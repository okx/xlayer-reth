package rcs_filter

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum"
	"github.com/ethereum/go-ethereum/common"

	"github.com/ethereum-optimism/optimism/op-devstack/devtest"
	"github.com/ethereum-optimism/optimism/op-devstack/presets"
	"github.com/ethereum-optimism/optimism/op-service/eth"
	"github.com/ethereum-optimism/optimism/op-service/txplan"

	xcommon "github.com/okx/xlayer-reth/tests/common"
)

const (
	mainRcsReceiptTimeout = 12 * time.Second
	mainRcsRecordTimeout  = 30 * time.Second
)

type mainRcsDenyEvidence struct {
	ChainID  uint64 `json:"chain_id"`
	From     string `json:"from"`
	To       string `json:"to"`
	TxHash   string `json:"tx_hash"`
	RuleID   string `json:"rule_id"`
	RecordID string `json:"record_id"`
}

// TestDenyReportingToMainRCS exercises the full devstack with a local rule-control mock and
// external deny reporting: it funds the sender before activating the rule, then reads the
// resulting filter_deny row back from Main RCS.
func TestDenyReportingToMainRCS(gt *testing.T) {
	t := devtest.ParallelT(gt)
	mainRCSURL, ruleID := requiredMainRCSInputs(t)
	evidenceFile := requiredEvidenceFile(t, "XLAYER_RCS_E2E_EVIDENCE_FILE")
	fd4ReadyFile := os.Getenv("XLAYER_RCS_E2E_FD4_READY_FILE")
	fd4ContinueFile := os.Getenv("XLAYER_RCS_E2E_FD4_CONTINUE_FILE")
	fd4OutageFile := os.Getenv("XLAYER_RCS_E2E_FD4_OUTAGE_OBSERVED_FILE")
	fd4RecoverFile := os.Getenv("XLAYER_RCS_E2E_FD4_RECOVER_FILE")

	cfg, err := xcommon.LoadXLayerConfig()
	t.Require().NoError(err, "harness config must load")
	t.Require().NoError(cfg.RequireExecutionBinary(),
		"RUST_BINARY_PATH_OP_RETH must point to a system-installed XLayer reth binary")
	mock := StartMockRCSWithMainURL(t, mainRCSURL)
	sys := newXLayerWithRCSURL(t, cfg.ForgeArtifactsDir(), mock.URL())

	sender := sys.FunderL2.NewFundedEOA(eth.OneEther)
	activateAndConfirmInstalled(t, sys, mock, sender)
	if fd4ReadyFile != "" || fd4ContinueFile != "" || fd4OutageFile != "" || fd4RecoverFile != "" {
		t.Require().NotEmpty(fd4ReadyFile, "FD4 ready marker path is required when outage coordination is enabled")
		t.Require().NotEmpty(fd4ContinueFile, "FD4 continue marker path is required when outage coordination is enabled")
		t.Require().NotEmpty(fd4OutageFile, "FD4 outage marker path is required when outage coordination is enabled")
		t.Require().NotEmpty(fd4RecoverFile, "FD4 recovery marker path is required when outage coordination is enabled")
		writeControlMarker(t, fd4ReadyFile, "rules-active")
		waitForControlMarker(t, fd4ContinueFile, 2*time.Minute)
	}
	recipient := sys.Wallet.NewEOA(sys.L2EL).Address()
	planned := txplan.NewPlannedTx(sender.Plan(),
		txplan.WithTo(&recipient),
		txplan.WithValue(eth.OneGWei),
	)
	signed, err := planned.Signed.Eval(t.Ctx())
	t.Require().NoError(err, "sign native transfer")
	txHash := signed.Hash()
	_, submitErr := planned.Submitted.Eval(t.Ctx())
	if submitErr != nil {
		t.Logger().Info("Native transfer rejected at submission", "tx_hash", txHash, "err", submitErr)
	}

	ctx, cancel := context.WithTimeout(t.Ctx(), mainRcsReceiptTimeout)
	defer cancel()
	assertNoCanonicalReceipt(t, sys, ctx, txHash)
	if fd4OutageFile != "" {
		t.Require().Eventually(func() bool {
			return len(mock.FailedDenyForwards()) > 0
		}, 20*time.Second, 100*time.Millisecond, "FD4 reporter must observe the stopped Main RCS and retain its in-memory batch")
		writeControlMarker(t, fd4OutageFile, txHash.Hex())
		waitForControlMarker(t, fd4RecoverFile, 2*time.Minute)
	}

	chainID := sys.L2EL.ChainID().ToBig().Uint64()
	from := sender.Address()
	recordID := waitForMainRcsDenyRecord(t, mainRCSURL, from, txHash, ruleID)
	evidence := mainRcsDenyEvidence{
		ChainID:  chainID,
		From:     from.Hex(),
		To:       recipient.Hex(),
		TxHash:   txHash.Hex(),
		RuleID:   ruleID,
		RecordID: recordID,
	}
	writeMainRcsEvidence(t, evidenceFile, evidence)
	t.Logger().Info("Verified deny record in Main RCS", "record_id", recordID, "tx_hash", txHash, "rule_id", ruleID)
}

