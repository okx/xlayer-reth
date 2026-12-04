package rcs_filter

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-node/rollup/derive"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/txintent/bindings"
	"github.com/ethereum-optimism/optimism/op-service/txintent/contractio"
	"github.com/ethereum-optimism/optimism/op-service/txplan"

	xcommon "github.com/okx/xlayer-reth/tests/common"
)

const (
	fd5ReceiptTimeout   = 20 * time.Second
	fd7ReceiptTimeout   = 8 * time.Second
	fd7MaxBatchRecords  = 2
	fd2MaxEventBindings = 1
)

type ordinaryTxEvidence struct {
	Case                  string `json:"case"`
	FilterEnabled         bool   `json:"filter_enabled"`
	ChainID               uint64 `json:"chain_id"`
	From                  string `json:"from"`
	To                    string `json:"to"`
	TxHash                string `json:"tx_hash"`
	ReceiptStatus         uint64 `json:"receipt_status"`
	CanonicalReceipt      bool   `json:"canonical_receipt"`
	DenyEvidence          bool   `json:"deny_evidence"`
	RcsUnavailableAtSend  *bool  `json:"rcs_unavailable_at_send,omitempty"`
	ActiveRuleID          string `json:"active_rule_id,omitempty"`
	RcsRuleSnapshotLoaded bool   `json:"rcs_rule_snapshot_loaded,omitempty"`
}

type fd7TransactionEvidence struct {
	From     string `json:"from"`
	To       string `json:"to"`
	TxHash   string `json:"tx_hash"`
	RecordID string `json:"record_id"`
}

type fd7BatchEvidence struct {
	BatchID string `json:"batch_id"`
	Size    int    `json:"size"`
}

type fd7Evidence struct {
	Case              string                   `json:"case"`
	ChainID           uint64                   `json:"chain_id"`
	RuleID            string                   `json:"rule_id"`
	ConfiguredLimit   int                      `json:"configured_max_records"`
	Transactions      []fd7TransactionEvidence `json:"transactions"`
	Batches           []fd7BatchEvidence       `json:"batches"`
	TotalBatchRecords int                      `json:"total_batch_records"`
}

// TestFD5FilterDisabledTransaction starts a complete XLayer devstack without the RCS filter,
// mines an ordinary transfer, and writes a receipt artifact with no deny evidence.
func TestFD5FilterDisabledTransaction(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FD5_EVIDENCE_FILE")
	cfg := loadRcsTestConfig(t)
	sys := presets.NewXLayer(t, presets.WithLocalContractSourcesAt(cfg.ForgeArtifactsDir()))

	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	to := sys.Wallet.NewEOA(sys.L2EL).Address()
	planned := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.OneGWei))
	receipt, err := planned.Included.Eval(t.Ctx())
	t.Require().NoError(err, "ordinary transfer must be included with the filter disabled")
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "ordinary transfer must succeed")

	evidence := ordinaryTxEvidence{
		Case:             "FD5",
		FilterEnabled:    false,
		ChainID:          sys.L2EL.ChainID().ToBig().Uint64(),
		From:             sender.Address().Hex(),
		To:               to.Hex(),
		TxHash:           receipt.TxHash.Hex(),
		ReceiptStatus:    receipt.Status,
		CanonicalReceipt: true,
		DenyEvidence:     false,
	}
	writeFixtureEvidence(t, evidenceFile, evidence)
}

// TestFD8RcsOutageDoesNotBlockAllowTransaction starts the filter against the local RCS mock,
// installs an allow rule, stops RCS, then proves a real transfer still reaches a successful
// canonical receipt while the endpoint is unavailable.
func TestFD8RcsOutageDoesNotBlockAllowTransaction(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FD8_EVIDENCE_FILE")
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCS(t)
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.rules-version-poll-interval-ms=100",
	)

	probeSender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	warmupSenders := sys.FunderL2.NewFundedEOAs(3, eth.OneEther)
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	target := common.HexToAddress("0x000000000000000000000000000000000000d008")
	mock.ActivateEmergencyRules()
	_, _ = sendUntilDenied(t, sys, probeSender)
	t.Require().Eventually(func() bool {
		return batchRecordCount(mock.DenyBatches()) > 0
	}, 10*time.Second, 100*time.Millisecond, "FD8 probe denial must reach the mock RCS before rule replacement")
	ruleID := "e2e-fd8-allow"
	ruleVersion := mock.ContentVersion() + 1
	t.Require().NoError(mock.SetRulesBody(targetRuleBody(ruleVersion, ruleID, target, "allow")),
		"serve FD8 allow rule")
	awaitRulesSnapshot(t, mock, ruleVersion)
	allowActive := false
	for _, warmupSender := range warmupSenders {
		if transferIncluded(t, sys, warmupSender, target, 3*time.Second) {
			allowActive = true
			break
		}
	}
	t.Require().True(allowActive, "FD8 allow rule must be active on the sequencer before taking RCS offline")
	mock.ClearDenyBatches()

	mock.Close()
	endpointAvailable := mockEndpointAvailable(mock.URL())
	t.Require().False(endpointAvailable, "RCS endpoint must be unavailable before sending the allow transaction")

	planned := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&target), txplan.WithValue(eth.OneGWei))
	receipt, err := planned.Included.Eval(t.Ctx())
	t.Require().NoError(err, "allow transfer must be included while RCS is down")
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "allow transfer must succeed while RCS is down")

	rcsUnavailable := true
	evidence := ordinaryTxEvidence{
		Case:                  "FD8",
		FilterEnabled:         true,
		ChainID:               sys.L2EL.ChainID().ToBig().Uint64(),
		From:                  sender.Address().Hex(),
		To:                    target.Hex(),
		TxHash:                receipt.TxHash.Hex(),
		ReceiptStatus:         receipt.Status,
		CanonicalReceipt:      true,
		DenyEvidence:          false,
		RcsUnavailableAtSend:  &rcsUnavailable,
		ActiveRuleID:          ruleID,
		RcsRuleSnapshotLoaded: true,
	}
	writeFixtureEvidence(t, evidenceFile, evidence)
}

