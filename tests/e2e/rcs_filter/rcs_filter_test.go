package rcs_filter

import (
	"context"
	"encoding/json"
	"net/http"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/lmittmann/w3"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/dsl"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-devstack/sysgo"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/txplan"

	xcommon "github.com/okx/xlayer-reth/tests/common"
)

// txBlacklist is the chain-195 TxBlacklist address the emergency rule excepts (lowercase).
var txBlacklist = common.HexToAddress("0xb1ac000000000000000000000000000000000001")

// denyReceiptTimeout bounds how long we wait before concluding a transaction was denied
// (never included). It must exceed several block-production cycles.
const denyReceiptTimeout = 12 * time.Second

// probeGasLimit is a fixed gas cap for the call/create probes so txplan does not have to
// gas-estimate a transaction the emergency rule is expected to deny (estimation of a denied
// tx is unnecessary and its result is unused).
const probeGasLimit uint64 = 200_000

func newXLayerRCS(gt *testing.T) (devtest.T, *presets.XLayer, *MockRCS) {
	t := devtest.ParallelT(gt)
	cfg, err := xcommon.LoadXLayerConfig()
	t.Require().NoError(err, "harness config must load")
	t.Require().NoError(cfg.RequireExecutionBinary(),
		"RUST_BINARY_PATH_OP_RETH must point to a system-installed XLayer reth binary")

	// XLAYER_RCS_E2E_MAIN_URL optionally forwards deny batches to Main RCS while this test keeps
	// serving its deterministic local rule fixture. XLAYER_RCS_E2E_OUTPUT_DIR receives the tracked
	// deny transaction artifact for the e2e-v2 A/B database check.
	mock := StartMockRCSWithMainURL(t, os.Getenv("XLAYER_RCS_E2E_MAIN_URL"))
	return t, newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL()), mock
}

func newXLayerWithRCSURL(t devtest.T, forgeArtifactsDir, rcsURL string) *presets.XLayer {
	return newXLayerWithRCSURLAndArgs(t, forgeArtifactsDir, rcsURL)
}

func newXLayerWithRCSURLAndArgs(t devtest.T, forgeArtifactsDir, rcsURL string, extraArgs ...string) *presets.XLayer {
	args := []string{
		"--rcs-filter.enabled",
		"--rcs-filter.rcs-base-url=" + rcsURL,
	}
	args = append(args, extraArgs...)
	return presets.NewXLayer(t,
		presets.WithLocalContractSourcesAt(forgeArtifactsDir),
		presets.WithOpRethOption(sysgo.OpRethWithExtraArgs(args...)),
	)
}

// headBlock reads the current L2 head block number from the sequencer EL.
func headBlock(t devtest.T, sys *presets.XLayer) uint64 {
	var n hexutil.Uint64
	err := sys.L2EL.EthClient().RPC().CallContext(t.Ctx(), &n, "eth_blockNumber")
	t.Require().NoError(err, "read L2 head block number")
	return uint64(n)
}

// included submits a planned transaction and reports whether it reached a successful canonical
// receipt within timeout. A transaction the RCS filter denies is rejected at txpool ingress (the
// submit fails) or is never built into a block (the receipt poll times out); both map to false, so
// execution failures also map to false; true means "allowed and successfully mined". It never fails
// the test — the caller asserts the boolean — which is why the failing-on-timeout tests/common
// helpers (SendTransfer / WaitForReceipt) are not reused here.
func included(t devtest.T, sys *presets.XLayer, ptx *txplan.PlannedTx, timeout time.Duration) bool {
	included, _, _ := includedWithEvidence(t, sys, ptx, timeout)
	return included
}

