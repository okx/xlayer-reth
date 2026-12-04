//! Canonical-block observer for failed deposit Force Tx interceptions.
//!
//! This adapter belongs with `rcs-filter` because the interception decision and reporting queue
//! are owned here. The `reth-observer` feature keeps node-runtime dependencies out of the default
//! rule-engine build: only [`start_force_tx_interception_handle`] (the reth event adapter) needs
//! it, while the subscription lifecycle below is runtime-agnostic and always compiled.
//!
//! Lifecycle: the observer is a non-critical, supervised task. When its event stream ends it
//! re-subscribes through a listener factory with bounded exponential backoff; a panic restarts it
//! under the same supervisor as the other background workers. Neither path can stop the node, and
//! the per-block callback only enqueues (no network IO, no await on RCS).

use std::sync::Arc;
use std::time::Duration;

use alloy_primitives::B256;
use futures_util::{Stream, StreamExt};
use tracing::{error, info, warn};

use crate::{deny::failed_deposit_interceptions, worker::RetryBackoff, FilterHandle};

/// Supervisor/log name of the observer task.
const OBSERVER_NAME: &str = "force_tx_interception_observer";
/// First re-subscribe delay after the canonical event stream ends.
const RESUBSCRIBE_INITIAL_BACKOFF: Duration = Duration::from_millis(100);
/// Upper bound of the re-subscribe delay.
const RESUBSCRIBE_MAX_BACKOFF: Duration = Duration::from_secs(5);

/// Transaction-index aligned facts of one executed canonical block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalBlockOutcome {
    pub number: u64,
    pub hash: B256,
    /// `(tx_hash, source_hash)` per transaction; `source_hash` is `None` for non-deposits.
    pub transactions: Vec<(B256, Option<B256>)>,
    /// Receipt success flags, aligned with `transactions` by index.
    pub receipt_statuses: Vec<bool>,
}

/// Enqueues one Force Tx interception per failed deposit in `block`. Synchronous and bounded.
pub fn record_canonical_block(filter: &FilterHandle, chain_id: u64, block: &CanonicalBlockOutcome) {
    if block.transactions.len() != block.receipt_statuses.len() {
        error!(
            target: "rcs_filter",
            block_number = block.number,
            transactions = block.transactions.len(),
            receipts = block.receipt_statuses.len(),
            "canonical execution block has misaligned transactions and receipts"
        );
        return;
    }
    for (tx_hash, source_hash) in
        failed_deposit_interceptions(&block.transactions, &block.receipt_statuses)
    {
        filter.record_force_tx_interception(
            chain_id,
            block.number,
            block.hash,
            tx_hash,
            source_hash,
        );
    }
}

/// The supervised observer future: it never completes on its own. `subscribe` is called for the
/// first subscription and again after every stream end or worker restart. The caller owns the
/// spawn; dropping the future stops the observer.
pub fn canonical_observer<F, S>(
    filter: Arc<FilterHandle>,
    chain_id: u64,
    subscribe: F,
) -> impl std::future::Future<Output = ()> + Send + 'static
where
    F: Fn() -> S + Send + Sync + 'static,
    S: Stream<Item = CanonicalBlockOutcome> + Send + 'static,
{
    let subscribe = Arc::new(subscribe);
    crate::worker::supervise(OBSERVER_NAME, move || {
        observe_with_resubscribe(filter.clone(), chain_id, subscribe.clone())
    })
}

async fn observe_with_resubscribe<F, S>(filter: Arc<FilterHandle>, chain_id: u64, subscribe: Arc<F>)
where
    F: Fn() -> S + Send + Sync + 'static,
    S: Stream<Item = CanonicalBlockOutcome> + Send + 'static,
{
    let mut backoff = RetryBackoff::new(RESUBSCRIBE_INITIAL_BACKOFF, RESUBSCRIBE_MAX_BACKOFF);
    // Consecutive subscriptions that ended; reset once a subscription delivers an event.
    let mut failures = 0u64;
    loop {
        let mut events = std::pin::pin!(subscribe());
        let mut received = false;
        while let Some(block) = events.next().await {
            if !received && failures > 0 {
                info!(target: "rcs_filter", worker = OBSERVER_NAME, attempts = failures,
                    "canonical event subscription recovered");
            }
            received = true;
            record_canonical_block(&filter, chain_id, &block);
        }
        if received {
            failures = 0;
            backoff.reset();
        }
        failures += 1;
        let delay = backoff.next_delay();
        if failures == 1 || backoff.is_capped() {
            warn!(target: "rcs_filter", worker = OBSERVER_NAME, attempt = failures,
                next_delay = ?delay, "canonical event stream ended; re-subscribing");
        }
        tokio::time::sleep(delay).await;
    }
}

