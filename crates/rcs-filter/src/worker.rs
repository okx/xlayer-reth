//! Background workers. All RCS network IO lives here; the hot path
//! ([`crate::handle::FilterHandle::screen_tx`]) never blocks on the network.
//!
//! Five cooperating tokio tasks, each run under a supervisor ([`spawn_supervised`]) so a
//! panic is logged (never silent) and the task self-heals:
//! - **rules**: asynchronous initial load (unbounded exponential backoff, empty rules until
//!   ready), then hot-reload (`content_version`-triggered atomic swap).
//! - **submit**: batch submit every `batch_window`.
//! - **query**: adjudication poll, mapping RCS status → buffer transitions.
//! - **timeout**: timeout tick (outer 90s fallback + 8s/20s stalls) + terminal-tombstone
//!   eviction (bounds pool memory).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::client::{DenyBatchRequest, QueryParams, RcsClient};
use crate::config::is_supported_protocol;
use crate::handle::{Shared, TerminalEvent, TerminalReason};
use crate::metrics::RequestEndpoint;
use crate::pool::{QueryResolution, Resolution};
use crate::rules::load_rules;

pub(crate) use crate::submit::submit_once;

/// Adjudication poll interval / timeout tick interval.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Delay before a supervised worker is restarted after an unexpected exit/panic.
const SUPERVISOR_RESTART_BACKOFF: Duration = Duration::from_secs(1);

/// Spawns all background workers under supervision. No-op when the filter is disabled.
/// Returns the supervisor task handles; aborting them (on [`crate::FilterHandle`] drop) stops
/// the workers and prevents leaked tasks.
pub(crate) fn spawn(shared: Shared, client: Arc<dyn RcsClient>) -> Vec<JoinHandle<()>> {
    if !shared.config.enabled {
        return Vec::new();
    }
    let deny_reporting = shared.config.deny_reporting_active();
    shared.metrics.deny_report_enabled.set(if deny_reporting { 1.0 } else { 0.0 });
    info!(
        target: "rcs_filter",
        deny_report_enabled = deny_reporting,
        "RCS deny reporter {}",
        if deny_reporting { "enabled" } else { "disabled by configuration" }
    );
    let mut workers = vec![
        spawn_supervised("rules", {
            let shared = shared.clone();
            let client = client.clone();
            move || rules_task(shared.clone(), client.clone())
        }),
        spawn_supervised("submit", {
            let shared = shared.clone();
            let client = client.clone();
            move || submit_task(shared.clone(), client.clone())
        }),
        spawn_supervised("query", {
            let shared = shared.clone();
            let client = client.clone();
            move || query_task(shared.clone(), client.clone())
        }),
        spawn_supervised("timeout", {
            let shared = shared.clone();
            move || timeout_task(shared.clone())
        }),
    ];
    // The reporter is the only consumer of the deny buffer; with the switch off it never starts
    // and `record_deny`/`record_force_tx_interception` never enqueue.
    if deny_reporting {
        workers.push(spawn_supervised("deny_report", {
            let shared = shared.clone();
            let client = client.clone();
            move || deny_report_task(shared.clone(), client.clone())
        }));
    }
    workers
}

/// Bounded attempts for a batch whose response is not the expected protocol (202 with an
/// undecodable body, or an unexpected non-error status) before the batch is discarded.
pub(crate) const DENY_REPORT_PROTOCOL_RETRY_LIMIT: u32 = 3;
const DENY_REPORT_ENDPOINT: &str = "/deny-records/batch-submit";

/// Retry state of the single-in-flight deny reporter.
#[derive(Debug)]
pub(crate) struct DenyReportState {
    /// The request currently being (re)sent. `None` once it is ACKed, discarded or abandoned
    /// after a partial ACK; the next request is then rebuilt from the buffer with a new batch_id.
    pub(crate) pending: Option<DenyBatchRequest>,
    backoff: RetryBackoff,
    /// Consecutive failed attempts, including partial ACKs; reset by a fully ACKed batch.
    pub(crate) failures: u64,
    /// Protocol-mismatch attempts of the current pending batch.
    pub(crate) protocol_failures: u32,
    /// Per-request record limit: halved on 413, restored after a fully ACKed batch.
    pub(crate) batch_limit: usize,
    max_records: usize,
}