// TestFD7DenyReportsRespectBatchLimit sends three separate real denials with a reporter batch
// limit of two, then verifies each exact transaction in Main RCS and records the accepted batch
// sizes for the e2e-v2 database checks.
func TestFD7DenyReportsRespectBatchLimit(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FD7_EVIDENCE_FILE")
	mainRCSURL, ruleID := requiredMainRCSInputs(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainRCSURL)
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.deny-report-max-records=2",
		"--rcs-filter.deny-report-window-ms=5000",
	)
	probeSender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	senders := sys.FunderL2.NewFundedEOAs(3, eth.OneEther)
	baselineTo := common.HexToAddress("0x000000000000000000000000000000000000d1234")
	t.Require().True(transferIncluded(t, sys, probeSender, baselineTo, denyReceiptTimeout),
		"FD7 probe sender must be usable while the mock still serves empty rules")
	ruleVersion := mock.ContentVersion() + 1
	t.Require().NoError(mock.SetRulesBody(emergencyRulesBody(t, ruleVersion, ruleID)),
		"serve FD7 deny rule")
	awaitRulesSnapshot(t, mock, ruleVersion)
	probeHash, _ := sendUntilDenied(t, sys, probeSender)
	_ = waitForMainRcsDenyRecord(t, mainRCSURL, probeSender.Address(), probeHash, ruleID)
	mock.ClearDenyBatches()

	txHashes := make([]common.Hash, len(senders))
	recipients := make([]common.Address, len(senders))
	for i, sender := range senders {
		to := sys.Wallet.NewEOA(sys.L2EL).Address()
		recipients[i] = to
		txHashes[i] = submitTrackedTransfer(t, sender, to)
	}
	assertNoCanonicalReceipts(t, sys, txHashes, fd7ReceiptTimeout)

	transactions := make([]fd7TransactionEvidence, 0, len(senders))
	for i, sender := range senders {
		recordID := waitForMainRcsDenyRecord(t, mainRCSURL, sender.Address(), txHashes[i], ruleID)
		transactions = append(transactions, fd7TransactionEvidence{
			From:     sender.Address().Hex(),
			To:       recipients[i].Hex(),
			TxHash:   txHashes[i].Hex(),
			RecordID: recordID,
		})
	}

	var batches []denyBatch
	t.Require().Eventually(func() bool {
		batches = mock.DenyBatches()
		return batchRecordCount(batches) == len(txHashes)
	}, 30*time.Second, 100*time.Millisecond, "all three FD7 deny records must be ACKed by Main RCS")

	evidence := fd7Evidence{
		Case:              "FD7",
		ChainID:           sys.L2EL.ChainID().ToBig().Uint64(),
		RuleID:            ruleID,
		ConfiguredLimit:   fd7MaxBatchRecords,
		Transactions:      transactions,
		TotalBatchRecords: batchRecordCount(batches),
	}
	for _, batch := range batches {
		size := len(batch.Records)
		t.Require().LessOrEqual(size, fd7MaxBatchRecords, "FD7 batch size must respect the configured record limit")
		evidence.Batches = append(evidence.Batches, fd7BatchEvidence{BatchID: batch.BatchID, Size: size})
	}
	t.Require().GreaterOrEqual(len(evidence.Batches), 2, "three deny records must split across multiple requests at a limit of two")
	t.Require().Equal(len(txHashes), evidence.TotalBatchRecords, "FD7 reporter batches must contain exactly the three test records")
	writeFixtureEvidence(t, evidenceFile, evidence)
}

type duplicateDenyEvidence struct {
	Case            string `json:"case"`
	ChainID         uint64 `json:"chain_id"`
	From            string `json:"from"`
	To              string `json:"to"`
	TxHash          string `json:"tx_hash"`
	RuleID          string `json:"rule_id"`
	RecordID        string `json:"record_id"`
	SubmissionCount int    `json:"submission_count"`
	DBRowCount      int    `json:"db_row_count"`
}

type budgetDenyEvidence struct {
	Case             string `json:"case"`
	ChainID          uint64 `json:"chain_id"`
	From             string `json:"from"`
	To               string `json:"to"`
	TxHash           string `json:"tx_hash"`
	RuleID           string `json:"rule_id"`
	RecordID         string `json:"record_id"`
	DenyType         string `json:"deny_type"`
	ReasonCode       string `json:"reason_code"`
	TransferLogs     int    `json:"transfer_logs"`
	MaxEventBindings int    `json:"max_event_bindings"`
}