func includedWithEvidence(
	t devtest.T,
	sys *presets.XLayer,
	ptx *txplan.PlannedTx,
	timeout time.Duration,
) (bool, common.Hash, []byte) {
	ctx, cancel := context.WithTimeout(t.Ctx(), timeout)
	defer cancel()

	if _, err := ptx.Submitted.Eval(ctx); err != nil {
		// Rejected before entering the pool (the deny path for txpool-ingress screening).
		t.Logger().Info("Probe submission failed", "err", err)
		return false, common.Hash{}, nil
	}
	signed, err := ptx.Signed.Eval(ctx)
	if err != nil {
		t.Logger().Info("Probe signing failed", "err", err)
		return false, common.Hash{}, nil
	}
	hash := signed.Hash()
	rawTx, err := signed.MarshalBinary()
	if err != nil {
		t.Logger().Info("Probe encoding failed", "err", err)
		return false, hash, nil
	}

	client := sys.L2EL.EthClient()
	ticker := time.NewTicker(300 * time.Millisecond)
	defer ticker.Stop()
	for {
		receipt, err := client.TransactionReceipt(ctx, hash)
		if err == nil && receipt != nil {
			t.Logger().Info("Probe receipt", "tx", hash, "status", receipt.Status)
			return receipt.Status == types.ReceiptStatusSuccessful, hash, rawTx
		}
		select {
		case <-ctx.Done():
			t.Logger().Info("Probe receipt wait ended", "tx", hash, "err", ctx.Err(), "receiptErr", err)
			return false, hash, rawTx
		case <-ticker.C:
		}
	}
}

func transferIncludedWithEvidence(
	t devtest.T,
	sys *presets.XLayer,
	sender *dsl.EOA,
	to common.Address,
	timeout time.Duration,
) (bool, common.Hash, []byte) {
	ptx := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.OneGWei))
	return includedWithEvidence(t, sys, ptx, timeout)
}

func findDenyRecord(batches []denyBatch, txHash common.Hash) (map[string]any, bool) {
	for _, batch := range batches {
		for _, raw := range batch.Records {
			var record map[string]any
			if json.Unmarshal(raw, &record) == nil && record["tx_hash"] == txHash.Hex() {
				return record, true
			}
		}
	}
	return nil, false
}

func writeDenyEvidence(t devtest.T, txHash common.Hash, rawTx []byte, record map[string]any) {
	outputDir := os.Getenv("XLAYER_RCS_E2E_OUTPUT_DIR")
	if outputDir == "" {
		return
	}
	ruleIDs, ok := record["matched_rule_ids"].([]any)
	t.Require().True(ok, "deny record must contain matched_rule_ids")
	t.Require().NotEmpty(ruleIDs, "deny record must identify its matched rule")
	ruleID, ok := ruleIDs[0].(string)
	t.Require().True(ok, "matched rule id must be a string")
	evidence := map[string]any{
		"tx_hash":   txHash.Hex(),
		"rule_id":   ruleID,
		"record_id": record["record_id"],
		"tx": map[string]string{
			"raw_tx": "0x" + common.Bytes2Hex(rawTx),
		},
		"record": record,
	}
	encoded, err := json.MarshalIndent(evidence, "", "  ")
	t.Require().NoError(err, "encode deny evidence")
	t.Require().NoError(os.MkdirAll(outputDir, 0o700), "create E2E evidence directory")
	file := filepath.Join(outputDir, "filter-deny-"+txHash.Hex()[2:]+".json")
	t.Require().NoError(os.WriteFile(file, encoded, 0o600), "write deny evidence")
	t.Logger().Info("Wrote filter deny E2E evidence", "path", file, "tx_hash", txHash, "rule_id", ruleID)
}

// transferIncluded submits a native-value transfer and returns whether it was included.
func transferIncluded(t devtest.T, sys *presets.XLayer, sender *dsl.EOA, to common.Address, timeout time.Duration) bool {
	ptx := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.OneGWei))
	return included(t, sys, ptx, timeout)
}

// callIncluded submits a zero-value contract call carrying data and returns whether it was
// included. Passing nil data yields a plain no-log call.
func callIncluded(t devtest.T, sys *presets.XLayer, sender *dsl.EOA, to common.Address, data []byte, timeout time.Duration) bool {
	ptx := txplan.NewPlannedTx(
		sender.Plan(),
		txplan.WithTo(&to),
		txplan.WithValue(eth.ZeroWei),
		txplan.WithData(data),
		txplan.WithGasLimit(probeGasLimit),
	)
	return included(t, sys, ptx, timeout)
}