impl DenyReportState {
    pub(crate) fn new(config: &crate::config::FilterConfig) -> Self {
        Self {
            pending: None,
            backoff: RetryBackoff::new(config.retry_initial_backoff, config.retry_max_backoff),
            failures: 0,
            protocol_failures: 0,
            batch_limit: config.deny_report_max_records,
            max_records: config.deny_report_max_records,
        }
    }

    fn record_failure(&mut self, shared: &Shared) -> Duration {
        self.failures += 1;
        shared.metrics.deny_report_failures_total.increment(1);
        let delay = self.backoff.next_delay();
        shared.metrics.deny_report_retry_delay_seconds.set(delay.as_secs_f64());
        delay
    }
}

/// Applies the outcome of one `submit_denies` attempt for `state.pending`.
///
/// Returns the delay the reporter must wait before its next request: every outcome other than a
/// fully ACKed batch backs off, so neither a poison batch nor a partial ACK can turn into a hot
/// request loop. A batch is resent only for retryable failures; non-retryable ones discard it
/// (clearing in-flight) with an `XL_RCS_ALERT` and a `deny_report_discarded_total{reason}` count.
pub(crate) fn apply_deny_report_result(
    shared: &Shared,
    state: &mut DenyReportState,
    result: crate::Result<crate::client::DenyBatchResponse>,
) -> Option<Duration> {
    let request = state.pending.take()?;
    match result {
        Ok(response) => apply_deny_report_ack(shared, state, &request, response),
        Err(error) => Some(apply_deny_report_failure(shared, state, request, &error)),
    }
}

fn apply_deny_report_ack(
    shared: &Shared,
    state: &mut DenyReportState,
    request: &DenyBatchRequest,
    response: crate::client::DenyBatchResponse,
) -> Option<Duration> {
    let malformed = response
        .rejected_malformed
        .iter()
        .map(|record| record.record_id.clone())
        .collect::<Vec<_>>();
    let outcome = {
        let mut buffer = shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = buffer.acknowledge(&response.accepted, &response.duplicates, &malformed);
        shared.metrics.deny_buffer_records.set(buffer.len() as f64);
        shared.metrics.deny_buffer_bytes.set(buffer.bytes() as f64);
        outcome
    };
    state.protocol_failures = 0;
    if !outcome.unknown.is_empty() {
        shared.metrics.deny_report_ack_protocol_anomaly_total.increment(1);
        warn!(target: "rcs_filter", alert = "XL_RCS_ALERT", stage = "deny_report",
            reason = "ack_unknown_record_id", batch_id = %request.batch_id,
            records = request.records.len(), unknown_ids = outcome.unknown.len(),
            "XL_RCS_ALERT deny report ACK names records outside the batch; nothing retired");
    } else {
        for record in &response.rejected_malformed {
            warn!(target: "rcs_filter", record_id = %record.record_id, reason = %record.reason,
                "RCS rejected malformed deny record; retiring poison record");
        }
        shared.metrics.deny_report_malformed_total.increment(malformed.len() as u64);
    }
    if outcome.is_complete() {
        state.failures = 0;
        state.backoff.reset();
        state.batch_limit = state.max_records;
        shared.metrics.deny_report_retry_delay_seconds.set(0.0);
        return None;
    }
    // Partial ACK (empty, partial or anomalous): the unconfirmed records stay queued and the next
    // request waits out the backoff instead of resending at the batching threshold.
    shared.metrics.deny_report_partial_ack_total.increment(1);
    shared.metrics.deny_report_unacked_records_total.increment(outcome.unacknowledged.len() as u64);
    let delay = state.record_failure(shared);
    if state.failures == 1 || state.backoff.is_capped() {
        warn!(target: "rcs_filter", endpoint = DENY_REPORT_ENDPOINT, batch_id = %request.batch_id,
            records = request.records.len(), unacked = outcome.unacknowledged.len(),
            attempt = state.failures, next_delay = ?delay,
            "Deny report partially acknowledged; retrying unconfirmed records after backoff");
    }
    Some(delay)
}

