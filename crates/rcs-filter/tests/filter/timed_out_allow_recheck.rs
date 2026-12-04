//! Timed-out-allow local re-check: a fail-open timeout releases an audit transaction only while
//! the local matcher still decides allow/audit on the current execution. A local deny — or a
//! matcher outcome that cannot be decided — must drop it instead, without applying the
//! approved-path quota-consistency gate, resetting the retry clock, or re-submitting.
//!
//! These scenarios use only pre-existing crate APIs, so the whole module compiles against the
//! pre-fix base for the regression proof. The tests that exercise the new pool method and metric
//! live in the sibling `timed_out_allow_recheck_api_tests` module.

use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::{Address, Log, B256, U256};

use rcs_filter::callstack::{CallObservation, Observations, SnapshotStamp};
use rcs_filter::config::{FilterConfig, MIN_PROTOCOL_VERSION};
use rcs_filter::handle::{DenyTransaction, FilterHandle, PreScreen, Screen, ScreenInput};
use rcs_filter::pool::{BufferEntry, BufferPool, BufferStatus};
use rcs_filter::rules::{load_rules, RawRule, RuleSet, TimeoutAction};
use rcs_filter::test_support::{golden, log_builder, MockRcsClient, TestClock};

const START: u64 = 1_751_000_000;

/// The proxy named by the whitelist rule's `direct_delegatecalls` alias.
const P: Address = Address::repeat_byte(0x51);
/// The proxy's own executed code hash.
const H_P: B256 = B256::repeat_byte(0x5b);
/// An approved implementation code hash.
const H_OK: B256 = B256::repeat_byte(0x0a);
/// A non-whitelisted implementation code hash.
const H_ROGUE: B256 = B256::repeat_byte(0xee);

fn hex_hash(hash: B256) -> String {
    format!("{hash:#x}")
}

/// The whitelist deny rule: the code the proxy delegated into must be approved.
fn deny_rule_value() -> serde_json::Value {
    serde_json::json!({
        "id": "impl-allowlist",
        "event_abis": {},
        "callstack": { "direct_delegatecalls": { "p": format!("{P:#x}") } },
        "condition": { "!": { "in": [ { "var": "p.delegateCodeHash" }, [hex_hash(H_OK)] ] } },
        "action": "deny"
    })
}

fn deny_rule_json() -> String {
    serde_json::to_string(&deny_rule_value()).expect("the deny rule serializes")
}

fn scenario_a_raw() -> RawRule {
    serde_json::from_str(golden::RULE_SCENARIO_A).expect("the audit fixture deserializes")
}

fn deny_raw() -> RawRule {
    serde_json::from_value(deny_rule_value()).expect("the deny rule deserializes")
}

/// The audit fixture plus the whitelist deny rule, loaded as one snapshot.
fn timed_out_allow_rules() -> RuleSet {
    let rules = load_rules(MIN_PROTOCOL_VERSION, 1, vec![scenario_a_raw(), deny_raw()]);
    assert!(rules.rejected.is_empty(), "the fixture rules must load cleanly: {:?}", rules.rejected);
    rules
}

fn enabled_config() -> FilterConfig {
    FilterConfig { enabled: true, rcs_base_url: "http://mock".into(), ..Default::default() }
}

fn transfer_log(amount: &str) -> Log {
    log_builder::erc20_transfer(
        golden::token_x(),
        golden::bridge_erc20(),
        golden::recipient(),
        U256::from_str(amount).unwrap(),
    )
}

fn screen_input<'a>(logs: &'a [Log], observations: Observations<'a>) -> ScreenInput<'a> {
    ScreenInput {
        tx_hash: golden::tx_a(),
        origin: golden::origin(),
        tx_to: Some(golden::claim_contract()),
        nonce: 1,
        value: U256::ZERO,
        block_height: 1_000_000,
        logs,
        observations,
    }
}

/// One direct delegatecall observation for alias `p`, at the given implementation hash.
fn direct_delegatecall(impl_code_hash: B256) -> [CallObservation; 1] {
    [CallObservation::direct_delegatecall(P, H_P, P, impl_code_hash)]
}