// TestFD6DuplicateDeniedTransactionIsIdempotent resubmits the same signed raw transaction twice
// and checks that Main RCS stores a single row for its deterministic record ID.
func TestFD6DuplicateDeniedTransactionIsIdempotent(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FD6_EVIDENCE_FILE")
	mainURL, ruleID := requiredMainRCSInputs(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(), "--rcs-filter.rules-version-poll-interval-ms=100")
	probe := sys.FunderL2.NewFundedEOA(eth.OneEther)
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	to := common.HexToAddress("0x000000000000000000000000000000000000d006")
	t.Require().True(transferIncluded(t, sys, probe, to, denyReceiptTimeout), "probe sender must work before deny rules")
	version := mock.ContentVersion() + 1
	t.Require().NoError(mock.SetRulesBody(emergencyRulesBody(t, version, ruleID)), "serve FD6 deny rule")
	awaitRulesSnapshot(t, mock, version)
	probeHash, _ := sendUntilDenied(t, sys, probe)
	_ = waitForMainRcsDenyRecord(t, mainURL, probe.Address(), probeHash, ruleID)
	mock.ClearDenyBatches()

	planned := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.OneGWei))
	signed, err := planned.Signed.Eval(t.Ctx())
	t.Require().NoError(err, "sign the FD6 transaction once")
	raw, err := signed.MarshalBinary()
	t.Require().NoError(err, "encode the FD6 raw transaction")
	for i := 0; i < 2; i++ {
		var returned common.Hash
		err := sys.L2EL.EthClient().RPC().CallContext(t.Ctx(), &returned, "eth_sendRawTransaction", hexutil.Encode(raw))
		if err != nil {
			t.Logger().Info("FD6 raw transaction submission returned an error", "submission", i+1, "tx_hash", signed.Hash(), "err", err)
		} else {
			t.Require().Equal(signed.Hash(), returned, "both submissions must identify the same transaction")
		}
	}
	assertNoCanonicalReceipts(t, sys, []common.Hash{signed.Hash()}, 8*time.Second)
	rows := waitForMainRcsRecords(t, mainURL, sender.Address(), signed.Hash(), ruleID)
	t.Require().Len(rows, 1, "repeated submission must produce exactly one Main RCS row")
	evidence := duplicateDenyEvidence{
		Case: "FD6", ChainID: sys.L2EL.ChainID().ToBig().Uint64(), From: sender.Address().Hex(),
		To: to.Hex(), TxHash: signed.Hash().Hex(), RuleID: ruleID, RecordID: mainRecordID(rows[0]),
		SubmissionCount: 2, DBRowCount: len(rows),
	}
	t.Require().NotEmpty(evidence.RecordID, "stored FD6 row must include record_id")
	writeFixtureEvidence(t, evidenceFile, evidence)
}

// TestFD2MatchingBudgetFailClose makes one real contract call emit two Transfer logs while the
// filter permits only one event binding, then verifies the canonical denial and reported budget
// reason in Main RCS.
func TestFD2MatchingBudgetFailClose(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FD2_EVIDENCE_FILE")
	mainURL, ruleID := requiredMainRCSInputs(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.rules-version-poll-interval-ms=100",
		"--rcs-filter.max-event-bindings-per-tx=1",
	)
	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	probeSender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	contract := deployDoubleEmitter(t, sys, deployer)
	warmupHash := submitTrackedCall(t, probeSender, contract, 500_000)
	t.Require().True(waitForCanonicalReceipt(t, sys, warmupHash, denyReceiptTimeout), "double-emitter call must work before rules")
	probeReceipt := receiptForHash(t, sys, warmupHash)
	transferLogs := countTransferLogs(probeReceipt, transferTopic0)
	t.Require().Equal(2, transferLogs, "double-emitter fixture must produce two real Transfer logs")

	version := mock.ContentVersion() + 1
	t.Require().NoError(mock.SetRulesBody(eventBudgetRuleBody(version, ruleID, contract)), "serve FD2 event binding rule")
	awaitRulesSnapshot(t, mock, version)
	probeHash, probeRecord := sendCallUntilReported(t, sys, mock, probeSender, contract, ruleID, 30*time.Second)
	probeRows := waitForMainRcsRecords(t, mainURL, probeSender.Address(), probeHash, ruleID)
	t.Require().NotEmpty(probeRows, "FD2 probe denial must be reported")
	t.Require().Equal("other", recordString(probeRecord, "deny_type"), "budget fail-close must use the Main RCS compatible deny_type")
	t.Require().Equal("matching_budget_exceeded", recordString(probeRecord, "reason_code"), "probe must report the matching budget failure")
	mock.ClearDenyBatches()

	txHash := submitTrackedCall(t, sender, contract, 500_000)
	assertNoCanonicalReceipts(t, sys, []common.Hash{txHash}, denyReceiptTimeout)
	rows := waitForMainRcsRecords(t, mainURL, sender.Address(), txHash, ruleID)
	t.Require().NotEmpty(rows, "FD2 transaction must be reported to Main RCS")
	record := waitForMockDenyRecord(t, mock, txHash, 10*time.Second)
	t.Require().Equal("other", recordString(record, "deny_type"), "FD2 budget fail-close must use the Main RCS compatible deny_type")
	t.Require().Equal("matching_budget_exceeded", recordString(record, "reason_code"), "FD2 report must identify the exhausted matching budget")
	evidence := budgetDenyEvidence{
		Case: "FD2", ChainID: sys.L2EL.ChainID().ToBig().Uint64(), From: sender.Address().Hex(), To: contract.Hex(),
		TxHash: txHash.Hex(), RuleID: ruleID, RecordID: mainRecordID(rows[0]), DenyType: recordString(record, "deny_type"),
		ReasonCode: recordString(record, "reason_code"), TransferLogs: transferLogs, MaxEventBindings: fd2MaxEventBindings,
	}
	t.Require().NotEmpty(evidence.RecordID, "FD2 row must include record_id")
	writeFixtureEvidence(t, evidenceFile, evidence)
}

type auditDenyEvidence struct {
	Case       string `json:"case"`
	ChainID    uint64 `json:"chain_id"`
	From       string `json:"from"`
	To         string `json:"to"`
	TxHash     string `json:"tx_hash"`
	RuleID     string `json:"rule_id"`
	RecordID   string `json:"record_id"`
	DenyType   string `json:"deny_type"`
	ReasonCode string `json:"reason_code"`
}