fn apply_deny_report_failure(
    shared: &Shared,
    state: &mut DenyReportState,
    request: DenyBatchRequest,
    error: &crate::FilterError,
) -> Duration {
    use crate::error::DenyReportDisposition;
    match error.deny_report_disposition() {
        DenyReportDisposition::Retry => {
            let delay = state.record_failure(shared);
            if state.failures == 1 || state.backoff.is_capped() {
                warn!(target: "rcs_filter", endpoint = DENY_REPORT_ENDPOINT,
                    batch_id = %request.batch_id, records = request.records.len(),
                    attempt = state.failures, next_delay = ?delay, status = error.http_status(),
                    error_class = error.class(), error = %error,
                    "Deny report failed; retaining in-memory batch for retry");
            }
            state.pending = Some(request);
            delay
        }
        DenyReportDisposition::Misconfigured(reason) => {
            // Never a hot loop: wait the capped backoff on every attempt, keep the records.
            state.backoff.saturate();
            let delay = state.record_failure(shared);
            error!(target: "rcs_filter", alert = "XL_RCS_ALERT", stage = "deny_report", reason,
                batch_id = %request.batch_id, records = request.records.len(),
                status = error.http_status(), error_class = error.class(), next_delay = ?delay,
                "XL_RCS_ALERT deny report rejected by RCS configuration; retrying at capped backoff");
            state.pending = Some(request);
            delay
        }
        DenyReportDisposition::ShrinkBatch => {
            let delay = state.record_failure(shared);
            let records = request.records.len();
            if records > 1 {
                shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner()).retry();
                state.batch_limit = (records / 2).max(1);
                warn!(target: "rcs_filter", alert = "XL_RCS_ALERT", stage = "deny_report",
                    reason = "payload_too_large", batch_id = %request.batch_id, records,
                    status = error.http_status(), next_batch_limit = state.batch_limit,
                    "XL_RCS_ALERT deny report batch too large; splitting batch");
            } else {
                discard_deny_batch(shared, &request, "record_too_large", error);
            }
            delay
        }
        DenyReportDisposition::DiscardBatch => {
            let delay = state.record_failure(shared);
            discard_deny_batch(shared, &request, "non_retryable_status", error);
            delay
        }
        DenyReportDisposition::ProtocolMismatch => {
            let delay = state.record_failure(shared);
            state.protocol_failures += 1;
            if state.protocol_failures >= DENY_REPORT_PROTOCOL_RETRY_LIMIT {
                state.protocol_failures = 0;
                discard_deny_batch(shared, &request, "protocol_incompatible", error);
            } else {
                warn!(target: "rcs_filter", endpoint = DENY_REPORT_ENDPOINT,
                    batch_id = %request.batch_id, records = request.records.len(),
                    attempt = state.protocol_failures, limit = DENY_REPORT_PROTOCOL_RETRY_LIMIT,
                    status = error.http_status(), error_class = error.class(), error = %error,
                    "Deny report response is not the expected protocol; bounded retry");
                state.pending = Some(request);
            }
            delay
        }
    }
}

/// Retires the in-flight batch without delivery. Never silent: alert plus labelled counter.
fn discard_deny_batch(
    shared: &Shared,
    request: &DenyBatchRequest,
    reason: &'static str,
    error: &crate::FilterError,
) {
    let discarded = {
        let mut buffer = shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner());
        let discarded = buffer.discard_in_flight();
        shared.metrics.deny_buffer_records.set(buffer.len() as f64);
        shared.metrics.deny_buffer_bytes.set(buffer.bytes() as f64);
        discarded
    };
    shared.metrics.record_deny_report_discard(reason, discarded as u64);
    error!(target: "rcs_filter", alert = "XL_RCS_ALERT", stage = "deny_report", reason,
        batch_id = %request.batch_id, records = discarded, status = error.http_status(),
        error_class = error.class(), error = %error,
        "XL_RCS_ALERT deny report batch discarded without delivery");
}