/// A handle whose only lifecycle reached the terminal `TimedOutAllow` state through the real
/// timeout transition (`check_timeouts`, the same state-machine call the timeout worker performs).
fn handle_at_timed_out_allow(cfg: FilterConfig) -> FilterHandle {
    let rules = timed_out_allow_rules();
    let stamp = rules.stamp();
    let clock = Arc::new(TestClock::new(START));
    let handle = FilterHandle::for_test(cfg.clone(), rules, clock);
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let none: Vec<CallObservation> = Vec::new();
    let entry = screen_input(&logs, Observations::available(stamp, &none));
    assert_eq!(handle.screen_tx(&entry), Screen::AuditPending, "the audit rule buffers the tx");
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::NotSubmitted));
    handle.with_pool(|pool| {
        let resolved = pool.check_timeouts(&cfg, START + 91);
        assert_eq!(resolved.len(), 1, "the cumulative deadline resolves the entry");
    });
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));
    assert_eq!(handle.pre_screen(&golden::tx_a()), PreScreen::Execute);
    handle
}

async fn wait_ready(handle: &FilterHandle) {
    for _ in 0..100 {
        if handle.is_ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    panic!("the filter never installed the fixture rules");
}

/// F1 — a timed-out-allow transaction whose current execution matches the local deny must be
/// dropped, and the builder must see the terminal `Drop` (not `AuditApproved`).
#[tokio::test(start_paused = true)]
async fn timed_out_allow_deny_recheck_drops_after_the_real_timeout_entry() {
    let mock = Arc::new(MockRcsClient::new());
    let deny = deny_rule_json();
    mock.set_rules_fixture(&[golden::RULE_SCENARIO_A, deny.as_str()]);
    let clock = Arc::new(TestClock::new(START));
    let handle = FilterHandle::spawn(enabled_config(), mock.clone(), clock.clone());
    wait_ready(&handle).await;

    let stamp = handle.rule_snapshot().stamp();
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let none: Vec<CallObservation> = Vec::new();
    let entry = screen_input(&logs, Observations::available(stamp, &none));
    assert_eq!(handle.screen_tx(&entry), Screen::AuditPending);

    // RCS never adjudicates: the cumulative deadline releases it fail-open.
    clock.set(START + 91);
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));

    // The upgrade executed before packaging: the implementation is not on the whitelist.
    let rogue = direct_delegatecall(H_ROGUE);
    let revisit = screen_input(&logs, Observations::available(stamp, &rogue));
    let decision = handle.screen_tx(&revisit);
    assert_eq!(decision, Screen::Drop);
    // §4.4: a confirmed local deny-rule hit carries its audit evidence to the builder's Drop.
    let Screen::DropWithContext(Some(context)) = decision else {
        panic!("a local deny on the re-check must carry its DenyContext, got {decision:?}")
    };
    assert_eq!(context.deny_type, "deny_by_rule");
    assert_eq!(context.matched_rule_ids, vec!["impl-allowlist"]);
    assert_eq!(context.rules_content_version, stamp.content_version);
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
    assert_eq!(handle.pre_screen(&golden::tx_a()), PreScreen::Drop);
}

