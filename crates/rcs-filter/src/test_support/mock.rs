//! Hand-written [`RcsClient`] test double. It is in-memory and network-free, making it suitable
//! for module tests. Golden payloads come from [`crate::test_support::golden`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::client::{
    DenyBatchRequest, DenyBatchResponse, MalformedDenyRecord, QueryParams, QueryResponse, QueryTx,
    RcsClient, RulesResponse, SubmitRequest, SubmitResponse, VersionResponse,
};
use crate::error::{FilterError, Result};

/// One registered query result.
#[derive(Debug, Clone)]
struct QueryState {
    status: String,
    decided_at: Option<i64>,
    reason: Option<String>,
}

#[derive(Debug, Default)]
struct MockState {
    protocol_version: u32,
    content_version: u64,
    rules: Vec<Value>,
    rules_response_override: Option<Value>,
    submit_accepted: Option<Vec<String>>,
    submit_rejected: Vec<String>,
    query_states: HashMap<String, QueryState>,
    calls: Vec<String>,
    /// Every `submit` request body received in order, for exact-payload assertions.
    submitted: Vec<SubmitRequest>,
    denied: Vec<DenyBatchRequest>,
    deny_attempts: Vec<DenyBatchRequest>,
    deny_response: Option<DenyBatchResponse>,
    deny_failures_remaining: usize,
    /// Scripted deny-batch failures, returned in order before any ACK.
    deny_scripted_errors: std::collections::VecDeque<FilterError>,
    /// tokio-clock instant of every deny-batch attempt (virtual under a paused runtime).
    deny_attempt_instants: Vec<tokio::time::Instant>,
    queried_modes: Vec<String>,
    failed_query_statuses: HashSet<String>,
    failed_submit_heights: HashSet<u64>,
    unavailable: bool,
}

/// In-process mock RCS server double.
#[derive(Debug, Clone)]
pub struct MockRcsClient {
    state: Arc<Mutex<MockState>>,
}

impl Default for MockRcsClient {
    fn default() -> Self {
        Self::new()
    }
}

