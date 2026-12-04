package rcs_filter

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-node/rollup/derive"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/txintent/bindings"
	"github.com/ethereum-optimism/optimism/op-service/txintent/contractio"
	"github.com/ethereum-optimism/optimism/op-service/txplan"

	xcommon "github.com/okx/xlayer-reth/tests/common"
)

type forceTxNoRowEvidence struct {
	Case          string `json:"case"`
	ChainID       uint64 `json:"chain_id"`
	SourceHash    string `json:"source_hash,omitempty"`
	TxHash        string `json:"tx_hash,omitempty"`
	ReceiptStatus uint64 `json:"receipt_status"`
	ForceRows     int    `json:"force_rows"`
	FilterRows    int    `json:"filter_rows,omitempty"`
}

type mainDenyRecord struct {
	RecordID   string `json:"record_id"`
	RecordType string `json:"record_type"`
	TxHash     string `json:"tx_hash"`
	SourceHash string `json:"source_hash"`
}

type mainDenyBatchResponse struct {
	Accepted          []string `json:"accepted"`
	Duplicates        []string `json:"duplicates"`
	RejectedMalformed []any    `json:"rejected_malformed"`
}

type ftx8PartialEvidence struct {
	Case                string `json:"case"`
	ChainID             uint64 `json:"chain_id"`
	SourceHash          string `json:"source_hash"`
	DepositTxHash       string `json:"deposit_tx_hash"`
	From                string `json:"from"`
	To                  string `json:"to"`
	Mint                string `json:"mint"`
	Value               string `json:"value"`
	GasLimit            uint64 `json:"gas_limit"`
	IsSystemTransaction bool   `json:"is_system_transaction"`
	Data                string `json:"data"`
	L1BlockHash         string `json:"l1_block_hash"`
	L1Height            uint64 `json:"l1_height"`
	LogIndex            uint   `json:"log_index"`
	OnchainBlockNumber  uint64 `json:"onchain_block_number"`
	BlockHash           string `json:"block_hash"`
	ReceiptStatus       uint64 `json:"receipt_status"`
	InterceptedAt       string `json:"intercepted_at"`
}

// TestFTX8PartialForceRecordCompleted coordinates a real failed L1 deposit with the e2e-v2
// wrapper: the wrapper seeds its L1 fields into Main RCS before allowing the L2 observer to
// report the canonical failed receipt and enrich the existing row.
func TestFTX8PartialForceRecordCompleted(gt *testing.T) {
	t := devtest.ParallelT(gt)
	mainURL := requiredMainRCSURL(t)
	readyFile := crossServiceEnv(t, "XLAYER_RCS_E2E_FTX8_READY_FILE", "names the e2e-v2 ready marker")
	continueFile := crossServiceEnv(t, "XLAYER_RCS_E2E_FTX8_CONTINUE_FILE", "names the e2e-v2 continue marker")
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FTX8_EVIDENCE_FILE")
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())

	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	revertingContract := deployAlwaysRevert(t, sys, deployer)
	deposit, l1Receipt, depositLogIndex := submitPortalDepositL1(t, sys, revertingContract, 100_000)
	depositTx := types.NewTx(deposit)
	t.Require().NotNil(l1Receipt.BlockNumber)
	mint := "0"
	if deposit.Mint != nil {
		mint = deposit.Mint.String()
	}
	value := "0"
	if deposit.Value != nil {
		value = deposit.Value.String()
	}
	to := ""
	if deposit.To != nil {
		to = deposit.To.Hex()
	}
	evidence := ftx8PartialEvidence{
		Case: "FTX8", ChainID: sys.L2EL.ChainID().ToBig().Uint64(),
		SourceHash: deposit.SourceHash.Hex(), DepositTxHash: depositTx.Hash().Hex(),
		From: deposit.From.Hex(), To: to, Mint: mint, Value: value, GasLimit: deposit.Gas,
		IsSystemTransaction: deposit.IsSystemTransaction, Data: common.Bytes2Hex(deposit.Data),
		L1BlockHash: l1Receipt.BlockHash.Hex(), L1Height: l1Receipt.BlockNumber.Uint64(), LogIndex: depositLogIndex,
	}
	readyBody, err := json.Marshal(evidence)
	t.Require().NoError(err, "marshal FTX8 partial-row seed evidence")
	writeFTX8Marker(t, readyFile, readyBody)
	waitFTX8Marker(t, continueFile, 2*time.Minute)

	l2Receipt := xcommon.WaitForReceipt(t, sys.L2EL.EthClient(), depositTx.Hash(), 2*time.Minute)
	t.Require().Equal(types.ReceiptStatusFailed, l2Receipt.Status, "deposit must fail in a canonical L2 block")
	completed := waitForMainRcsForceTxRecord(t, mock, mainURL, evidence.ChainID, deposit.SourceHash)
	t.Require().NotNil(completed.OnchainBlockNumber)
	t.Require().Equal(l2Receipt.BlockNumber.Uint64(), uint64(*completed.OnchainBlockNumber))
	t.Require().Equal(l2Receipt.BlockHash.Hex(), strings.ToLower(completed.BlockHash))
	t.Require().Equal(evidence.DepositTxHash, strings.ToLower(completed.DepositTxHash))
	t.Require().NotNil(completed.InterceptedAt)
	evidence.OnchainBlockNumber = uint64(*completed.OnchainBlockNumber)
	evidence.BlockHash = completed.BlockHash
	evidence.ReceiptStatus = l2Receipt.Status
	evidence.InterceptedAt = completed.InterceptedAt.UTC().Format(time.RFC3339Nano)
	writeFixtureEvidence(t, evidenceFile, evidence)
}