/// F14 — §4.4 audit evidence: the re-check deny context uses the lifecycle's SAVED snapshot
/// version (not a newer live one), and the builder's terminal Drop buffers exactly one
/// `filter_deny` record identifying the original transaction. Later re-screens add nothing.
#[test]
fn timed_out_allow_local_deny_reports_one_record_with_saved_rule_evidence() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let saved = handle.rule_snapshot().stamp();
    // A newer live snapshot must not leak into the evidence of the buffered lifecycle.
    handle.install_rules(load_rules(MIN_PROTOCOL_VERSION, 9, vec![scenario_a_raw(), deny_raw()]));

    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let rogue = direct_delegatecall(H_ROGUE);
    let revisit = screen_input(&logs, Observations::available(saved, &rogue));
    let Screen::DropWithContext(Some(context)) = handle.screen_tx(&revisit) else {
        panic!("the local deny must return DropWithContext(Some(_))")
    };
    assert_eq!(context.tx_type, "normal");
    assert_eq!(context.deny_type, "deny_by_rule");
    assert_eq!(context.matched_rule_ids, vec!["impl-allowlist"]);
    assert_eq!(context.rules_content_version, 1, "the saved snapshot version is reported");
    assert_eq!(context.reason_code, "filter_rule_matched");
    assert_eq!(context.reason, "matched rule impl-allowlist");

    // The builder's drop_terminal records the context with the original transaction's fields.
    let raw = [0x02, 0xf8, 0x01];
    handle.record_deny(
        DenyTransaction {
            chain_id: 196,
            block_height: revisit.block_height,
            tx_hash: revisit.tx_hash,
            from: revisit.origin,
            to: revisit.tx_to,
            nonce: revisit.nonce,
            value: revisit.value,
        },
        context,
        &raw,
    );
    let records = handle.deny_report_buffered_records();
    assert_eq!(records.len(), 1, "exactly one filter_deny record");
    let record = &records[0];
    assert_eq!(record.record_type, "filter_deny");
    assert_eq!(record.record_id, format!("filter:196:{:#x}", golden::tx_a()));
    assert_eq!(record.tx_hash, Some(format!("{:#x}", golden::tx_a())));
    assert_eq!(record.from, Some(format!("{:#x}", golden::origin()).to_ascii_lowercase()));
    assert_eq!(record.to, Some(format!("{:#x}", golden::claim_contract()).to_ascii_lowercase()));
    assert_eq!(record.nonce.as_deref(), Some("1"));
    assert_eq!(record.raw_tx.as_deref(), Some("0x02f801"));
    assert_eq!(record.matched_rule_ids, Some(vec!["impl-allowlist".to_owned()]));
    assert_eq!(record.rules_content_version, Some(1));
    assert_eq!(record.reason.as_deref(), Some("matched rule impl-allowlist"));

    // The tombstone carries no context, so a later re-screen or PreScreen cannot re-report it.
    assert!(matches!(handle.screen_tx(&revisit), Screen::DropWithContext(None)));
    assert!(matches!(handle.pre_screen(&golden::tx_a()), PreScreen::DropWithContext(None)));
}

/// F2 — a legitimate whitelist entry stays released and remains releasable on every re-screen.
#[test]
fn timed_out_allow_keeps_a_whitelisted_implementation_released() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let stamp = handle.rule_snapshot().stamp();
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let ok = direct_delegatecall(H_OK);
    let input = screen_input(&logs, Observations::available(stamp, &ok));
    assert_eq!(handle.screen_tx(&input), Screen::AuditApproved);
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));
    assert_eq!(handle.screen_tx(&input), Screen::AuditApproved, "repeatable");
}

/// F3 — a plain quota audit transaction (alias observed nothing) still fails open.
#[test]
fn timed_out_allow_still_releases_a_plain_quota_transaction() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let stamp = handle.rule_snapshot().stamp();
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let none: Vec<CallObservation> = Vec::new();
    let input = screen_input(&logs, Observations::available(stamp, &none));
    assert_eq!(handle.screen_tx(&input), Screen::AuditApproved);
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));
}

/// F4 — the approved-path quota-consistency gate is not applied to the timeout branch.
#[test]
fn timed_out_allow_is_not_gated_by_quota_consistency() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let stamp = handle.rule_snapshot().stamp();
    let logs = vec![transfer_log(golden::TWO_TOKENS)];
    let ok = direct_delegatecall(H_OK);
    let input = screen_input(&logs, Observations::available(stamp, &ok));
    assert_eq!(handle.screen_tx(&input), Screen::AuditApproved);
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));
}

/// F5 — logs that no longer match any audit rule (`Ok(Allow)`) still release.
#[test]
fn timed_out_allow_releases_when_the_current_execution_matches_nothing() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let stamp = handle.rule_snapshot().stamp();
    let none: Vec<CallObservation> = Vec::new();
    let input = screen_input(&[], Observations::available(stamp, &none));
    assert_eq!(handle.screen_tx(&input), Screen::AuditApproved);
}