impl MockRcsClient {
    /// Creates a mock with `protocol_version=1`, `content_version=1`, no rules.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState {
                protocol_version: 1,
                content_version: 1,
                ..Default::default()
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state.lock().expect("mock state lock")
    }

    /// Registers the rule fixtures (each a JSON rule object string, e.g. golden RULE_SCENARIO_A).
    pub fn set_rules_fixture(&self, rules: &[&str]) {
        let parsed =
            rules.iter().map(|r| serde_json::from_str(r).expect("valid rule json")).collect();
        self.lock().rules = parsed;
    }

    /// Bumps `content_version` to simulate an RCS-side rule content change.
    pub fn bump_rules_version(&self) {
        self.lock().content_version += 1;
    }

    /// Overrides the advertised `protocol_version` for unsupported-version tests.
    pub fn set_rules_protocol_version(&self, pv: u32) {
        self.lock().protocol_version = pv;
    }

    /// Overrides the complete `GET /rules` body to exercise wire decode failures.
    pub fn set_rules_response_override(&self, body: Value) {
        self.lock().rules_response_override = Some(body);
    }

    /// Registers the `202` submit response (accepted / rejected_malformed hash lists).
    pub fn register_submit_response(&self, accepted: &[&str], rejected: &[&str]) {
        let mut s = self.lock();
        s.submit_accepted = Some(accepted.iter().map(|x| x.to_string()).collect());
        s.submit_rejected = rejected.iter().map(|x| x.to_string()).collect();
    }

    /// Registers the query status for a tx_hash.
    pub fn register_query_state(&self, tx_hash: &str, status: &str, decided_at: Option<i64>) {
        self.register_query_state_with_reason(tx_hash, status, decided_at, None);
    }

    /// Registers a query status including the optional diagnostic reason returned by RCS.
    pub fn register_query_state_with_reason(
        &self,
        tx_hash: &str,
        status: &str,
        decided_at: Option<i64>,
        reason: Option<&str>,
    ) {
        self.lock().query_states.insert(
            tx_hash.to_string(),
            QueryState {
                status: status.to_string(),
                decided_at,
                reason: reason.map(str::to_string),
            },
        );
    }

    /// Removes a registered query state so the transaction becomes silently absent.
    pub fn unregister_query_state(&self, tx_hash: &str) {
        self.lock().query_states.remove(tx_hash);
    }

    /// Makes all endpoints fail as if RCS is unreachable.
    pub fn set_unavailable(&self, unavailable: bool) {
        self.lock().unavailable = unavailable;
    }

    /// Makes one status-mode query fail while other status modes remain available.
    pub fn fail_query_status(&self, status: &str) {
        self.lock().failed_query_statuses.insert(status.to_string());
    }

    /// Makes submission for one block height fail while later groups remain available.
    pub fn fail_submit_height(&self, block_height: u64) {
        self.lock().failed_submit_heights.insert(block_height);
    }

    /// Ordered query modes received by the mock.
    pub fn queried_modes(&self) -> Vec<String> {
        self.lock().queried_modes.clone()
    }

    /// Number of recorded calls to `endpoint` (`get_rules`/`get_rules_version`/`submit`/`query`).
    pub fn call_count(&self, endpoint: &str) -> usize {
        self.lock().calls.iter().filter(|c| c.as_str() == endpoint).count()
    }

    /// Full ordered call log.
    pub fn call_log(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    /// Every `submit` request body received (that reached the server, in order), for
    /// payload-verbatim assertions.
    pub fn submitted_requests(&self) -> Vec<SubmitRequest> {
        self.lock().submitted.clone()
    }

    /// The most recent `submit` request body, if any.
    pub fn last_submit(&self) -> Option<SubmitRequest> {
        self.lock().submitted.last().cloned()
    }

    /// Scripts the next and subsequent deny-batch ACKs.
    pub fn set_deny_response(
        &self,
        accepted: &[&str],
        duplicates: &[&str],
        malformed: &[(&str, &str)],
    ) {
        self.lock().deny_response = Some(DenyBatchResponse {
            accepted: accepted.iter().map(|id| (*id).to_owned()).collect(),
            duplicates: duplicates.iter().map(|id| (*id).to_owned()).collect(),
            rejected_malformed: malformed
                .iter()
                .map(|(id, reason)| MalformedDenyRecord {
                    record_id: (*id).to_owned(),
                    reason: (*reason).to_owned(),
                })
                .collect(),
        });
    }

    /// Fails the next `count` deny-batch requests to exercise retry behavior.
    pub fn fail_next_deny_submits(&self, count: usize) {
        self.lock().deny_failures_remaining = count;
    }

    /// Scripts the next deny-batch attempts to fail with `errors`, in order (e.g. an HTTP status
    /// as `FilterError::UnexpectedStatus`, or a 202 decode failure as `FilterError::Decode`).
    pub fn script_deny_failures(&self, errors: impl IntoIterator<Item = FilterError>) {
        self.lock().deny_scripted_errors.extend(errors);
    }

    /// When each deny-batch attempt happened, in order.
    pub fn deny_attempt_instants(&self) -> Vec<tokio::time::Instant> {
        self.lock().deny_attempt_instants.clone()
    }

    /// Every unified deny/interception request received by this mock.
    pub fn submitted_deny_batches(&self) -> Vec<DenyBatchRequest> {
        self.lock().denied.clone()
    }

    /// Every deny-batch attempt, including transport failures, in order.
    pub fn deny_batch_attempts(&self) -> Vec<DenyBatchRequest> {
        self.lock().deny_attempts.clone()
    }

    fn record(&self, endpoint: &str) {
        self.lock().calls.push(endpoint.to_string());
    }
}

#[async_trait]
impl RcsClient for MockRcsClient {
    async fn get_rules(&self) -> Result<RulesResponse> {
        self.record("get_rules");
        let s = self.lock();
        if s.unavailable {
            return Err(FilterError::Transport("mock unavailable".into()));
        }
        let body = s.rules_response_override.clone().unwrap_or_else(|| {
            json!({
                "protocol_version": s.protocol_version,
                "content_version": s.content_version,
                "rules": Value::Array(s.rules.clone()),
            })
        });
        serde_json::from_value(body).map_err(|e| FilterError::Decode(e.to_string()))
    }

    async fn get_rules_version(&self) -> Result<VersionResponse> {
        self.record("get_rules_version");
        let s = self.lock();
        if s.unavailable {
            return Err(FilterError::Transport("mock unavailable".into()));
        }
        Ok(VersionResponse {
            protocol_version: s.protocol_version,
            content_version: s.content_version,
        })
    }

