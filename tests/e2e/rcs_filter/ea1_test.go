package rcs_filter

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/txplan"
)

const tzBridgeABIEnv = "XLAYER_RCS_E2E_TZBRIDGE_ABI_FILE"

// TestEA1AllowRuleWithAllBridgeEventAliases loads the deployed TZBridge Forge artifact, serves an
// allow rule containing every declared event alias, and proves a real EVM call emitting TZBridge's
// Paused event is included without producing a deny report.
func TestEA1AllowRuleWithAllBridgeEventAliases(gt *testing.T) {
	t := devtest.ParallelT(gt)
	abiFile := crossServiceEnv(t, tzBridgeABIEnv, "points to the deployed TZBridge Forge artifact TZBridge.json")
	eventABIs, pausedTopic := loadTZBridgeEventAliases(t, abiFile)
	t.Require().Contains(eventABIs, "Paused", "TZBridge artifact must declare the Paused event alias")

	cfg := loadRcsTestConfig(t)
	mock := StartMockRCS(t)
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.rules-version-poll-interval-ms=100",
		"--rcs-filter.deny-report-window-ms=100",
	)
	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	contract := deployPausedEmitter(t, sys, deployer, pausedTopic)
	probeSender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)

	// First prove the node has accepted and applied an event rule for this fixture. Without this
	// deny probe, the later allow call could pass under the filter's empty-rules default behavior.
	ruleID := "e2e-ea1-all-bridge-event-aliases"
	version := mock.ContentVersion() + 1
	denyRule := map[string]any{
		"id":               ruleID,
		"contract_address": contract.Hex(),
		"event_abis":       map[string]any{"Paused": eventABIs["Paused"]},
		"condition":        true,
		"action":           "deny",
	}
	t.Require().NoError(mock.SetRulesBody(mustJSON(map[string]any{
		"protocol_version": 1,
		"content_version":  version,
		"rules":            []any{denyRule},
	})), "serve EA1 Paused deny probe rule")
	awaitRulesSnapshot(t, mock, version)
	probeHash, probeRecord := sendPausedCallUntilReported(t, sys, mock, probeSender, contract, ruleID, 20*time.Second)
	assertNoCanonicalReceipts(t, sys, []common.Hash{probeHash}, denyReceiptTimeout)
	t.Require().True(mainRecordMatchesRule(probeRecord, ruleID), "Paused deny probe must match its configured rule")
	mock.ClearDenyBatches()

	version = mock.ContentVersion() + 1
	rule := map[string]any{
		"id":               ruleID,
		"contract_address": contract.Hex(),
		"event_abis":       eventABIs,
		"condition":        true,
		"action":           "allow",
	}
	t.Require().NoError(mock.SetRulesBody(mustJSON(map[string]any{
		"protocol_version": 1,
		"content_version":  version,
		"rules":            []any{rule},
	})), "serve EA1 allow rule with every TZBridge event alias")
	awaitRulesSnapshot(t, mock, version)
	// The ABI map is populated from the artifact; require multiple aliases so a malformed or
	// unexpectedly truncated artifact cannot silently weaken EA1.
	t.Require().Greater(len(eventABIs), 1, "EA1 must load the full TZBridge event ABI, not only Paused")

	receipt := sendPausedCallUntilIncluded(t, sender, contract, 30*time.Second)
	// The allow update may race one or more retries against the prior deny snapshot. Once this
	// receipt proves the new snapshot is active, discard those activation-probe reports so the
	// assertion below measures only reporting after the allowed call.
	mock.ClearDenyBatches()
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "Paused-emitting call must succeed")
	t.Require().NotEmpty(receipt.Logs, "fixture call must emit a real Paused log")
	pausedLogs := 0
	for _, eventLog := range receipt.Logs {
		if eventLog.Address == contract && len(eventLog.Topics) == 1 && eventLog.Topics[0] == pausedTopic {
			pausedLogs++
		}
	}
	t.Require().Equal(1, pausedLogs, "fixture must emit exactly one TZBridge Paused event")

	// Allow the configured reporter window to elapse before checking the asynchronous endpoint.
	time.Sleep(300 * time.Millisecond)
	t.Require().Equal(0, batchRecordCount(mock.DenyBatches()), "allowed Paused event must not create a deny batch")
}

func sendPausedCallUntilIncluded(t devtest.T, sender *dsl.EOA, contract common.Address, timeout time.Duration) *types.Receipt {
	deadline := time.Now().Add(timeout)
	var lastErr error
	var attempt uint64
	for time.Now().Before(deadline) {
		attempt++
		// A deny removes the tx and leaves a tombstone keyed by its hash. Incrementing value keeps
		// each activation probe unique, so retries after the allow snapshot arrives cannot be stuck
		// behind a previous denied transaction with the same sender/nonce/calldata.
		planned := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&contract), txplan.WithValue(eth.WeiU64(attempt)), txplan.WithGasLimit(200_000))
		ctx, cancel := context.WithTimeout(t.Ctx(), 2*time.Second)
		receipt, err := planned.Included.Eval(ctx)
		cancel()
		if err == nil {
			return receipt
		}
		lastErr = err
		time.Sleep(100 * time.Millisecond)
	}
	t.Require().NoError(fmt.Errorf("Paused call was not included under the full-alias allow rule within %s: %v", timeout, lastErr))
	return nil
}

