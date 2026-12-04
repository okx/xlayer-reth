//! RCS capture and candidate preparation/screening for the flashblocks builder loop.

pub use rcs_filter::capture::*;

use std::sync::Arc;

use alloy_consensus::{transaction::Recovered, Transaction as _};
use alloy_evm::{Database, Evm};
use alloy_op_evm::{OpEvm, OpEvmContext};
use alloy_primitives::{Log, B256};
use rcs_filter::rules::RuleSet;
use rcs_filter::{DenyContext, DenyTransaction, FilterHandle, PreScreen, Screen, ScreenTx};
use reth_evm::precompiles::PrecompilesMap;
use reth_optimism_primitives::OpTransactionSigned;
use reth_transaction_pool::TransactionPool;
use revm::Inspector;
use tracing::debug;

#[cfg(any(test, feature = "test-utils"))]
use rcs_filter::callstack::CallObservation;

use super::FlashblocksBuilderCtx;
use crate::traits::PayloadTxsBounds;

/// The builder's EVM adapter for the shared [`RcsCaptureScope`].
///
/// [`RcsCaptureScope`] is owned by `rcs-filter` and `OpEvm` by `alloy-op-evm`, so
/// `impl RcsCaptureScope for OpEvm<..>` cannot be written in either of those crates. The
/// builder owns this wrapper to make the foreign-trait implementation legal.
pub(super) struct BuilderCaptureScope<'e, DB: Database, I>(
    pub(super) &'e mut OpEvm<DB, I, PrecompilesMap>,
);

impl<DB: Database, I> BuilderCaptureScope<'_, DB, I> {
    pub(super) fn evm_mut(&mut self) -> &mut OpEvm<DB, I, PrecompilesMap> {
        self.0
    }
}

impl<DB, I> RcsCaptureScope for BuilderCaptureScope<'_, DB, I>
where
    DB: Database,
    I: Inspector<OpEvmContext<DB>> + RcsCaptureControl,
{
    fn scope_start_capture(&mut self) {
        self.0.components_mut().1.start_capture();
    }

    fn scope_finish_capture(&mut self, result_logs: &[Log]) -> CaptureOutcome {
        self.0.components_mut().1.finish_capture(result_logs)
    }

    fn scope_abort_capture(&mut self) {
        self.0.components_mut().1.abort_capture();
    }
}