    async fn submit(&self, req: SubmitRequest) -> Result<SubmitResponse> {
        self.record("submit");
        let mut s = self.lock();
        if s.unavailable {
            return Err(FilterError::Transport("mock unavailable".into()));
        }
        if s.failed_submit_heights.contains(&req.xlayer_block_height) {
            return Err(FilterError::Transport("mock submit group unavailable".into()));
        }
        s.submitted.push(req.clone());
        // Default: echo all submitted hashes as accepted (idempotent RCS).
        let accepted = s
            .submit_accepted
            .clone()
            .unwrap_or_else(|| req.txs.iter().map(|t| t.tx_hash.clone()).collect());
        Ok(SubmitResponse { accepted, rejected_malformed: s.submit_rejected.clone() })
    }

    async fn query(&self, q: QueryParams) -> Result<QueryResponse> {
        self.record("query");
        let mut s = self.lock();
        if s.unavailable {
            return Err(FilterError::Transport("mock unavailable".into()));
        }
        let mode = match &q {
            QueryParams::TxHashes(_) => "tx_hashes".to_string(),
            QueryParams::Status(status) => format!("status:{status}"),
        };
        s.queried_modes.push(mode);
        if let QueryParams::Status(status) = &q
            && s.failed_query_statuses.contains(status)
        {
            return Err(FilterError::Transport("mock query status unavailable".into()));
        }
        let txs = match q {
            QueryParams::TxHashes(hashes) => {
                hashes.iter().filter_map(|h| s.query_states.get(h).map(|st| to_tx(h, st))).collect()
            }
            QueryParams::Status(status) => s
                .query_states
                .iter()
                .filter(|(_, st)| st.status == status)
                .map(|(h, st)| to_tx(h, st))
                .collect(),
        };
        Ok(QueryResponse { txs })
    }

    async fn submit_denies(&self, req: DenyBatchRequest) -> Result<DenyBatchResponse> {
        self.record("submit_denies");
        let mut s = self.lock();
        if s.unavailable {
            return Err(FilterError::Transport("mock unavailable".into()));
        }
        s.deny_attempts.push(req.clone());
        s.deny_attempt_instants.push(tokio::time::Instant::now());
        if let Some(error) = s.deny_scripted_errors.pop_front() {
            return Err(error);
        }
        if s.deny_failures_remaining > 0 {
            s.deny_failures_remaining -= 1;
            return Err(FilterError::Transport("mock deny submit failure".into()));
        }
        s.denied.push(req.clone());
        if let Some(response) = &s.deny_response {
            return Ok(response.clone());
        }
        Ok(DenyBatchResponse {
            accepted: req.records.iter().map(|record| record.record_id.clone()).collect(),
            duplicates: Vec::new(),
            rejected_malformed: Vec::new(),
        })
    }
}

fn to_tx(tx_hash: &str, st: &QueryState) -> QueryTx {
    QueryTx {
        tx_hash: tx_hash.to_string(),
        status: st.status.clone(),
        decided_at: st.decided_at,
        reason: st.reason.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::golden;

    #[tokio::test]
    async fn get_rules_returns_registered_fixture() {
        let mock = MockRcsClient::new();
        mock.set_rules_fixture(&[golden::RULE_SCENARIO_A]);
        let resp = mock.get_rules().await.expect("ok");
        assert_eq!(resp.protocol_version, 1);
        assert_eq!(resp.rules.len(), 1);
        assert_eq!(mock.call_count("get_rules"), 1);
    }

    #[tokio::test]
    async fn unavailable_errors() {
        let mock = MockRcsClient::new();
        mock.set_unavailable(true);
        assert!(mock.get_rules().await.is_err());
    }

    #[tokio::test]
    async fn submit_echoes_and_query_returns_state() {
        let mock = MockRcsClient::new();
        mock.register_query_state_with_reason(
            golden::TX_A,
            "approved",
            Some(1_751_000_002),
            Some("quota reserved"),
        );
        let resp = mock.query(QueryParams::TxHashes(vec![golden::TX_A.to_string()])).await.unwrap();
        assert_eq!(resp.txs.len(), 1);
        assert_eq!(resp.txs[0].status, "approved");
        assert_eq!(resp.txs[0].reason.as_deref(), Some("quota reserved"));
        // Absent hash → silently missing.
        let empty =
            mock.query(QueryParams::TxHashes(vec![golden::TX_B.to_string()])).await.unwrap();
        assert!(empty.txs.is_empty());
    }
}