/// Independent best-effort deny reporter for both record types. No builder/query task awaits it.
async fn deny_report_task(shared: Shared, client: Arc<dyn RcsClient>) {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    static BATCH_SEQUENCE: AtomicU64 = AtomicU64::new(1);
    // A restarted worker may inherit records that were marked in-flight by its predecessor.
    shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner()).retry();
    let mut state = DenyReportState::new(&shared.config);
    loop {
        if state.pending.is_none() {
            let oversized = shared
                .deny_buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .discard_oversized_head(shared.config.deny_report_max_bytes);
            if let Some(record_id) = oversized {
                shared.metrics.deny_buffer_dropped_total.increment(1);
                shared.metrics.record_deny_report_discard("record_exceeds_request_limit", 1);
                error!(target: "rcs_filter", alert = "XL_RCS_ALERT", stage = "deny_report",
                    reason = "record_exceeds_request_limit", record_id,
                    max_bytes = shared.config.deny_report_max_bytes,
                    "XL_RCS_ALERT deny report record exceeds per-request byte limit; dropping record");
            }
            let should_send = {
                let buffer = shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner());
                buffer.len() >= shared.config.deny_report_max_records
                    || buffer.bytes() >= shared.config.deny_report_max_bytes
            };
            if !should_send {
                let window_elapsed = tokio::select! {
                    _ = shared.deny_notify.notified() => false,
                    _ = tokio::time::sleep(shared.config.deny_report_window) => true,
                };
                if shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    continue;
                }
                let threshold = {
                    let buffer = shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner());
                    buffer.len() >= shared.config.deny_report_max_records
                        || buffer.bytes() >= shared.config.deny_report_max_bytes
                };
                if !threshold && !window_elapsed {
                    // Wakeups coalesce under low volume; the latest record gets a full window.
                    tokio::time::sleep(shared.config.deny_report_window).await;
                }
            }
            let records = shared
                .deny_buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .next_batch(state.batch_limit, shared.config.deny_report_max_bytes);
            let Some(records) = records else { continue };
            let sequence = BATCH_SEQUENCE.fetch_add(1, AtomicOrdering::Relaxed);
            let produced_at = chrono::Utc::now().to_rfc3339();
            state.pending = Some(DenyBatchRequest {
                protocol_version: 1,
                producer_id: "xlayer-reth".into(),
                batch_id: format!("deny-{}-{sequence}", chrono::Utc::now().timestamp_millis()),
                produced_at,
                records,
            });
        }

        let Some(request) = state.pending.clone() else { continue };
        shared.metrics.deny_report_requests_total.increment(1);
        let result = client.submit_denies(request).await;
        if let Some(delay) = apply_deny_report_result(&shared, &mut state, result) {
            tokio::time::sleep(delay).await;
        }
    }
}

/// Aborts the wrapped task when dropped, so aborting a supervisor also stops its worker.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs `make()` under a supervisor: the worker loop should never return, so any exit or
/// panic is logged (never silent) and the worker is restarted after a short backoff. The
/// returned handle is the supervisor; aborting it stops the worker for good.
fn spawn_supervised<F, Fut>(name: &'static str, make: F) -> JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    tokio::spawn(supervise(name, make))
}

/// The supervisor loop behind [`spawn_supervised`], for callers that own the spawn (e.g. a node
/// task executor). Dropping the returned future aborts the current worker.
pub(crate) async fn supervise<F, Fut>(name: &'static str, make: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        let handle = tokio::spawn(make());
        // If the supervisor itself is cancelled while awaiting, this guard aborts the
        // in-flight worker task rather than detaching (leaking) it.
        let guard = AbortOnDrop(handle.abort_handle());
        match handle.await {
            Ok(()) => {
                warn!(target: "rcs_filter", worker = name, "worker exited unexpectedly; restarting");
            }
            Err(e) if e.is_panic() => {
                error!(target: "rcs_filter", worker = name, "worker panicked; restarting");
            }
            Err(_) => return, // cancelled (supervisor aborted) → stop.
        }
        drop(guard); // worker already finished; nothing to abort.
        tokio::time::sleep(SUPERVISOR_RESTART_BACKOFF).await;
    }
}