#[cfg(any(test, feature = "test-utils"))]
thread_local! {
    pub(crate) static LAST_CANDIDATE_OBSERVATIONS: std::cell::RefCell<Option<Vec<CallObservation>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static LAST_SCREEN_DECISION: std::cell::RefCell<Option<Screen>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-utils"))]
fn record_candidate_observations(outcome: &CaptureOutcome) {
    if let CaptureOutcome::Complete { observations, .. } = outcome {
        LAST_CANDIDATE_OBSERVATIONS.with(|o| *o.borrow_mut() = Some(observations.items.clone()));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CandidateAction {
    Continue,
    Skip,
}

pub(super) fn candidate_inspector(
    filter: &FilterHandle,
    snapshot: Option<&RuleSet>,
) -> RcsInspector {
    RcsInspector::new(filter.candidate_inspector_config(snapshot))
}

/// The rule snapshot one candidate is both captured and screened under.
///
/// A buffered candidate keeps the snapshot saved on its pool entry. Fresh candidates use the
/// snapshot pinned for the current L2 block. The lookup happens immediately before simulation.
pub(super) fn candidate_rule_snapshot(
    ctx: &FlashblocksBuilderCtx,
    filter: &FilterHandle,
    tx_hash: &B256,
) -> Option<Arc<RuleSet>> {
    filter.saved_rule_snapshot(tx_hash).or_else(|| ctx.rcs_rule_snapshot.clone())
}

pub(super) fn configure_candidate_capture<DB, I>(
    evm: &mut OpEvm<DB, I, PrecompilesMap>,
    filter: &FilterHandle,
    snapshot: Option<&RuleSet>,
) where
    DB: Database,
    I: Inspector<OpEvmContext<DB>> + RcsCaptureControl,
{
    evm.components_mut()
        .1
        .configure_callstack_capture(filter.candidate_callstack_capture_config(snapshot));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn pre_screen_candidate(
    filter: &FilterHandle,
    tx: &Recovered<OpTransactionSigned>,
    tx_hash: B256,
    raw_tx: &[u8],
    chain_id: u64,
    block_height: u64,
    best_txs: &mut impl PayloadTxsBounds,
    tx_pool: &impl TransactionPool,
) -> CandidateAction {
    match filter.pre_screen(&tx_hash) {
        PreScreen::Execute => CandidateAction::Continue,
        PreScreen::Defer => {
            best_txs.mark_invalid(tx.signer(), tx.nonce());
            CandidateAction::Skip
        }
        PreScreen::Drop => {
            drop_terminal(
                filter,
                tx,
                tx_hash,
                raw_tx,
                chain_id,
                block_height,
                None,
                best_txs,
                tx_pool,
                false,
            );
            CandidateAction::Skip
        }
        PreScreen::DropWithContext(context) => {
            drop_terminal(
                filter,
                tx,
                tx_hash,
                raw_tx,
                chain_id,
                block_height,
                context,
                best_txs,
                tx_pool,
                false,
            );
            CandidateAction::Skip
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn screen_and_handle(
    filter: &FilterHandle,
    snapshot: Option<&Arc<RuleSet>>,
    tx: &Recovered<OpTransactionSigned>,
    tx_hash: B256,
    raw_tx: &[u8],
    chain_id: u64,
    block_height: u64,
    capture_outcome: &CaptureOutcome,
    best_txs: &mut impl PayloadTxsBounds,
    tx_pool: &impl TransactionPool,
) -> CandidateAction {
    #[cfg(any(test, feature = "test-utils"))]
    record_candidate_observations(capture_outcome);

    let decision = match snapshot {
        Some(snapshot) => filter.screen_captured(
            snapshot,
            ScreenTx {
                tx_hash,
                origin: tx.signer(),
                tx_to: tx.to(),
                nonce: tx.nonce(),
                value: tx.value(),
                block_height,
            },
            capture_outcome,
        ),
        None => filter.screen_captured_without_snapshot(tx_hash, capture_outcome),
    };

    #[cfg(any(test, feature = "test-utils"))]
    LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = Some(decision.clone()));

    match decision {
        Screen::Allow | Screen::AuditApproved => CandidateAction::Continue,
        Screen::Deny => {
            drop_terminal(
                filter,
                tx,
                tx_hash,
                raw_tx,
                chain_id,
                block_height,
                None,
                best_txs,
                tx_pool,
                false,
            );
            CandidateAction::Skip
        }
        Screen::DenyWithContext(context) => {
            drop_terminal(
                filter,
                tx,
                tx_hash,
                raw_tx,
                chain_id,
                block_height,
                Some(context),
                best_txs,
                tx_pool,
                false,
            );
            CandidateAction::Skip
        }
        Screen::Drop => {
            drop_terminal(
                filter,
                tx,
                tx_hash,
                raw_tx,
                chain_id,
                block_height,
                None,
                best_txs,
                tx_pool,
                false,
            );
            CandidateAction::Skip
        }
        Screen::DropWithContext(context) => {
            drop_terminal(
                filter,
                tx,
                tx_hash,
                raw_tx,
                chain_id,
                block_height,
                context,
                best_txs,
                tx_pool,
                true,
            );
            CandidateAction::Skip
        }
        Screen::AuditPending => {
            best_txs.mark_invalid(tx.signer(), tx.nonce());
            CandidateAction::Skip
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drop_terminal(
    filter: &FilterHandle,
    tx: &Recovered<OpTransactionSigned>,
    tx_hash: B256,
    raw_tx: &[u8],
    chain_id: u64,
    block_height: u64,
    context: Option<DenyContext>,
    best_txs: &mut impl PayloadTxsBounds,
    tx_pool: &impl TransactionPool,
    log_if_already_absent: bool,
) {
    if let Some(context) = context {
        filter.record_deny(
            DenyTransaction {
                chain_id,
                block_height,
                tx_hash,
                from: tx.signer(),
                to: tx.to(),
                nonce: tx.nonce(),
                value: tx.value(),
            },
            context,
            raw_tx,
        );
    }
    best_txs.mark_invalid(tx.signer(), tx.nonce());
    let removed = tx_pool.remove_transaction(tx_hash).is_some();
    filter.record_txpool_discard(removed);
    if log_if_already_absent && !removed {
        debug!(
            target: "rcs_filter",
            %tx_hash,
            "terminally rejected transaction was already absent from txpool"
        );
    }
}
