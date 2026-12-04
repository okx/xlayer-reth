//! [`FilterHandle`] — the synchronous entry the block builder calls per transaction, plus
//! the owner of shared filter state and background workers.
//!
//! `screen_tx` performs **zero network IO**: dedup short-circuit → in-memory match/merge →
//! buffer-pool bookkeeping. All RCS traffic happens on the [`crate::worker`] tasks spawned
//! by [`FilterHandle::spawn`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use alloy_primitives::{Address, Log, B256, U256};
use tracing::error;

use crate::callstack::Observations;
use crate::capture::{
    CallstackCaptureConfig, CaptureInvariantError, CaptureOutcome, ObservationBudget,
    RcsInspectorConfig,
};
use crate::client::{DenyRecord, RcsClient};
use crate::clock::Clock;
use crate::config::FilterConfig;
use crate::deny::DenyBuffer;
use crate::matching::{self, MatchOutcome};
use crate::metrics::RcsFilterMetrics;
use crate::pool::{BufferEntry, BufferPool, BufferStatus, Resolution};
use crate::quota_hash;
use crate::rules::RuleSet;

const TERMINAL_EVENT_CAPACITY: usize = 1024;

/// Terminal decision delivered to the builder-owned txpool integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalEvent {
    pub tx_hash: B256,
    pub generation: u64,
    pub reason: TerminalReason,
}

/// Why a buffered transaction became permanently rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    Denied,
    Outdated,
    FailCloseTimeout,
}

/// The screening decision returned to the builder hot path.
#[derive(Debug, Clone)]
pub enum Screen {
    /// Package normally (no rule required action, or an already-approved-and-consistent tx).
    Allow,
    /// Exclude via `mark_invalid` (a `deny` rule matched).
    Deny,
    /// A terminal deny carrying audit evidence for the reporting path.
    DenyWithContext(DenyContext),
    /// Permanently discard an audit transaction from the transaction pool after a terminal
    /// rejection (`denied`, `outdated`, fail-close, or consistency mismatch).
    Drop,
    /// A terminal drop that may carry an audit denial context.
    DropWithContext(Option<DenyContext>),
    /// Skip this round (do not commit, do not `mark_invalid`); tx stays in the pool for a
    /// later round while its audit adjudication proceeds.
    AuditPending,
    /// Approved and the pre-package consistency check passed → package normally.
    AuditApproved,
}

/// Cheap status-only decision made before EVM execution.
#[derive(Debug, Clone)]
pub enum PreScreen {
    /// Execute the transaction and run the authoritative post-execution screen.
    Execute,
    /// Keep the transaction in txpool but skip it and its nonce descendants this iteration.
    Defer,
    /// Permanently rejected: remove it from txpool without executing it.
    Drop,
    /// A pre-screen terminal drop that may carry an audit denial context.
    DropWithContext(Option<DenyContext>),
}

impl PartialEq for Screen {
    fn eq(&self, other: &Self) -> bool {
        use Screen::*;
        matches!(
            (self, other),
            (Allow, Allow)
                | (Deny, Deny)
                | (Deny, DenyWithContext(_))
                | (DenyWithContext(_), Deny)
                | (DenyWithContext(_), DenyWithContext(_))
                | (Drop, Drop)
                | (Drop, DropWithContext(_))
                | (DropWithContext(_), Drop)
                | (DropWithContext(_), DropWithContext(_))
                | (AuditPending, AuditPending)
                | (AuditApproved, AuditApproved)
        )
    }
}

impl Eq for Screen {}

impl PartialEq for PreScreen {
    fn eq(&self, other: &Self) -> bool {
        use PreScreen::*;
        matches!(
            (self, other),
            (Execute, Execute)
                | (Defer, Defer)
                | (Drop, Drop)
                | (Drop, DropWithContext(_))
                | (DropWithContext(_), Drop)
                | (DropWithContext(_), DropWithContext(_))
        )
    }
}

impl Eq for PreScreen {}

/// Small, stable decision evidence associated with a terminal deny/drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DenyContext {
    pub tx_type: String,
    pub deny_type: String,
    pub matched_rule_ids: Vec<String>,
    pub rules_content_version: u64,
    pub reason_code: String,
    pub reason: String,
}

/// Transaction fields captured by the builder at an existing terminal Deny/Drop branch.
#[derive(Debug, Clone)]
pub struct DenyTransaction {
    pub chain_id: u64,
    pub block_height: u64,
    pub tx_hash: B256,
    pub from: Address,
    pub to: Option<Address>,
    pub nonce: u64,
    pub value: U256,
}

/// Why the builder locally denied a transaction before rule evaluation, driven by its native
/// observation pipeline. A fixed, low-cardinality enum used as a metric label — never a dynamic
/// error string. This crate stays revm-free;
/// [`FilterHandle::capture_failure_decision`] maps capture outcomes onto this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalDenyReason {
    /// The per-transaction internal native-transfer observation budget was exceeded.
    NativeTransferLimit,
    /// An observation invariant failed: the captured real-log subsequence did not match the
    /// execution result, or an enabled filter received a passthrough capture outcome.
    ObservationInvariant,
    /// The per-transaction call-frame observation budget was exceeded during capture.
    CallstackObservationLimit,
}

/// Input to [`FilterHandle::screen_tx`], borrowed from the builder loop.
pub struct ScreenInput<'a> {
    pub tx_hash: B256,
    pub origin: Address,
    /// `tx.to` (`None` for contract creation).
    pub tx_to: Option<Address>,
    pub nonce: u64,
    /// Native ETH value of the transaction.
    pub value: U256,
    /// Simulated block height for the submit payload (`xlayer_block_height`).
    pub block_height: u64,
    /// Execution logs of the transaction (borrowed; screening does not consume them).
    pub logs: &'a [Log],
    /// Call-frame observations for this execution. A tri-state: a path that captures nothing
    /// passes [`Observations::NOT_CAPTURED`] so a rule with callstack selectors fails closed
    /// instead of reading an empty list as "observed nothing".
    pub observations: Observations<'a>,
}

/// The transaction metadata screening needs besides the capture result. Copy-only values, so the
/// builder can pass it by value without borrowing the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenTx {
    pub tx_hash: B256,
    pub origin: Address,
    /// `tx.to` (`None` for contract creation).
    pub tx_to: Option<Address>,
    pub nonce: u64,
    pub value: U256,
    /// Simulated block height for the submit payload.
    pub block_height: u64,
}

/// Shared, cheaply-clonable filter state used by the handle and background workers.
#[derive(Clone)]
pub(crate) struct Shared {
    pub config: FilterConfig,
    /// Atomically hot-swapped rule snapshot (`Arc<RwLock<Arc<..>>>`, with no
    /// new dependency — hot path takes a read lock and clones the inner `Arc`).
    pub rules: Arc<RwLock<Arc<RuleSet>>>,
    pub pool: Arc<Mutex<BufferPool>>,
    pub clock: Arc<dyn Clock>,
    /// Set once the first valid rule set is loaded. Before that, screening uses empty rules.
    pub ready: Arc<AtomicBool>,
    pub terminal_events: tokio::sync::broadcast::Sender<TerminalEvent>,
    pub metrics: RcsFilterMetrics,
    pub deny_buffer: Arc<Mutex<DenyBuffer>>,
    pub deny_notify: Arc<tokio::sync::Notify>,
}

impl Shared {
    /// Current rule snapshot. Recovers from lock poisoning: a panic elsewhere while the lock
    /// was held must not permanently brick screening or the background workers (FR robustness).
    pub(crate) fn current_rules(&self) -> Arc<RuleSet> {
        self.rules.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Locks the buffer pool, recovering from poisoning.
    pub(crate) fn pool_lock(&self) -> std::sync::MutexGuard<'_, BufferPool> {
        self.pool.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write guard for the hot-swappable rule slot, recovering from poisoning.
    pub(crate) fn rules_write(&self) -> std::sync::RwLockWriteGuard<'_, Arc<RuleSet>> {
        self.rules.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Atomically installs a supported rule snapshot and publishes its operational state.
    pub(crate) fn install_rules(&self, rules: RuleSet) {
        let content_version = rules.content_version;
        *self.rules_write() = Arc::new(rules);
        self.metrics.rules_content_version.set(content_version as f64);
        self.metrics.rules_ready.set(1.0);
        self.ready.store(true, Ordering::Release);
    }

    pub(crate) fn emit_terminal(&self, event: TerminalEvent) {
        self.metrics.terminal_discard_events_total.increment(1);
        // No active receiver is acceptable during startup/tests. The builder reconciles the
        // Dropped snapshot when it attaches or if a bounded receiver lags.
        let _ = self.terminal_events.send(event);
    }

    pub(crate) fn emit_timeout_resolutions(&self, resolved: &[(B256, u64, Resolution)]) {
        for (hash, generation, resolution) in resolved {
            tracing::debug!(target: "rcs_filter", tx_hash = %format!("{hash:#x}"), ?resolution, "cumulative timeout resolution");
            if *resolution == Resolution::Discard {
                self.emit_terminal(TerminalEvent {
                    tx_hash: *hash,
                    generation: *generation,
                    reason: TerminalReason::FailCloseTimeout,
                });
            }
        }
    }

    pub(crate) fn update_buffer_metric(&self) {
        let pool = self.pool_lock();
        let counts = pool.status_counts();
        self.metrics.buffered_transactions.set(pool.len() as f64);
        self.metrics.buffer_not_submitted.set(counts[0] as f64);
        self.metrics.buffer_submitted.set(counts[1] as f64);
        self.metrics.buffer_pending.set(counts[2] as f64);
        self.metrics.buffer_approved.set(counts[3] as f64);
        self.metrics.buffer_timed_out_allow.set(counts[4] as f64);
        self.metrics.buffer_dropped.set(counts[5] as f64);
    }
}

/// Handle exposing the synchronous screening entry and owning background workers.
pub struct FilterHandle {
    shared: Shared,
    /// Supervisor task handles for the background workers. Retained (not dropped) so the tasks
    /// are observable and are aborted when the handle is dropped (no leaked tasks). Empty for
    /// [`FilterHandle::for_test`].
    workers: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for FilterHandle {
    fn drop(&mut self) {
        for w in &self.workers {
            w.abort();
        }
    }
}

impl std::fmt::Debug for FilterHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilterHandle")
            .field("enabled", &self.shared.config.enabled)
            .field("ready", &self.is_ready())
            .field("buffered", &self.buffered_len())
            .finish()
    }
}

/// Extracts the bounded diagnostic counts `(observed_count, limit)` from a matcher [`MatchError`]
/// for structured overflow logging. It NEVER returns rule ids or binding/transfer content — only
/// the numeric budget counts. A count-overflow (usize multiplication overflow) reports
/// `observed_count = usize::MAX` against the configured limit.
/// Evidence of a confirmed `deny` rule hit, evaluated against the snapshot of `content_version`.
fn rule_deny_context(
    matched_rule_ids: Vec<String>,
    content_version: u64,
    reason_code: &'static str,
    reason: String,
) -> DenyContext {
    DenyContext {
        tx_type: "normal".into(),
        deny_type: "deny_by_rule".into(),
        matched_rule_ids,
        rules_content_version: content_version,
        reason_code: reason_code.into(),
        reason,
    }
}

fn binding_overflow_counts(
    error: &matching::MatchError,
    configured_limit: usize,
) -> (usize, usize) {
    match error {
        matching::MatchError::BindingBudgetExceeded { attempted, limit, .. } => {
            (*attempted, *limit)
        }
        matching::MatchError::BindingCountOverflow { .. } => (usize::MAX, configured_limit),
        matching::MatchError::ObservationsUnavailable { .. }
        | matching::MatchError::ObservationSnapshotMismatch { .. } => (0, configured_limit),
    }
}