/// Asynchronous initial load followed by hot-reload polling.
async fn rules_task(shared: Shared, client: Arc<dyn RcsClient>) {
    // Retry until a valid, supported rule set is loaded. Screening remains live with
    // an empty snapshot until then; readiness metrics make that fail-open window observable.
    let mut backoff =
        RetryBackoff::new(shared.config.retry_initial_backoff, shared.config.retry_max_backoff);
    let mut failures = 0u64;
    loop {
        let failure = match load_and_install(&shared, &client).await {
            Ok(true) => {
                if failures > 0 {
                    info!(target: "rcs_filter", endpoint = "/rules", attempts = failures, "RCS endpoint recovered");
                }
                break;
            }
            Ok(false) => "unsupported_protocol".to_string(),
            Err(error) => error_class(&error).to_string(),
        };
        failures += 1;
        let delay = backoff.next_delay();
        shared.metrics.rules_retry_delay_seconds.set(delay.as_secs_f64());
        if failures == 1 || backoff.is_capped() {
            warn!(target: "rcs_filter", endpoint = "/rules", attempt = failures, next_delay = ?delay, error_class = %failure, "RCS request retrying");
        }
        tokio::time::sleep(delay).await;
    }
    shared.metrics.rules_retry_delay_seconds.set(0.0);

    // Poll `content_version`; only pull the full `/rules` body on change. The lightweight
    // probe also carries `protocol_version`, so an unsupported version is filtered out *here*
    // without pulling the body every tick. Because the decision is
    // re-derived from each probe (no sticky "rejected version" state), a later protocol fix —
    // even one that keeps the same `content_version` — recovers automatically on the next poll.
    let interval = shared.config.rules_version_poll_interval;
    loop {
        tokio::time::sleep(interval).await;
        let current = shared.current_rules().content_version;
        let started = std::time::Instant::now();
        let version_result = client.get_rules_version().await;
        shared.metrics.record_request(
            RequestEndpoint::RulesVersion,
            started.elapsed(),
            &version_result,
        );
        match version_result {
            Ok(v) if v.content_version != current => {
                if !is_supported_protocol(v.protocol_version) {
                    // Keep the old rules and keep mining; do not pull the body because it would
                    // only be rejected. Initial loading follows the same live/retry policy.
                    warn!(
                        target: "rcs_filter",
                        protocol_version = v.protocol_version,
                        "advertised unsupported protocol_version; keeping current rules"
                    );
                } else if let Err(e) = load_and_install(&shared, &client).await {
                    warn!(target: "rcs_filter", error = %e, "hot-reload rule pull failed; keeping current rules");
                }
            }
            Ok(_) => {}
            Err(e) => {
                debug!(target: "rcs_filter", error = %e, "rules/version probe failed; keeping current rules")
            }
        }
    }
}

/// Pulls `GET /rules`, validates the protocol version, and atomically installs the new set.
/// Returns `Ok(true)` when installed, `Ok(false)` when the protocol version is unsupported
/// (rejected — no install), `Err` on transport/decode failure.
pub(crate) async fn load_and_install(
    shared: &Shared,
    client: &Arc<dyn RcsClient>,
) -> crate::Result<bool> {
    let started = std::time::Instant::now();
    let result = client.get_rules().await;
    shared.metrics.record_request(RequestEndpoint::Rules, started.elapsed(), &result);
    let resp = result?;
    if !is_supported_protocol(resp.protocol_version) {
        warn!(
            target: "rcs_filter",
            protocol_version = resp.protocol_version,
            "unsupported protocol_version; rejecting rule set"
        );
        return Ok(false);
    }
    let set = load_rules(resp.protocol_version, resp.content_version, resp.rules);
    if !set.rejected.is_empty() {
        // Fail the whole update rather than installing a rule set that's silently missing
        // the rule(s) that failed validation — a partial/degraded rule set with no operator
        // visibility is worse than keeping the last-known-good one and retrying next poll.
        warn!(
            target: "rcs_filter",
            content_version = resp.content_version,
            rejected_count = set.rejected.len(),
            rejected = ?set.rejected,
            "rule set contains invalid rule(s); rejecting entire update, keeping current rules"
        );
        return Err(crate::FilterError::InvalidRules(set.rejected.len(), set.rejected));
    }
    shared.install_rules(set);
    Ok(true)
}