func sendPausedCallUntilReported(t devtest.T, sys *presets.XLayer, mock *MockRCS, sender *dsl.EOA, contract common.Address, ruleID string, timeout time.Duration) (common.Hash, map[string]any) {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		txHash := submitTrackedCall(t, sender, contract, 200_000)
		for waitUntil := time.Now().Add(250 * time.Millisecond); time.Now().Before(waitUntil); time.Sleep(50 * time.Millisecond) {
			if record, found := findMockDenyRecord(mock.DenyBatches(), txHash, ruleID); found {
				return txHash, record
			}
			if receiptPresent(sys, txHash) {
				break
			}
		}
	}
	t.Require().NoError(fmt.Errorf("Paused deny probe did not reach the deny reporter within %s; failed upstream responses: %v", timeout, mock.FailedDenyForwards()))
	return common.Hash{}, nil
}

type tzBridgeArtifact struct {
	ABI []json.RawMessage `json:"abi"`
}

type tzBridgeABIEntry struct {
	Type      string `json:"type"`
	Name      string `json:"name"`
	Anonymous bool   `json:"anonymous"`
	Inputs    []struct {
		Name    string `json:"name"`
		Type    string `json:"type"`
		Indexed bool   `json:"indexed"`
	} `json:"inputs"`
}

func loadTZBridgeEventAliases(t devtest.T, filename string) (map[string]any, common.Hash) {
	content, err := os.ReadFile(filename)
	t.Require().NoError(err, "read TZBridge Forge artifact from %s", tzBridgeABIEnv)
	var artifact tzBridgeArtifact
	t.Require().NoError(json.Unmarshal(content, &artifact), "decode TZBridge Forge artifact")
	t.Require().NotEmpty(artifact.ABI, "TZBridge Forge artifact must contain an ABI")

	eventABIs := make(map[string]any)
	var pausedTopic common.Hash
	for _, rawEntry := range artifact.ABI {
		var entry tzBridgeABIEntry
		t.Require().NoError(json.Unmarshal(rawEntry, &entry), "decode TZBridge ABI entry")
		if entry.Type != "event" {
			continue
		}
		t.Require().NotEmpty(entry.Name, "TZBridge event must have a name")
		t.Require().NotContains(eventABIs, entry.Name, "TZBridge artifact contains duplicate event names")
		inputs := make([]map[string]any, 0, len(entry.Inputs))
		for _, input := range entry.Inputs {
			inputs = append(inputs, map[string]any{
				"name":    input.Name,
				"type":    input.Type,
				"indexed": input.Indexed,
			})
		}
		eventABIs[entry.Name] = map[string]any{
			"type":      "event",
			"name":      entry.Name,
			"anonymous": entry.Anonymous,
			"inputs":    inputs,
		}
		if entry.Name == "Paused" {
			var signature strings.Builder
			signature.WriteString("Paused(")
			for i, input := range entry.Inputs {
				if i > 0 {
					signature.WriteByte(',')
				}
				signature.WriteString(input.Type)
			}
			signature.WriteByte(')')
			pausedTopic = crypto.Keccak256Hash([]byte(signature.String()))
		}
	}
	t.Require().NotEmpty(eventABIs, "TZBridge ABI must contain event aliases")
	t.Require().NotEqual(common.Hash{}, pausedTopic, "TZBridge ABI must contain Paused event")
	return eventABIs, pausedTopic
}

// deployPausedEmitter installs a small real EVM contract whose call emits the exact Paused event
// declared in TZBridge.json, with msg.sender encoded as the non-indexed account argument.
func deployPausedEmitter(t devtest.T, sys *presets.XLayer, owner *dsl.EOA, pausedTopic common.Hash) common.Address {
	runtime := common.FromHex("0x336000527f" + hex.EncodeToString(pausedTopic[:]) + "60206000a100")
	t.Require().LessOrEqual(len(runtime), 255, "fixture runtime must fit PUSH1 init-code length")
	length := fmt.Sprintf("%02x", len(runtime))
	creation := common.FromHex("0x60" + length + "600c60003960" + length + "6000f3" + hex.EncodeToString(runtime))
	planned := txplan.NewPlannedTx(owner.Plan(), txplan.WithData(creation), txplan.WithGasLimit(250_000))
	ctx, cancel := context.WithTimeout(t.Ctx(), 30*time.Second)
	defer cancel()
	receipt, err := planned.Included.Eval(ctx)
	t.Require().NoError(err, "deploy Paused EVM fixture")
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "Paused EVM fixture deployment must succeed")
	t.Require().NotEqual(common.Address{}, receipt.ContractAddress, "Paused EVM fixture must have a contract address")
	return receipt.ContractAddress
}