// TestFTX9SuccessfulDepositHasNoForceRecord confirms the observer only reports a canonical
// failed deposit, even when a real portal deposit is included successfully.
func TestFTX9SuccessfulDepositHasNoForceRecord(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FTX9_EVIDENCE_FILE")
	mainURL := requiredMainRCSURL(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())

	to := sys.Wallet.NewEOA(sys.L2EL).Address()
	deposit, _, receipt := submitCanonicalDeposit(t, sys, to, 100_000)
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status, "ordinary portal deposit should succeed")
	assertNoForceRecord(t, mock, mainURL, sys.L2EL.ChainID().ToBig().Uint64(), deposit.SourceHash)

	writeFixtureEvidence(t, evidenceFile, forceTxNoRowEvidence{
		Case: "FTX9", ChainID: sys.L2EL.ChainID().ToBig().Uint64(), SourceHash: deposit.SourceHash.Hex(),
		TxHash: types.NewTx(deposit).Hash().Hex(), ReceiptStatus: receipt.Status, ForceRows: 0,
	})
}

// TestFTX10OrdinaryTransactionsHaveNoForceRecord checks both successful and failed canonical
// non-deposit transactions. Neither should be classified as Force Tx interception.
func TestFTX10OrdinaryTransactionsHaveNoForceRecord(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FTX10_EVIDENCE_FILE")
	mainURL := requiredMainRCSURL(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())
	chainID := sys.L2EL.ChainID().ToBig().Uint64()

	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	to := sys.Wallet.NewEOA(sys.L2EL).Address()
	successPlan := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&to), txplan.WithValue(eth.OneGWei))
	successReceipt, err := successPlan.Included.Eval(t.Ctx())
	t.Require().NoError(err, "ordinary successful transfer must be included")
	t.Require().Equal(types.ReceiptStatusSuccessful, successReceipt.Status)

	revertingContract := deployAlwaysRevert(t, sys, sender)
	failedPlan := txplan.NewPlannedTx(sender.Plan(), txplan.WithTo(&revertingContract), txplan.WithGasLimit(100_000))
	signed, err := failedPlan.Signed.Eval(t.Ctx())
	t.Require().NoError(err, "sign ordinary reverting call")
	_, err = failedPlan.Submitted.Eval(t.Ctx())
	t.Require().NoError(err, "submit ordinary reverting call")
	failedReceipt := xcommon.WaitForReceipt(t, sys.L2EL.EthClient(), signed.Hash(), time.Minute)
	t.Require().Equal(types.ReceiptStatusFailed, failedReceipt.Status)

	assertNoForceRecord(t, mock, mainURL, chainID, signed.Hash())
	assertNoForceRecord(t, mock, mainURL, chainID, successReceipt.TxHash)
	writeFixtureEvidence(t, evidenceFile, map[string]any{
		"case": "FTX10", "chain_id": chainID,
		"successful_tx_hash": successReceipt.TxHash.Hex(), "successful_receipt_status": successReceipt.Status,
		"failed_tx_hash": signed.Hash().Hex(), "failed_receipt_status": failedReceipt.Status,
		"force_rows_for_both": 0,
	})
}

