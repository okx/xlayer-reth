package rcs_filter

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// testingT is the minimal test-handle surface the mock needs. Both the standard-library
// *testing.T (used by the mock's own unit test) and op-devstack's devtest.T (used by the
// op-devstack E2E scenario) satisfy it, so one StartMockRCS serves both callers.
type testingT interface {
	Helper()
	Cleanup(func())
}

// MockRCS is an in-repo, test-only stand-in for the RCS REST service. It serves the rule and audit
// endpoints and captures the unified deny/interception batch endpoint.
type MockRCS struct {
	srv                  *httptest.Server
	mainRCSURL           string
	client               *http.Client
	mu                   sync.RWMutex
	body                 []byte // current GET /rules body
	version              uint64 // current content_version
	submitCount          int64
	queryCount           int64
	auditSubmitted       []string
	auditDecision        string
	rulesVersionCount    int64
	rulesFetchCount      int64
	rulesSnapshotVersion int64
	denyBatches          []denyBatch
	failedDenyForwards   []string
	denyScript           []DenyResponseStep
	denyAttempts         []DenyAttempt
}

// DenyResponseStep scripts one response of the deny batch endpoint. A non-zero, non-202 Status
// is returned as an HTTP error; EmptyAck answers 202 without confirming any record.
type DenyResponseStep struct {
	Status   int
	EmptyAck bool
}

// DenyAttempt is one received deny batch request and how the mock answered it.
type DenyAttempt struct {
	At      time.Time
	BatchID string
	Records []string
	Outcome string // "passthrough" (normal ACK or Main RCS forward), "empty_ack" or "status_<code>"
}

type denyBatch struct {
	ProtocolVersion int               `json:"protocol_version"`
	ProducerID      string            `json:"producer_id"`
	BatchID         string            `json:"batch_id"`
	ProducedAt      string            `json:"produced_at"`
	Records         []json.RawMessage `json:"records"`
}

// emptyRulesBody is the initial GET /rules body: a valid, empty rule set at content_version 1.
func emptyRulesBody() []byte {
	return []byte(`{"protocol_version":1,"content_version":1,"rules":[]}`)
}

// StartMockRCS starts the mock and serves an empty rule set at content_version 1.
func StartMockRCS(t testingT) *MockRCS {
	return StartMockRCSWithMainURL(t, "")
}

// StartMockRCSWithMainURL serves deterministic local rules and optionally forwards deny batches
// to an external Main RCS service. The devstack node always uses this local URL, so the test keeps
// control of rule activation while the database-facing deny request reaches Main RCS.
func StartMockRCSWithMainURL(t testingT, mainRCSURL string) *MockRCS {
	t.Helper()
	m := &MockRCS{
		body:       emptyRulesBody(),
		version:    1,
		mainRCSURL: strings.TrimRight(mainRCSURL, "/"),
		client:     &http.Client{Timeout: 10 * time.Second},
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/rules/version", func(w http.ResponseWriter, _ *http.Request) {
		atomic.AddInt64(&m.rulesVersionCount, 1)
		m.mu.RLock()
		v := m.version
		m.mu.RUnlock()
		writeJSON(w, map[string]any{"protocol_version": 1, "content_version": v})
	})
	mux.HandleFunc("/rules", func(w http.ResponseWriter, _ *http.Request) {
		atomic.AddInt64(&m.rulesFetchCount, 1)
		m.mu.RLock()
		body := m.body
		version := m.version
		m.mu.RUnlock()
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(body)
		atomic.StoreInt64(&m.rulesSnapshotVersion, int64(version))
	})
	mux.HandleFunc("/permission-requests/submit", func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt64(&m.submitCount, 1)
		var request struct {
			Txs []struct {
				TxHash string `json:"tx_hash"`
			} `json:"txs"`
		}
		if err := json.NewDecoder(io.LimitReader(r.Body, 16<<20)).Decode(&request); err != nil {
			http.Error(w, "malformed permission request", http.StatusBadRequest)
			return
		}
		accepted := make([]string, 0, len(request.Txs))
		m.mu.Lock()
		for _, tx := range request.Txs {
			if tx.TxHash == "" {
				continue
			}
			m.auditSubmitted = append(m.auditSubmitted, tx.TxHash)
			accepted = append(accepted, tx.TxHash)
		}
		m.mu.Unlock()
		w.WriteHeader(http.StatusAccepted)
		writeJSON(w, map[string]any{"accepted": accepted, "rejected_malformed": []string{}})
	})
	mux.HandleFunc("/permission-requests/query", func(w http.ResponseWriter, r *http.Request) {
		atomic.AddInt64(&m.queryCount, 1)
		txs := make([]map[string]any, 0)
		if r.URL.Query().Get("status") == "denied" {
			m.mu.RLock()
			decision := m.auditDecision
			if decision == "" {
				decision = "denied"
			}
			for _, txHash := range m.auditSubmitted {
				txs = append(txs, map[string]any{"tx_hash": txHash, "status": decision, "reason": "mock RCS denied audit request"})
			}
			m.mu.RUnlock()
		}
		writeJSON(w, map[string]any{"txs": txs})
	})
	mux.HandleFunc("/deny-records/batch-submit", func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			http.Error(w, "failed to read batch", http.StatusBadRequest)
			return
		}
		var batch denyBatch
		if err := json.Unmarshal(body, &batch); err != nil {
			http.Error(w, "malformed batch", http.StatusBadRequest)
			return
		}
		accepted := make([]string, 0, len(batch.Records))
		for _, raw := range batch.Records {
			var record struct {
				RecordID string `json:"record_id"`
			}
			if json.Unmarshal(raw, &record) == nil {
				accepted = append(accepted, record.RecordID)
			}
		}
		if step, scripted := m.nextDenyStep(); scripted {
			switch {
			case step.Status != 0 && step.Status != http.StatusAccepted:
				m.recordDenyAttempt(batch.BatchID, accepted, fmt.Sprintf("status_%d", step.Status))
				http.Error(w, "scripted deny batch failure", step.Status)
				return
			case step.EmptyAck:
				m.recordDenyAttempt(batch.BatchID, accepted, "empty_ack")
				w.WriteHeader(http.StatusAccepted)
				writeJSON(w, map[string]any{"accepted": []string{}, "duplicates": []string{}, "rejected_malformed": []any{}})
				return
			}
		}
		m.recordDenyAttempt(batch.BatchID, accepted, "passthrough")
		if m.mainRCSURL != "" {
			m.forwardDenyBatch(w, r, body)
			return
		}
		w.WriteHeader(http.StatusAccepted)
		writeJSON(w, map[string]any{"accepted": accepted, "duplicates": []string{}, "rejected_malformed": []any{}})
		m.captureDenyBatch(batch)
	})
	m.srv = httptest.NewServer(mux)
	t.Cleanup(m.srv.Close)
	return m
}