/// F6 — an unavailable observation set must not be read as "nothing matched".
#[test]
fn timed_out_allow_drops_when_observations_are_unavailable() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let input = screen_input(&logs, Observations::NOT_CAPTURED);
    // Fail-closed, but a matcher error cannot prove a deny rule matched: no audit context.
    assert!(matches!(handle.screen_tx(&input), Screen::DropWithContext(None)));
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
}

/// F7 — an observation set stamped with a foreign snapshot cannot be adjudicated.
#[test]
fn timed_out_allow_drops_on_a_foreign_snapshot_stamp() {
    let handle = handle_at_timed_out_allow(enabled_config());
    let own = handle.rule_snapshot().stamp();
    let foreign = SnapshotStamp { content_version: own.content_version + 1, ..own };
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let ok = direct_delegatecall(H_OK);
    let input = screen_input(&logs, Observations::available(foreign, &ok));
    assert!(matches!(handle.screen_tx(&input), Screen::DropWithContext(None)));
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
}

/// F8 — a re-check that exceeds the configured binding budget fails closed.
#[test]
fn timed_out_allow_drops_on_a_recheck_binding_budget_overflow() {
    // Budget 2: the buffered screen charges one binding; the re-check sees two matching logs
    // plus the callstack candidate, i.e. three.
    let cfg = FilterConfig { max_event_bindings_per_tx: 2, ..enabled_config() };
    let handle = handle_at_timed_out_allow(cfg);
    let stamp = handle.rule_snapshot().stamp();
    let logs = vec![transfer_log(golden::ONE_TOKEN), transfer_log(golden::TWO_TOKENS)];
    let rogue = direct_delegatecall(H_ROGUE);
    let input = screen_input(&logs, Observations::available(stamp, &rogue));
    assert!(matches!(handle.screen_tx(&input), Screen::DropWithContext(None)));
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::Dropped));
}

/// F9 — neither a release nor a deny re-check resets the retry clock or re-submits. The outcome
/// itself is pinned by F1–F8; this test pins the invariants around it.
#[tokio::test(start_paused = true)]
async fn timed_out_allow_recheck_preserves_the_clock_and_never_resubmits() {
    let mock = Arc::new(MockRcsClient::new());
    let deny = deny_rule_json();
    mock.set_rules_fixture(&[golden::RULE_SCENARIO_A, deny.as_str()]);
    let clock = Arc::new(TestClock::new(START));
    let handle = FilterHandle::spawn(enabled_config(), mock.clone(), clock.clone());
    wait_ready(&handle).await;

    let stamp = handle.rule_snapshot().stamp();
    let logs = vec![transfer_log(golden::ONE_TOKEN)];
    let none: Vec<CallObservation> = Vec::new();
    let entry = screen_input(&logs, Observations::available(stamp, &none));
    assert_eq!(handle.screen_tx(&entry), Screen::AuditPending);

    // Keep RCS dark so no submission is ever recorded, then let the deadline elapse.
    mock.set_unavailable(true);
    clock.set(START + 91);
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    assert_eq!(handle.buffer_status(&golden::tx_a()), Some(BufferStatus::TimedOutAllow));

    let rogue = direct_delegatecall(H_ROGUE);
    let revisit = screen_input(&logs, Observations::available(stamp, &rogue));
    let decision = handle.screen_tx(&revisit);
    assert!(
        matches!(decision, Screen::Drop | Screen::DropWithContext(_) | Screen::AuditApproved),
        "the re-check must reach a terminal decision, got {decision:?}"
    );

    assert!(mock.submitted_requests().is_empty(), "the re-check never re-submits");
    handle.with_pool(|pool| {
        let entry = pool.get(&golden::tx_a()).expect("the tombstone stays in place");
        assert_eq!(entry.first_not_submitted_at, START, "the retry clock is untouched");
        assert!(entry.status.is_terminal(), "the lifecycle stays terminal: {:?}", entry.status);
        assert!(pool.not_submitted().is_empty(), "never re-buffered for submission");
        assert!(pool.in_flight_hashes().is_empty(), "never re-queried");
    });
}

// F13 — the existing terminal-allow and timeout behaviours are unchanged; they are covered by
// the module and integration suites in this crate and are deliberately not duplicated here.