// createIncluded submits a contract-creation transaction (no `to`) and returns whether it was
// included. tx.to == nil binds contract_address to null in the matcher.
func createIncluded(t devtest.T, sys *presets.XLayer, sender *dsl.EOA, initCode []byte, timeout time.Duration) bool {
	ptx := txplan.NewPlannedTx(
		sender.Plan(),
		txplan.WithValue(eth.ZeroWei),
		txplan.WithData(initCode),
		txplan.WithGasLimit(probeGasLimit),
	)
	return included(t, sys, ptx, timeout)
}

// contractInitBytecode returns minimal init code that deploys an empty contract and succeeds:
// PUSH1 0x00 PUSH1 0x00 RETURN.
func contractInitBytecode() []byte {
	return []byte{0x60, 0x00, 0x60, 0x00, 0xf3}
}

// activateAndConfirmInstalled flips the mock to the emergency rule set and confirms the node has
// actually installed it: a transfer to a normal target that was includable under the empty rule
// set must stop being included. Polling guards against mistaking transient fetch/parse failures
// for a successful install.
func activateAndConfirmInstalled(t devtest.T, sys *presets.XLayer, mock *MockRCS, probeSender *dsl.EOA) {
	// Baseline: with empty rules, a normal transfer is included.
	t.Require().True(
		transferIncluded(t, sys, probeSender,
			common.HexToAddress("0x00000000000000000000000000000000000d1234"), denyReceiptTimeout),
		"a normal transfer must be included while the rule set is empty",
	)
	t.Require().Empty(mock.DenyBatches(), "successful transactions must not create deny/interception records")

	mock.ActivateEmergencyRules()
	t.Require().Equal(uint64(2), mock.ContentVersion(), "mock must serve emergency content_version 2")

	// Poll until a fresh transfer is no longer includable, i.e. the deny-all rule is live.
	t.Require().Eventually(func() bool {
		to := common.HexToAddress("0x00000000000000000000000000000000000dbeef")
		return !transferIncluded(t, sys, probeSender, to, denyReceiptTimeout)
	}, 60*time.Second, time.Second, "emergency rule must become active and start denying")
}