impl FilterHandle {
    /// Builds a handle and spawns the background workers (rule load/hot-reload, batch
    /// submit, adjudication poll, timeout tick). Must be called from within a tokio runtime.
    pub fn spawn(
        config: FilterConfig,
        client: Arc<dyn RcsClient>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        let (terminal_events, _) = tokio::sync::broadcast::channel(TERMINAL_EVENT_CAPACITY);
        let metrics = RcsFilterMetrics::default();
        metrics.rules_ready.set(0.0);
        metrics.rules_content_version.set(0.0);
        let deny_buffer = Arc::new(Mutex::new(DenyBuffer::new(
            config.deny_buffer_max_records,
            config.deny_buffer_max_bytes,
        )));
        let shared = Shared {
            config,
            rules: Arc::new(RwLock::new(Arc::new(RuleSet::default()))),
            pool: Arc::new(Mutex::new(BufferPool::default())),
            clock,
            ready: Arc::new(AtomicBool::new(false)),
            terminal_events,
            metrics,
            deny_buffer,
            deny_notify: Arc::new(tokio::sync::Notify::new()),
        };
        let workers = crate::worker::spawn(shared.clone(), client);
        Arc::new(Self { shared, workers })
    }

    /// True once the first valid rule set has loaded. Until then screening uses the empty
    /// snapshot while background loading retries, so block production remains live.
    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    /// Whether Deny / Force Tx interception reporting runs (filter enabled and the independent
    /// `deny_report_enabled` switch on). Screening decisions never depend on it.
    pub fn deny_reporting_active(&self) -> bool {
        self.shared.config.deny_reporting_active()
    }

    /// Number of transactions currently buffered awaiting adjudication.
    pub fn buffered_len(&self) -> usize {
        self.shared.pool_lock().len()
    }