func writeControlMarker(t devtest.T, filename, contents string) {
	if dir := filepath.Dir(filename); dir != "." {
		t.Require().NoError(os.MkdirAll(dir, 0o700), "create control marker directory")
	}
	t.Require().NoError(os.WriteFile(filename, []byte(contents), 0o600), "write control marker")
}

func waitForControlMarker(t devtest.T, filename string, timeout time.Duration) {
	t.Require().Eventually(func() bool {
		_, err := os.Stat(filename)
		return err == nil
	}, timeout, 100*time.Millisecond, "wait for E2E wrapper control marker "+filename)
}

func assertNoCanonicalReceipt(t devtest.T, sys *presets.XLayer, ctx context.Context, txHash common.Hash) {
	client := sys.L2EL.EthClient()
	ticker := time.NewTicker(300 * time.Millisecond)
	defer ticker.Stop()
	for {
		receipt, err := client.TransactionReceipt(ctx, txHash)
		if err == nil && receipt != nil {
			t.Require().Nil(receipt, "denied transaction %s was included in block %s", txHash, receipt.BlockNumber)
		}
		if err != nil && !errors.Is(err, ethereum.NotFound) && err.Error() != "not found" && !isTransientTimeout(err) {
			t.Require().NoError(err, "query receipt for denied transaction %s", txHash)
		}
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
		}
	}
}

func waitForMainRcsDenyRecord(t devtest.T, mainRCSURL string, from common.Address, txHash common.Hash, ruleID string) string {
	endpoint, err := url.Parse(mainRCSURL + "/deny-records")
	t.Require().NoError(err, "parse Main RCS URL")
	query := endpoint.Query()
	query.Set("from", from.Hex())
	query.Set("rule_id", ruleID)
	endpoint.RawQuery = query.Encode()

	client := &http.Client{Timeout: 5 * time.Second}
	ctx, cancel := context.WithTimeout(t.Ctx(), mainRcsRecordTimeout)
	defer cancel()
	ticker := time.NewTicker(500 * time.Millisecond)
	defer ticker.Stop()
	var lastErr error
	for {
		request, requestErr := http.NewRequestWithContext(ctx, http.MethodGet, endpoint.String(), nil)
		if requestErr != nil {
			lastErr = requestErr
		} else if response, doErr := client.Do(request); doErr != nil {
			lastErr = doErr
		} else {
			body, readErr := io.ReadAll(io.LimitReader(response.Body, 16<<20))
			response.Body.Close()
			if readErr != nil {
				lastErr = readErr
			} else if response.StatusCode != http.StatusOK {
				lastErr = fmt.Errorf("GET /deny-records returned %s: %s", response.Status, strings.TrimSpace(string(body)))
			} else if recordID, found, parseErr := findMainRcsDenyRecord(body, from, txHash, ruleID); parseErr != nil {
				lastErr = parseErr
			} else if found {
				return recordID
			} else {
				lastErr = fmt.Errorf("no deny record for from=%s rule_id=%s yet", from, ruleID)
			}
		}
		select {
		case <-ctx.Done():
			t.Require().NoError(fmt.Errorf("timed out waiting for Main RCS deny record: %w", lastErr))
			return ""
		case <-ticker.C:
		}
	}
}

func waitForMainRcsRecords(t devtest.T, mainRCSURL string, from common.Address, txHash common.Hash, ruleID string) []map[string]any {
	endpoint, err := url.Parse(mainRCSURL + "/deny-records")
	t.Require().NoError(err, "parse Main RCS URL")
	query := endpoint.Query()
	query.Set("from", from.Hex())
	query.Set("rule_id", ruleID)
	query.Set("tx_hash", txHash.Hex())
	endpoint.RawQuery = query.Encode()
	client := &http.Client{Timeout: 5 * time.Second}
	ctx, cancel := context.WithTimeout(t.Ctx(), mainRcsRecordTimeout)
	defer cancel()
	ticker := time.NewTicker(500 * time.Millisecond)
	defer ticker.Stop()
	var lastErr error
	for {
		request, requestErr := http.NewRequestWithContext(ctx, http.MethodGet, endpoint.String(), nil)
		if requestErr != nil {
			lastErr = requestErr
		} else if response, doErr := client.Do(request); doErr != nil {
			lastErr = doErr
		} else {
			body, readErr := io.ReadAll(io.LimitReader(response.Body, 16<<20))
			response.Body.Close()
			if readErr != nil {
				lastErr = readErr
			} else if response.StatusCode != http.StatusOK {
				lastErr = fmt.Errorf("GET /deny-records returned %s: %s", response.Status, strings.TrimSpace(string(body)))
			} else if records, parseErr := matchingMainRcsDenyRecords(body, from, txHash, ruleID); parseErr != nil {
				lastErr = parseErr
			} else if len(records) > 0 {
				return records
			} else {
				lastErr = fmt.Errorf("no deny record for from=%s tx_hash=%s rule_id=%s yet", from, txHash, ruleID)
			}
		}
		select {
		case <-ctx.Done():
			t.Require().NoError(fmt.Errorf("timed out waiting for Main RCS deny records: %w", lastErr))
			return nil
		case <-ticker.C:
		}
	}
}