// TestEmergencyDenyAll drives the emergency deny-all rule end to end against a system-installed
// node binary and the in-repo mock RCS: every no-log transaction class is denied, the TxBlacklist
// exception is included, blocks keep advancing, no audit traffic is emitted in the deny window,
// and clearing the rules restores normal transfers.
func TestEmergencyDenyAll(gt *testing.T) {
	t, sys, mock := newXLayerRCS(gt)

	// Distinct senders per transaction class so a per-sender nonce stall cannot masquerade as a
	// deny (a denied tx never consumes its nonce, but isolating senders removes all ambiguity).
	native := sys.FunderL2.NewFundedEOA(eth.OneEther)
	nolog := sys.FunderL2.NewFundedEOA(eth.OneEther)
	event := sys.FunderL2.NewFundedEOA(eth.OneEther)
	create := sys.FunderL2.NewFundedEOA(eth.OneEther)
	exception := sys.FunderL2.NewFundedEOA(eth.OneEther)

	// D6: deploy the emitter WHILE RULES ARE EMPTY so its creation tx is allowed and committed
	// (its runtime code + a zero slot-0 baseline persist). Must precede activation — a creation
	// submitted after activation would itself be denied by the contract-creation class. `event`
	// owns it and later makes the (denied) emit call.
	emitter := deployEmitter(t, sys, event)
	baseSlot0 := readCounterSlot(t, sys, emitter)
	t.Require().Equal(common.Hash{}, baseSlot0, "emitter counter (slot 0) must start at zero")

	// Install the emergency rules and confirm they are actually live.
	activateAndConfirmInstalled(t, sys, mock, native)

	blockBefore := headBlock(t, sys)
	submitBefore, queryBefore := mock.SubmitCount(), mock.QueryCount()

	// (a) native transfer to a normal target → denied (never included).
	nativeIncluded, nativeTxHash, nativeRawTx := transferIncludedWithEvidence(t, sys, native,
		common.HexToAddress("0x00000000000000000000000000000000000d0001"), denyReceiptTimeout)
	t.Require().False(nativeIncluded,
		"native transfer to a normal target must be denied")

	// (b) no-log contract call to a normal target → denied.
	t.Require().False(callIncluded(t, sys, nolog,
		common.HexToAddress("0x00000000000000000000000000000000000d0002"), nil, denyReceiptTimeout),
		"no-log call to a normal target must be denied")

	// (c) event-emitting call → denied, EVEN THOUGH it really emits the rule-declared Transfer
	// event (topic0 matches). Calls the pre-deployed emitter (a real event, not calldata that
	// merely looks like one against a code-less address). Deny short-circuits BEFORE state commit,
	// so the emitter's counter slot stays at baseline. This is the AC#9 event-class coverage the
	// first round lacked (MR !72 review).
	t.Require().False(callIncluded(t, sys, event, emitter, emitterCalldata(), denyReceiptTimeout),
		"event-emitting call to the emitter must be denied even though it emits a matching Transfer")
	t.Require().Equal(baseSlot0, readCounterSlot(t, sys, emitter),
		"denied emit-call must not commit: emitter counter (slot 0) must be unchanged")

	// (d) contract creation (to == nil) → denied.
	t.Require().False(createIncluded(t, sys, create, contractInitBytecode(), denyReceiptTimeout),
		"contract creation must be denied")

	// (e) A no-log call to the same exception address must succeed. The predeployed
	// TxBlacklist has no payable receive/fallback, so use a valid zero-value call.
	data, err := w3.MustNewFunc("isBlacklisted(bytes32)", "bool").EncodeArgs(common.Hash{})
	t.Require().NoError(err, "encode TxBlacklist exception probe")
	t.Require().True(callIncluded(t, sys, exception, txBlacklist, data, denyReceiptTimeout),
		"call to the TxBlacklist exception address must be allowed and included")

	// Chain keeps producing blocks during the emergency (the exception tx alone advanced it, but
	// assert progress explicitly).
	t.Require().Eventually(func() bool {
		return headBlock(t, sys) > blockBefore
	}, 20*time.Second, time.Second, "blocks must keep being produced during the emergency")

	// Zero audit traffic in the deny-only window: denies and the exception carry no audit content.
	t.Require().Equal(submitBefore, mock.SubmitCount(), "no RCS submit traffic during deny-only window")
	t.Require().Equal(queryBefore, mock.QueryCount(), "no RCS query traffic during deny-only window")

	// Real rule denials are delivered through the unified endpoint, separately from audit submit/query.
	t.Require().Eventually(func() bool {
		count := 0
		for _, batch := range mock.DenyBatches() {
			count += len(batch.Records)
		}
		return count >= 4
	}, 10*time.Second, 100*time.Millisecond, "ordinary filter denials must be reported asynchronously")
	for _, batch := range mock.DenyBatches() {
		t.Require().Equal(1, batch.ProtocolVersion)
		t.Require().NotEmpty(batch.BatchID)
		for _, raw := range batch.Records {
			var record map[string]any
			t.Require().NoError(json.Unmarshal(raw, &record))
			t.Require().Equal("filter_deny", record["record_type"])
			t.Require().Equal("deny_by_rule", record["deny_type"])
			t.Require().NotEmpty(record["matched_rule_ids"])
			t.Require().NotEmpty(record["reason_code"])
		}
	}
	t.Require().Eventually(func() bool {
		_, ok := findDenyRecord(mock.DenyBatches(), nativeTxHash)
		return ok
	}, 10*time.Second, 100*time.Millisecond, "the tracked native deny must reach the batch endpoint")
	nativeRecord, ok := findDenyRecord(mock.DenyBatches(), nativeTxHash)
	t.Require().True(ok, "the tracked native deny record must be present")
	t.Require().Equal("emergency-deny-all", nativeRecord["matched_rule_ids"].([]any)[0])
	t.Require().NotEmpty(nativeRawTx, "tracked denied tx must retain its signed raw bytes")
	writeDenyEvidence(t, nativeTxHash, nativeRawTx, nativeRecord)

	// Recovery: revert to empty rules; normal transfers resume.
	mock.RestoreEmptyRules()
	t.Require().Eventually(func() bool {
		to := common.HexToAddress("0x00000000000000000000000000000000000d9999")
		return transferIncluded(t, sys, native, to, denyReceiptTimeout)
	}, 60*time.Second, time.Second, "normal transfers must resume after rules are cleared")
}