// TestFD3AuditWithdrawSubmittedDenied emits a real WithdrawSubmitted log from a deployed
// full-devstack EVM fixture, routes it through an audit rule, receives denied from RCS query,
// and verifies that the resulting filter_deny record reaches Main RCS.
func TestFD3AuditWithdrawSubmittedDenied(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FD3_EVIDENCE_FILE")
	mainURL, ruleID := requiredMainRCSInputs(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	mock.SetAuditDecision("denied")
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(), "--rcs-filter.rules-version-poll-interval-ms=100")
	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	probeSender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	contract := deployWithdrawSubmittedEmitter(t, sys, deployer)
	warmupHash := submitTrackedCall(t, probeSender, contract, 500_000)
	t.Require().True(waitForCanonicalReceipt(t, sys, warmupHash, denyReceiptTimeout), "WithdrawSubmitted fixture call must be included before audit rules")
	transferTopic := crypto.Keccak256Hash([]byte("WithdrawSubmitted(bytes32,address,address,address,uint256,uint256,uint64)"))
	t.Require().Equal(1, countTransferLogs(receiptForHash(t, sys, warmupHash), transferTopic), "fixture must emit a real WithdrawSubmitted event")

	version := mock.ContentVersion() + 1
	t.Require().NoError(mock.SetRulesBody(withdrawAuditRuleBody(version, ruleID, contract)), "serve FD3 audit rule")
	awaitRulesSnapshot(t, mock, version)
	probeHash, _ := sendCallUntilReported(t, sys, mock, probeSender, contract, ruleID, 30*time.Second)
	probeRows := waitForMainRcsRecords(t, mainURL, probeSender.Address(), probeHash, ruleID)
	t.Require().NotEmpty(probeRows, "FD3 probe audit denial must reach Main RCS")
	t.Require().Equal("deny_by_audit", recordString(waitForMockDenyRecord(t, mock, probeHash, 10*time.Second), "deny_type"))
	mock.ClearDenyBatches()

	txHash := submitTrackedCall(t, sender, contract, 500_000)
	assertNoCanonicalReceipts(t, sys, []common.Hash{txHash}, denyReceiptTimeout)
	record := waitForMockDenyRecord(t, mock, txHash, 10*time.Second)
	rows := waitForMainRcsRecords(t, mainURL, sender.Address(), txHash, ruleID)
	t.Require().NotEmpty(rows, "FD3 audited transaction denial must be stored in Main RCS")
	t.Require().Equal("deny_by_audit", recordString(record, "deny_type"))
	t.Require().Equal("rcs_audit_denied", recordString(record, "reason_code"))
	evidence := auditDenyEvidence{
		Case: "FD3", ChainID: sys.L2EL.ChainID().ToBig().Uint64(), From: sender.Address().Hex(), To: contract.Hex(),
		TxHash: txHash.Hex(), RuleID: ruleID, RecordID: mainRecordID(rows[0]),
		DenyType: recordString(record, "deny_type"), ReasonCode: recordString(record, "reason_code"),
	}
	t.Require().NotEmpty(evidence.RecordID, "FD3 row must include record_id")
	writeFixtureEvidence(t, evidenceFile, evidence)
}

func withdrawAuditRuleBody(version uint64, ruleID string, contract common.Address) []byte {
	return mustJSON(map[string]any{
		"protocol_version": 1,
		"content_version":  version,
		"rules": []any{map[string]any{
			"id":               ruleID,
			"contract_address": contract.Hex(),
			"event_abis": map[string]any{"withdraw": map[string]any{
				"type": "event", "name": "WithdrawSubmitted", "anonymous": false,
				"inputs": []any{
					map[string]any{"name": "txhashFromTZ", "type": "bytes32", "indexed": true},
					map[string]any{"name": "from", "type": "address", "indexed": true},
					map[string]any{"name": "to", "type": "address", "indexed": true},
					map[string]any{"name": "tokenAddress", "type": "address", "indexed": false},
					map[string]any{"name": "amountTZ", "type": "uint256", "indexed": false},
					map[string]any{"name": "amountEVM", "type": "uint256", "indexed": false},
					map[string]any{"name": "claimableAt", "type": "uint64", "indexed": false},
				},
			}},
			"audit_types": []string{"withdraw"}, "condition": true, "action": "audit", "audit_timeout_action": "deny",
		}},
	})
}

func deployWithdrawSubmittedEmitter(t devtest.T, sys *presets.XLayer, owner *dsl.EOA) common.Address {
	from := common.HexToAddress("0x000000000000000000000000000000000000f003")
	to := common.HexToAddress("0x000000000000000000000000000000000000f004")
	token := common.HexToAddress("0x000000000000000000000000000000000000f005")
	txHash := common.HexToHash("0x1234000000000000000000000000000000000000000000000000000000005678")
	topic0 := crypto.Keccak256Hash([]byte("WithdrawSubmitted(bytes32,address,address,address,uint256,uint256,uint64)"))
	var runtime strings.Builder
	appendMStore := func(value []byte, offset byte) {
		runtime.WriteString(pushBytes(value))
		runtime.WriteString(fmt.Sprintf("60%02x52", offset))
	}
	appendMStore(token.Bytes(), 0x00)
	appendMStore([]byte{0x0f, 0x42, 0x40}, 0x20) // 1,000,000
	appendMStore([]byte{0x01}, 0x40)
	appendMStore([]byte{0x01}, 0x60)
	runtime.WriteString(pushBytes(to.Bytes()))
	runtime.WriteString(pushBytes(from.Bytes()))
	runtime.WriteString(pushBytes(txHash.Bytes()))
	runtime.WriteString(pushBytes(topic0.Bytes()))
	runtime.WriteString("60806000a400") // LOG4 over four ABI data words, then STOP.
	runtimeCode := runtime.String()
	runtimeBytes := common.FromHex("0x" + runtimeCode)
	t.Require().LessOrEqual(len(runtimeBytes), 255, "fixture runtime must fit PUSH1 init-code length")
	length := fmt.Sprintf("%02x", len(runtimeBytes))
	creation := common.FromHex("0x60" + length + "600c60003960" + length + "6000f3" + runtimeCode)
	planned := txplan.NewPlannedTx(owner.Plan(), txplan.WithValue(eth.ZeroWei), txplan.WithData(creation), txplan.WithGasLimit(1_000_000))
	receipt, err := planned.Included.Eval(t.Ctx())
	t.Require().NoError(err, "deploy WithdrawSubmitted EVM emitter")
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "WithdrawSubmitted emitter deployment must succeed")
	t.Require().NotEqual(common.Address{}, receipt.ContractAddress)
	return receipt.ContractAddress
}