/// Batch-submit loop.
async fn submit_task(shared: Shared, client: Arc<dyn RcsClient>) {
    let mut backoff =
        RetryBackoff::new(shared.config.retry_initial_backoff, shared.config.retry_max_backoff);
    let mut failures = 0u64;
    loop {
        tokio::time::sleep(shared.config.batch_window).await;
        match submit_once(&shared, &client).await {
            Ok(()) => {
                if failures > 0 {
                    info!(target: "rcs_filter", endpoint = "/permission-requests/submit", attempts = failures, "RCS endpoint recovered");
                }
                failures = 0;
                backoff.reset();
            }
            Err(e) => {
                failures += 1;
                let delay = backoff.next_delay();
                shared.metrics.submit_retry_delay_seconds.set(delay.as_secs_f64());
                if failures == 1 || backoff.is_capped() {
                    warn!(target: "rcs_filter", endpoint = "/permission-requests/submit", attempt = failures, next_delay = ?delay, error_class = error_class(&e), error = %e, "batch submit failed; keeping NotSubmitted");
                }
                tokio::time::sleep(delay).await;
            }
        }
        if backoff.current == backoff.initial {
            shared.metrics.submit_retry_delay_seconds.set(0.0);
        }
    }
}

/// Adjudication poll loop.
async fn query_task(shared: Shared, client: Arc<dyn RcsClient>) {
    let mut backoff =
        RetryBackoff::new(shared.config.retry_initial_backoff, shared.config.retry_max_backoff);
    let mut failures = 0u64;
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        match query_once(&shared, &client).await {
            Ok(()) => {
                if failures > 0 {
                    info!(target: "rcs_filter", endpoint = "/permission-requests/query", attempts = failures, "RCS endpoint recovered");
                }
                failures = 0;
                backoff.reset();
            }
            Err(e) => {
                failures += 1;
                let delay = backoff.next_delay();
                shared.metrics.query_retry_delay_seconds.set(delay.as_secs_f64());
                if failures == 1 || backoff.is_capped() {
                    warn!(target: "rcs_filter", endpoint = "/permission-requests/query", attempt = failures, next_delay = ?delay, error_class = error_class(&e), error = %e, "query failed; timeout fallback will apply");
                }
                tokio::time::sleep(delay).await;
            }
        }
        if backoff.current == backoff.initial {
            shared.metrics.query_retry_delay_seconds.set(0.0);
        }
    }
}