// TestDenyReportPoisonBatchDoesNotBlockLaterDenials (owner spec §5.2.1): the first deny batch is
// answered with HTTP 400. The reporter must isolate that poison batch instead of retrying it
// forever, so a later tracked denial still reaches the unified endpoint.
func TestDenyReportPoisonBatchDoesNotBlockLaterDenials(gt *testing.T) {
	t := devtest.ParallelT(gt)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCS(t)
	mock.ScriptDenyResponses(DenyResponseStep{Status: http.StatusBadRequest})
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.rules-version-poll-interval-ms=100",
		"--rcs-filter.deny-report-window-ms=100",
	)
	probe := sys.FunderL2.NewFundedEOA(eth.OneEther)
	// Fund the later sender while the rule set is still empty: the emergency rule denies every
	// native transfer, including the faucet's own funding transfer.
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	activateAndConfirmInstalled(t, sys, mock, probe)
	t.Require().Eventually(func() bool {
		attempts := mock.DenyAttempts()
		return len(attempts) > 0 && attempts[0].Outcome == "status_400"
	}, 20*time.Second, 100*time.Millisecond, "the first deny batch must receive the scripted 400")
	poison := mock.DenyAttempts()[0]

	txHash, _ := sendUntilDenied(t, sys, sender)
	t.Require().Eventually(func() bool {
		_, ok := findDenyRecord(mock.DenyBatches(), txHash)
		return ok
	}, 20*time.Second, 100*time.Millisecond, "a denial after the poison batch must still be reported")
	for _, attempt := range mock.DenyAttempts()[1:] {
		t.Require().NotEqual(poison.BatchID, attempt.BatchID, "the poison batch must never be resent")
		for _, id := range attempt.Records {
			t.Require().NotContains(poison.Records, id, "a poison record must not be retried")
		}
	}
}

// TestDenyReportPartialAckBacksOff (owner spec §5.2.2): with a one-record batch threshold, empty
// ACKs must back off between requests instead of resending at the threshold, and the
// unconfirmed record is delivered once RCS acknowledges it.
func TestDenyReportPartialAckBacksOff(gt *testing.T) {
	t := devtest.ParallelT(gt)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCS(t)
	mock.ScriptDenyResponses(DenyResponseStep{EmptyAck: true}, DenyResponseStep{EmptyAck: true}, DenyResponseStep{EmptyAck: true})
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.rules-version-poll-interval-ms=100",
		"--rcs-filter.deny-report-max-records=1",
		"--rcs-filter.retry-initial-backoff-ms=500",
		"--rcs-filter.retry-max-backoff-ms=2000",
	)
	activateAndConfirmInstalled(t, sys, mock, sys.FunderL2.NewFundedEOA(eth.OneEther))
	t.Require().Eventually(func() bool {
		return len(mock.DenyAttempts()) >= 4
	}, 30*time.Second, 100*time.Millisecond, "the reporter must retry after the scripted empty ACKs")
	attempts := mock.DenyAttempts()
	for i := 0; i < 3; i++ {
		t.Require().Equal("empty_ack", attempts[i].Outcome)
		// Equal jitter keeps every delay at or above half of the 500ms initial backoff.
		t.Require().GreaterOrEqual(attempts[i+1].At.Sub(attempts[i].At), 250*time.Millisecond,
			"request %d followed an empty ACK without backoff", i+1)
	}
	t.Require().Eventually(func() bool {
		for _, batch := range mock.DenyBatches() {
			for _, raw := range batch.Records {
				var record map[string]any
				if json.Unmarshal(raw, &record) == nil && record["record_id"] == attempts[0].Records[0] {
					return true
				}
			}
		}
		return false
	}, 20*time.Second, 100*time.Millisecond, "the record left unconfirmed by empty ACKs must be delivered later")
}