func pushBytes(data []byte) string {
	return fmt.Sprintf("%02x", 0x5f+len(data)) + common.Bytes2Hex(data)
}

type forceTxEvidence struct {
	Case               string `json:"case"`
	ChainID            uint64 `json:"chain_id"`
	SourceHash         string `json:"source_hash"`
	DepositTxHash      string `json:"deposit_tx_hash"`
	ReceiptStatus      uint64 `json:"receipt_status"`
	OnchainBlockNumber uint64 `json:"onchain_block_number"`
	BlockHash          string `json:"block_hash"`
	InterceptedAt      string `json:"intercepted_at"`
}

// TestFTX7CanonicalFailedDeposit reports an actual failed L1-originated deposit after its
// failed receipt is committed to the canonical XLayer chain, then verifies the on-chain
// projection persisted in Main RCS's force_tx_record.
func TestFTX7CanonicalFailedDeposit(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FTX7_EVIDENCE_FILE")
	mainURL := requiredMainRCSURL(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())

	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	creationCode := common.FromHex("0x6005600c60003960056000f360006000fd") // runtime: REVERT(0, 0)
	deploy := txplan.NewPlannedTx(deployer.Plan(), txplan.WithData(creationCode), txplan.WithGasLimit(100_000))
	deployReceipt, err := deploy.Included.Eval(t.Ctx())
	t.Require().NoError(err, "deploy an EVM contract that always reverts")
	t.Require().Equal(types.ReceiptStatusSuccessful, deployReceipt.Status)
	t.Require().NotEqual(common.Address{}, deployReceipt.ContractAddress)

	l1Sender := sys.FunderL1.NewFundedEOA(eth.OneEther)
	portalAddr := sys.L2Chain.DepositContractAddr()
	portal := bindings.NewBindings[bindings.OptimismPortal2](
		bindings.WithClient(sys.L1EL.EthClient()), bindings.WithTo(portalAddr), bindings.WithTest(t),
	)
	minimumGas, err := contractio.Read(portal.MinimumGasLimit(0), t.Ctx())
	t.Require().NoError(err, "read portal minimum deposit gas")
	gasLimit := minimumGas
	if gasLimit < 100_000 {
		gasLimit = 100_000
	}
	l1Receipt, err := contractio.Write(
		portal.DepositTransaction(deployReceipt.ContractAddress, eth.ZeroWei, gasLimit, false, nil),
		t.Ctx(), l1Sender.Plan(),
	)
	t.Require().NoError(err, "submit L1 portal deposit to reverting contract")
	t.Require().Equal(types.ReceiptStatusSuccessful, l1Receipt.Status, "L1 portal transaction must succeed")

	var deposit *types.DepositTx
	for _, log := range l1Receipt.Logs {
		if parsed, parseErr := derive.UnmarshalDepositLogEvent(log); parseErr == nil {
			deposit = parsed
			break
		}
	}
	t.Require().NotNil(deposit, "L1 portal receipt must contain TransactionDeposited")
	depositTx := types.NewTx(deposit)
	l2Receipt := xcommon.WaitForReceipt(t, sys.L2EL.EthClient(), depositTx.Hash(), 2*time.Minute)
	t.Require().Equal(types.ReceiptStatusFailed, l2Receipt.Status, "deposit must fail in a canonical L2 receipt")
	t.Require().Equal(deposit.SourceHash, depositTx.SourceHash(), "source hash must come from the canonical L1 deposit log")

	record := waitForMainRcsForceTxRecord(t, mock, mainURL, sys.L2EL.ChainID().ToBig().Uint64(), deposit.SourceHash)
	t.Require().Equal(deposit.SourceHash.Hex(), strings.ToLower(record.SourceHash))
	t.Require().NotNil(record.OnchainBlockNumber, "force_tx_record must include canonical block number")
	t.Require().Equal(l2Receipt.BlockNumber.Uint64(), uint64(*record.OnchainBlockNumber))
	t.Require().Equal(l2Receipt.BlockHash.Hex(), strings.ToLower(record.BlockHash))
	t.Require().Equal(depositTx.Hash().Hex(), strings.ToLower(record.DepositTxHash))
	t.Require().NotNil(record.InterceptedAt, "force_tx_record must include interception timestamp")

	evidence := forceTxEvidence{
		Case: "FTX7", ChainID: sys.L2EL.ChainID().ToBig().Uint64(), SourceHash: deposit.SourceHash.Hex(),
		DepositTxHash: depositTx.Hash().Hex(), ReceiptStatus: l2Receipt.Status,
		OnchainBlockNumber: uint64(*record.OnchainBlockNumber), BlockHash: record.BlockHash,
		InterceptedAt: record.InterceptedAt.UTC().Format(time.RFC3339Nano),
	}
	writeFixtureEvidence(t, evidenceFile, evidence)
}