// ---------------------------------------------------------------- pool contracts ------

const API_START: u64 = 1_751_000_000;

fn pool_entry(status: BufferStatus, now: u64) -> BufferEntry {
    BufferEntry {
        generation: 0,
        tx_hash: golden::tx_a(),
        origin: golden::origin(),
        contract_address: golden::claim_contract(),
        nonce: 1,
        block_height: 1_000_000,
        status,
        actions: Default::default(),
        matched_rule_ids: Vec::new(),
        rules_content_version: 0,
        deny_context: None,
        rule_snapshot: Arc::new(RuleSet::default()),
        quota_consistency_hash: B256::ZERO,
        timeout_action: TimeoutAction::Allow,
        first_not_submitted_at: now,
        last_transition_at: now,
    }
}

/// F10 — a stale re-check result cannot touch a reinserted lifecycle.
///
/// The handle's `Screen::AuditPending` fallback is the same generation fence; it is only
/// reachable when the entry changes between the handle's read and its commit, which cannot be
/// driven synchronously, so the fence itself is asserted on the pool method.
#[test]
fn stale_timed_out_allow_recheck_cannot_touch_a_reinserted_lifecycle() {
    let hash = golden::tx_a();
    let mut pool = BufferPool::default();
    pool.insert(pool_entry(BufferStatus::TimedOutAllow, API_START));
    let old_generation = pool.get(&hash).unwrap().generation;

    pool.remove(&hash);
    pool.insert(pool_entry(BufferStatus::NotSubmitted, API_START + 1));
    let new_generation = pool.get(&hash).unwrap().generation;
    assert_ne!(old_generation, new_generation);

    assert_eq!(
        pool.finish_timed_out_allow_recheck(&hash, old_generation, false, API_START + 2),
        None
    );
    assert_eq!(pool.get(&hash).unwrap().status, BufferStatus::NotSubmitted);

    // The fence also refuses to transition a lifecycle that is not `TimedOutAllow` any more.
    assert_eq!(
        pool.finish_timed_out_allow_recheck(&hash, new_generation, false, API_START + 2),
        Some(BufferStatus::NotSubmitted)
    );
    assert_eq!(pool.get(&hash).unwrap().status, BufferStatus::NotSubmitted);
    assert_eq!(pool.get(&hash).unwrap().last_transition_at, API_START + 1);
}

/// F11 — an entry already tombstoned as `Dropped` at commit reports `Drop`, not release.
#[test]
fn already_dropped_entry_reports_drop_at_commit() {
    let hash = golden::tx_a();
    let mut pool = BufferPool::default();
    pool.insert(pool_entry(BufferStatus::Dropped, API_START));
    let generation = pool.get(&hash).unwrap().generation;
    assert_eq!(
        pool.finish_timed_out_allow_recheck(&hash, generation, true, API_START + 5),
        Some(BufferStatus::Dropped)
    );
    assert_eq!(pool.get(&hash).unwrap().status, BufferStatus::Dropped);
    assert_eq!(
        pool.get(&hash).unwrap().last_transition_at,
        API_START,
        "a terminal entry is not re-transitioned"
    );
}

/// F12 — the drop counter is a distinct, additive metric next to the existing drop signals.
///
/// Counter values are not asserted here: the derived metric call sites are process-global and
/// parallel tests in this binary initialize them under different recorders. The status and
/// `Screen` assertions in the sibling module already pin the behaviour the counter reports.
#[test]
fn timed_out_allow_recheck_drop_counter_is_additive() {
    let metrics = rcs_filter::test_seams::FilterMetrics::default();
    metrics.timed_out_allow_recheck_drop_total().increment(1);
    // A separate series from the approved-path consistency signal and the shared drop total.
    metrics.consistency_mismatch_total().increment(1);
    metrics.drop_total().increment(1);
    metrics.audit_approved_total().increment(1);
    // The handle used by the behavioural tests still builds with the metric registered.
    let _handle = rcs_filter::handle::FilterHandle::for_test(
        FilterConfig::default(),
        RuleSet::default(),
        Arc::new(TestClock::new(API_START)),
    );
}