func matchingMainRcsDenyRecords(body []byte, from common.Address, txHash common.Hash, ruleID string) ([]map[string]any, error) {
	var payload any
	if err := json.Unmarshal(body, &payload); err != nil {
		return nil, fmt.Errorf("decode Main RCS deny records: %w", err)
	}
	var records []map[string]any
	var walk func(any)
	walk = func(value any) {
		switch value := value.(type) {
		case []any:
			for _, item := range value {
				walk(item)
			}
		case map[string]any:
			recordFrom, fromOK := value["from"].(string)
			recordTxHash, hashOK := value["tx_hash"].(string)
			recordType, typeOK := value["record_type"].(string)
			if fromOK && strings.EqualFold(recordFrom, from.Hex()) && hashOK && strings.EqualFold(recordTxHash, txHash.Hex()) && typeOK && recordType == "filter_deny" && mainRecordMatchesRule(value, ruleID) {
				records = append(records, value)
			}
			for _, item := range value {
				walk(item)
			}
		}
	}
	walk(payload)
	return records, nil
}

func mainRecordMatchesRule(record map[string]any, ruleID string) bool {
	if id, ok := record["rule_id"].(string); ok && id == ruleID {
		return true
	}
	if ids, ok := record["matched_rule_ids"].([]any); ok {
		for _, id := range ids {
			if id, ok := id.(string); ok && id == ruleID {
				return true
			}
		}
	}
	return false
}

func mainRecordID(record map[string]any) string {
	id, _ := record["record_id"].(string)
	return id
}

func recordString(record map[string]any, field string) string {
	value, _ := record[field].(string)
	return value
}

func findMainRcsDenyRecord(body []byte, from common.Address, txHash common.Hash, ruleID string) (string, bool, error) {
	var payload any
	if err := json.Unmarshal(body, &payload); err != nil {
		return "", false, fmt.Errorf("decode Main RCS deny records: %w", err)
	}
	var walk func(any) (string, bool)
	walk = func(value any) (string, bool) {
		switch value := value.(type) {
		case []any:
			for _, item := range value {
				if id, ok := walk(item); ok {
					return id, true
				}
			}
		case map[string]any:
			if recordFrom, ok := value["from"].(string); ok && strings.EqualFold(recordFrom, from.Hex()) {
				matched := false
				if id, ok := value["rule_id"].(string); ok && id == ruleID {
					matched = true
				}
				if ids, ok := value["matched_rule_ids"].([]any); ok {
					for _, id := range ids {
						if id, ok := id.(string); ok && id == ruleID {
							matched = true
						}
					}
				}
				recordTxHash, hasTxHash := value["tx_hash"].(string)
				recordType, hasRecordType := value["record_type"].(string)
				if recordID, ok := value["record_id"].(string); ok && recordID != "" && matched &&
					hasTxHash && strings.EqualFold(recordTxHash, txHash.Hex()) && hasRecordType && recordType == "filter_deny" {
					return recordID, true
				}
			}
			for _, item := range value {
				if id, ok := walk(item); ok {
					return id, true
				}
			}
		}
		return "", false
	}
	if recordID, found := walk(payload); found {
		return recordID, true, nil
	}
	return "", false, nil
}

func writeMainRcsEvidence(t devtest.T, filename string, evidence mainRcsDenyEvidence) {
	encoded, err := json.MarshalIndent(evidence, "", "  ")
	t.Require().NoError(err, "encode Main RCS deny evidence")
	if dir := filepath.Dir(filename); dir != "." {
		t.Require().NoError(os.MkdirAll(dir, 0o700), "create evidence directory")
	}
	t.Require().NoError(os.WriteFile(filename, encoded, 0o600), "write Main RCS deny evidence")
}