type mainRcsForceTxRecord struct {
	ChainID            string     `json:"chain_id"`
	SourceHash         string     `json:"source_hash"`
	OnchainBlockNumber *int64     `json:"onchain_block_number"`
	BlockHash          string     `json:"block_hash"`
	DepositTxHash      string     `json:"deposit_tx_hash"`
	InterceptedAt      *time.Time `json:"intercepted_at"`
}

func waitForMainRcsForceTxRecord(t devtest.T, mock *MockRCS, mainURL string, chainID uint64, sourceHash common.Hash) mainRcsForceTxRecord {
	endpoint, err := url.Parse(mainURL + "/force-tx-records")
	t.Require().NoError(err, "parse Main RCS Force Tx URL")
	query := endpoint.Query()
	query.Set("chain_id", fmt.Sprint(chainID))
	query.Set("source_hash", sourceHash.Hex())
	endpoint.RawQuery = query.Encode()
	client := &http.Client{Timeout: 5 * time.Second}
	ctx, cancel := context.WithTimeout(t.Ctx(), 30*time.Second)
	defer cancel()
	ticker := time.NewTicker(250 * time.Millisecond)
	defer ticker.Stop()
	var lastErr error
	for {
		request, requestErr := http.NewRequestWithContext(ctx, http.MethodGet, endpoint.String(), nil)
		if requestErr != nil {
			lastErr = requestErr
		} else if response, doErr := client.Do(request); doErr != nil {
			lastErr = doErr
		} else {
			var payload struct {
				Records []mainRcsForceTxRecord `json:"records"`
			}
			decodeErr := json.NewDecoder(response.Body).Decode(&payload)
			response.Body.Close()
			if decodeErr != nil {
				lastErr = decodeErr
			} else if response.StatusCode != http.StatusOK {
				lastErr = fmt.Errorf("GET /force-tx-records returned %s", response.Status)
			} else if len(payload.Records) > 0 {
				record := payload.Records[0]
				if record.OnchainBlockNumber != nil && record.BlockHash != "" && record.DepositTxHash != "" && record.InterceptedAt != nil {
					return record
				}
				lastErr = fmt.Errorf("force_tx_record for source_hash=%s exists but canonical projection is still partial", sourceHash)
			} else {
				lastErr = fmt.Errorf("no force_tx_record for source_hash=%s yet", sourceHash)
			}
		}
		select {
		case <-ctx.Done():
			t.Require().NoError(fmt.Errorf("timed out waiting for Main RCS force_tx_record: %w; failed forwards: %v", lastErr, mock.FailedDenyForwards()))
			return mainRcsForceTxRecord{}
		case <-ticker.C:
		}
	}
}

func requiredMainRCSURL(t devtest.T) string {
	return strings.TrimRight(crossServiceEnv(t, "XLAYER_RCS_E2E_MAIN_URL", "points to Main RCS"), "/")
}

func requiredMainRCSInputs(t devtest.T) (string, string) {
	mainURL := requiredMainRCSURL(t)
	ruleID := crossServiceEnv(t, "XLAYER_RCS_E2E_RULE_ID", "identifies the active Main RCS rule")
	return mainURL, ruleID
}

func eventBudgetRuleBody(version uint64, ruleID string, contract common.Address) []byte {
	transferABI := map[string]any{
		"type": "event", "name": "Transfer", "anonymous": false,
		"inputs": []any{
			map[string]any{"name": "from", "type": "address", "indexed": true},
			map[string]any{"name": "to", "type": "address", "indexed": true},
			map[string]any{"name": "value", "type": "uint256", "indexed": false},
		},
	}
	return mustJSON(map[string]any{
		"protocol_version": 1, "content_version": version,
		"rules": []any{map[string]any{
			"id": ruleID, "contract_address": contract.Hex(),
			"event_abis": map[string]any{"transfer": transferABI, "transfer_alias": transferABI},
			"condition":  true, "action": "deny",
		}},
	})
}

func submitTrackedCall(t devtest.T, sender *dsl.EOA, to common.Address, gas uint64) common.Hash {
	planned := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.ZeroWei), txplan.WithGasLimit(gas))
	signed, err := planned.Signed.Eval(t.Ctx())
	t.Require().NoError(err, "sign tracked contract call")
	if _, err := planned.Submitted.Eval(t.Ctx()); err != nil {
		t.Logger().Info("Tracked contract call rejected at submission", "tx_hash", signed.Hash(), "err", err)
	}
	return signed.Hash()
}

func sendCallUntilReported(t devtest.T, sys *presets.XLayer, mock *MockRCS, sender *dsl.EOA, to common.Address, ruleID string, timeout time.Duration) (common.Hash, map[string]any) {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		hash := submitTrackedCall(t, sender, to, 500_000)
		if record, found := findMockDenyRecord(mock.DenyBatches(), hash, ruleID); found {
			return hash, record
		}
		if receiptPresent(sys, hash) {
			continue
		}
		if record, found := findMockDenyRecord(mock.DenyBatches(), hash, ruleID); found {
			return hash, record
		}
	}
	t.Require().NoError(fmt.Errorf("FD2 matching budget rule did not produce a reported denial within 30 seconds; failed upstream responses: %v", mock.FailedDenyForwards()))
	return common.Hash{}, nil
}