func (m *MockRCS) forwardDenyBatch(w http.ResponseWriter, incoming *http.Request, body []byte) {
	request, err := http.NewRequestWithContext(
		incoming.Context(),
		http.MethodPost,
		m.mainRCSURL+"/deny-records/batch-submit",
		bytes.NewReader(body),
	)
	if err != nil {
		m.recordFailedDenyForward("create upstream request: " + err.Error())
		http.Error(w, "failed to create Main RCS request", http.StatusBadGateway)
		return
	}
	request.Header.Set("Content-Type", incoming.Header.Get("Content-Type"))
	response, err := m.client.Do(request)
	if err != nil {
		m.recordFailedDenyForward("Main RCS transport: " + err.Error())
		http.Error(w, "Main RCS request failed", http.StatusBadGateway)
		return
	}
	defer response.Body.Close()
	responseBody, err := io.ReadAll(response.Body)
	if err != nil {
		m.recordFailedDenyForward("read Main RCS response: " + err.Error())
		http.Error(w, "failed to read Main RCS response", http.StatusBadGateway)
		return
	}
	if contentType := response.Header.Get("Content-Type"); contentType != "" {
		w.Header().Set("Content-Type", contentType)
	}
	w.WriteHeader(response.StatusCode)
	_, _ = w.Write(responseBody)
	if response.StatusCode == http.StatusAccepted {
		var batch denyBatch
		if json.Unmarshal(body, &batch) == nil {
			m.captureDenyBatch(batch)
		}
	} else {
		m.mu.Lock()
		m.failedDenyForwards = append(m.failedDenyForwards, fmt.Sprintf("status=%s body=%s", response.Status, strings.TrimSpace(string(responseBody))))
		m.mu.Unlock()
	}
}

func (m *MockRCS) recordFailedDenyForward(failure string) {
	m.mu.Lock()
	m.failedDenyForwards = append(m.failedDenyForwards, failure)
	m.mu.Unlock()
}

func (m *MockRCS) captureDenyBatch(batch denyBatch) {
	m.mu.Lock()
	m.denyBatches = append(m.denyBatches, batch)
	m.mu.Unlock()
}

func writeJSON(w http.ResponseWriter, v any) {
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(v)
}

// URL returns the mock base URL for --rcs-filter.rcs-base-url.
func (m *MockRCS) URL() string { return m.srv.URL }

// ActivateEmergencyRules swaps the served body to testdata/emergency_rules.json (content_version 2),
// so the node's next version probe pulls the full emergency rule set.
func (m *MockRCS) ActivateEmergencyRules() {
	body, err := os.ReadFile(filepath.Join("testdata", "emergency_rules.json"))
	if err != nil {
		panic("read testdata/emergency_rules.json: " + err.Error())
	}
	if err := m.SetRulesBody(body); err != nil {
		panic("emergency_rules.json must be valid: " + err.Error())
	}
}