/// Starts the task that observes executed canonical blocks and records every failed deposit that
/// used an L1 source hash as a Force Tx interception. `new_listener` creates a fresh engine-event
/// subscription; it is called again whenever the previous subscription ends.
///
/// Not started while Deny reporting is switched off (`deny_report_enabled=false`): the observer
/// only feeds the reporter, so it would have nothing to do.
#[cfg(feature = "reth-observer")]
pub fn start_force_tx_interception_handle<F>(
    task_executor: &reth_tasks::TaskExecutor,
    chain_id: u64,
    filter: Arc<FilterHandle>,
    new_listener: F,
) where
    F: Fn() -> reth_tokio_util::EventStream<
            reth_engine_primitives::ConsensusEngineEvent<reth_optimism_primitives::OpPrimitives>,
        > + Send
        + Sync
        + 'static,
{
    if !filter.deny_reporting_active() {
        info!(target: "rcs_filter", worker = OBSERVER_NAME,
            "Deny reporting disabled; Force Tx interception observer not started");
        return;
    }
    task_executor.spawn_task(canonical_observer(filter, chain_id, move || {
        new_listener().filter_map(|event| std::future::ready(reth_adapter::canonical_block(event)))
    }));
}

#[cfg(feature = "reth-observer")]
mod reth_adapter {
    use alloy_consensus::{BlockHeader as _, TxReceipt};
    use alloy_primitives::B256;
    use reth_engine_primitives::ConsensusEngineEvent;
    use reth_optimism_primitives::OpPrimitives;

    use super::CanonicalBlockOutcome;