func receiptPresent(sys *presets.XLayer, txHash common.Hash) bool {
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	receipt, err := sys.L2EL.EthClient().TransactionReceipt(ctx, txHash)
	return err == nil && receipt != nil
}

func waitForMockDenyRecord(t devtest.T, mock *MockRCS, txHash common.Hash, timeout time.Duration) map[string]any {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if record, found := findMockDenyRecord(mock.DenyBatches(), txHash, ""); found {
			return record
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Require().NoError(fmt.Errorf("raw deny record for %s did not reach mock RCS; failed upstream responses: %v", txHash, mock.FailedDenyForwards()))
	return nil
}

func findMockDenyRecord(batches []denyBatch, txHash common.Hash, ruleID string) (map[string]any, bool) {
	for _, batch := range batches {
		for _, raw := range batch.Records {
			var record map[string]any
			if json.Unmarshal(raw, &record) != nil || recordString(record, "tx_hash") != txHash.Hex() {
				continue
			}
			if recordString(record, "record_type") != "filter_deny" {
				continue
			}
			if ruleID != "" && !mainRecordMatchesRule(record, ruleID) {
				continue
			}
			return record, true
		}
	}
	return nil, false
}

func receiptForHash(t devtest.T, sys *presets.XLayer, txHash common.Hash) *types.Receipt {
	ctx, cancel := context.WithTimeout(t.Ctx(), 20*time.Second)
	defer cancel()
	receipt, err := sys.L2EL.EthClient().TransactionReceipt(ctx, txHash)
	t.Require().NoError(err, "read successful fixture transaction receipt")
	t.Require().NotNil(receipt)
	return receipt
}

func countTransferLogs(receipt *types.Receipt, topic common.Hash) int {
	count := 0
	for _, log := range receipt.Logs {
		if len(log.Topics) > 0 && log.Topics[0] == topic {
			count++
		}
	}
	return count
}

func deployDoubleEmitter(t devtest.T, sys *presets.XLayer, owner *dsl.EOA) common.Address {
	logCode := "600260017f" + strings.TrimPrefix(transferTopic0.Hex(), "0x") + "60206000a3"
	runtime := "602a6000526001600055" + logCode + logCode + "00"
	creation := common.FromHex("0x605f600c600039605f6000f3" + runtime)
	planned := txplan.NewPlannedTx(owner.Plan(), txplan.WithValue(eth.ZeroWei), txplan.WithData(creation), txplan.WithGasLimit(750_000))
	receipt, err := planned.Included.Eval(t.Ctx())
	t.Require().NoError(err, "deploy FD2 double-emitter contract")
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "FD2 fixture deployment must succeed")
	t.Require().NotEqual(common.Address{}, receipt.ContractAddress)
	return receipt.ContractAddress
}

func loadRcsTestConfig(t devtest.T) *xcommon.XLayerConfig {
	cfg, err := xcommon.LoadXLayerConfig()
	t.Require().NoError(err, "harness config must load")
	t.Require().NoError(cfg.RequireExecutionBinary(),
		"RUST_BINARY_PATH_OP_RETH must point to a system-installed XLayer reth binary")
	return cfg
}

// crossServiceEnv returns an input that only the cross-service e2e-v2 environment provides
// (Main RCS, evidence/coordination files, external artifacts). When it is unset, as in plain
// CI, the case is skipped with the variable name before any devstack starts; when it is set,
// the case runs unchanged. DEVNET_EXPECT_PRECONDITIONS_MET=true turns the skip into a failure.
func crossServiceEnv(t devtest.T, envName, purpose string) string {
	t.Helper()
	value := os.Getenv(envName)
	if value == "" {
		t.Skipf("cross-service input %s is not set (%s); this case runs only in the e2e-v2 environment", envName, purpose)
		// Reached only when devtest reports the skip as a non-fatal error (preconditions are
		// expected to be met): stop before the case starts a devstack without its input.
		t.FailNow()
	}
	return value
}

func requiredEvidenceFile(t devtest.T, envName string) string {
	return crossServiceEnv(t, envName, "names the evidence JSON file")
}

// TestCrossServiceEnvSkipsWhenUnset checks the cross-service gate without a devstack: an unset
// input skips (it does not fail) and stops the case, and a provided input is returned as is.
func TestCrossServiceEnvSkipsWhenUnset(gt *testing.T) {
	const envName = "XLAYER_RCS_E2E_GATE_UNIT_INPUT"
	gt.Setenv(devtest.ExpectPreconditionsMet, "")
	gt.Run("unset", func(st *testing.T) {
		st.Setenv(envName, "")
		st.Cleanup(func() {
			if !st.Skipped() {
				st.Error("an unset cross-service input must skip the case")
			}
		})
		crossServiceEnv(devtest.SerialT(st), envName, "unit gate")
		st.Error("crossServiceEnv must stop the case when its input is unset")
	})
	gt.Run("set", func(st *testing.T) {
		st.Setenv(envName, "/tmp/evidence.json")
		if got := crossServiceEnv(devtest.SerialT(st), envName, "unit gate"); got != "/tmp/evidence.json" {
			st.Fatalf("crossServiceEnv = %q, want the provided value", got)
		}
		if st.Skipped() {
			st.Fatal("a provided cross-service input must not skip the case")
		}
	})
}

func awaitRulesSnapshot(t devtest.T, mock *MockRCS, expectedVersion uint64) {
	t.Require().Eventually(func() bool {
		return mock.RulesSnapshotVersion() >= expectedVersion
	}, 30*time.Second, 100*time.Millisecond, "XLayer must fetch the requested rules content_version")
	time.Sleep(200 * time.Millisecond)
}