/// Queries the status of all in-flight txs and applies transitions. Absent/unrecognized
/// statuses leave the entry untouched (handled by the timeout task) — no optimistic pass.
pub(crate) async fn query_once(shared: &Shared, client: &Arc<dyn RcsClient>) -> crate::Result<()> {
    let (expected_generations, expired) = {
        let mut pool = shared.pool_lock();
        let now = shared.clock.now_unix();
        let expired = pool.resolve_total_timeouts(&shared.config, now);
        (pool.in_flight_generations(), expired)
    };
    shared.emit_timeout_resolutions(&expired);
    if !expired.is_empty() {
        shared.update_buffer_metric();
    }
    if expected_generations.is_empty() {
        return Ok(());
    }

    let mut first_error = None;
    for status in ["pending", "approved", "denied", "outdated"] {
        let started = std::time::Instant::now();
        let result = client.query(QueryParams::Status(status.to_string())).await;
        shared.metrics.record_request(RequestEndpoint::Query, started.elapsed(), &result);
        let resp = match result {
            Ok(resp) => resp,
            Err(error) => {
                let expired = {
                    let mut pool = shared.pool_lock();
                    let now = shared.clock.now_unix();
                    pool.resolve_total_timeouts(&shared.config, now)
                };
                shared.emit_timeout_resolutions(&expired);
                if !expired.is_empty() {
                    shared.update_buffer_metric();
                }
                first_error.get_or_insert(error);
                continue;
            }
        };
        // Parse, filter and deduplicate outside the pool lock. The resulting set is bounded by
        // this node's in-flight snapshot even if RCS returns an unexpectedly large response.
        let mut relevant = std::collections::BTreeMap::new();
        for tx in &resp.txs {
            let Ok(hash) = tx.tx_hash.parse() else {
                continue;
            };
            let Some(expected_generation) = expected_generations.get(&hash).copied() else {
                continue;
            };
            if let Some(reason) = &tx.reason {
                debug!(target: "rcs_filter", tx_hash = %tx.tx_hash, status = %tx.status, %reason, "query result");
            }
            let priority = match tx.status.as_str() {
                "denied" | "outdated" => 2,
                "approved" => 1,
                "pending" => 0,
                _ => continue,
            };
            let replace = relevant
                .get(&hash)
                .is_none_or(|(current_priority, _, _)| priority > *current_priority);
            if replace {
                relevant.insert(hash, (priority, expected_generation, tx));
            }
        }
        let terminal = {
            let mut pool = shared.pool_lock();
            let now = shared.clock.now_unix();
            let mut terminal = Vec::new();
            for (hash, (_, expected_generation, tx)) in relevant {
                // Deadline check and query transition happen under one pool lock. Events are
                // emitted only after the lock is released.
                if let Some(resolution) = pool.apply_query_status_with_reason(
                    &hash,
                    expected_generation,
                    &tx.status,
                    tx.reason.as_deref(),
                    &shared.config,
                    now,
                ) {
                    debug!(target: "rcs_filter", tx_hash = %tx.tx_hash, ?resolution, "query resolution");
                    let reason = match resolution {
                        QueryResolution::RetryTimeout(Resolution::Discard) => {
                            Some(TerminalReason::FailCloseTimeout)
                        }
                        QueryResolution::RetryTimeout(Resolution::ReleaseForPackaging) => None,
                        QueryResolution::Denied => {
                            let entry = pool.get(&hash);
                            warn!(
                                target: "rcs_filter",
                                alert = "XL_RCS_ALERT",
                                stage = "audit_query",
                                reason = "rcs_denied",
                                outcome = "txpool_dropped",
                                tx_hash = %hash,
                                generation = expected_generation,
                                status = "denied",
                                rcs_reason = tx.reason.as_deref(),
                                decided_at = tx.decided_at,
                                origin = entry.map(|e| tracing::field::display(e.origin)),
                                tx_to = entry.map(|e| tracing::field::display(e.contract_address)),
                                nonce = entry.map(|e| e.nonce),
                                block_height = entry.map(|e| e.block_height),
                                "XL_RCS_ALERT RCS denied audited transaction"
                            );
                            Some(TerminalReason::Denied)
                        }
                        QueryResolution::Outdated => Some(TerminalReason::Outdated),
                    };
                    if let Some(reason) = reason {
                        terminal.push(TerminalEvent {
                            tx_hash: hash,
                            generation: expected_generation,
                            reason,
                        });
                    }
                }
            }
            terminal
        };
        for event in terminal {
            shared.emit_terminal(event);
        }
    }
    shared.update_buffer_metric();
    first_error.map_or(Ok(()), Err)
}

#[derive(Debug)]
pub(crate) struct RetryBackoff {
    initial: Duration,
    maximum: Duration,
    current: Duration,
    jitter_state: u64,
}