// TestFTX11DuplicateForceRecordPostIsIdempotent replays the raw force record captured from the
// canonical observer and verifies Main RCS acknowledges it as duplicate without adding a row.
func TestFTX11DuplicateForceRecordPostIsIdempotent(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FTX11_EVIDENCE_FILE")
	mainURL := requiredMainRCSURL(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())
	deposit, _, receipt := submitFailedCanonicalDeposit(t, sys)
	chainID := sys.L2EL.ChainID().ToBig().Uint64()
	first := waitForMainRcsForceTxRecord(t, mock, mainURL, chainID, deposit.SourceHash)
	t.Require().Equal(types.ReceiptStatusFailed, receipt.Status)

	batch, raw, found := mock.ForceTxRecord(deposit.SourceHash.Hex())
	t.Require().True(found, "mock must retain the exact force_tx_interception record")
	recordBody, err := json.Marshal(struct {
		ProtocolVersion int               `json:"protocol_version"`
		ProducerID      string            `json:"producer_id"`
		BatchID         string            `json:"batch_id"`
		ProducedAt      string            `json:"produced_at"`
		Records         []json.RawMessage `json:"records"`
	}{batch.ProtocolVersion, batch.ProducerID, batch.BatchID + "-duplicate", batch.ProducedAt, []json.RawMessage{raw}})
	t.Require().NoError(err, "marshal duplicate batch retaining original record bytes")
	request, err := http.NewRequestWithContext(t.Ctx(), http.MethodPost, mainURL+"/deny-records/batch-submit", bytes.NewReader(recordBody))
	t.Require().NoError(err)
	request.Header.Set("Content-Type", "application/json")
	response, err := (&http.Client{Timeout: 10 * time.Second}).Do(request)
	t.Require().NoError(err, "POST duplicate force interception to Main RCS")
	defer response.Body.Close()
	responseBytes, err := io.ReadAll(response.Body)
	t.Require().NoError(err)
	t.Require().Equal(http.StatusAccepted, response.StatusCode, "duplicate batch should be accepted")
	var ack mainDenyBatchResponse
	t.Require().NoError(json.Unmarshal(responseBytes, &ack), "decode duplicate acknowledgement")
	wantID := "force-tx-interception:" + fmt.Sprint(chainID) + ":" + deposit.SourceHash.Hex()
	t.Require().Contains(ack.Duplicates, wantID)
	t.Require().Empty(ack.RejectedMalformed)
	rows := queryMainRcsForceRows(t, mainURL, chainID, deposit.SourceHash)
	t.Require().Len(rows, 1, "duplicate force record must remain one DB row")
	t.Require().NotNil(rows[0].OnchainBlockNumber)
	t.Require().Equal(*first.OnchainBlockNumber, *rows[0].OnchainBlockNumber)

	writeFixtureEvidence(t, evidenceFile, map[string]any{
		"case": "FTX11", "chain_id": chainID, "source_hash": deposit.SourceHash.Hex(),
		"deposit_tx_hash": types.NewTx(deposit).Hash().Hex(), "record_id": wantID,
		"ack_duplicates": ack.Duplicates, "force_rows_after_duplicate": len(rows),
	})
}