func targetRuleBody(contentVersion uint64, ruleID string, target common.Address, action string) []byte {
	rule := map[string]any{
		"id": ruleID,
		"event_abis": map[string]any{
			"transfer": map[string]any{
				"type": "event", "name": "Transfer", "anonymous": false,
				"inputs": []any{
					map[string]any{"name": "from", "type": "address", "indexed": true},
					map[string]any{"name": "to", "type": "address", "indexed": true},
					map[string]any{"name": "value", "type": "uint256", "indexed": false},
				},
			},
		},
		"condition": true,
		"action":    action,
	}
	if target != (common.Address{}) {
		rule["contract_address"] = target.Hex()
	}
	return mustJSON(map[string]any{
		"protocol_version": 1,
		"content_version":  contentVersion,
		"rules":            []any{rule},
	})
}

func emergencyRulesBody(t devtest.T, contentVersion uint64, ruleID string) []byte {
	body, err := os.ReadFile("testdata/emergency_rules.json")
	t.Require().NoError(err, "read emergency rule fixture")
	var snapshot map[string]any
	t.Require().NoError(json.Unmarshal(body, &snapshot), "decode emergency rule fixture")
	snapshot["content_version"] = contentVersion
	rules, ok := snapshot["rules"].([]any)
	t.Require().True(ok, "emergency fixture must contain a rules array")
	t.Require().NotEmpty(rules, "emergency fixture must contain a deny rule")
	rule, ok := rules[0].(map[string]any)
	t.Require().True(ok, "first emergency rule must be an object")
	rule["id"] = ruleID
	return mustJSON(snapshot)
}

func sendUntilDenied(t devtest.T, sys *presets.XLayer, sender *dsl.EOA) (common.Hash, common.Address) {
	deadline := time.Now().Add(30 * time.Second)
	for time.Now().Before(deadline) {
		to := sys.Wallet.NewEOA(sys.L2EL).Address()
		txHash := submitTrackedTransfer(t, sender, to)
		if !waitForCanonicalReceipt(t, sys, txHash, 2*time.Second) {
			return txHash, to
		}
	}
	t.Require().NoError(errors.New("FD7 emergency deny rule did not stop a transfer within 30 seconds"))
	return common.Hash{}, common.Address{}
}

func submitTrackedTransfer(t devtest.T, sender *dsl.EOA, to common.Address) common.Hash {
	planned := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.OneGWei))
	signed, err := planned.Signed.Eval(t.Ctx())
	t.Require().NoError(err, "sign tracked native transfer")
	txHash := signed.Hash()
	if _, err := planned.Submitted.Eval(t.Ctx()); err != nil {
		t.Logger().Info("Tracked transfer rejected at submission", "tx_hash", txHash, "err", err)
	}
	return txHash
}

func waitForCanonicalReceipt(t devtest.T, sys *presets.XLayer, txHash common.Hash, timeout time.Duration) bool {
	ctx, cancel := context.WithTimeout(t.Ctx(), timeout)
	defer cancel()
	ticker := time.NewTicker(200 * time.Millisecond)
	defer ticker.Stop()
	for {
		receipt, err := sys.L2EL.EthClient().TransactionReceipt(ctx, txHash)
		if err == nil && receipt != nil {
			return true
		}
		if ctx.Err() != nil {
			return false
		}
		if err != nil && !isReceiptNotFound(err) && !isTransientTimeout(err) {
			t.Require().NoError(err, "query tracked transfer receipt")
		}
		select {
		case <-ctx.Done():
			return false
		case <-ticker.C:
		}
	}
}

func mustJSON(value any) []byte {
	body, err := json.Marshal(value)
	if err != nil {
		panic(err)
	}
	return body
}

func assertNoCanonicalReceipts(t devtest.T, sys *presets.XLayer, hashes []common.Hash, timeout time.Duration) {
	ctx, cancel := context.WithTimeout(t.Ctx(), timeout)
	defer cancel()
	for {
		if ctx.Err() != nil {
			return
		}
		for _, txHash := range hashes {
			receipt, err := sys.L2EL.EthClient().TransactionReceipt(ctx, txHash)
			if err == nil && receipt != nil {
				t.Require().Nil(receipt, "denied transaction %s was included in block %s", txHash, receipt.BlockNumber)
			}
			if err != nil && !isReceiptNotFound(err) && !isTransientTimeout(err) {
				t.Require().NoError(err, "query receipt for denied transaction %s", txHash)
			}
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(300 * time.Millisecond):
		}
	}
}

func batchRecordCount(batches []denyBatch) int {
	count := 0
	for _, batch := range batches {
		count += len(batch.Records)
	}
	return count
}

func mockEndpointAvailable(endpoint string) bool {
	client := &http.Client{Timeout: 500 * time.Millisecond}
	response, err := client.Get(strings.TrimRight(endpoint, "/") + "/rules/version")
	if err != nil {
		return false
	}
	response.Body.Close()
	return response.StatusCode == 200
}

func writeFixtureEvidence(t devtest.T, filename string, evidence any) {
	encoded, err := json.MarshalIndent(evidence, "", "  ")
	t.Require().NoError(err, "encode fixture evidence")
	if dir := filepath.Dir(filename); dir != "." {
		t.Require().NoError(os.MkdirAll(dir, 0o700), "create fixture evidence directory")
	}
	t.Require().NoError(os.WriteFile(filename, encoded, 0o600), "write fixture evidence")
}

func isReceiptNotFound(err error) bool {
	return errors.Is(err, ethereum.NotFound) || err.Error() == "not found"
}

func isTransientTimeout(err error) bool {
	var networkErr net.Error
	return errors.As(err, &networkErr) && networkErr.Timeout()
}