// SetRulesBody replaces the local rules snapshot with a validated protocol-v1 body.
func (m *MockRCS) SetRulesBody(body []byte) error {
	var probe struct {
		ProtocolVersion uint64            `json:"protocol_version"`
		ContentVersion  uint64            `json:"content_version"`
		Rules           []json.RawMessage `json:"rules"`
	}
	if err := json.Unmarshal(body, &probe); err != nil {
		return err
	}
	if probe.ProtocolVersion != 1 || probe.ContentVersion == 0 || probe.Rules == nil {
		return fmt.Errorf("rules body must have protocol_version=1, non-zero content_version, and rules")
	}
	m.mu.Lock()
	if probe.ContentVersion <= m.version {
		m.mu.Unlock()
		return fmt.Errorf("content_version %d must exceed current version %d", probe.ContentVersion, m.version)
	}
	m.body = append([]byte(nil), body...)
	m.version = probe.ContentVersion
	m.mu.Unlock()
	return nil
}

// ContentVersion returns the currently served content_version.
func (m *MockRCS) ContentVersion() uint64 {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.version
}

// RulesVersionCount and RulesFetchCount expose requests from the node's rules worker.
func (m *MockRCS) RulesVersionCount() int { return int(atomic.LoadInt64(&m.rulesVersionCount)) }
func (m *MockRCS) RulesFetchCount() int   { return int(atomic.LoadInt64(&m.rulesFetchCount)) }
func (m *MockRCS) RulesSnapshotVersion() uint64 {
	return uint64(atomic.LoadInt64(&m.rulesSnapshotVersion))
}

// RestoreEmptyRules reverts to an empty rule set at a higher content_version so the node hot-reloads
// back to no filtering (recovery path).
func (m *MockRCS) RestoreEmptyRules() {
	m.mu.Lock()
	m.version++
	m.body = []byte(fmt.Sprintf(`{"protocol_version":1,"content_version":%d,"rules":[]}`, m.version))
	m.mu.Unlock()
}

// SubmitCount / QueryCount return cumulative audit-endpoint hit counts.
func (m *MockRCS) SubmitCount() int { return int(atomic.LoadInt64(&m.submitCount)) }
func (m *MockRCS) QueryCount() int  { return int(atomic.LoadInt64(&m.queryCount)) }

// AuditSubmitted reports whether the audit submit endpoint has accepted txHash.
func (m *MockRCS) AuditSubmitted(txHash string) bool {
	m.mu.RLock()
	defer m.mu.RUnlock()
	for _, submitted := range m.auditSubmitted {
		if strings.EqualFold(submitted, txHash) {
			return true
		}
	}
	return false
}

func (m *MockRCS) SetAuditDecision(status string) {
	m.mu.Lock()
	m.auditDecision = status
	m.mu.Unlock()
}

// DenyBatches returns a copy of all unified deny/interception requests.
func (m *MockRCS) DenyBatches() []denyBatch {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return append([]denyBatch(nil), m.denyBatches...)
}

// ForceTxRecord returns the first captured force interception record for a source hash,
// retaining its raw JSON so an E2E can replay the exact record to Main RCS.
func (m *MockRCS) ForceTxRecord(sourceHash string) (denyBatch, json.RawMessage, bool) {
	m.mu.RLock()
	defer m.mu.RUnlock()
	for _, batch := range m.denyBatches {
		for _, raw := range batch.Records {
			var record struct {
				RecordType string `json:"record_type"`
				SourceHash string `json:"source_hash"`
			}
			if json.Unmarshal(raw, &record) == nil && record.RecordType == "force_tx_interception" && strings.EqualFold(record.SourceHash, sourceHash) {
				return batch, append(json.RawMessage(nil), raw...), true
			}
		}
	}
	return denyBatch{}, nil, false
}

// ScriptDenyResponses queues responses for the next deny batch requests, in order. Requests
// after the script is exhausted are acknowledged normally.
func (m *MockRCS) ScriptDenyResponses(steps ...DenyResponseStep) {
	m.mu.Lock()
	m.denyScript = append(m.denyScript, steps...)
	m.mu.Unlock()
}

func (m *MockRCS) nextDenyStep() (DenyResponseStep, bool) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if len(m.denyScript) == 0 {
		return DenyResponseStep{}, false
	}
	step := m.denyScript[0]
	m.denyScript = m.denyScript[1:]
	return step, true
}

func (m *MockRCS) recordDenyAttempt(batchID string, records []string, outcome string) {
	m.mu.Lock()
	m.denyAttempts = append(m.denyAttempts, DenyAttempt{At: time.Now(), BatchID: batchID, Records: records, Outcome: outcome})
	m.mu.Unlock()
}

// DenyAttempts returns every deny batch request received, including scripted failures.
func (m *MockRCS) DenyAttempts() []DenyAttempt {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return append([]DenyAttempt(nil), m.denyAttempts...)
}

// ClearDenyBatches resets captured batch evidence between independent E2E phases.
func (m *MockRCS) ClearDenyBatches() {
	m.mu.Lock()
	m.denyBatches = nil
	m.mu.Unlock()
}

func (m *MockRCS) FailedDenyForwards() []string {
	m.mu.RLock()
	defer m.mu.RUnlock()
	return append([]string(nil), m.failedDenyForwards...)
}

// Close stops the server (also registered via t.Cleanup).
func (m *MockRCS) Close() { m.srv.Close() }