// TestFTX12FailedDepositHasNoFilterDeniedEvent verifies the canonical observer row is not
// misclassified as a filter denial for the same deposit source and transaction hashes.
func TestFTX12FailedDepositHasNoFilterDeniedEvent(gt *testing.T) {
	t := devtest.ParallelT(gt)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_FTX12_EVIDENCE_FILE")
	mainURL := requiredMainRCSURL(t)
	cfg := loadRcsTestConfig(t)
	mock := StartMockRCSWithMainURL(t, mainURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())
	deposit, _, receipt := submitFailedCanonicalDeposit(t, sys)
	chainID := sys.L2EL.ChainID().ToBig().Uint64()
	force := waitForMainRcsForceTxRecord(t, mock, mainURL, chainID, deposit.SourceHash)
	depositHash := types.NewTx(deposit).Hash()
	byTx := queryMainDenyRecords(t, mainURL, chainID, depositHash.Hex())
	bySource := queryMainDenyRecords(t, mainURL, chainID, deposit.SourceHash.Hex())
	filterCount := 0
	for _, row := range append(byTx, bySource...) {
		if row.RecordType == "filter_deny" {
			filterCount++
		}
	}
	t.Require().Equal(types.ReceiptStatusFailed, receipt.Status)
	t.Require().NotNil(force.OnchainBlockNumber)
	t.Require().Zero(filterCount, "same source/tx must not create filter_denied_event")

	writeFixtureEvidence(t, evidenceFile, forceTxNoRowEvidence{
		Case: "FTX12", ChainID: chainID, SourceHash: deposit.SourceHash.Hex(),
		TxHash: depositHash.Hex(), ReceiptStatus: receipt.Status, ForceRows: 1, FilterRows: filterCount,
	})
}

func submitCanonicalDeposit(t devtest.T, sys *presets.XLayer, recipient common.Address, gasLimit uint64) (*types.DepositTx, *types.Receipt, *types.Receipt) {
	deposit, l1Receipt, _ := submitPortalDepositL1(t, sys, recipient, gasLimit)
	tx := types.NewTx(deposit)
	l2Receipt := xcommon.WaitForReceipt(t, sys.L2EL.EthClient(), tx.Hash(), 2*time.Minute)
	t.Require().Equal(deposit.SourceHash, tx.SourceHash())
	return deposit, l1Receipt, l2Receipt
}

func submitPortalDepositL1(t devtest.T, sys *presets.XLayer, recipient common.Address, gasLimit uint64) (*types.DepositTx, *types.Receipt, uint) {
	l1Sender := sys.FunderL1.NewFundedEOA(eth.OneEther)
	portal := bindings.NewBindings[bindings.OptimismPortal2](
		bindings.WithClient(sys.L1EL.EthClient()), bindings.WithTo(sys.L2Chain.DepositContractAddr()), bindings.WithTest(t),
	)
	minimumGas, err := contractio.Read(portal.MinimumGasLimit(0), t.Ctx())
	t.Require().NoError(err, "read portal minimum deposit gas")
	if gasLimit < minimumGas {
		gasLimit = minimumGas
	}
	l1Receipt, err := contractio.Write(portal.DepositTransaction(recipient, eth.ZeroWei, gasLimit, false, nil), t.Ctx(), l1Sender.Plan())
	t.Require().NoError(err, "submit L1 portal deposit")
	t.Require().Equal(types.ReceiptStatusSuccessful, l1Receipt.Status)
	var deposit *types.DepositTx
	var logIndex uint
	for _, log := range l1Receipt.Logs {
		if parsed, parseErr := derive.UnmarshalDepositLogEvent(log); parseErr == nil {
			deposit = parsed
			logIndex = log.Index
			break
		}
	}
	t.Require().NotNil(deposit, "portal receipt must contain TransactionDeposited")
	return deposit, l1Receipt, logIndex
}

func writeFTX8Marker(t devtest.T, filename string, body []byte) {
	t.Helper()
	dir := filepath.Dir(filename)
	if dir != "." {
		t.Require().NoError(os.MkdirAll(dir, 0o700), "create FTX8 marker directory")
	}
	tmp := filename + ".tmp"
	t.Require().NoError(os.WriteFile(tmp, body, 0o600), "write FTX8 ready marker")
	t.Require().NoError(os.Rename(tmp, filename), "publish FTX8 ready marker")
}

func waitFTX8Marker(t devtest.T, filename string, timeout time.Duration) {
	t.Helper()
	t.Require().Eventually(func() bool {
		info, err := os.Stat(filename)
		return err == nil && !info.IsDir()
	}, timeout, 100*time.Millisecond, "wait for FTX8 wrapper continue marker")
}

