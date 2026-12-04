package rcs_filter

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
)

func getJSON(t *testing.T, url string) map[string]any {
	t.Helper()
	resp, err := http.Get(url)
	if err != nil {
		t.Fatalf("GET %s: %v", url, err)
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(resp.Body)
	var out map[string]any
	if err := json.Unmarshal(body, &out); err != nil {
		t.Fatalf("decode %s: %v (%s)", url, err, body)
	}
	return out
}

func TestMockRCSVersionGatedActivation(t *testing.T) {
	m := StartMockRCS(t)
	defer m.Close()

	// Initially: empty rule set at content_version 1.
	v := getJSON(t, m.URL()+"/rules/version")
	if got := v["content_version"].(float64); got != 1 {
		t.Fatalf("initial content_version = %v, want 1", got)
	}
	rules := getJSON(t, m.URL()+"/rules")["rules"].([]any)
	if len(rules) != 0 {
		t.Fatalf("initial rules = %d, want 0", len(rules))
	}

	// Activate: version bumps and the emergency rule appears.
	m.ActivateEmergencyRules()
	v = getJSON(t, m.URL()+"/rules/version")
	if got := v["content_version"].(float64); got != 2 {
		t.Fatalf("post-activation content_version = %v, want 2", got)
	}
	rules = getJSON(t, m.URL()+"/rules")["rules"].([]any)
	if len(rules) != 1 {
		t.Fatalf("post-activation rules = %d, want 1", len(rules))
	}

	// Submit/query sinks count audit traffic and record the submitted transaction hashes.
	if _, err := http.Post(m.URL()+"/permission-requests/submit", "application/json", strings.NewReader(`{"txs":[{"tx_hash":"0xAB01"}]}`)); err != nil {
		t.Fatalf("submit: %v", err)
	}
	if m.SubmitCount() != 1 {
		t.Fatalf("SubmitCount = %d, want 1", m.SubmitCount())
	}
	if !m.AuditSubmitted("0xab01") || m.AuditSubmitted("0xab02") {
		t.Fatalf("AuditSubmitted must match exactly the submitted hash, case-insensitively")
	}
}

func TestMockRCSRestoreEmptyRules(t *testing.T) {
	m := StartMockRCS(t)
	defer m.Close()

	m.ActivateEmergencyRules()
	if got := len(getJSON(t, m.URL()+"/rules")["rules"].([]any)); got != 1 {
		t.Fatalf("post-activation rules = %d, want 1", got)
	}
	activatedVersion := m.ContentVersion()

	// Recovery: revert to an empty rule set at a higher content_version so the node hot-reloads.
	m.RestoreEmptyRules()
	if got := m.ContentVersion(); got <= activatedVersion {
		t.Fatalf("restored content_version = %d, want > %d", got, activatedVersion)
	}
	v := getJSON(t, m.URL()+"/rules/version")
	if got := v["content_version"].(float64); uint64(got) != m.ContentVersion() {
		t.Fatalf("served content_version = %v, want %d", got, m.ContentVersion())
	}
	if got := len(getJSON(t, m.URL()+"/rules")["rules"].([]any)); got != 0 {
		t.Fatalf("post-recovery rules = %d, want 0", got)
	}
}

func TestMockRCSScriptsDenyResponses(t *testing.T) {
	mock := StartMockRCS(t)
	mock.ScriptDenyResponses(DenyResponseStep{Status: http.StatusBadRequest}, DenyResponseStep{EmptyAck: true})
	body := `{"protocol_version":1,"producer_id":"xlayer-reth","batch_id":"b","produced_at":"2026-01-01T00:00:00Z","records":[{"record_id":"filter:195:0x01","record_type":"filter_deny"}]}`
	post := func() (int, map[string]any) {
		response, err := http.Post(mock.URL()+"/deny-records/batch-submit", "application/json", strings.NewReader(body))
		if err != nil {
			t.Fatalf("POST deny batch: %v", err)
		}
		defer response.Body.Close()
		var ack map[string]any
		_ = json.NewDecoder(response.Body).Decode(&ack)
		return response.StatusCode, ack
	}
	if status, _ := post(); status != http.StatusBadRequest {
		t.Fatalf("scripted status = %d, want 400", status)
	}
	if status, ack := post(); status != http.StatusAccepted || len(ack["accepted"].([]any)) != 0 {
		t.Fatalf("scripted empty ACK = %d %v", status, ack)
	}
	if status, ack := post(); status != http.StatusAccepted || len(ack["accepted"].([]any)) != 1 {
		t.Fatalf("unscripted ACK = %d %v", status, ack)
	}
	attempts := mock.DenyAttempts()
	if len(attempts) != 3 || attempts[0].Outcome != "status_400" || attempts[1].Outcome != "empty_ack" || attempts[2].Outcome != "passthrough" {
		t.Fatalf("attempts = %+v", attempts)
	}
	if got := len(mock.DenyBatches()); got != 1 {
		t.Fatalf("only the acknowledged batch is captured, got %d", got)
	}
}

func TestMockRCSForwardsDenyBatchesToMainRCS(t *testing.T) {
	var calls atomic.Int32
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost || r.URL.Path != "/deny-records/batch-submit" {
			t.Errorf("upstream request = %s %s, want POST /deny-records/batch-submit", r.Method, r.URL.Path)
		}
		calls.Add(1)
		w.WriteHeader(http.StatusAccepted)
		writeJSON(w, map[string]any{
			"accepted":           []string{"filter:195:0x01"},
			"duplicates":         []string{},
			"rejected_malformed": []any{},
		})
	}))
	defer upstream.Close()

	mock := StartMockRCSWithMainURL(t, upstream.URL)
	body := `{"protocol_version":1,"producer_id":"xlayer-reth","batch_id":"test-batch","produced_at":"2026-01-01T00:00:00Z","records":[{"record_id":"filter:195:0x01","record_type":"filter_deny"}]}`
	response, err := http.Post(mock.URL()+"/deny-records/batch-submit", "application/json", strings.NewReader(body))
	if err != nil {
		t.Fatalf("POST deny batch: %v", err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusAccepted {
		t.Fatalf("forwarded status = %d, want %d", response.StatusCode, http.StatusAccepted)
	}
	if calls.Load() != 1 {
		t.Fatalf("Main RCS request count = %d, want 1", calls.Load())
	}
	if got := len(mock.DenyBatches()); got != 1 {
		t.Fatalf("captured deny batches = %d, want 1", got)
	}
}