impl RetryBackoff {
    pub(crate) fn new(initial: Duration, maximum: Duration) -> Self {
        static SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seed = SEED.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed);
        Self::with_seed(initial, maximum, seed)
    }

    fn with_seed(initial: Duration, maximum: Duration, seed: u64) -> Self {
        Self { initial, maximum, current: initial, jitter_state: seed.max(1) }
    }

    pub(crate) fn next_delay(&mut self) -> Duration {
        let base = self.next_base_delay();
        self.jitter_state ^= self.jitter_state << 13;
        self.jitter_state ^= self.jitter_state >> 7;
        self.jitter_state ^= self.jitter_state << 17;
        // Equal jitter in [50%, 100%] keeps the configured maximum a hard cap.
        let base_nanos = base.as_nanos();
        let factor = 500u128 + u128::from(self.jitter_state % 501);
        let jittered = (base_nanos.saturating_mul(factor) / 1000).min(u64::MAX.into());
        Duration::from_nanos(jittered as u64)
    }

    fn next_base_delay(&mut self) -> Duration {
        let delay = self.current;
        self.current = self.current.saturating_mul(2).min(self.maximum);
        delay
    }

    pub(crate) fn reset(&mut self) {
        self.current = self.initial;
    }

    pub(crate) fn is_capped(&self) -> bool {
        self.current == self.maximum
    }

    /// Jumps straight to the capped delay (used when retrying faster cannot help).
    pub(crate) fn saturate(&mut self) {
        self.current = self.maximum;
    }
}

fn error_class(error: &crate::FilterError) -> &'static str {
    error.class()
}

/// Timeout tick loop + terminal-tombstone eviction (bounds pool memory).
async fn timeout_task(shared: Shared) {
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        let (_, pruned) = timeout_once(&shared);
        if pruned > 0 {
            debug!(target: "rcs_filter", pruned, "evicted expired terminal tombstones");
        }
    }
}

/// Executes one timeout/prune tick. Kept separate for deterministic state/event testing.
pub(crate) fn timeout_once(
    shared: &Shared,
) -> (Vec<(alloy_primitives::B256, u64, Resolution)>, usize) {
    let retention = shared.config.terminal_entry_retention.as_secs();
    let (resolved, pruned) = {
        let mut pool = shared.pool_lock();
        let now = shared.clock.now_unix();
        let resolved = pool.check_timeouts(&shared.config, now);
        let pruned = pool.prune_terminal(retention, now);
        (resolved, pruned)
    };
    shared.emit_timeout_resolutions(&resolved);
    shared.update_buffer_metric();
    (resolved, pruned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// The supervisor restarts a worker that panics (so a transient panic is not a silent
    /// permanent death), after a backoff.
    #[tokio::test(start_paused = true)]
    async fn supervisor_restarts_worker_after_panic() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let sup = spawn_supervised("test", move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("first run panics");
                }
                // Later run: park so the supervisor stays on this instance.
                loop {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
            }
        });

        // Allow the first run to panic and the backoff + restart to elapse.
        tokio::time::sleep(SUPERVISOR_RESTART_BACKOFF * 2).await;
        assert!(
            attempts.load(Ordering::SeqCst) >= 2,
            "worker must be restarted after a panic (attempts={})",
            attempts.load(Ordering::SeqCst)
        );
        sup.abort();
    }

    #[test]
    fn retry_schedule_is_exponential_capped_and_resets() {
        let mut backoff =
            RetryBackoff::with_seed(Duration::from_millis(200), Duration::from_secs(5), 7);
        let bases: Vec<_> = (0..7).map(|_| backoff.next_base_delay()).collect();
        assert_eq!(bases, [200, 400, 800, 1600, 3200, 5000, 5000].map(Duration::from_millis));
        backoff.reset();
        assert_eq!(backoff.next_base_delay(), Duration::from_millis(200));
    }

    #[test]
    fn retry_jitter_stays_between_half_base_and_cap() {
        let mut backoff =
            RetryBackoff::with_seed(Duration::from_millis(200), Duration::from_secs(5), 7);
        for base in [200, 400, 800, 1600, 3200, 5000] {
            let delay = backoff.next_delay();
            assert!(delay >= Duration::from_millis(base / 2));
            assert!(delay <= Duration::from_millis(base));
        }
    }
}