// TestDenyReportSwitchOffKeepsAuditPath (owner spec §5.2.3): with --rcs-filter.deny-report-enabled=false
// the audit submit/query/settlement path still runs and drops an RCS-denied transaction, while
// the unified deny endpoint receives zero requests.
func TestDenyReportSwitchOffKeepsAuditPath(gt *testing.T) {
	t := devtest.ParallelT(gt)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCS(t)
	mock.SetAuditDecision("denied")
	sys := newXLayerWithRCSURLAndArgs(t, cfg.ForgeArtifactsDir(), mock.URL(),
		"--rcs-filter.rules-version-poll-interval-ms=100",
		"--rcs-filter.deny-report-window-ms=100",
		"--rcs-filter.deny-report-enabled=false",
	)
	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	prober := sys.FunderL2.NewFundedEOA(eth.OneEther)
	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	contract := deployWithdrawSubmittedEmitter(t, sys, deployer)
	version := mock.ContentVersion() + 1
	t.Require().NoError(mock.SetRulesBody(withdrawAuditRuleBody(version, "e2e-deny-report-off", contract)), "serve audit rule")
	awaitRulesSnapshot(t, mock, version)
	awaitAuditRuleActive(t, sys, mock, prober, contract, 30*time.Second)

	submitBefore, queryBefore := mock.SubmitCount(), mock.QueryCount()
	txHash := submitTrackedCall(t, sender, contract, 500_000)
	assertNoCanonicalReceipts(t, sys, []common.Hash{txHash}, denyReceiptTimeout)
	t.Require().True(mock.AuditSubmitted(txHash.Hex()), "the RCS-denied call must go through audit submit")
	t.Require().Greater(mock.SubmitCount(), submitBefore, "audit submit must still run")
	t.Require().Greater(mock.QueryCount(), queryBefore, "adjudication query must still run")
	t.Require().Empty(mock.DenyAttempts(), "the deny endpoint must receive zero requests")
	t.Require().Empty(mock.DenyBatches(), "no deny batch may be reported")
}

// awaitAuditRuleActive proves the sequencer builder screens calls to contract with the audit
// rule. The mock serving the rules is not enough: the builder pins one rule snapshot per L2
// block payload job, so a reload landing mid-block first applies to the next block and a call
// sent in between is still built under the previous rules. Probe calls are sent until one
// reaches the audit submit endpoint, which runs whether or not Deny reporting is enabled; a
// probe that is included instead was built under the previous snapshot.
func awaitAuditRuleActive(t devtest.T, sys *presets.XLayer, mock *MockRCS, prober *dsl.EOA, contract common.Address, timeout time.Duration) {
	var probes []common.Hash
	submitted := func() bool {
		for _, hash := range probes {
			if mock.AuditSubmitted(hash.Hex()) {
				return true
			}
		}
		return false
	}
	for deadline := time.Now().Add(timeout); time.Now().Before(deadline); {
		hash := submitTrackedCall(t, prober, contract, 500_000)
		probes = append(probes, hash)
		for waitUntil := time.Now().Add(3 * time.Second); time.Now().Before(waitUntil); time.Sleep(100 * time.Millisecond) {
			if submitted() {
				return
			}
			if receiptPresent(sys, hash) {
				break
			}
		}
	}
	t.Require().Failf("audit rule never became active in the sequencer builder",
		"no probe call reached audit submit within %s (probes: %d, submit requests: %d)", timeout, len(probes), mock.SubmitCount())
}