    /// Number of queued/in-flight deny records (test-only observability).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn deny_report_buffered_len(&self) -> usize {
        self.shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Queued/in-flight deny records in FIFO order (test-only observability).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn deny_report_buffered_records(&self) -> Vec<crate::client::DenyRecord> {
        self.shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner()).records()
    }

    /// The configured maximum internal native-transfer observation candidates per transaction.
    /// This is the single source of truth for the builder's inspector budget; the builder reads it
    /// here rather than duplicating it into its own context, so the two can never drift.
    pub fn max_native_transfers_per_tx(&self) -> usize {
        self.shared.config.max_native_transfers_per_tx
    }

    /// The candidate inspector configuration for the snapshot the caller pinned (block-pinned for
    /// a block's inspector). Never reads the live rules: capture and screening must use one
    /// snapshot, and only the caller knows which one it pinned.
    pub fn candidate_inspector_config(&self, rules: Option<&RuleSet>) -> RcsInspectorConfig {
        RcsInspectorConfig::candidate(self.max_native_transfers_per_tx(), rules)
    }

    /// The per-candidate selector set for `rules` — the block-pinned snapshot for a fresh
    /// candidate, the saved one for a buffered candidate (an `Approved` re-simulation included).
    /// An absent snapshot yields an inert set. Never reads the live rules.
    pub fn candidate_callstack_capture_config(
        &self,
        rules: Option<&RuleSet>,
    ) -> CallstackCaptureConfig {
        rules.map(CallstackCaptureConfig::from_rules).unwrap_or_default()
    }

    /// Records a builder-side local deny that bypassed rule evaluation (native-transfer budget
    /// overflow or an observation invariant failure). Increments the total-deny metric once and the
    /// matching reason metric once. Creates no buffer-pool entry and performs no txpool removal —
    /// the shared builder `Screen::Deny` branch owns eviction.
    pub fn record_local_deny(&self, reason: LocalDenyReason) {
        self.shared.metrics.deny_total.increment(1);
        match reason {
            LocalDenyReason::NativeTransferLimit => {
                self.shared.metrics.local_deny_native_transfer_limit_total.increment(1)
            }
            LocalDenyReason::ObservationInvariant => {
                self.shared.metrics.local_deny_observation_invariant_total.increment(1)
            }
            LocalDenyReason::CallstackObservationLimit => {
                self.shared.metrics.local_deny_callstack_observation_limit_total.increment(1)
            }
        }
    }

    /// The current rule snapshot.
    ///
    /// A caller that observes call frames must acquire the snapshot **once**, configure capture
    /// from it, and then screen against the very same `Arc`. Acquiring it again after simulation
    /// could evaluate against rules whose selector set never configured the capture, which would
    /// make an unobserved frame look like an absent one.
    pub fn rule_snapshot(&self) -> Arc<RuleSet> {
        self.shared.current_rules()
    }

    /// The rule snapshot a candidate already present in the buffer pool must be re-simulated and
    /// re-screened under, or `None` when it has no entry.
    ///
    /// A buffered entry keeps the snapshot it was first evaluated against, and
    /// [`Self::screen_tx_with_snapshot`] re-evaluates an `Approved` entry against that saved
    /// snapshot rather than the one its caller pinned. A caller that also *captures* call frames
    /// must therefore configure capture from this snapshot, not from the one pinned for the block:
    /// otherwise the observation set would carry the block snapshot's stamp while the consistency
    /// recompute evaluates the saved one, and a reload that changed nothing but `content_version`
    /// would turn a legitimate re-simulation into a stamp mismatch.
    pub fn saved_rule_snapshot(&self, tx_hash: &B256) -> Option<Arc<RuleSet>> {
        self.shared.pool_lock().get(tx_hash).map(|entry| Arc::clone(&entry.rule_snapshot))
    }

    /// Screens one transaction (synchronous, no network IO) against the current rule snapshot.
    /// See [`Screen`].
    ///
    /// Callers that captured call-frame observations must use
    /// [`Self::screen_tx_with_snapshot`] with the snapshot that configured the capture.
    pub fn screen_tx(&self, input: &ScreenInput) -> Screen {
        self.screen_tx_with_snapshot(input, &self.shared.current_rules())
    }

    /// Screens one transaction against an explicitly pinned rule snapshot.
    pub fn screen_tx_with_snapshot(&self, input: &ScreenInput, pinned: &Arc<RuleSet>) -> Screen {
        // Stage zero: dedup short-circuit — a non-terminal buffered entry is reused without
        // re-decoding or re-submitting during the first screening stage.
        let existing = {
            let pool = self.shared.pool_lock();
            pool.get(&input.tx_hash).map(|e| {
                (e.status, e.quota_consistency_hash, e.generation, Arc::clone(&e.rule_snapshot))
            })
        };
        if let Some((status, stored_hash, generation, rule_snapshot)) = existing {
            return self.screen_existing(input, status, stored_hash, generation, rule_snapshot);
        }

        // Fresh evaluation against the pinned snapshot.
        let rules = Arc::clone(pinned);
        let outcome = match matching::try_evaluate(
            &rules,
            input,
            self.shared.config.max_event_bindings_per_tx,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.record_match_failure(input, &error);
                let matched_rule_ids = match &error {
                    matching::MatchError::BindingCountOverflow { rule_id }
                    | matching::MatchError::BindingBudgetExceeded { rule_id, .. }
                    | matching::MatchError::ObservationsUnavailable { rule_id, .. }
                    | matching::MatchError::ObservationSnapshotMismatch { rule_id } => {
                        vec![rule_id.clone()]
                    }
                };
                return Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    // Main RCS currently accepts the established deny_type vocabulary only.
                    // Keep the budget classification in reason_code and the diagnostic reason.
                    deny_type: "other".into(),
                    matched_rule_ids,
                    rules_content_version: rules.content_version,
                    reason_code: match error.kind() {
                        matching::MatchErrorKind::BindingBudget => "matching_budget_exceeded",
                        matching::MatchErrorKind::ObservationsUnavailable => {
                            "observations_unavailable"
                        }
                        matching::MatchErrorKind::ObservationSnapshotMismatch => {
                            "observation_snapshot_mismatch"
                        }
                    }
                    .into(),
                    reason: error.to_string(),
                });
            }
        };
        match outcome {
            MatchOutcome::Allow => {
                let concurrent = {
                    let pool = self.shared.pool_lock();
                    pool.get(&input.tx_hash).map(|entry| {
                        (
                            entry.status,
                            entry.quota_consistency_hash,
                            entry.generation,
                            Arc::clone(&entry.rule_snapshot),
                        )
                    })
                };
                if let Some((status, stored_hash, generation, rule_snapshot)) = concurrent {
                    return self.screen_existing(
                        input,
                        status,
                        stored_hash,
                        generation,
                        rule_snapshot,
                    );
                }
                self.shared.metrics.allow_total.increment(1);
                Screen::Allow
            }
            MatchOutcome::DenyWithContext { matched_rule_ids, reason_code, reason } => {
                self.shared.metrics.deny_total.increment(1);
                Screen::DenyWithContext(rule_deny_context(
                    matched_rule_ids,
                    rules.content_version,
                    reason_code,
                    reason,
                ))
            }
            MatchOutcome::Deny => {
                self.shared.metrics.deny_total.increment(1);
                Screen::DenyWithContext(rule_deny_context(
                    Vec::new(),
                    rules.content_version,
                    "filter_rule_matched",
                    "matched deny rule".into(),
                ))
            }
            MatchOutcome::Audit { actions, matched_rule_ids, timeout_action } => {
                let now = self.shared.clock.now_unix();
                let quota_consistency_hash = quota_hash::encode_and_hash(&actions);
                let entry = BufferEntry {
                    generation: 0,
                    tx_hash: input.tx_hash,
                    origin: input.origin,
                    contract_address: input.tx_to.unwrap_or(Address::ZERO),
                    nonce: input.nonce,
                    block_height: input.block_height,
                    status: BufferStatus::NotSubmitted,
                    actions,
                    matched_rule_ids,
                    rules_content_version: rules.content_version,
                    deny_context: None,
                    rule_snapshot: rules,
                    quota_consistency_hash,
                    timeout_action,
                    first_not_submitted_at: now,
                    last_transition_at: now,
                };
                self.shared.pool_lock().insert(entry);
                self.shared.metrics.audit_pending_total.increment(1);
                self.shared.update_buffer_metric();
                Screen::AuditPending
            }
        }
    }

    /// Screens one captured candidate against `pinned`, the snapshot that configured its capture.
    ///
    /// `Complete` builds the [`ScreenInput`] (captured stream + available observations with their
    /// stamp) and runs [`Self::screen_tx_with_snapshot`]; every other outcome fails closed through
    /// [`Self::capture_failure_decision`] without reaching rule evaluation or the buffer pool.
    pub fn screen_captured(
        &self,
        pinned: &Arc<RuleSet>,
        tx: ScreenTx,
        capture: &CaptureOutcome,
    ) -> Screen {
        match capture {
            CaptureOutcome::Complete { logs, observations } => {
                let input = ScreenInput {
                    tx_hash: tx.tx_hash,
                    origin: tx.origin,
                    tx_to: tx.tx_to,
                    nonce: tx.nonce,
                    value: tx.value,
                    block_height: tx.block_height,
                    logs,
                    // Capture completed, so the set is authoritative — an empty list genuinely
                    // means no observed frame, not an absence of capture. It carries the stamp of
                    // the snapshot whose selector set configured it.
                    observations: Observations::available(observations.stamp, &observations.items),
                };
                self.screen_tx_with_snapshot(&input, pinned)
            }
            failure => self.capture_failure_decision(tx.tx_hash, failure).unwrap_or_else(|| {
                Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: pinned.content_version,
                    reason_code: "filter_internal_error".into(),
                    reason: "capture failed".into(),
                })
            }),
        }
    }

    /// The screening entry for an enabled filter that has NO snapshot for this candidate.
    ///
    /// The two could not be proven to agree, so the candidate fails closed: a non-`Complete`
    /// outcome keeps its own failure diagnostic; a `Complete` one logs the existing
    /// "no rule snapshot was pinned for this block" error and records `ObservationInvariant`.
    pub fn screen_captured_without_snapshot(
        &self,
        tx_hash: B256,
        capture: &CaptureOutcome,
    ) -> Screen {
        match capture {
            CaptureOutcome::Complete { .. } => {
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = "no_rule_snapshot",
                    outcome = "excluded_from_block",
                    %tx_hash,
                    "XL_RCS_ALERT RCS capture failed closed: no rule snapshot was pinned for this block"
                );
                self.record_local_deny(LocalDenyReason::ObservationInvariant);
                Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "filter_internal_error".into(),
                    reason: "capture failed".into(),
                })
            }
            failure => self.capture_failure_decision(tx_hash, failure).unwrap_or_else(|| {
                Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "filter_internal_error".into(),
                    reason: "capture failed".into(),
                })
            }),
        }
    }

    /// Maps a non-`Complete` [`CaptureOutcome`] to a fail-closed screening decision, emitting a
    /// structured `error!` at every real budget-overflow / invariant decision point and recording
    /// the matching local-deny reason metric exactly once. Returns `None` only for `Complete` (the
    /// caller screens the captured stream instead). An enabled filter receiving `Passthrough` is a
    /// state-machine bug and fails closed exactly like an observation-invariant violation — it is
    /// never allowed to fall back to raw logs.
    ///
    /// Diagnostic fields are bounded to `tx_hash`, `observed_count`/`attempted`, and `limit`; the
    /// transfer list, individual from/to/value tuples, and the observation queue are NEVER logged.
    pub fn capture_failure_decision(
        &self,
        tx_hash: B256,
        outcome: &CaptureOutcome,
    ) -> Option<Screen> {
        match outcome {
            CaptureOutcome::Complete { .. } => None,
            // The two capture budgets are reported separately: one bounds internal native-transfer
            // volume, the other bounds call-frame observation volume, and conflating them would
            // hide which limit an operator needs to raise.
            CaptureOutcome::LimitExceeded { attempted, limit, budget } => {
                let reason = match budget {
                    ObservationBudget::NativeTransfer => "native_transfer_limit",
                    ObservationBudget::Callstack => "callstack_limit",
                };
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = reason,
                    outcome = "excluded_from_block",
                    %tx_hash,
                    attempted = *attempted,
                    budget = budget.as_str(),
                    observed_count = *attempted,
                    limit = *limit,
                    "XL_RCS_ALERT RCS capture failed closed: observation budget exceeded"
                );
                self.record_local_deny(match budget {
                    ObservationBudget::NativeTransfer => LocalDenyReason::NativeTransferLimit,
                    ObservationBudget::Callstack => LocalDenyReason::CallstackObservationLimit,
                });
                Some(Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: reason.into(),
                    reason: format!(
                        "observation budget exceeded: attempted {attempted}, limit {limit}"
                    ),
                }))
            }
            // A frame-stack invariant failure means parentage is untrustworthy, so the observation
            // set cannot be adjudicated. Bounded to the depth/remaining count — never any frame
            // address.
            CaptureOutcome::InvariantViolation {
                reason: CaptureInvariantError::FrameStackOverflow { depth },
            } => {
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = "frame_stack_overflow",
                    outcome = "excluded_from_block",
                    %tx_hash,
                    depth = *depth,
                    "XL_RCS_ALERT RCS capture failed closed"
                );
                self.record_local_deny(LocalDenyReason::ObservationInvariant);
                Some(Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "callstack_invariant_failed".into(),
                    reason: "callstack frame stack overflow".into(),
                }))
            }
            CaptureOutcome::InvariantViolation {
                reason: CaptureInvariantError::FrameStackUnbalanced { remaining },
            } => {
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = "frame_stack_unbalanced",
                    outcome = "excluded_from_block",
                    %tx_hash,
                    remaining = *remaining,
                    "XL_RCS_ALERT RCS capture failed closed"
                );
                self.record_local_deny(LocalDenyReason::ObservationInvariant);
                Some(Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "filter_internal_error".into(),
                    reason: "observation invariant failed".into(),
                }))
            }
            // `RealLogMismatch` is its OWN arm, emitting EXACTLY the four bounded fields —
            // `tx_hash`, `first_bad_index`, `observed`, `expected` — and NEVER the real-log list,
            // the observation queue, or any from/to/value content. It must not be merged with
            // `Passthrough` (a merged arm would drop these fields and log only `tx_hash`).
            CaptureOutcome::InvariantViolation {
                reason:
                    CaptureInvariantError::RealLogMismatch { first_bad_index, observed, expected },
            } => {
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = "real_log_mismatch",
                    outcome = "excluded_from_block",
                    %tx_hash,
                    first_bad_index = *first_bad_index,
                    observed = *observed,
                    expected = *expected,
                    "XL_RCS_ALERT RCS capture failed closed"
                );
                self.record_local_deny(LocalDenyReason::ObservationInvariant);
                Some(Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "filter_internal_error".into(),
                    reason: "observation invariant failed".into(),
                }))
            }
            // A successful CREATE returned an address that differed from the pre-derived expected
            // address. Fails closed with only the bounded `create_index` field (no addresses
            // logged).
            CaptureOutcome::InvariantViolation {
                reason: CaptureInvariantError::CreateAddressMismatch { create_index },
            } => {
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = "create_address_mismatch",
                    outcome = "excluded_from_block",
                    %tx_hash,
                    create_index = *create_index,
                    "XL_RCS_ALERT RCS capture failed closed"
                );
                self.record_local_deny(LocalDenyReason::ObservationInvariant);
                Some(Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "filter_internal_error".into(),
                    reason: "observation invariant failed".into(),
                }))
            }
            // An enabled filter receiving `Passthrough` is a state-machine bug: it stays a
            // `tx_hash`-only fail-closed log (no extra fields) and never falls back to raw logs.
            // Any future content-free `CaptureInvariantError` kind will force an explicit decision
            // here at compile time, so a new invariant can never silently inherit the mismatch
            // fields.
            CaptureOutcome::Passthrough => {
                error!(
                    target: "rcs_filter::capture",
                    alert = "XL_RCS_ALERT",
                    stage = "capture",
                    reason = "passthrough",
                    outcome = "excluded_from_block",
                    %tx_hash,
                    "XL_RCS_ALERT RCS capture failed closed"
                );
                self.record_local_deny(LocalDenyReason::ObservationInvariant);
                Some(Screen::DenyWithContext(DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "other".into(),
                    matched_rule_ids: Vec::new(),
                    rules_content_version: 0,
                    reason_code: "observation_invariant".into(),
                    reason: "observation invariant failed".into(),
                }))
            }
        }
    }

    /// Emits bounded diagnostics for a screening failure and counts the deny.
    ///
    /// The four fail-closed causes are operationally different incidents and are deliberately not
    /// collapsed into one log line or one counter: a matcher-budget overflow is a capacity signal,
    /// an unavailable observation set means the execution path cannot adjudicate callstack rules
    /// at all, and a snapshot-stamp mismatch means capture and screening disagreed about which
    /// rules were in force. Fields stay bounded to the hash, the rule identifier, counts and fixed
    /// reason tokens — never the matched binding, the rule content, or any observation value.
    fn record_match_failure(&self, input: &ScreenInput<'_>, error: &matching::MatchError) {
        let configured = self.shared.config.max_event_bindings_per_tx;
        match error.kind() {
            matching::MatchErrorKind::BindingBudget => {
                let (attempted, limit) = binding_overflow_counts(error, configured);
                // `BindingCountOverflow` cannot represent the attempted count, so only the
                // explicit budget-overflow variant carries `attempted`.
                let (reason, budget_attempted) = match error {
                    matching::MatchError::BindingBudgetExceeded { .. } => {
                        ("binding_budget_exceeded", Some(attempted))
                    }
                    _ => ("binding_count_overflow", None),
                };
                let rule_id = match error {
                    matching::MatchError::BindingBudgetExceeded { rule_id, .. }
                    | matching::MatchError::BindingCountOverflow { rule_id } => rule_id.as_str(),
                    _ => "unknown",
                };
                error!(
                    target: "rcs_filter",
                    alert = "XL_RCS_ALERT",
                    stage = "match",
                    reason = reason,
                    outcome = "excluded_from_block",
                    tx_hash = %input.tx_hash,
                    rule_id = rule_id,
                    attempted = budget_attempted,
                    limit = limit,
                    observed_count = attempted,
                    origin = %input.origin,
                    tx_to = input.tx_to.map(tracing::field::display),
                    nonce = input.nonce,
                    value = %input.value,
                    block_height = input.block_height,
                    "XL_RCS_ALERT RCS denied transaction because matching failed"
                );
                self.shared.metrics.deny_total.increment(1);
            }
            matching::MatchErrorKind::ObservationsUnavailable => {
                let (rule_id, observation_reason) = match error {
                    matching::MatchError::ObservationsUnavailable { rule_id, reason } => {
                        (rule_id.as_str(), reason.as_str())
                    }
                    _ => ("unknown", "unknown"),
                };
                error!(
                    target: "rcs_filter",
                    alert = "XL_RCS_ALERT",
                    stage = "match",
                    reason = "observations_unavailable",
                    outcome = "excluded_from_block",
                    tx_hash = %input.tx_hash,
                    rule_id = rule_id,
                    observation_reason = observation_reason,
                    origin = %input.origin,
                    tx_to = input.tx_to.map(tracing::field::display),
                    nonce = input.nonce,
                    value = %input.value,
                    block_height = input.block_height,
                    "XL_RCS_ALERT RCS denied transaction because matching failed"
                );
                self.shared.metrics.deny_total.increment(1);
                self.shared.metrics.deny_observations_unavailable_total.increment(1);
            }
            matching::MatchErrorKind::ObservationSnapshotMismatch => {
                let rule_id = match error {
                    matching::MatchError::ObservationSnapshotMismatch { rule_id } => {
                        rule_id.as_str()
                    }
                    _ => "unknown",
                };
                error!(
                    target: "rcs_filter",
                    alert = "XL_RCS_ALERT",
                    stage = "match",
                    reason = "observation_snapshot_mismatch",
                    outcome = "excluded_from_block",
                    tx_hash = %input.tx_hash,
                    rule_id = rule_id,
                    origin = %input.origin,
                    tx_to = input.tx_to.map(tracing::field::display),
                    nonce = input.nonce,
                    value = %input.value,
                    block_height = input.block_height,
                    "XL_RCS_ALERT RCS denied transaction because matching failed"
                );
                self.shared.metrics.deny_total.increment(1);
                self.shared.metrics.deny_observation_snapshot_mismatch_total.increment(1);
            }
        }
    }

    /// Returns a status-only decision before EVM execution. Fresh and approved transactions still
    /// require execution because their logs determine the authoritative screening result.
    pub fn pre_screen(&self, tx_hash: &B256) -> PreScreen {
        let state = self
            .shared
            .pool_lock()
            .get(tx_hash)
            .map(|entry| (entry.status, entry.deny_context.clone()));
        match state {
            None | Some((BufferStatus::Approved | BufferStatus::TimedOutAllow, _)) => {
                PreScreen::Execute
            }
            Some((BufferStatus::Dropped, context)) => PreScreen::DropWithContext(context),
            Some((
                BufferStatus::NotSubmitted | BufferStatus::Submitted | BufferStatus::Pending,
                _,
            )) => PreScreen::Defer,
        }
    }

    /// Removes buffered entries for transactions included in a newly canonical chain segment.
    pub fn remove_canonical_transactions(&self, hashes: &[B256]) -> usize {
        let removed = self.shared.pool_lock().remove_canonical(hashes);
        self.shared.metrics.canonical_cleanup_total.increment(removed as u64);
        self.shared.update_buffer_metric();
        removed
    }

    /// Invalidates lifecycle state that might have crossed an unobserved canonical update.
    pub fn recover_after_canonical_lag(&self, skipped: u64) -> usize {
        let removed = self.shared.pool_lock().recover_after_canonical_lag();
        self.shared.metrics.canonical_channel_lag_total.increment(skipped);
        self.shared.metrics.canonical_lag_recovery_total.increment(removed as u64);
        self.shared.update_buffer_metric();
        removed
    }

    /// Snapshot of dropped hashes used by the builder to reconcile missed discard notifications.
    pub fn dropped_hashes(&self) -> Vec<B256> {
        self.shared.pool_lock().dropped_hashes()
    }

    /// Snapshot of dropped hash/generation tokens used for race-safe txpool reconciliation.
    pub fn dropped_lifecycles(&self) -> Vec<(B256, u64)> {
        self.shared.pool_lock().dropped_lifecycles()
    }

    /// Snapshot of non-terminal lifecycle tokens used to remove state for transactions that no
    /// longer exist in the builder's transaction pool.
    pub fn non_terminal_lifecycles(&self) -> Vec<(B256, u64)> {
        self.shared.pool_lock().non_terminal_lifecycles()
    }

    /// Removes an exact non-terminal lifecycle after the builder confirms the transaction is no
    /// longer in txpool. A stale generation can never remove a reinserted lifecycle.
    pub fn remove_non_terminal_if_generation(&self, tx_hash: &B256, generation: u64) -> bool {
        let removed =
            self.shared.pool_lock().remove_non_terminal_if_generation(tx_hash, generation);
        if removed {
            self.shared.metrics.txpool_absent_cleanup_total.increment(1);
            self.shared.update_buffer_metric();
        }
        removed
    }

    /// Runs `action` while the exact dropped lifecycle is pinned under the filter pool lock.
    /// This closes the check/use window with canonical cleanup and same-hash reinsertion.
    pub fn with_dropped_lifecycle<R>(
        &self,
        tx_hash: &B256,
        generation: u64,
        action: impl FnOnce(Option<(DenyContext, u64)>) -> R,
    ) -> Option<R> {
        let pool = self.shared.pool_lock();
        if pool.matches(tx_hash, generation, BufferStatus::Dropped) {
            let deny_context = pool.get(tx_hash).and_then(|entry| {
                entry.deny_context.clone().map(|context| (context, entry.block_height))
            });
            Some(action(deny_context))
        } else {
            None
        }
    }

    /// Subscribes to background terminal decisions. Lagged consumers must reconcile via
    /// [`Self::dropped_hashes`].
    pub fn subscribe_terminal_events(&self) -> tokio::sync::broadcast::Receiver<TerminalEvent> {
        self.shared.terminal_events.subscribe()
    }

    /// Records builder-side terminal event receiver lag and reconciliation work.
    pub fn record_terminal_reconciliation(&self, skipped: u64, reconciled: usize) {
        self.shared.metrics.terminal_channel_lag_total.increment(skipped);
        self.shared.metrics.terminal_reconciliation_total.increment(reconciled as u64);
    }

    /// Records whether a terminal discard found the transaction in the transaction pool.
    pub fn record_txpool_discard(&self, removed: bool) {
        if removed {
            self.shared.metrics.txpool_discard_success_total.increment(1);
        } else {
            self.shared.metrics.txpool_discard_already_absent_total.increment(1);
        }
    }

    /// Enqueues a real terminal denial. This method is synchronous and bounded; all network IO
    /// is owned by the independent deny reporter task.
    /// A no-op (nothing is queued) while Deny reporting is switched off.
    pub fn record_deny(&self, tx: DenyTransaction, context: DenyContext, raw_tx: &[u8]) {
        if !self.deny_reporting_active() {
            return;
        }
        let raw_tx_size = raw_tx.len();
        let raw_tx = (raw_tx_size <= self.shared.config.deny_record_max_raw_tx_bytes)
            .then(|| format!("0x{}", alloy_primitives::hex::encode(raw_tx)));
        let hash = format!("{:#x}", tx.tx_hash).to_ascii_lowercase();
        let record = DenyRecord {
            record_id: format!("filter:{}:{}", tx.chain_id, hash),
            record_type: "filter_deny".into(),
            tx_type: Some(context.tx_type),
            deny_type: Some(context.deny_type),
            chain_id: tx.chain_id,
            block_height: Some(tx.block_height),
            tx_hash: Some(hash),
            source_hash: None,
            from: Some(format!("{:#x}", tx.from).to_ascii_lowercase()),
            to: tx.to.map(|address| format!("{address:#x}").to_ascii_lowercase()),
            nonce: Some(tx.nonce.to_string()),
            value: Some(tx.value.to_string()),
            raw_tx,
            raw_tx_size: Some(raw_tx_size),
            rules_content_version: Some(context.rules_content_version),
            matched_rule_ids: Some(context.matched_rule_ids),
            filter_version: Some(env!("CARGO_PKG_VERSION").into()),
            filter_instance_id: Some(
                std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into()),
            ),
            reason_code: Some(context.reason_code),
            reason: Some(context.reason),
            detected_at: chrono::Utc::now().to_rfc3339(),
            attributes: serde_json::Value::Object(Default::default()),
        };
        let mut buffer = self.shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner());
        match buffer.enqueue(record) {
            Ok(()) => {
                self.shared.metrics.deny_buffer_enqueued_total.increment(1);
                self.shared.metrics.deny_buffer_records.set(buffer.len() as f64);
                self.shared.metrics.deny_buffer_bytes.set(buffer.bytes() as f64);
                self.shared.deny_notify.notify_one();
            }
            Err(record) => {
                self.shared.metrics.deny_buffer_dropped_total.increment(1);
                tracing::error!(
                    target: "rcs_filter",
                    alert = "XL_RCS_ALERT",
                    record_id = %record.record_id,
                    buffer_records = buffer.len(),
                    buffer_bytes = buffer.bytes(),
                    "Deny report buffer full; dropping audit record"
                );
            }
        }
    }

    /// Enqueues a canonical failed-deposit observation in the same queue and reporter used by
    /// ordinary filter denials. The caller only supplies data read from the executed block.
    /// A no-op (nothing is queued) while Deny reporting is switched off.
    pub fn record_force_tx_interception(
        &self,
        chain_id: u64,
        block_number: u64,
        block_hash: B256,
        tx_hash: B256,
        source_hash: B256,
    ) {
        if !self.deny_reporting_active() {
            return;
        }
        let source = format!("{source_hash:#x}").to_ascii_lowercase();
        let record = DenyRecord {
            record_id: format!("force-tx-interception:{chain_id}:{source}"),
            record_type: "force_tx_interception".into(),
            tx_type: None,
            deny_type: None,
            chain_id,
            block_height: Some(block_number),
            tx_hash: Some(format!("{tx_hash:#x}").to_ascii_lowercase()),
            source_hash: Some(source),
            from: None,
            to: None,
            nonce: None,
            value: None,
            raw_tx: None,
            raw_tx_size: None,
            rules_content_version: None,
            matched_rule_ids: None,
            filter_version: None,
            filter_instance_id: Some(
                std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into()),
            ),
            reason_code: None,
            reason: None,
            detected_at: chrono::Utc::now().to_rfc3339(),
            attributes: serde_json::json!({ "block_hash": format!("{block_hash:#x}") }),
        };
        let mut buffer = self.shared.deny_buffer.lock().unwrap_or_else(|e| e.into_inner());
        match buffer.enqueue(record) {
            Ok(()) => {
                self.shared.metrics.deny_buffer_enqueued_total.increment(1);
                self.shared.metrics.deny_buffer_records.set(buffer.len() as f64);
                self.shared.metrics.deny_buffer_bytes.set(buffer.bytes() as f64);
                self.shared.deny_notify.notify_one();
            }
            Err(record) => {
                self.shared.metrics.deny_buffer_dropped_total.increment(1);
                tracing::error!(target: "rcs_filter", alert = "XL_RCS_ALERT", record_id = %record.record_id,
                    buffer_records = buffer.len(), buffer_bytes = buffer.bytes(),
                    "Deny report buffer full; dropping ForceTx interception record");
            }
        }
    }

    /// Runs one terminal-check commit under a single pool lock and reports whether this call moved
    /// the exact lifecycle from `from` to `Dropped` (as opposed to observing a drop that a
    /// concurrent query or re-check already applied).
    fn finish_transition(
        &self,
        tx_hash: &B256,
        generation: u64,
        from: BufferStatus,
        commit: impl FnOnce(&mut BufferPool) -> Option<BufferStatus>,
    ) -> (Option<BufferStatus>, bool) {
        let mut pool = self.shared.pool_lock();
        let before = pool.get(tx_hash).filter(|e| e.generation == generation).map(|e| e.status);
        let status = commit(&mut pool);
        (status, before == Some(from) && status == Some(BufferStatus::Dropped))
    }

    /// Handles a transaction that already has a buffer-pool entry (dedup short-circuit).
    /// Terminal tombstones map deterministically without re-screening; the in-flight and
    /// `Approved` cases are handled separately by the consistency check.
    fn screen_existing(
        &self,
        input: &ScreenInput,
        status: BufferStatus,
        stored_hash: B256,
        generation: u64,
        rule_snapshot: Arc<RuleSet>,
    ) -> Screen {
        match status {
            // Terminal fail-open for the RCS verdict only: the audit service never answered, but a
            // local deny (e.g. a codeHash whitelist rule) needs no RCS and must still win. Re-run
            // the matcher on THIS execution against the saved snapshot; no quota-consistency gate,
            // no clock reset, no re-submit.
            BufferStatus::TimedOutAllow => {
                // `deny_context` is the evidence of a confirmed deny-rule hit; a matcher error is
                // still fail-closed but carries none (it cannot prove a rule matched).
                let (release, deny_context) = match matching::try_evaluate(
                    &rule_snapshot,
                    input,
                    self.shared.config.max_event_bindings_per_tx,
                ) {
                    Ok(MatchOutcome::Allow | MatchOutcome::Audit { .. }) => (true, None),
                    Ok(MatchOutcome::DenyWithContext { matched_rule_ids, reason_code, reason }) => {
                        // Bounded: tx hash and a fixed reason only.
                        tracing::warn!(
                            target: "rcs_filter",
                            tx_hash = %input.tx_hash,
                            "local deny matched on timed-out-allow re-check; dropping (Screen::Drop)"
                        );
                        let context = rule_deny_context(
                            matched_rule_ids,
                            rule_snapshot.content_version,
                            reason_code,
                            reason,
                        );
                        (false, Some(context))
                    }
                    Ok(MatchOutcome::Deny) => (
                        false,
                        Some(rule_deny_context(
                            Vec::new(),
                            rule_snapshot.content_version,
                            "filter_rule_matched",
                            "matched deny rule".into(),
                        )),
                    ),
                    Err(error) => {
                        let (attempted, limit) = binding_overflow_counts(
                            &error,
                            self.shared.config.max_event_bindings_per_tx,
                        );
                        error!(
                            target: "rcs_filter",
                            tx_hash = %input.tx_hash,
                            kind = ?error.kind(),
                            observed_count = attempted,
                            limit = limit,
                            "screening failed closed during timed-out-allow re-check"
                        );
                        (false, None)
                    }
                };
                let now = self.shared.clock.now_unix();
                let (status, dropped_here) = self.finish_transition(
                    &input.tx_hash,
                    generation,
                    BufferStatus::TimedOutAllow,
                    |pool| {
                        pool.finish_timed_out_allow_recheck(
                            &input.tx_hash,
                            generation,
                            release,
                            now,
                        )
                    },
                );
                if !release {
                    self.shared.update_buffer_metric();
                }
                match status {
                    Some(BufferStatus::TimedOutAllow) if release => {
                        self.shared.metrics.audit_approved_total.increment(1);
                        Screen::AuditApproved
                    }
                    Some(BufferStatus::Dropped) => {
                        if !release {
                            self.shared.metrics.timed_out_allow_recheck_drop_total.increment(1);
                        }
                        self.shared.metrics.drop_total.increment(1);
                        // Only the call that performed this local-deny transition reports it, so a
                        // concurrent re-check of the same lifecycle cannot emit a second record.
                        Screen::DropWithContext(deny_context.filter(|_| dropped_here))
                    }
                    _ => Screen::AuditPending,
                }
            }

            // Terminal: dropped (denied/outdated/fail-close/consistency-mismatch). Never
            // packaged, never re-submitted, and never re-admitted this build cycle.
            BufferStatus::Dropped => {
                if !self.shared.pool_lock().matches(
                    &input.tx_hash,
                    generation,
                    BufferStatus::Dropped,
                ) {
                    return Screen::AuditPending;
                }
                self.shared.metrics.drop_total.increment(1);
                let context = self
                    .shared
                    .pool_lock()
                    .get(&input.tx_hash)
                    .and_then(|entry| entry.deny_context.clone());
                Screen::DropWithContext(context)
            }

            // Approved → pre-package consistency check: re-simulate the quota from the
            // current logs and compare to the submit-time hash. Transition to a terminal
            // tombstone either way (no RCS cancel call on mismatch).
            BufferStatus::Approved => {
                // Uses the SAME configured budget as the first `screen_tx` so a transaction that
                // passes first screening can never be dropped at consistency recompute for a
                // divergent limit.
                // `recompute` is a fixed token describing why the recompute disagreed (logs only).
                let (consistent, recompute) = match matching::try_evaluate(
                    &rule_snapshot,
                    input,
                    self.shared.config.max_event_bindings_per_tx,
                ) {
                    Ok(MatchOutcome::Audit { actions, .. }) => {
                        (quota_hash::encode_and_hash(&actions) == stored_hash, "quota_hash_changed")
                    }
                    Err(error) => {
                        // Determinism invariant: post-approval re-simulation runs against the SAME
                        // rule snapshot and the SAME `max_event_bindings_per_tx` as the first
                        // screen, so a matcher-binding overflow cannot newly fire here. A
                        // re-simulation does, however, re-capture its own observations, so an
                        // unavailable or over-budget observation set CAN first appear at this
                        // point; it must not be read as a clean no-match either, and inconsistency
                        // is the fail-closed answer. Diagnostics stay bounded.
                        let (attempted, limit) = binding_overflow_counts(
                            &error,
                            self.shared.config.max_event_bindings_per_tx,
                        );
                        error!(
                            target: "rcs_filter",
                            tx_hash = %input.tx_hash,
                            kind = ?error.kind(),
                            observed_count = attempted,
                            limit = limit,
                            "screening failed closed during consistency recompute"
                        );
                        (false, "matcher_error")
                    }
                    Ok(MatchOutcome::Allow) => (false, "audit_not_matched"),
                    Ok(MatchOutcome::Deny | MatchOutcome::DenyWithContext { .. }) => {
                        (false, "deny_rule_matched")
                    }
                };
                let now = self.shared.clock.now_unix();
                let (status, dropped_here) = self.finish_transition(
                    &input.tx_hash,
                    generation,
                    BufferStatus::Approved,
                    |pool| {
                        pool.finish_consistency_check(&input.tx_hash, generation, consistent, now)
                    },
                );
                self.shared.update_buffer_metric();
                match status {
                    Some(BufferStatus::Approved) if consistent => {
                        self.shared.metrics.audit_approved_total.increment(1);
                        Screen::AuditApproved
                    }
                    Some(BufferStatus::Dropped) => {
                        // A quota-consistency mismatch is an internal fail-close, not a filter
                        // deny: it is alerted and counted, never recorded in the DenyBuffer. A
                        // lifecycle a concurrent query already dropped is not a mismatch.
                        if dropped_here {
                            self.shared.metrics.consistency_mismatch_total.increment(1);
                            tracing::warn!(
                                target: "rcs_filter",
                                alert = "XL_RCS_ALERT",
                                stage = "consistency_check",
                                reason = "quota_consistency_mismatch",
                                outcome = "excluded_from_block",
                                recompute,
                                tx_hash = %input.tx_hash,
                                origin = %input.origin,
                                nonce = input.nonce,
                                value = %input.value,
                                block_height = input.block_height,
                                rules_content_version = rule_snapshot.content_version,
                                "XL_RCS_ALERT approved transaction failed the quota consistency check"
                            );
                        }
                        self.shared.metrics.drop_total.increment(1);
                        Screen::DropWithContext(None)
                    }
                    // A concurrent query resolution takes precedence over the stale consistency
                    // result. Other non-terminal states remain pending.
                    _ => Screen::AuditPending,
                }
            }

            // NotSubmitted / Submitted / Pending → still in flight; skip this round.
            _ => Screen::AuditPending,
        }
    }

    /// Installs a rule set and marks the handle ready. Intended for tests and for a
    /// synchronous first-load path; production hot-reload goes through the worker.
    pub fn install_rules(&self, rules: RuleSet) {
        self.shared.install_rules(rules);
    }

    /// Buffer status of a transaction, if buffered (test/observability helper).
    pub fn buffer_status(&self, tx_hash: &B256) -> Option<BufferStatus> {
        self.shared.pool_lock().get(tx_hash).map(|e| e.status)
    }

    /// Test-only accessor to drive the buffer pool directly (simulating worker transitions)
    /// without spawning the async workers.
    ///
    /// Compiled for this crate's own tests and for dependents whose `[dev-dependencies]` enable
    /// the non-default `test-utils` feature. It is absent from every production build: a
    /// dependent's `cfg(test)` is inactive while this crate is compiled as a dependency, so the
    /// feature — not `test` — is what carries the helper across the crate boundary.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_pool<R>(&self, f: impl FnOnce(&mut crate::pool::BufferPool) -> R) -> R {
        let mut pool = self.shared.pool_lock();
        f(&mut pool)
    }

    /// Advances a buffered transaction to Approved state for testing, without spawning workers.
    ///
    /// Compiled for this crate's own tests and for dependents that enable the non-default
    /// `test-utils` feature from `[dev-dependencies]`; never exposed by a production build.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn advance_to_approved_for_test(&self, tx_hash: &B256) {
        let hash_str = format!("{tx_hash:#x}");
        let now = self.shared.clock.now_unix();
        let mut pool = self.shared.pool_lock();
        let Some(generation) = pool.get(tx_hash).map(|e| e.generation) else { return };
        let expected = std::collections::HashMap::from([(*tx_hash, generation)]);
        pool.apply_submit_response(&[hash_str], &expected, &FilterConfig::default(), now);
        pool.apply_query_status(tx_hash, generation, "approved", &FilterConfig::default(), now);
    }

    /// Constructs a handle without spawning workers, pre-loaded with `rules` (test helper —
    /// lets `screen_tx` be exercised without a tokio runtime).
    pub fn for_test(config: FilterConfig, rules: RuleSet, clock: Arc<dyn Clock>) -> Self {
        let (terminal_events, _) = tokio::sync::broadcast::channel(TERMINAL_EVENT_CAPACITY);
        let metrics = RcsFilterMetrics::default();
        metrics.rules_ready.set(1.0);
        metrics.rules_content_version.set(rules.content_version as f64);
        metrics.deny_report_enabled.set(if config.deny_reporting_active() { 1.0 } else { 0.0 });
        let deny_buffer = Arc::new(Mutex::new(DenyBuffer::new(
            config.deny_buffer_max_records,
            config.deny_buffer_max_bytes,
        )));
        let shared = Shared {
            config,
            rules: Arc::new(RwLock::new(Arc::new(rules))),
            pool: Arc::new(Mutex::new(BufferPool::default())),
            clock,
            ready: Arc::new(AtomicBool::new(true)),
            terminal_events,
            metrics,
            deny_buffer,
            deny_notify: Arc::new(tokio::sync::Notify::new()),
        };
        Self { shared, workers: Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{load_rules, RawRule};
    use crate::test_support::{golden, log_builder, TestClock};
    use alloy_primitives::{Bytes, LogData};
    use std::str::FromStr;

    fn handle_with_scenario_a() -> FilterHandle {
        let rules = load_rules(1, 1, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        FilterHandle::for_test(
            FilterConfig::default(),
            rules,
            Arc::new(TestClock::new(1_751_000_000)),
        )
    }

    fn scenario_a_input<'a>(logs: &'a [Log]) -> ScreenInput<'a> {
        ScreenInput {
            tx_hash: golden::tx_a(),
            origin: golden::origin(),
            tx_to: Some(golden::claim_contract()),
            nonce: 1,
            value: U256::ZERO,
            block_height: 1_000_000,
            logs,
            observations: Observations::NOT_CAPTURED,
        }
    }

    #[test]
    fn audit_tx_enters_pool_as_pending() {
        let h = handle_with_scenario_a();
        let logs = vec![log_builder::erc20_transfer(
            golden::token_x(),
            golden::bridge_erc20(),
            golden::recipient(),
            golden::one_token(),
        )];
        assert_eq!(h.screen_tx(&scenario_a_input(&logs)), Screen::AuditPending);
        assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::NotSubmitted));
        // Second call is deduped (still pending, not re-added).
        assert_eq!(h.screen_tx(&scenario_a_input(&logs)), Screen::AuditPending);
        assert_eq!(h.buffered_len(), 1);
    }

    // A single audit rule with two anonymous zero-topic events: K matching logs yield K × K
    // complete bindings, a precise knob for the configurable binding budget.
    fn two_event_rules() -> RuleSet {
        let raw: RawRule = serde_json::from_value(serde_json::json!({
            "id": "binding-budget",
            "event_abis": {
                "a": {"type": "event", "name": "A", "inputs": [], "anonymous": true},
                "b": {"type": "event", "name": "B", "inputs": [], "anonymous": true}
            },
            "audit_types": ["custom"],
            "condition": false,
            "action": "audit"
        }))
        .unwrap();
        load_rules(1, 1, vec![raw])
    }

    fn callstack_rule() -> RuleSet {
        let raw: RawRule = serde_json::from_value(serde_json::json!({
            "id": "callstack-rule",
            "event_abis": {},
            "callstack": { "direct_delegatecalls": {
                "entry": format!("{:#x}", Address::repeat_byte(0xAA))
            } },
            "condition": true,
            "action": "deny"
        }))
        .unwrap();
        load_rules(1, 1, vec![raw])
    }

    #[test]
    fn match_error_denials_keep_rule_id_and_reason_in_reporter_buffer() {
        use crate::callstack::{ObservationUnavailable, SnapshotStamp};

        fn buffered_record(observations: Observations<'_>) -> DenyRecord {
            let rules = Arc::new(callstack_rule());
            let handle = FilterHandle::for_test(
                FilterConfig { enabled: true, ..FilterConfig::default() },
                (*rules).clone(),
                Arc::new(TestClock::new(1)),
            );
            let input = ScreenInput {
                tx_hash: B256::repeat_byte(0x11),
                origin: Address::repeat_byte(0x22),
                tx_to: None,
                nonce: 3,
                value: U256::ZERO,
                block_height: 9,
                logs: &[],
                observations,
            };
            let Screen::DenyWithContext(context) = handle.screen_tx_with_snapshot(&input, &rules)
            else {
                panic!("match error must fail closed with context")
            };
            handle.record_deny(
                DenyTransaction {
                    chain_id: 196,
                    block_height: input.block_height,
                    tx_hash: input.tx_hash,
                    from: input.origin,
                    to: input.tx_to,
                    nonce: input.nonce,
                    value: input.value,
                },
                context,
                &[],
            );
            handle.shared.deny_buffer.lock().unwrap().next_batch(1, usize::MAX).unwrap().remove(0)
        }

        let unavailable = buffered_record(Observations::Unavailable {
            reason: ObservationUnavailable::NotCaptured,
        });
        assert_eq!(unavailable.deny_type.as_deref(), Some("other"));
        assert_eq!(unavailable.matched_rule_ids.as_deref(), Some(&["callstack-rule".into()][..]));
        assert_eq!(unavailable.reason_code.as_deref(), Some("observations_unavailable"));

        let items = [];
        let mismatch = buffered_record(Observations::available(
            SnapshotStamp { protocol_version: 0, content_version: 0, selector_digest: B256::ZERO },
            &items,
        ));
        assert_eq!(mismatch.deny_type.as_deref(), Some("other"));
        assert_eq!(mismatch.matched_rule_ids.as_deref(), Some(&["callstack-rule".into()][..]));
        assert_eq!(mismatch.reason_code.as_deref(), Some("observation_snapshot_mismatch"));
    }

    #[test]
    fn deny_record_raw_tx_is_hex_up_to_cap_and_omitted_above_it() {
        let cap = 4;
        // (raw bytes, expected raw_tx): at the cap the bytes are kept as 0x-hex; above it the
        // content is omitted while `raw_tx_size` still reports the real length.
        let cases: [(&[u8], Option<&str>); 3] = [
            (&[0x02, 0xab], Some("0x02ab")),
            (&[0x02, 0xab, 0xcd, 0xef], Some("0x02abcdef")),
            (&[0x02, 0xab, 0xcd, 0xef, 0x01], None),
        ];
        for (raw, expected) in cases {
            let handle = FilterHandle::for_test(
                FilterConfig {
                    enabled: true,
                    deny_record_max_raw_tx_bytes: cap,
                    ..FilterConfig::default()
                },
                RuleSet::default(),
                Arc::new(TestClock::new(1)),
            );
            handle.record_deny(
                DenyTransaction {
                    chain_id: 196,
                    block_height: 9,
                    tx_hash: B256::repeat_byte(0xab),
                    from: Address::repeat_byte(0x22),
                    to: Some(Address::repeat_byte(0x33)),
                    nonce: 3,
                    value: U256::from(7),
                },
                DenyContext {
                    tx_type: "normal".into(),
                    deny_type: "deny_by_rule".into(),
                    matched_rule_ids: vec!["rule-a".into()],
                    rules_content_version: 5,
                    reason_code: "filter_rule_matched".into(),
                    reason: "matched rule rule-a".into(),
                },
                raw,
            );
            let records = handle.deny_report_buffered_records();
            assert_eq!(records.len(), 1, "{} raw bytes", raw.len());
            assert_eq!(records[0].raw_tx.as_deref(), expected, "{} raw bytes", raw.len());
            assert_eq!(records[0].raw_tx_size, Some(raw.len()));
        }
    }

    #[test]
    fn screen_tx_uses_configured_event_binding_limit() {
        let logs: Vec<Log> = (0..3)
            .map(|_| Log {
                address: golden::token_x(),
                data: LogData::new_unchecked(vec![], Bytes::new()),
            })
            .collect();
        let input = ScreenInput {
            tx_hash: B256::repeat_byte(0x11),
            origin: Address::repeat_byte(0x22),
            tx_to: None,
            nonce: 0,
            value: U256::ZERO,
            block_height: 0,
            logs: &logs,
            observations: Observations::NOT_CAPTURED,
        };
        // Tight budget of 2: 3 × 3 = 9 bindings > 2 → fail-closed Deny (proves screen_tx reads
        // the configured limit, not a fixed constant).
        let tight = FilterHandle::for_test(
            FilterConfig { max_event_bindings_per_tx: 2, ..FilterConfig::default() },
            two_event_rules(),
            Arc::new(TestClock::new(1)),
        );
        assert_eq!(tight.screen_tx(&input), Screen::Deny);
        // Default budget (10,000): the same rule set does not overflow (condition false → Allow).
        let generous = FilterHandle::for_test(
            FilterConfig::default(),
            two_event_rules(),
            Arc::new(TestClock::new(1)),
        );
        assert_eq!(generous.screen_tx(&input), Screen::Allow);
    }

    /// Minimal in-memory writer so tests can inspect the emitted diagnostics.
    #[derive(Clone)]
    struct BufWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for BufWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl tracing_subscriber::fmt::MakeWriter<'_> for BufWriter {
        type Writer = BufWriter;
        fn make_writer(&self) -> BufWriter {
            self.clone()
        }
    }

    /// Runs `f` with a thread-local subscriber and returns its result plus the captured log text.
    fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
        let buf = BufWriter(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_target(true)
            .with_writer(buf.clone())
            .finish();
        let result = tracing::subscriber::with_default(subscriber, f);
        let out = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (result, out)
    }

    #[test]
    fn first_screen_matcher_overflow_emits_error_bounded_fields() {
        // 3 zero-topic logs × two anonymous events = 9 complete bindings, over the tight budget of 2.
        let logs: Vec<Log> = (0..3)
            .map(|_| Log {
                address: golden::token_x(),
                data: LogData::new_unchecked(vec![], Bytes::new()),
            })
            .collect();
        let input = ScreenInput {
            tx_hash: B256::repeat_byte(0xAB),
            origin: Address::repeat_byte(0x22),
            tx_to: None,
            nonce: 0,
            value: U256::ZERO,
            block_height: 0,
            logs: &logs,
            observations: Observations::NOT_CAPTURED,
        };
        let handle = FilterHandle::for_test(
            FilterConfig { max_event_bindings_per_tx: 2, ..FilterConfig::default() },
            two_event_rules(),
            Arc::new(TestClock::new(1)),
        );

        let (decision, out) = capture_logs(|| handle.screen_tx(&input));
        let Screen::DenyWithContext(context) = decision else { panic!("expected contextual deny") };
        assert_eq!(context.deny_type, "other");
        assert_eq!(context.reason_code, "matching_budget_exceeded");
        assert_eq!(context.rules_content_version, 1);
        assert_eq!(context.matched_rule_ids, vec!["binding-budget"]);

        assert!(out.contains("ERROR"), "expected error-level diagnostic, got: {out}");
        assert!(out.contains("rcs_filter"), "expected target, got: {out}");
        assert!(out.contains("observed_count"), "expected observed_count field, got: {out}");
        assert!(out.contains("limit"), "expected limit field, got: {out}");
    }

    #[test]
    fn max_native_transfers_accessor_returns_config_value() {
        let handle = FilterHandle::for_test(
            FilterConfig { max_native_transfers_per_tx: 7, ..FilterConfig::default() },
            RuleSet::default(),
            Arc::new(TestClock::new(1)),
        );
        assert_eq!(handle.max_native_transfers_per_tx(), 7);
    }

    #[test]
    fn record_local_deny_creates_no_buffer_entry() {
        let handle = FilterHandle::for_test(
            FilterConfig::default(),
            RuleSet::default(),
            Arc::new(TestClock::new(1)),
        );
        handle.record_local_deny(LocalDenyReason::NativeTransferLimit);
        handle.record_local_deny(LocalDenyReason::ObservationInvariant);
        // A local deny records metrics only; it must never enter the pending buffer.
        assert_eq!(handle.buffered_len(), 0);
    }

    #[test]
    fn deny_tx_returns_deny_without_buffering() {
        let rules = load_rules(1, 1, vec![serde_json::from_str(golden::RULE_SCENARIO_B).unwrap()]);
        let h = FilterHandle::for_test(FilterConfig::default(), rules, Arc::new(TestClock::new(1)));
        let logs = vec![log_builder::erc20_transfer(
            golden::token_x(),
            golden::blacklisted_from(),
            golden::recipient(),
            golden::one_token(),
        )];
        let input = ScreenInput {
            tx_hash: golden::tx_b(),
            origin: golden::origin_b(),
            tx_to: Some(golden::claim_contract()),
            nonce: 0,
            value: U256::ZERO,
            block_height: 1_000_000,
            logs: &logs,
            observations: Observations::NOT_CAPTURED,
        };
        let Screen::DenyWithContext(context) = h.screen_tx(&input) else {
            panic!("expected contextual deny")
        };
        assert_eq!(context.deny_type, "deny_by_rule");
        assert_eq!(context.matched_rule_ids, vec!["blk-compromised-contract"]);
        assert_eq!(context.rules_content_version, 1);
        assert_eq!(context.reason_code, "filter_rule_matched");
        assert!(h.buffer_status(&golden::tx_b()).is_none());
    }

    #[test]
    fn audit_denied_context_is_created_once_with_saved_rule_evidence() {
        let handle = handle_with_scenario_a();
        let logs = vec![log_builder::erc20_transfer(
            golden::token_x(),
            golden::bridge_erc20(),
            golden::recipient(),
            golden::one_token(),
        )];
        let input = scenario_a_input(&logs);
        assert_eq!(handle.screen_tx(&input), Screen::AuditPending);
        let generation = handle.with_pool(|pool| pool.get(&input.tx_hash).unwrap().generation);
        handle.with_pool(|pool| {
            assert_eq!(
                pool.apply_query_status_with_reason(
                    &input.tx_hash,
                    generation,
                    "denied",
                    Some("audit policy rejected"),
                    &FilterConfig::default(),
                    10,
                ),
                Some(crate::pool::QueryResolution::Denied)
            );
            assert_eq!(
                pool.apply_query_status_with_reason(
                    &input.tx_hash,
                    generation,
                    "denied",
                    Some("duplicate"),
                    &FilterConfig::default(),
                    11,
                ),
                None
            );
        });
        let PreScreen::DropWithContext(Some(context)) = handle.pre_screen(&input.tx_hash) else {
            panic!("expected audit denial context")
        };
        assert_eq!(context.deny_type, "deny_by_audit");
        assert_eq!(context.matched_rule_ids, vec!["risk-check-erc20-tokenx-bridge"]);
        assert_eq!(context.rules_content_version, 1);
        assert_eq!(context.reason, "audit policy rejected");
    }

    #[test]
    fn excessive_complete_bindings_deny_without_buffering() {
        let raw: RawRule = serde_json::from_str(
            r#"{"id":"excessive","event_abis":{"a":{"type":"event","name":"A","inputs":[],"anonymous":true},"b":{"type":"event","name":"B","inputs":[],"anonymous":true}},"audit_types":["custom"],"condition":true,"action":"audit"}"#,
        )
        .unwrap();
        let rules = load_rules(1, 1, vec![raw]);
        // Pin the binding budget to 4,096 so the 65 × 65 = 4,225 bindings below overflow it
        // (the scenario predates the configurable budget, whose default is now 10,000).
        let h = FilterHandle::for_test(
            FilterConfig { max_event_bindings_per_tx: 4_096, ..FilterConfig::default() },
            rules,
            Arc::new(TestClock::new(1)),
        );
        let logs = (0..65)
            .map(|_| Log {
                address: golden::token_x(),
                data: LogData::new_unchecked(vec![], Bytes::new()),
            })
            .collect::<Vec<_>>();
        let input = scenario_a_input(&logs);

        assert_eq!(h.screen_tx(&input), Screen::Deny);
        assert!(h.buffer_status(&input.tx_hash).is_none());
    }

    #[test]
    fn unmatched_tx_is_allowed() {
        let h = handle_with_scenario_a();
        assert_eq!(h.screen_tx(&scenario_a_input(&[])), Screen::Allow);
    }

    // ---- Builder-visible terminal tombstone semantics ------------------------------------

    fn handle_and_clock(start: u64) -> (FilterHandle, std::sync::Arc<TestClock>) {
        let rules = load_rules(1, 1, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        let clock = std::sync::Arc::new(TestClock::new(start));
        (FilterHandle::for_test(FilterConfig::default(), rules, clock.clone()), clock)
    }

    fn audit_input<'a>(
        tx_hash: B256,
        nonce: u64,
        block_height: u64,
        logs: &'a [Log],
    ) -> ScreenInput<'a> {
        ScreenInput {
            tx_hash,
            origin: golden::origin(),
            tx_to: Some(golden::claim_contract()),
            nonce,
            value: U256::ZERO,
            block_height,
            logs,
            observations: Observations::NOT_CAPTURED,
        }
    }

    fn transfer_log(amount: &str) -> Log {
        log_builder::erc20_transfer(
            golden::token_x(),
            golden::bridge_erc20(),
            golden::recipient(),
            U256::from_str(amount).unwrap(),
        )
    }

    /// A denied decision tombstones the tx as `Dropped`; it is never
    /// packaged or re-submitted, and re-screening requests tx-pool eviction.
    #[test]
    fn scenario_c_denied_drops_and_never_resubmits() {
        let (h, _clock) = handle_and_clock(1_751_000_000);
        let logs = vec![transfer_log(golden::THREE_TOKENS)];
        let input = audit_input(golden::tx_c(), 2, 1_000_010, &logs);

        assert_eq!(h.screen_tx(&input), Screen::AuditPending);
        assert_eq!(h.buffer_status(&golden::tx_c()), Some(BufferStatus::NotSubmitted));

        let now = 1_751_000_000;
        h.with_pool(|p| {
            p.apply_submit_response_current(&[format!("{:#x}", golden::tx_c())], now);
            p.apply_query_status_current(&golden::tx_c(), "denied", now);
        });
        assert_eq!(h.buffer_status(&golden::tx_c()), Some(BufferStatus::Dropped));

        // Re-screen: still dropped; not re-admitted, not re-submitted, not re-queried.
        assert_eq!(h.screen_tx(&input), Screen::Drop);
        h.with_pool(|p| {
            assert!(p.not_submitted().is_empty());
            assert!(p.in_flight_hashes().is_empty());
        });
    }

    /// For a pending → approved → outdated flow, the first `outdated`
    /// observation drops the tx; re-screening never returns `AuditApproved` and the
    /// consistency check is never triggered (it went straight to `Dropped`).
    #[test]
    fn scenario_d_outdated_drops_without_consistency_check() {
        let (h, _clock) = handle_and_clock(1_751_000_000);
        let logs = vec![transfer_log(golden::TWO_TOKENS)];
        let input = audit_input(golden::tx_d(), 3, 1_000_020, &logs);

        assert_eq!(h.screen_tx(&input), Screen::AuditPending);

        let now = 1_751_000_000;
        h.with_pool(|p| {
            p.apply_submit_response_current(&[format!("{:#x}", golden::tx_d())], now);
            p.apply_query_status_current(&golden::tx_d(), "pending", now);
            p.apply_query_status_current(&golden::tx_d(), "approved", now);
            p.apply_query_status_current(&golden::tx_d(), "outdated", now);
        });
        assert_eq!(h.buffer_status(&golden::tx_d()), Some(BufferStatus::Dropped));
        assert_eq!(h.screen_tx(&input), Screen::Drop);
    }

    /// Fail-open behavior: an audit tx whose `audit_timeout_action=allow` exceeds the 90s
    /// outer timeout is released into the block via `TimedOutAllow → AuditApproved`,
    /// deterministically on every subsequent round (no clock reset, no re-buffer).
    #[test]
    fn timed_out_allow_is_terminal_allow() {
        let (h, clock) = handle_and_clock(1_751_000_000);
        let logs = vec![transfer_log(golden::ONE_TOKEN)];
        let input = audit_input(golden::tx_a(), 1, 1_000_000, &logs);

        assert_eq!(h.screen_tx(&input), Screen::AuditPending);

        clock.advance(91);
        let now = clock.now_unix();
        h.with_pool(|p| {
            let resolved = p.check_timeouts(&FilterConfig::default(), now);
            assert_eq!(resolved.len(), 1);
        });
        assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));
        assert_eq!(h.screen_tx(&input), Screen::AuditApproved);
        // Deterministic on re-entry.
        assert_eq!(h.screen_tx(&input), Screen::AuditApproved);
    }

    #[test]
    fn cancelled_attempt_rechecks_changed_actions() {
        let (h, _clock) = handle_and_clock(1_751_000_000);
        let original_logs = vec![transfer_log(golden::ONE_TOKEN)];
        let original = audit_input(golden::tx_a(), 1, 1_000_000, &original_logs);
        assert_eq!(h.screen_tx(&original), Screen::AuditPending);
        h.with_pool(|p| {
            p.apply_submit_response_current(&[format!("{:#x}", golden::tx_a())], 1_751_000_000);
            p.apply_query_status_current(&golden::tx_a(), "approved", 1_751_000_000);
        });
        assert_eq!(h.screen_tx(&original), Screen::AuditApproved);
        assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::Approved));

        let changed_logs = vec![transfer_log(golden::TWO_TOKENS)];
        let changed = audit_input(golden::tx_a(), 1, 1_000_000, &changed_logs);
        assert_eq!(h.screen_tx(&changed), Screen::Drop);
    }

    #[test]
    fn pre_screen_defers_all_inflight_states() {
        for target in ["not_submitted", "submitted", "pending"] {
            let (h, _) = handle_and_clock(1_751_000_000);
            let logs = vec![transfer_log(golden::ONE_TOKEN)];
            let input = audit_input(golden::tx_a(), 1, 1_000_000, &logs);
            assert_eq!(h.screen_tx(&input), Screen::AuditPending);
            h.with_pool(|pool| {
                if target != "not_submitted" {
                    pool.apply_submit_response_current(
                        &[format!("{:#x}", golden::tx_a())],
                        1_751_000_000,
                    );
                }
                if target == "pending" {
                    pool.apply_query_status_current(&golden::tx_a(), "pending", 1_751_000_000);
                }
            });
            assert_eq!(h.pre_screen(&golden::tx_a()), PreScreen::Defer);
        }
    }

    #[test]
    fn pre_screen_executes_approved_and_timeout_allow() {
        for target in ["approved", "timed_out_allow"] {
            let (h, _) = handle_and_clock(1_751_000_000);
            let logs = vec![transfer_log(golden::ONE_TOKEN)];
            let input = audit_input(golden::tx_a(), 1, 1_000_000, &logs);
            assert_eq!(h.screen_tx(&input), Screen::AuditPending);
            h.with_pool(|pool| {
                if target == "approved" {
                    pool.apply_submit_response_current(
                        &[format!("{:#x}", golden::tx_a())],
                        1_751_000_000,
                    );
                    pool.apply_query_status_current(&golden::tx_a(), "approved", 1_751_000_000);
                } else {
                    pool.check_timeouts(&FilterConfig::default(), 1_751_000_091);
                }
            });
            assert_eq!(h.pre_screen(&golden::tx_a()), PreScreen::Execute);
        }
    }

    #[test]
    fn approved_can_become_outdated_before_canonical_cleanup() {
        let (h, _) = handle_and_clock(1_751_000_000);
        let logs = vec![transfer_log(golden::ONE_TOKEN)];
        let input = audit_input(golden::tx_a(), 1, 1_000_000, &logs);
        assert_eq!(h.screen_tx(&input), Screen::AuditPending);
        h.with_pool(|pool| {
            pool.apply_submit_response_current(&[format!("{:#x}", golden::tx_a())], 1_751_000_000);
            pool.apply_query_status_current(&golden::tx_a(), "approved", 1_751_000_000);
        });
        assert_eq!(h.screen_tx(&input), Screen::AuditApproved);
        h.with_pool(|pool| {
            pool.apply_query_status_current(&golden::tx_a(), "outdated", 1_751_000_001);
        });
        assert_eq!(h.pre_screen(&golden::tx_a()), PreScreen::Drop);
    }

    /// Consistency mismatch: approved but the pre-package re-simulation yields
    /// a different quota → hard drop, no RCS cancel, never re-admitted.
    #[test]
    fn approved_consistency_mismatch_hard_drops() {
        let (h, _clock) = handle_and_clock(1_751_000_000);
        let submit_logs = vec![transfer_log(golden::ONE_TOKEN)];
        let input_submit = audit_input(golden::tx_a(), 1, 1_000_000, &submit_logs);

        assert_eq!(h.screen_tx(&input_submit), Screen::AuditPending);
        let now = 1_751_000_000;
        h.with_pool(|p| {
            p.apply_submit_response_current(&[format!("{:#x}", golden::tx_a())], now);
            p.apply_query_status_current(&golden::tx_a(), "approved", now);
        });

        // Re-simulate with a different amount → quota hash mismatch → drop.
        let repackage_logs = vec![transfer_log(golden::TWO_TOKENS)];
        let input_repackage = audit_input(golden::tx_a(), 1, 1_000_000, &repackage_logs);
        assert_eq!(h.screen_tx(&input_repackage), Screen::Drop);
        assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
        // Never re-admitted / never released.
        assert_eq!(h.screen_tx(&input_repackage), Screen::Drop);
    }

    #[test]
    fn approved_mismatch_after_total_timeout_still_drops() {
        let (h, clock) = handle_and_clock(1_751_000_000);
        let original_logs = vec![transfer_log(golden::ONE_TOKEN)];
        let original = audit_input(golden::tx_a(), 1, 1_000_000, &original_logs);
        assert_eq!(h.screen_tx(&original), Screen::AuditPending);
        h.with_pool(|pool| {
            pool.apply_submit_response_current(&[format!("{:#x}", golden::tx_a())], 1_751_000_000);
            pool.apply_query_status_current(&golden::tx_a(), "approved", 1_751_000_001);
        });

        clock.set(1_751_000_200);
        let changed_logs = vec![transfer_log(golden::TWO_TOKENS)];
        let changed = audit_input(golden::tx_a(), 1, 1_000_000, &changed_logs);
        assert_eq!(h.screen_tx(&changed), Screen::Drop);
        assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
    }

    /// A clock that runs a one-shot hook on its next read. The screening paths read the clock
    /// right before committing a terminal check, so the hook deterministically models a
    /// concurrent worker transition landing between the evaluation and the commit.
    #[derive(Default)]
    struct HookClock {
        now: std::sync::atomic::AtomicU64,
        hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl std::fmt::Debug for HookClock {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("HookClock").finish_non_exhaustive()
        }
    }
    impl Clock for HookClock {
        fn now_unix(&self) -> u64 {
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            self.now.load(Ordering::SeqCst)
        }
    }

    fn enabled_reporting_config() -> FilterConfig {
        FilterConfig { enabled: true, rcs_base_url: "http://rcs".into(), ..FilterConfig::default() }
    }

    /// An enabled handle (reporting on) whose scenario-a transaction reached `Approved`.
    fn approved_handle(clock: Arc<HookClock>) -> FilterHandle {
        clock.now.store(1_751_000_000, Ordering::SeqCst);
        let rules = load_rules(1, 4, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        let h = FilterHandle::for_test(enabled_reporting_config(), rules, clock);
        let logs = vec![transfer_log(golden::ONE_TOKEN)];
        assert_eq!(
            h.screen_tx(&audit_input(golden::tx_a(), 1, 1_000_000, &logs)),
            Screen::AuditPending
        );
        h.with_pool(|p| {
            p.apply_submit_response_current(&[format!("{:#x}", golden::tx_a())], 1_751_000_000);
            p.apply_query_status_current(&golden::tx_a(), "approved", 1_751_000_000);
        });
        h
    }

    /// §4.5: a quota consistency mismatch is an internal fail-close. It is alerted with bounded
    /// fields and excluded from the block, but never becomes a filter_deny record.
    #[test]
    fn approved_quota_mismatch_only_alerts_and_creates_no_deny_record() {
        let clock = Arc::new(HookClock::default());
        let h = approved_handle(clock);
        let changed_logs = vec![transfer_log(golden::TWO_TOKENS)];
        let changed = ScreenInput {
            value: U256::from(77),
            ..audit_input(golden::tx_a(), 1, 1_000_000, &changed_logs)
        };

        let (decision, out) = capture_logs(|| h.screen_tx(&changed));

        assert!(matches!(decision, Screen::DropWithContext(None)), "{decision:?}");
        assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
        assert!(matches!(h.pre_screen(&golden::tx_a()), PreScreen::DropWithContext(None)));
        assert_eq!(h.deny_report_buffered_len(), 0, "no DenyBuffer record for a quota mismatch");
        for field in [
            "XL_RCS_ALERT",
            "stage=\"consistency_check\"",
            "reason=\"quota_consistency_mismatch\"",
            "outcome=\"excluded_from_block\"",
            "recompute=\"quota_hash_changed\"",
            &format!("tx_hash={}", golden::tx_a()),
            &format!("origin={}", golden::origin()),
            "nonce=1",
            "value=77",
            "block_height=1000000",
            "rules_content_version=4",
        ] {
            assert!(out.contains(field), "missing `{field}` in: {out}");
        }
        assert!(!out.contains("raw_tx") && !out.contains("event_abis"), "no raw tx/rule content");
        assert_eq!(out.matches("quota_consistency_mismatch").count(), 1, "logged exactly once");
    }

    /// §4.5: when a concurrent query already dropped the lifecycle, the stale consistency result
    /// is not reported as a quota mismatch.
    #[test]
    fn concurrent_query_drop_is_not_reported_as_quota_mismatch() {
        let clock = Arc::new(HookClock::default());
        let h = approved_handle(clock.clone());
        let pool = Arc::clone(&h.shared.pool);
        *clock.hook.lock().unwrap() = Some(Box::new(move || {
            let mut pool = pool.lock().unwrap();
            pool.apply_query_status_current(&golden::tx_a(), "outdated", 1_751_000_001);
        }));
        let changed_logs = vec![transfer_log(golden::TWO_TOKENS)];

        let (decision, out) =
            capture_logs(|| h.screen_tx(&audit_input(golden::tx_a(), 1, 1_000_000, &changed_logs)));

        assert_eq!(decision, Screen::Drop);
        assert!(clock.hook.lock().unwrap().is_none(), "the concurrent transition was injected");
        assert!(!out.contains("quota_consistency_mismatch"), "not a mismatch: {out}");
        assert_eq!(h.deny_report_buffered_len(), 0);
    }

    /// Audit rule (scenario a) plus a deny rule for transfers to `0x0909..`, at `version`.
    fn audit_and_deny_to_rules(version: u64) -> RuleSet {
        let deny: RawRule = serde_json::from_value(serde_json::json!({
            "id": "deny-transfer-to-0909",
            "event_abis": { "transfer": {
                "type": "event", "name": "Transfer", "anonymous": false,
                "inputs": [
                    { "name": "from", "type": "address", "indexed": true },
                    { "name": "to", "type": "address", "indexed": true },
                    { "name": "value", "type": "uint256", "indexed": false }
                ]
            } },
            "condition": { "==": [{ "var": "transfer.to" }, format!("{:#x}", Address::repeat_byte(9))] },
            "action": "deny"
        }))
        .unwrap();
        let rules = load_rules(
            1,
            version,
            vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap(), deny],
        );
        assert!(rules.rejected.is_empty(), "{:?}", rules.rejected);
        rules
    }

    /// §4.4: only the call that tombstones a timed-out-allow lifecycle reports its local deny; a
    /// concurrent re-check that dropped it first leaves this call with no context.
    #[test]
    fn timed_out_allow_deny_context_is_emitted_only_by_the_transitioning_call() {
        for concurrent in [false, true] {
            let clock = Arc::new(HookClock::default());
            clock.now.store(1_751_000_000, Ordering::SeqCst);
            let h = FilterHandle::for_test(
                enabled_reporting_config(),
                audit_and_deny_to_rules(6),
                clock.clone(),
            );
            let logs = vec![transfer_log(golden::ONE_TOKEN)];
            assert_eq!(
                h.screen_tx(&audit_input(golden::tx_a(), 1, 1_000_000, &logs)),
                Screen::AuditPending
            );
            h.with_pool(|p| {
                assert_eq!(p.check_timeouts(&FilterConfig::default(), 1_751_000_091).len(), 1)
            });
            assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));
            if concurrent {
                let pool = Arc::clone(&h.shared.pool);
                *clock.hook.lock().unwrap() = Some(Box::new(move || {
                    let mut pool = pool.lock().unwrap();
                    let generation = pool.get(&golden::tx_a()).unwrap().generation;
                    pool.finish_timed_out_allow_recheck(&golden::tx_a(), generation, false, 1);
                }));
            }
            let denied = vec![log_builder::erc20_transfer(
                golden::token_x(),
                golden::bridge_erc20(),
                Address::repeat_byte(9),
                golden::one_token(),
            )];

            let decision = h.screen_tx(&audit_input(golden::tx_a(), 1, 1_000_000, &denied));

            assert_eq!(h.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
            match (concurrent, decision) {
                (false, Screen::DropWithContext(Some(context))) => {
                    assert_eq!(context.matched_rule_ids, vec!["deny-transfer-to-0909"]);
                    assert_eq!(context.rules_content_version, 6);
                    assert_eq!(context.deny_type, "deny_by_rule");
                }
                (true, Screen::DropWithContext(None)) => {}
                (concurrent, other) => panic!("concurrent={concurrent}: unexpected {other:?}"),
            }
        }
    }

    /// §4.6: with the independent switch off, recording is a no-op (no queue writes) and the
    /// local screening decision is unchanged.
    #[test]
    fn deny_report_switch_off_disables_recording_but_not_screening() {
        let rules = load_rules(1, 2, vec![serde_json::from_str(golden::RULE_SCENARIO_B).unwrap()]);
        let off = FilterConfig { deny_report_enabled: false, ..enabled_reporting_config() };
        let h = FilterHandle::for_test(off, rules, Arc::new(TestClock::new(1)));
        assert!(!h.deny_reporting_active());
        let logs = vec![log_builder::erc20_transfer(
            golden::token_x(),
            golden::blacklisted_from(),
            golden::recipient(),
            golden::one_token(),
        )];
        let input = ScreenInput {
            tx_hash: golden::tx_b(),
            origin: golden::origin_b(),
            tx_to: None,
            nonce: 0,
            value: U256::ZERO,
            block_height: 1,
            logs: &logs,
            observations: Observations::NOT_CAPTURED,
        };
        let Screen::DenyWithContext(context) = h.screen_tx(&input) else {
            panic!("the local deny decision must not depend on the report switch")
        };
        h.record_deny(
            DenyTransaction {
                chain_id: 196,
                block_height: 1,
                tx_hash: input.tx_hash,
                from: input.origin,
                to: None,
                nonce: 0,
                value: U256::ZERO,
            },
            context,
            &[1, 2],
        );
        h.record_force_tx_interception(196, 1, B256::ZERO, B256::ZERO, B256::with_last_byte(1));
        assert_eq!(h.deny_report_buffered_len(), 0, "switch=false must not write the queue");
    }

    #[test]
    fn rules_state_updates_on_install_and_reload() {
        let (h, _) = handle_and_clock(1_751_000_000);
        assert!(h.is_ready());
        assert_eq!(h.shared.current_rules().content_version, 1);

        let replacement =
            load_rules(1, 2, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        h.install_rules(replacement);
        assert!(h.is_ready());
        assert_eq!(h.shared.current_rules().content_version, 2);
    }

    #[test]
    fn capture_failure_decision_records_one_local_deny_reason_per_outcome() {
        use crate::callstack::SnapshotStamp;
        use crate::capture::ObservationBudget;
        use crate::capture::{CaptureInvariantError, CaptureOutcome, CapturedObservations};
        use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let mut handle = FilterHandle::for_test(
            FilterConfig::default(),
            RuleSet::default(),
            Arc::new(TestClock::new(1_751_000_000)),
        );
        // Unique test-only call sites keep this recorder deterministic when other tests have
        // already initialized the production handles.
        handle.shared.metrics.deny_total = metrics::counter!("rcs_filter_test.capture_deny_total");
        handle.shared.metrics.local_deny_native_transfer_limit_total =
            metrics::counter!("rcs_filter_test.capture_native_limit_total");
        handle.shared.metrics.local_deny_callstack_observation_limit_total =
            metrics::counter!("rcs_filter_test.capture_callstack_limit_total");
        handle.shared.metrics.local_deny_observation_invariant_total =
            metrics::counter!("rcs_filter_test.capture_invariant_total");

        const DENY_TOTAL: &str = "rcs_filter_test.capture_deny_total";
        const NATIVE_LIMIT: &str = "rcs_filter_test.capture_native_limit_total";
        const CALLSTACK_LIMIT: &str = "rcs_filter_test.capture_callstack_limit_total";
        const OBSERVATION_INVARIANT: &str = "rcs_filter_test.capture_invariant_total";

        let counter = |values: &[(String, u64)], name: &str| -> u64 {
            values.iter().find(|(key, _)| key == name).map_or(0, |(_, value)| *value)
        };

        // A snapshot drains the recorder, so each reading below is exactly the delta recorded for
        // the case that preceded it. Taking one snapshot per case — instead of one running total at
        // the end — keeps a missed or double-counted increment from cancelling out.
        //
        // Columns: deny_total, native-transfer limit, callstack limit, observation invariant.
        let read_counters = |snapshotter: &Snapshotter| -> [u64; 4] {
            let values: Vec<(String, u64)> = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter_map(|(key, _, _, value)| match value {
                    DebugValue::Counter(count) => Some((key.key().name().to_string(), count)),
                    _ => None,
                })
                .collect();
            [
                counter(&values, DENY_TOTAL),
                counter(&values, NATIVE_LIMIT),
                counter(&values, CALLSTACK_LIMIT),
                counter(&values, OBSERVATION_INVARIANT),
            ]
        };

        // A complete capture is not a failure and records nothing.
        let complete = CaptureOutcome::Complete {
            logs: vec![],
            observations: CapturedObservations::new(
                SnapshotStamp {
                    protocol_version: 1,
                    content_version: 0,
                    selector_digest: B256::ZERO,
                },
                vec![],
            ),
        };
        assert_eq!(handle.capture_failure_decision(B256::ZERO, &complete), None);
        assert_eq!(
            read_counters(&snapshotter),
            [0, 0, 0, 0],
            "a complete capture records no local deny"
        );

        // Every failure variant records exactly one total deny and exactly one matching reason,
        // leaving the other two reason counters untouched. The three invariant failures that are
        // not a frame-stack imbalance carry production-shaped fields (a depth past the frame bound,
        // a real-log count divergence, and the detected CREATE index).
        let outcomes = [
            (
                "native-transfer budget",
                CaptureOutcome::LimitExceeded {
                    attempted: 2,
                    limit: 1,
                    budget: ObservationBudget::NativeTransfer,
                },
                [1, 1, 0, 0],
            ),
            (
                "callstack budget",
                CaptureOutcome::LimitExceeded {
                    attempted: 2,
                    limit: 1,
                    budget: ObservationBudget::Callstack,
                },
                [1, 0, 1, 0],
            ),
            (
                "frame-stack overflow",
                CaptureOutcome::InvariantViolation {
                    reason: CaptureInvariantError::FrameStackOverflow { depth: 1_025 },
                },
                [1, 0, 0, 1],
            ),
            (
                "frame-stack unbalanced",
                CaptureOutcome::InvariantViolation {
                    reason: CaptureInvariantError::FrameStackUnbalanced { remaining: 1 },
                },
                [1, 0, 0, 1],
            ),
            (
                "real-log mismatch",
                CaptureOutcome::InvariantViolation {
                    reason: CaptureInvariantError::RealLogMismatch {
                        first_bad_index: 0,
                        observed: 1,
                        expected: 2,
                    },
                },
                [1, 0, 0, 1],
            ),
            (
                "create address mismatch",
                CaptureOutcome::InvariantViolation {
                    reason: CaptureInvariantError::CreateAddressMismatch { create_index: 0 },
                },
                [1, 0, 0, 1],
            ),
            ("passthrough", CaptureOutcome::Passthrough, [1, 0, 0, 1]),
        ];
        for (index, (case, outcome, expected)) in outcomes.iter().enumerate() {
            assert_eq!(
                handle.capture_failure_decision(
                    B256::repeat_byte(0x10 + u8::try_from(index).unwrap()),
                    outcome
                ),
                Some(Screen::Deny),
                "{case}: every failure outcome fails closed"
            );
            // The snapshot drains the recorder, so this is this case's own delta.
            assert_eq!(
                read_counters(&snapshotter),
                *expected,
                "{case}: exactly one total deny, exactly one matching reason, no other reason moves"
            );
        }
    }
}