    /// Maps a `CanonicalBlockAdded` event to its aligned block facts; other events yield `None`.
    pub(super) fn canonical_block(
        event: ConsensusEngineEvent<OpPrimitives>,
    ) -> Option<CanonicalBlockOutcome> {
        let ConsensusEngineEvent::CanonicalBlockAdded(executed, _) = event else {
            return None;
        };
        let block = &executed.recovered_block;
        let transactions = block
            .body()
            .transactions()
            .map(|tx| {
                let tx_hash = B256::from(*tx.tx_hash());
                let source_hash = tx.as_deposit().map(|deposit| deposit.source_hash);
                (tx_hash, source_hash)
            })
            .collect();
        let receipt_statuses =
            executed.execution_output.result.receipts.iter().map(TxReceipt::status).collect();
        Some(CanonicalBlockOutcome {
            number: block.header().number(),
            hash: block.hash(),
            transactions,
            receipt_statuses,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures_util::stream::{self, BoxStream};

    use super::*;
    use crate::config::FilterConfig;
    use crate::rules::RuleSet;
    use crate::test_support::{golden, log_builder, MockRcsClient, TestClock};
    use crate::{BufferStatus, Screen, ScreenInput};

    const CHAIN_ID: u64 = 196;

    fn failed_deposit_block(number: u8) -> CanonicalBlockOutcome {
        CanonicalBlockOutcome {
            number: u64::from(number),
            hash: B256::repeat_byte(number),
            transactions: vec![
                (B256::with_last_byte(number), Some(B256::repeat_byte(0x50 + number))),
                (B256::with_last_byte(0x80 + number), None),
            ],
            receipt_statuses: vec![false, false],
        }
    }

    fn enabled_config() -> FilterConfig {
        FilterConfig {
            enabled: true,
            rcs_base_url: "http://mock.invalid".into(),
            ..Default::default()
        }
    }

    async fn wait_until(mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("condition reached");
    }

    #[tokio::test(start_paused = true)]
    async fn ended_stream_resubscribes_and_later_failed_deposit_is_enqueued() {
        let filter = Arc::new(FilterHandle::for_test(
            enabled_config(),
            RuleSet::default(),
            Arc::new(TestClock::new(1)),
        ));
        let subscriptions = Arc::new(AtomicUsize::new(0));
        let observer = tokio::spawn(canonical_observer(filter.clone(), CHAIN_ID, {
            let subscriptions = subscriptions.clone();
            move || -> BoxStream<'static, CanonicalBlockOutcome> {
                match subscriptions.fetch_add(1, Ordering::SeqCst) {
                    // First subscription delivers one block, then the stream disconnects.
                    0 => stream::iter([failed_deposit_block(1)]).boxed(),
                    // A transient empty subscription that ends immediately.
                    1 => stream::empty().boxed(),
                    // The recovered subscription delivers a later block and stays open.
                    _ => stream::iter([failed_deposit_block(2)]).chain(stream::pending()).boxed(),
                }
            }
        }));

        wait_until(|| filter.deny_report_buffered_len() == 2).await;

        assert_eq!(subscriptions.load(Ordering::SeqCst), 3, "observer re-subscribed twice");
        let records = filter.deny_report_buffered_records();
        let sources = records.iter().map(|r| r.source_hash.clone().unwrap()).collect::<Vec<_>>();
        assert_eq!(
            sources,
            vec![
                format!("{:#x}", B256::repeat_byte(0x51)),
                format!("{:#x}", B256::repeat_byte(0x52))
            ]
        );
        assert_eq!(records[1].block_height, Some(2));
        assert_eq!(records[1].tx_hash, Some(format!("{:#x}", B256::with_last_byte(2))));
        assert!(records.iter().all(|r| r.record_type == "force_tx_interception"));
        assert!(!observer.is_finished(), "observer keeps running after recovery");
        observer.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn observer_restarts_after_subscription_panic() {
        let filter = Arc::new(FilterHandle::for_test(
            enabled_config(),
            RuleSet::default(),
            Arc::new(TestClock::new(1)),
        ));
        let subscriptions = Arc::new(AtomicUsize::new(0));
        let observer = tokio::spawn(canonical_observer(filter.clone(), CHAIN_ID, {
            let subscriptions = subscriptions.clone();
            move || -> BoxStream<'static, CanonicalBlockOutcome> {
                if subscriptions.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("listener factory failure");
                }
                stream::iter([failed_deposit_block(3)]).chain(stream::pending()).boxed()
            }
        }));

        wait_until(|| filter.deny_report_buffered_len() == 1).await;

        assert_eq!(subscriptions.load(Ordering::SeqCst), 2);
        assert!(!observer.is_finished(), "a worker panic must not end the supervised observer");
        observer.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn flapping_event_stream_does_not_affect_submit_or_query() {
        let mock = Arc::new(MockRcsClient::new());
        mock.set_rules_fixture(&[golden::RULE_SCENARIO_A]);
        let filter = FilterHandle::spawn(
            enabled_config(),
            mock.clone(),
            Arc::new(TestClock::new(1_751_000_000)),
        );
        // Every subscription ends immediately, so the observer keeps re-subscribing.
        let subscriptions = Arc::new(AtomicUsize::new(0));
        let observer = tokio::spawn(canonical_observer(filter.clone(), CHAIN_ID, {
            let subscriptions = subscriptions.clone();
            move || {
                subscriptions.fetch_add(1, Ordering::SeqCst);
                stream::empty::<CanonicalBlockOutcome>()
            }
        }));
        wait_until(|| filter.is_ready()).await;

        let logs = vec![log_builder::erc20_transfer(
            golden::token_x(),
            golden::bridge_erc20(),
            golden::recipient(),
            golden::one_token(),
        )];
        let input = ScreenInput {
            tx_hash: golden::tx_a(),
            origin: golden::origin(),
            tx_to: Some(golden::claim_contract()),
            nonce: 1,
            value: alloy_primitives::U256::ZERO,
            block_height: 1_000_000,
            logs: &logs,
            observations: crate::Observations::NOT_CAPTURED,
        };
        let started = std::time::Instant::now();
        assert_eq!(filter.screen_tx(&input), Screen::AuditPending);
        assert!(
            started.elapsed() < Duration::from_millis(25),
            "screening never waits on the observer"
        );

        wait_until(|| filter.buffer_status(&golden::tx_a()) == Some(BufferStatus::Submitted)).await;
        mock.register_query_state(golden::TX_A, "approved", Some(1_751_000_002));
        wait_until(|| filter.buffer_status(&golden::tx_a()) == Some(BufferStatus::Approved)).await;

        assert!(mock.call_count("submit") >= 1);
        assert!(mock.call_count("query") >= 1);
        assert!(subscriptions.load(Ordering::SeqCst) >= 3, "the observer kept re-subscribing");
        assert!(!observer.is_finished());
        observer.abort();
    }
}