func submitFailedCanonicalDeposit(t devtest.T, sys *presets.XLayer) (*types.DepositTx, *types.Receipt, *types.Receipt) {
	deployer := sys.FunderL2.NewFundedEOA(eth.OneEther)
	contract := deployAlwaysRevert(t, sys, deployer)
	deposit, l1Receipt, l2Receipt := submitCanonicalDeposit(t, sys, contract, 100_000)
	t.Require().Equal(types.ReceiptStatusFailed, l2Receipt.Status, "deposit must fail in canonical L2 block")
	return deposit, l1Receipt, l2Receipt
}

func deployAlwaysRevert(t devtest.T, sys *presets.XLayer, deployer interface{ Plan() txplan.Option }) common.Address {
	creationCode := common.FromHex("0x6005600c60003960056000f360006000fd")
	deploy := txplan.NewPlannedTx(deployer.Plan(), txplan.WithData(creationCode), txplan.WithGasLimit(100_000))
	receipt, err := deploy.Included.Eval(t.Ctx())
	t.Require().NoError(err, "deploy an always-reverting EVM contract")
	t.Require().Equal(types.ReceiptStatusSuccessful, receipt.Status)
	t.Require().NotEqual(common.Address{}, receipt.ContractAddress)
	return receipt.ContractAddress
}

func assertNoForceRecord(t devtest.T, mock *MockRCS, mainURL string, chainID uint64, sourceOrTx common.Hash) {
	ctx, cancel := context.WithTimeout(t.Ctx(), 4*time.Second)
	defer cancel()
	ticker := time.NewTicker(250 * time.Millisecond)
	defer ticker.Stop()
	for {
		rows := queryMainRcsForceRows(t, mainURL, chainID, sourceOrTx)
		found := false
		for _, row := range rows {
			if strings.EqualFold(row.SourceHash, sourceOrTx.Hex()) || strings.EqualFold(row.DepositTxHash, sourceOrTx.Hex()) {
				found = true
			}
		}
		if found {
			t.Require().FailNow("unexpected force_tx_record for " + sourceOrTx.Hex())
		}
		if _, _, captured := mock.ForceTxRecord(sourceOrTx.Hex()); captured {
			t.Require().FailNow("unexpected captured force_tx_interception for " + sourceOrTx.Hex())
		}
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
	}
}

func queryMainRcsForceRows(t devtest.T, mainURL string, chainID uint64, sourceHash common.Hash) []mainRcsForceTxRecord {
	endpoint, err := url.Parse(mainURL + "/force-tx-records")
	t.Require().NoError(err)
	query := endpoint.Query()
	query.Set("chain_id", fmt.Sprint(chainID))
	query.Set("source_hash", sourceHash.Hex())
	endpoint.RawQuery = query.Encode()
	request, err := http.NewRequestWithContext(t.Ctx(), http.MethodGet, endpoint.String(), nil)
	t.Require().NoError(err)
	response, err := (&http.Client{Timeout: 5 * time.Second}).Do(request)
	t.Require().NoError(err, "query Main RCS force rows")
	defer response.Body.Close()
	t.Require().Equal(http.StatusOK, response.StatusCode)
	var payload struct {
		Records []mainRcsForceTxRecord `json:"records"`
	}
	t.Require().NoError(json.NewDecoder(response.Body).Decode(&payload))
	return payload.Records
}

func queryMainDenyRecords(t devtest.T, mainURL string, chainID uint64, hash string) []mainDenyRecord {
	endpoint, err := url.Parse(mainURL + "/deny-records")
	t.Require().NoError(err)
	query := endpoint.Query()
	query.Set("chain_id", fmt.Sprint(chainID))
	query.Set("tx_hash", hash)
	endpoint.RawQuery = query.Encode()
	request, err := http.NewRequestWithContext(t.Ctx(), http.MethodGet, endpoint.String(), nil)
	t.Require().NoError(err)
	response, err := (&http.Client{Timeout: 5 * time.Second}).Do(request)
	t.Require().NoError(err, "query Main RCS deny rows")
	defer response.Body.Close()
	t.Require().Equal(http.StatusOK, response.StatusCode)
	var payload struct {
		Records []mainDenyRecord `json:"records"`
	}
	t.Require().NoError(json.NewDecoder(response.Body).Decode(&payload))
	return payload.Records
}
