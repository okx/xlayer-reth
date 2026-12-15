use crate::{
    flashblocks::utils::execution::{ExecutionInfo, TxnExecutionResult},
    metrics::BuilderMetrics,
    signer::Signer,
    traits::PayloadTxsBounds,
};
use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, trace, warn};

use alloy_consensus::{
    conditional::BlockConditionalAttributes, transaction::Recovered, Eip658Value, Transaction,
};
use alloy_eips::eip2718::WithEncoded;
use alloy_eips::{Encodable2718, Typed2718};
use alloy_evm::Database;
use alloy_op_evm::{block::receipt_builder::OpReceiptBuilder, block::OpTxEnv, OpEvm, OpEvmContext};
use alloy_primitives::{BlockHash, Bytes, U256};
use alloy_rpc_types_eth::Withdrawals;
use core::fmt::Debug;
use op_alloy_consensus::{OpDepositReceipt, OpTxType};
use op_revm::{L1BlockInfo, OpSpecId};

use rcs_filter::rules::RuleSet;
use rcs_filter::FilterHandle;
use reth_basic_payload_builder::PayloadConfig;
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_evm::{
    eth::receipt_builder::ReceiptBuilderCtx, precompiles::PrecompilesMap, ConfigureEvm, Evm,
    EvmEnv, EvmError, InvalidTxError,
};
use reth_node_api::PayloadBuilderError;
use reth_optimism_chainspec::OpChainSpec;
use reth_optimism_evm::{GaslessContract, OpEvmConfig, OpNextBlockEnvAttributes};
use reth_optimism_forks::OpHardforks;
use reth_optimism_node::OpPayloadBuilderAttributes;
use reth_optimism_payload_builder::{
    config::{OpDAConfig, OpGasLimitConfig},
    error::OpPayloadBuilderError,
};
use reth_optimism_primitives::{OpReceipt, OpTransactionSigned};
use reth_optimism_txpool::{
    conditional::MaybeConditionalTransaction,
    estimated_da_size::DataAvailabilitySized,
    interop::{is_valid_interop, MaybeInteropTransaction},
};
use reth_payload_builder::PayloadId;
use reth_primitives_traits::{InMemorySize, SealedHeader, SignedTransaction};
use reth_revm::{context::Block, State};
use reth_transaction_pool::{BestTransactionsAttributes, PoolTransaction, TransactionPool};
use revm::{
    context::result::ResultAndState,
    context_interface::{ContextTr, JournalTr},
    interpreter::as_u64_saturated,
    DatabaseCommit, Inspector,
};

use super::rcs::{
    self, BuilderCaptureScope, CandidateAction, CaptureGuard, CaptureOutcome, RcsCaptureControl,
};

/// Container type that holds all necessities to build a new payload.
#[derive(Debug)]
pub struct FlashblocksBuilderCtx {
    /// The type that knows how to perform system calls and configure the evm.
    pub evm_config: OpEvmConfig,
    /// The DA config for the payload builder
    pub da_config: OpDAConfig,
    // Gas limit configuration for the payload builder
    pub gas_limit_config: OpGasLimitConfig,
    /// The chainspec
    pub chain_spec: Arc<OpChainSpec>,
    /// How to build the payload.
    pub config: PayloadConfig<OpPayloadBuilderAttributes<OpTransactionSigned>>,
    /// Evm Settings
    pub evm_env: EvmEnv<OpSpecId>,
    /// Block env attributes for the current block.
    pub block_env_attributes: OpNextBlockEnvAttributes,
    /// Marker to check whether the job has been cancelled.
    pub cancel: CancellationToken,
    /// The builder signer
    pub builder_signer: Option<Signer>,
    /// The metrics for the builder
    pub metrics: Arc<BuilderMetrics>,
    /// Max gas that can be used by a transaction.
    pub max_gas_per_txn: Option<u64>,
    /// Configuration for bridge transaction interception.
    pub bridge_intercept_config: xlayer_bridge_intercept::BridgeInterceptConfig,
    /// On-chain gasless whitelist contract, derived from the chain id by `OpEvmConfig` (consensus
    /// uniform with the block executor; `None` on non-gasless chains). Used to detect zero-priced,
    /// whitelisted txs during block building.
    pub gasless_contract: Option<GaslessContract>,
    /// Per-block gas budget for gasless transactions (in gas units). `None` = unlimited.
    pub gasless_block_gas_limit: Option<u64>,
    /// RCS Filter handle. `None` when the risk-control master switch is disabled.
    pub filter: Option<Arc<FilterHandle>>,
    /// The rule snapshot pinned for this **L2 block** payload job.
    ///
    /// Rule installation is an immediate atomic swap, so acquiring the snapshot per transaction
    /// would let a hot reload that lands between two transactions take effect inside the block
    /// already being built. This context is constructed once per L2 block payload job and
    /// outlives the per-flashblock execution routines, so pinning the snapshot here is what makes
    /// a newly installed rule set visible only from the next L2 block — never between two
    /// transactions, and never between two flashblocks, of the current one.
    ///
    /// The same `Arc` configures observation capture and evaluates the result, which is what
    /// prevents capture and screening from disagreeing about which rules are in force. `None`
    /// when screening is disabled.
    pub rcs_rule_snapshot: Option<Arc<RuleSet>>,
}

/// Per-flashblock execution capacity passed to the transaction executor.
#[derive(Debug, Clone, Copy)]
pub struct TransactionLimits {
    pub block_gas: u64,
    pub block_da: Option<u64>,
    pub block_da_footprint: Option<u64>,
}

impl FlashblocksBuilderCtx {
    pub(super) fn with_cancel(self, cancel: CancellationToken) -> Self {
        Self { cancel, ..self }
    }

    /// Returns the parent block the payload will be build on.
    pub fn parent(&self) -> &SealedHeader {
        &self.config.parent_header
    }

    /// Returns the parent hash
    pub fn parent_hash(&self) -> BlockHash {
        self.parent().hash()
    }

    /// Returns the timestamp
    pub fn timestamp(&self) -> u64 {
        self.attributes().timestamp()
    }

    /// Returns the builder attributes.
    pub(super) const fn attributes(&self) -> &OpPayloadBuilderAttributes<OpTransactionSigned> {
        &self.config.attributes
    }

    /// Returns the withdrawals if shanghai is active.
    pub fn withdrawals(&self) -> Option<&Withdrawals> {
        self.chain_spec
            .is_shanghai_active_at_timestamp(self.attributes().timestamp())
            .then(|| &self.attributes().withdrawals)
    }

    /// Returns the block gas limit to target.
    pub fn block_gas_limit(&self) -> u64 {
        match self.gas_limit_config.gas_limit() {
            Some(gas_limit) => gas_limit,
            None => self.attributes().gas_limit.unwrap_or(self.evm_env.block_env.gas_limit),
        }
    }

    /// Returns the block number for the block.
    pub fn block_number(&self) -> u64 {
        as_u64_saturated!(self.evm_env.block_env.number)
    }

    /// Returns the current base fee
    pub fn base_fee(&self) -> u64 {
        self.evm_env.block_env.basefee
    }

    /// Returns the current blob gas price.
    pub fn get_blob_gasprice(&self) -> Option<u64> {
        self.evm_env.block_env.blob_gasprice().map(|gasprice| gasprice as u64)
    }

    /// Returns the blob fields for the header.
    ///
    /// This will return the culmative DA bytes * scalar after Jovian
    /// after Ecotone, this will always return Some(0) as blobs aren't supported
    /// pre Ecotone, these fields aren't used.
    pub fn blob_fields(&self, info: &ExecutionInfo) -> (Option<u64>, Option<u64>) {
        // For payload validation
        if let Some(blob_fields) = info.optional_blob_fields {
            return blob_fields;
        }
        // Compute from execution info
        if self.is_jovian_active() {
            let scalar =
                info.da_footprint_scalar.expect("Scalar must be defined for Jovian blocks");
            let result = info.cumulative_da_bytes_used * scalar as u64;
            (Some(0), Some(result))
        } else if self.is_ecotone_active() {
            (Some(0), Some(0))
        } else {
            (None, None)
        }
    }

    /// Returns the extra data for the block.
    ///
    /// After holocene this extracts the extradata from the payload
    pub fn extra_data(&self) -> Result<Bytes, PayloadBuilderError> {
        if self.is_jovian_active() {
            self.attributes()
                .get_jovian_extra_data(
                    self.chain_spec.base_fee_params_at_timestamp(self.attributes().timestamp),
                )
                .map_err(PayloadBuilderError::other)
        } else if self.is_holocene_active() {
            self.attributes()
                .get_holocene_extra_data(
                    self.chain_spec.base_fee_params_at_timestamp(self.attributes().timestamp),
                )
                .map_err(PayloadBuilderError::other)
        } else {
            Ok(Default::default())
        }
    }

    /// Returns the current fee settings for transactions from the mempool
    pub fn best_transaction_attributes(&self) -> BestTransactionsAttributes {
        BestTransactionsAttributes::new(self.base_fee(), self.get_blob_gasprice())
    }

    /// Returns the unique id for this payload job.
    pub fn payload_id(&self) -> PayloadId {
        self.attributes().payload_id()
    }

    /// Returns true if regolith is active for the payload.
    pub fn is_regolith_active(&self) -> bool {
        self.chain_spec.is_regolith_active_at_timestamp(self.attributes().timestamp())
    }

    /// Returns true if ecotone is active for the payload.
    pub fn is_ecotone_active(&self) -> bool {
        self.chain_spec.is_ecotone_active_at_timestamp(self.attributes().timestamp())
    }

    /// Returns true if canyon is active for the payload.
    pub fn is_canyon_active(&self) -> bool {
        self.chain_spec.is_canyon_active_at_timestamp(self.attributes().timestamp())
    }

    /// Returns true if holocene is active for the payload.
    pub fn is_holocene_active(&self) -> bool {
        self.chain_spec.is_holocene_active_at_timestamp(self.attributes().timestamp())
    }

    /// Returns true if isthmus is active for the payload.
    pub fn is_isthmus_active(&self) -> bool {
        self.chain_spec.is_isthmus_active_at_timestamp(self.attributes().timestamp())
    }

    /// Returns true if isthmus is active for the payload.
    pub fn is_jovian_active(&self) -> bool {
        self.chain_spec.is_jovian_active_at_timestamp(self.attributes().timestamp())
    }

    /// Returns the chain id
    pub fn chain_id(&self) -> u64 {
        self.chain_spec.chain_id()
    }
}

impl FlashblocksBuilderCtx {
    /// Constructs a receipt for the given transaction.
    pub fn build_receipt<E: Evm>(
        &self,
        ctx: ReceiptBuilderCtx<'_, OpTxType, E>,
        deposit_nonce: Option<u64>,
    ) -> OpReceipt {
        let receipt_builder = self.evm_config.block_executor_factory().receipt_builder();
        match receipt_builder.build_receipt(ctx) {
            Ok(receipt) => receipt,
            Err(ctx) => {
                let receipt = alloy_consensus::Receipt {
                    // Success flag was added in `EIP-658: Embedding transaction status code
                    // in receipts`.
                    status: Eip658Value::Eip658(ctx.result.is_success()),
                    cumulative_gas_used: ctx.cumulative_gas_used,
                    logs: ctx.result.into_logs(),
                };

                receipt_builder.build_deposit_receipt(OpDepositReceipt {
                    inner: receipt,
                    deposit_nonce,
                    // The deposit receipt version was introduced in Canyon to indicate an
                    // update to how receipt hashes should be computed
                    // when set. The state transition process ensures
                    // this is only set for post-Canyon deposit
                    // transactions.
                    deposit_receipt_version: self.is_canyon_active().then_some(1),
                })
            }
        }
    }

    /// Mirrors the gasless detection in the upstream block executor
    /// (`OpBlockExecutor::execute_transaction_without_commit`). The flashblocks builder executes
    /// pool transactions directly via [`Evm::transact`] rather than through the block executor, so
    /// the detection and base-fee relaxation have to be replicated here, otherwise zero-priced
    /// (whitelisted) transactions would be rejected by base-fee validation even when gasless is
    /// enabled.
    #[allow(clippy::type_complexity)]
    fn transact_maybe_gasless<DB, I>(
        &self,
        evm: &mut OpEvm<DB, I, PrecompilesMap>,
        tx: &Recovered<OpTransactionSigned>,
    ) -> Result<
        (ResultAndState<<OpEvm<DB, I, PrecompilesMap> as Evm>::HaltReason>, bool, CaptureOutcome),
        <OpEvm<DB, I, PrecompilesMap> as Evm>::Error,
    >
    where
        DB: Database,
        I: Inspector<OpEvmContext<DB>> + RcsCaptureControl,
    {
        // The gasless pre-check runs `getGaslessAllowance` as a system call on the same EVM. It
        // MUST run with the inspector inactive so the native-transfer observation seam never
        // captures anything from a non-real-user simulation.
        let is_gasless = self.is_gasless(evm, tx)?;
        let mut tx_env = self.evm_config.tx_env(tx);
        tx_env.set_gasless(is_gasless);
        // Gasless design (kona 1.6.0): no separate fee hook. With `is_gasless` set on the tx env,
        // the Optimism execution layer temporarily toggles `cfg.disable_base_fee` for this single
        // tx — a base-fee *validation* bypass only — and restores it after the tx returns (including
        // on error), so the toggle never leaks into the next tx in the block. `block.basefee` is
        // never mutated (`BASEFEE` still reports the real header base fee) and `OpHandler` skips fee
        // charge/reimbursement/reward, so a plain `transact` applies the full gasless policy.
        //
        // Capture is armed only around the real candidate `evm.transact` through a panic-safe RAII
        // guard: `start_capture` on construction, `abort_capture` on `Drop` unless disarmed by a
        // successful `finish`. Every early return / unwind below therefore leaves the inspector
        // inactive without relying on manual cleanup, and abort runs exactly once (spec §5.2, R9
        // item 3). So every early exit downstream sees an inactive inspector.
        let mut scope = BuilderCaptureScope(evm);
        let mut guard = CaptureGuard::new(&mut scope);
        // On the `Err` path `?` early-returns while the guard is still armed, so its `Drop` runs a
        // single `abort_capture`; on `Ok`, `guard.finish` disarms it (no double-abort).
        let result = guard.scope_mut().evm_mut().transact(tx_env);
        if result.is_err() {
            // `revm-inspector`'s `inspect_tx` returns before finalizing the journal on error,
            // while this EVM is reused for later candidates in the same flashblock. Discard any
            // partial caller deduction so a failed transaction cannot leak into the next one.
            let _ = guard.scope_mut().evm_mut().ctx_mut().journal_mut().finalize();
        }
        let result = result?;
        let capture = guard.finish(result.result.logs());
        Ok((result, is_gasless, capture))
    }

    fn is_gasless<DB, I>(
        &self,
        evm: &mut OpEvm<DB, I, PrecompilesMap>,
        tx: &Recovered<OpTransactionSigned>,
    ) -> Result<bool, <OpEvm<DB, I, PrecompilesMap> as Evm>::Error>
    where
        DB: Database,
        I: Inspector<OpEvmContext<DB>>,
    {
        if tx.is_deposit() || tx.max_fee_per_gas() != 0 {
            return Ok(false);
        }
        match self.gasless_contract {
            // `GaslessContract::is_gasless` only fails on an unrecoverable EVM/db error during the
            // uncommitted system call; surface it as an EVM error so the caller can treat the tx
            // as fatal for this build attempt (matching the executor's behavior).
            Some(contract) => contract
                .is_gasless(evm, tx.inner())
                .map_err(|err| revm::context::result::EVMError::Custom(err.to_string())),
            None => Ok(false),
        }
    }

    /// Executes the sequencer-provided txs (`attributes().transactions`) via `transact_maybe_gasless`,
    /// so gasless txs get `is_gasless` set (a plain `evm.transact` would skip them at the base-fee
    /// check). Does NOT apply the per-block gasless gas budget — same reason as `execute_cached_transactions`.
    pub(super) fn execute_sequencer_transactions(
        &self,
        db: &mut State<impl Database>,
    ) -> Result<ExecutionInfo, PayloadBuilderError> {
        let mut info = ExecutionInfo::with_capacity(self.attributes().transactions.len());

        let mut evm = self.evm_config.evm_with_env(&mut *db, self.evm_env.clone());

        for sequencer_tx in &self.attributes().transactions {
            // A sequencer's block should never contain blob transactions.
            if sequencer_tx.value().is_eip4844() {
                return Err(PayloadBuilderError::other(
                    OpPayloadBuilderError::BlobTransactionRejected,
                ));
            }

            // Convert the transaction to a [Recovered<TransactionSigned>]. This is
            // purely for the purposes of utilizing the `evm_config.tx_env`` function.
            // Deposit transactions do not have signatures, so if the tx is a deposit, this
            // will just pull in its `from` address.
            let sequencer_tx = sequencer_tx.value().try_clone_into_recovered().map_err(|_| {
                PayloadBuilderError::other(OpPayloadBuilderError::TransactionEcRecoverFailed)
            })?;

            // Cache the depositor account prior to the state transition for the deposit nonce.
            //
            // Note that this *only* needs to be done post-regolith hardfork, as deposit nonces
            // were not introduced in Bedrock. In addition, regular transactions don't have deposit
            // nonces, so we don't need to touch the DB for those.
            let depositor_nonce = (self.is_regolith_active() && sequencer_tx.is_deposit())
                .then(|| {
                    evm.db_mut()
                        .load_cache_account(sequencer_tx.signer())
                        .map(|acc| acc.account_info().unwrap_or_default().nonce)
                })
                .transpose()
                .map_err(|_| {
                    PayloadBuilderError::other(OpPayloadBuilderError::AccountLoadFailed(
                        sequencer_tx.signer(),
                    ))
                })?;

            let (ResultAndState { result, state }, _is_gasless, _capture) =
                match self.transact_maybe_gasless(&mut evm, &sequencer_tx) {
                    Ok(res) => res,
                    Err(err) => {
                        if err.is_invalid_tx_err() {
                            warn!(
                                target: "payload_builder",
                                id = %self.payload_id(),
                                block_number = self.block_number(),
                                tx_hash = %sequencer_tx.tx_hash(),
                                %err,
                                "Error in sequencer transaction, skipping."
                            );
                            continue;
                        }
                        // this is an error that we should treat as fatal for this attempt
                        return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                    }
                };

            // add gas used by the transaction to cumulative gas used, before creating the receipt
            let gas_used = result.tx_gas_used();
            info.cumulative_gas_used += gas_used;

            if !sequencer_tx.is_deposit() {
                info.cumulative_da_bytes_used += op_alloy_flz::tx_estimated_size_fjord_bytes(
                    sequencer_tx.encoded_2718().as_slice(),
                );
            }

            let ctx = ReceiptBuilderCtx {
                tx_type: sequencer_tx.tx_type(),
                evm: &evm,
                result,
                state: &state,
                cumulative_gas_used: info.cumulative_gas_used,
            };

            info.receipts.push(self.build_receipt(ctx, depositor_nonce));

            // commit changes
            evm.db_mut().commit(state);

            // append sender and transaction to the respective lists
            info.executed_senders.push(sequencer_tx.signer());
            info.executed_transactions.push(sequencer_tx.into_inner());
        }

        let da_footprint_gas_scalar = self
            .chain_spec
            .is_jovian_active_at_timestamp(self.attributes().timestamp())
            .then(|| {
                L1BlockInfo::fetch_da_footprint_gas_scalar(evm.db_mut())
                    .expect("DA footprint should always be available from the database post jovian")
            });

        info.da_footprint_scalar = da_footprint_gas_scalar;

        Ok(info)
    }

    /// Executes cached transactions received via P2P, used to replay previously sequenced flashblock
    /// transactions when the builder changes before the full block is built.
    /// Detects whether each `tx` should execute gaslessly and, if so, executes it through the
    /// standard EVM entry with a transaction-scoped base-fee validation bypass (see
    /// [`Self::transact_maybe_gasless`]) — not a separate fee hook.
    pub(super) fn execute_cached_flashblocks_transactions(
        &self,
        info: &mut ExecutionInfo,
        db: &mut State<impl Database>,
        cached_txs: Vec<WithEncoded<alloy_consensus::transaction::Recovered<OpTransactionSigned>>>,
    ) -> Result<(), PayloadBuilderError> {
        let tx_da_limit = self.da_config.max_da_tx_size();
        let block_gas_limit = self.block_gas_limit();
        let block_da_limit = self.da_config.max_da_block_size();
        let block_da_footprint_limit = info.da_footprint_scalar.map(|_| self.block_gas_limit());

        info!(
            target: "payload_builder",
            message = "Found cached flashblocks sequence transactions from p2p, replaying",
            parent_hash = ?self.parent_hash(),
            cached_tx_count = cached_txs.len(),
            block_da_limit = ?block_da_limit,
            tx_da_limit = ?tx_da_limit,
            block_gas_limit = ?block_gas_limit,
        );

        let mut evm = self.evm_config.evm_with_env(&mut *db, self.evm_env.clone());

        for with_encoded_tx in cached_txs {
            let (encoded_bytes, recovered_tx) = with_encoded_tx.split();
            let sender = recovered_tx.signer();

            // ensure transaction is valid
            let tx_da_size = op_alloy_flz::tx_estimated_size_fjord_bytes(encoded_bytes.as_ref());
            if let Err(result) = info.is_tx_over_limits(
                tx_da_size,
                block_gas_limit,
                tx_da_limit,
                block_da_limit,
                recovered_tx.gas_limit(),
                info.da_footprint_scalar,
                block_da_footprint_limit,
            ) {
                return Err(PayloadBuilderError::Other(
                    eyre::eyre!(
                        "invalid flashblocks sequence, tx {tx_hash} over block limits: {result}",
                        tx_hash = recovered_tx.tx_hash(),
                    )
                    .into(),
                ));
            }
            if recovered_tx.is_eip4844() {
                return Err(PayloadBuilderError::other(
                    OpPayloadBuilderError::BlobTransactionRejected,
                ));
            }
            if recovered_tx.is_deposit() {
                return Err(PayloadBuilderError::Other(
                    eyre::eyre!("invalid flashblocks sequence, deposit transaction rejected")
                        .into(),
                ));
            }

            // Ensure transaction execution is valid.
            let (ResultAndState { result, state }, _is_gasless, _capture) =
                match self.transact_maybe_gasless(&mut evm, &recovered_tx) {
                    Ok(res) => res,
                    Err(err) => {
                        trace!(
                            target: "payload_builder",
                            %err,
                            ?recovered_tx,
                            "Error replaying cached flashblock transaction"
                        );
                        return Err(PayloadBuilderError::EvmExecutionError(Box::new(err)));
                    }
                };

            // Add gas used by the transaction to cumulative gas used
            let gas_used = result.tx_gas_used();
            info.cumulative_gas_used += gas_used;
            // Record tx da size
            info.cumulative_da_bytes_used += tx_da_size;

            // Push transaction changeset and calculate header bloom filter for receipt.
            let ctx = ReceiptBuilderCtx {
                tx_type: recovered_tx.tx_type(),
                evm: &evm,
                result,
                state: &state,
                cumulative_gas_used: info.cumulative_gas_used,
            };
            info.receipts.push(self.build_receipt(ctx, None));

            // Commit changes
            evm.db_mut().commit(state);

            // update add to total fees. Gasless txs contribute no miner fee: they execute with an
            // effective gas price of 0, so `effective_tip_per_gas` returns `None` and `unwrap_or(0)`
            // yields a 0 tip for them (see the equivalent note in `execute_best_transactions`).
            let miner_fee = recovered_tx.effective_tip_per_gas(self.base_fee()).unwrap_or(0);
            info.total_fees += U256::from(miner_fee) * U256::from(gas_used);

            // Append sender and transaction to the respective lists
            info.executed_senders.push(sender);
            info.executed_transactions.push(recovered_tx.into_inner());
        }

        Ok(())
    }

    /// Executes the given best transactions and updates the execution info.
    ///
    /// Returns `Ok(Some(())` if the job was cancelled.
    pub(super) fn execute_best_transactions(
        &self,
        info: &mut ExecutionInfo,
        db: &mut State<impl Database>,
        best_txs: &mut impl PayloadTxsBounds,
        tx_pool: &impl TransactionPool,
        limits: TransactionLimits,
    ) -> Result<Option<()>, PayloadBuilderError> {
        // Two typed EVM-construction branches feed one generic loop. When the RCS Filter is enabled
        // the RCS capture inspector becomes the composite's inner inspector so internal native-token
        // transfers can be observed during the real-user candidate simulation; when it is disabled
        // the zero-overhead no-op inspector is kept and behavior is unchanged.
        if let Some(filter) = self.filter.clone() {
            let inspector = rcs::candidate_inspector(&filter, self.rcs_rule_snapshot.as_deref());
            let mut evm = self.evm_config.evm_with_env_and_inspector(
                &mut *db,
                self.evm_env.clone(),
                inspector,
            );
            self.run_tx_loop(&mut evm, info, best_txs, tx_pool, limits)
        } else {
            let mut evm = self.evm_config.evm_with_env(&mut *db, self.evm_env.clone());
            self.run_tx_loop(&mut evm, info, best_txs, tx_pool, limits)
        }
    }

    /// The per-flashblock transaction simulation loop, generic over the inner inspector so the
    /// Filter-disabled (`NoOpInspector`) and Filter-enabled (`RcsInspector`) EVMs share one body.
    /// Native-transfer capture is driven through the [`RcsCaptureControl`] seam bound on `I`.
    fn run_tx_loop<DB, I>(
        &self,
        evm: &mut OpEvm<DB, I, PrecompilesMap>,
        info: &mut ExecutionInfo,
        best_txs: &mut impl PayloadTxsBounds,
        tx_pool: &impl TransactionPool,
        limits: TransactionLimits,
    ) -> Result<Option<()>, PayloadBuilderError>
    where
        DB: Database + DatabaseCommit,
        I: Inspector<OpEvmContext<DB>> + RcsCaptureControl,
    {
        let execute_txs_start_time = Instant::now();
        let mut num_txs_considered = 0;
        let mut num_txs_simulated = 0;
        let mut num_txs_simulated_success = 0;
        let mut num_txs_simulated_fail = 0;
        let mut reverted_gas_used = 0;
        let base_fee = self.base_fee();

        let tx_da_limit = self.da_config.max_da_tx_size();

        debug!(
            target: "payload_builder",
            id = ?self.payload_id(),
            block_da_limit = ?limits.block_da,
            tx_da_limit = ?tx_da_limit,
            block_gas_limit = ?limits.block_gas,
            "Executing best transactions",
        );

        let block_attr = BlockConditionalAttributes {
            number: self.block_number(),
            timestamp: self.attributes().timestamp(),
        };

        while let Some(tx) = best_txs.next(()) {
            let interop = tx.interop_deadline();
            let conditional = tx.conditional().cloned();

            let tx_da_size = tx.estimated_da_size();
            // Preserve the txpool's cached EIP-2718 bytes through every terminal branch. In
            // particular, Deny reporting consumes this byte slice without re-encoding the tx.
            let (raw_tx, tx) = tx.into_consensus_with2718().split();
            let tx_hash = tx.tx_hash();
            let log_txn = |result: TxnExecutionResult| {
                debug!(
                    target: "payload_builder",
                    id = ?self.payload_id(),
                    tx_hash = ?tx_hash,
                    tx_da_size = ?tx_da_size,
                    result = %result,
                    "Considering transaction",
                );
            };

            num_txs_considered += 1;

            // TODO: ideally we should get this from the txpool stream
            if let Some(conditional) = conditional
                && !conditional.matches_block_attributes(&block_attr)
            {
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // TODO: remove this condition and feature once we are comfortable enabling interop for everything
            if cfg!(feature = "interop") {
                // We skip invalid cross chain txs, they would be removed on the next block update in
                // the maintenance job
                if let Some(interop) = interop
                    && !is_valid_interop(interop, self.config.attributes.timestamp())
                {
                    log_txn(TxnExecutionResult::InteropFailed);
                    best_txs.mark_invalid(tx.signer(), tx.nonce());
                    continue;
                }
            }

            // ensure we still have capacity for this transaction
            if let Err(result) = info.is_tx_over_limits(
                tx_da_size,
                limits.block_gas,
                tx_da_limit,
                limits.block_da,
                tx.gas_limit(),
                info.da_footprint_scalar,
                limits.block_da_footprint,
            ) {
                // we can't fit this transaction into the block, so we need to mark it as
                // invalid which also removes all dependent transaction from
                // the iterator before we can continue
                log_txn(result);
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // A sequencer's block should never contain blob or deposit transactions from the pool.
            if tx.is_eip4844() || tx.is_deposit() {
                log_txn(TxnExecutionResult::SequencerTransaction);
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // check if the job was cancelled, if so we can exit early
            if self.cancel.is_cancelled() {
                return Ok(Some(()));
            }

            if let Some(filter) = self.filter.as_ref()
                && rcs::pre_screen_candidate(
                    filter,
                    &tx,
                    tx_hash,
                    raw_tx.as_ref(),
                    self.chain_id(),
                    self.block_number(),
                    best_txs,
                    tx_pool,
                ) == CandidateAction::Skip
            {
                continue;
            }

            // Once the per-block gasless budget is spent, skip further gasless candidates without
            // simulating them.
            if info.gasless_budget_exhausted && tx.max_fee_per_gas() == 0 {
                log_txn(TxnExecutionResult::GaslessBlockGasLimitExceeded(
                    info.cumulative_gasless_gas_used,
                    0,
                    self.gasless_block_gas_limit.unwrap_or(0),
                ));
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            let candidate_snapshot = self.filter.as_ref().and_then(|filter| {
                let snapshot = rcs::candidate_rule_snapshot(self, filter, &tx_hash);
                rcs::configure_candidate_capture(evm, filter, snapshot.as_deref());
                snapshot
            });

            let tx_simulation_start_time = Instant::now();
            // Gasless: zero-priced, whitelisted txs are executed with a transaction-scoped base-fee
            // validation bypass (a per-tx `cfg.disable_base_fee` toggle applied and restored by the
            // Optimism layer, never a `block.basefee` mutation), gated on the chain's gasless
            // contract approving the tx. Non-gasless txs are unaffected — see
            // [`Self::transact_maybe_gasless`].
            let (ResultAndState { result, state }, is_gasless, capture_outcome) =
                match self.transact_maybe_gasless(&mut *evm, &tx) {
                    Ok(res) => res,
                    Err(err) => {
                        if let Some(err) = err.as_invalid_tx_err() {
                            if err.is_nonce_too_low() {
                                // if the nonce is too low, we can skip this transaction
                                log_txn(TxnExecutionResult::NonceTooLow);
                                warn!(
                                    target: "payload_builder",
                                    id = %self.payload_id(),
                                    block_number = self.block_number(),
                                    tx_hash = %tx.tx_hash(),
                                    %err,
                                    "skipping nonce too low transaction"
                                );
                            } else {
                                // if the transaction is invalid, we can skip it and all of its
                                // descendants
                                log_txn(TxnExecutionResult::InternalError(err.0.clone()));
                                warn!(
                                    target: "payload_builder",
                                    id = %self.payload_id(),
                                    block_number = self.block_number(),
                                    tx_hash = %tx.tx_hash(),
                                    %err,
                                    "skipping invalid transaction and its descendants"
                                );
                                best_txs.mark_invalid(tx.signer(), tx.nonce());
                            }

                            continue;
                        }
                        // this is an error that we should treat as fatal for this attempt
                        log_txn(TxnExecutionResult::EvmError);
                        return Err(PayloadBuilderError::evm(err));
                    }
                };

            self.metrics.tx_simulation_duration.record(tx_simulation_start_time.elapsed());
            self.metrics.tx_byte_size.record(tx.inner().size() as f64);
            num_txs_simulated += 1;

            let gas_used = result.tx_gas_used();

            if result.is_success() {
                log_txn(TxnExecutionResult::Success);
                num_txs_simulated_success += 1;
                self.metrics.successful_tx_gas_used.record(gas_used as f64);
            } else {
                num_txs_simulated_fail += 1;
                reverted_gas_used += gas_used as i32;
                self.metrics.reverted_tx_gas_used.record(gas_used as f64);
                log_txn(TxnExecutionResult::Reverted);
            }

            // add gas used by the transaction to cumulative gas used, before creating the
            // receipt
            if let Some(max_gas_per_txn) = self.max_gas_per_txn
                && gas_used > max_gas_per_txn
            {
                log_txn(TxnExecutionResult::MaxGasUsageExceeded);
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            if is_gasless
                && let Some(limit) = self.gasless_block_gas_limit
                && info.cumulative_gasless_gas_used.saturating_add(gas_used) > limit
            {
                log_txn(TxnExecutionResult::GaslessBlockGasLimitExceeded(
                    info.cumulative_gasless_gas_used,
                    gas_used,
                    limit,
                ));
                if !info.gasless_budget_exhausted {
                    warn!(
                        target: "payload_builder",
                        id = ?self.payload_id(),
                        gasless_gas_used = info.cumulative_gasless_gas_used,
                        limit,
                        "gasless block gas budget exhausted; skipping remaining gasless txs",
                    );
                }
                // Stop simulating further gasless candidates in this block (accross flashblocks).
                info.gasless_budget_exhausted = true;
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            // Bridge interception check: if the transaction triggered a bridge event that
            // should be blocked, skip committing state and mark it for pool removal.
            if xlayer_bridge_intercept::intercept_bridge_transaction_if_need(
                result.logs(),
                tx.signer(),
                &self.bridge_intercept_config,
            )
            .is_err()
            {
                best_txs.mark_invalid(tx.signer(), tx.nonce());
                continue;
            }

            if let Some(filter) = self.filter.as_ref()
                && rcs::screen_and_handle(
                    filter,
                    candidate_snapshot.as_ref(),
                    &tx,
                    tx_hash,
                    raw_tx.as_ref(),
                    self.chain_id(),
                    self.block_number(),
                    &capture_outcome,
                    best_txs,
                    tx_pool,
                ) == CandidateAction::Skip
            {
                continue;
            }

            info.cumulative_gas_used += gas_used;
            if is_gasless {
                info.cumulative_gasless_gas_used += gas_used;
            }
            // record tx da size
            info.cumulative_da_bytes_used += tx_da_size;

            // Push transaction changeset and calculate header bloom filter for receipt.
            let ctx = ReceiptBuilderCtx {
                tx_type: tx.tx_type(),
                evm: &*evm,
                result,
                state: &state,
                cumulative_gas_used: info.cumulative_gas_used,
            };
            info.receipts.push(self.build_receipt(ctx, None));

            // commit changes
            evm.db_mut().commit(state);

            // update add to total fees. Gasless txs contribute no miner fee: they execute with an
            // effective gas price of 0, so `effective_tip_per_gas` returns `None` for a zero-priced
            // tx under a non-zero base fee and `unwrap_or(0)` yields a 0 tip for them.
            let miner_fee = tx.effective_tip_per_gas(base_fee).unwrap_or(0);
            info.total_fees += U256::from(miner_fee) * U256::from(gas_used);

            // append sender and transaction to the respective lists
            info.executed_senders.push(tx.signer());
            info.executed_transactions.push(tx.into_inner());
        }

        let payload_transaction_simulation_time = execute_txs_start_time.elapsed();
        self.metrics.set_payload_builder_metrics(
            payload_transaction_simulation_time,
            num_txs_considered,
            num_txs_simulated,
            num_txs_simulated_success,
            num_txs_simulated_fail,
            reverted_gas_used,
        );

        debug!(
            target: "payload_builder",
            id = ?self.payload_id(),
            txs_executed = num_txs_considered,
            txs_applied = num_txs_simulated_success,
            txs_rejected = num_txs_simulated_fail,
            "Completed executing best transactions",
        );
        Ok(None)
    }
}

/// Spec §8 **test 35** (R12, GATING) — a LOOP-LEVEL builder-path fail-closed test driven through the
/// ACTUAL `execute_best_transactions` / `run_tx_loop` candidate loop (§5.1), not a direct
/// `FilterHandle::capture_failure_decision` call and not a re-implementation. R12 rewrites each proof obligation as a
/// FALSIFIABLE, mutation-resistant assertion (§5.10.3): each MUST fail under a specific incorrect
/// implementation.
/// - **P1.1** — the candidate can reach `AuditPending` (option (a): it emits a REAL ERC20 `Transfer`
///   log matching `RULE_SCENARIO_A`), so 「buffer not increased + candidate has no entry」 on the
///   fail-closed path proves `screen_tx` was SKIPPED. Fails under **M1** (candidate wrongly reaches
///   `screen_tx` → a `BufferEntry` appears). A no-mismatch CONTROL run of the SAME candidate asserts
///   `AuditPending`, making the negative meaningful.
/// - **P1.2** — `Screen::Deny` is observed DIRECTLY via a Deny-only decision seam
///   ([`LAST_SCREEN_DECISION`]); it is NEVER inferred from `mark_invalid`/txpool removal, which
///   `Screen::Drop` shares. Fails under **M2** (loop returns `Screen::Drop`).
/// - **P1.3** — no state commit is observed DIRECTLY by reading sender nonce/balance before+after the
///   loop. Fails under **M3** (a `commit` moved before the `continue`).
///
/// Retained from R10/R11: no `info.executed_transactions`, no receipt, zero gas, and no virtual native
/// event on any receipt/RPC/bloom output. The real `RealLogMismatch` comes from the loop's own
/// `RcsInspector::finish_capture` via the `FORCE_REALLOG_MISMATCH` seam (P2: set through a panic-safe
/// RAII guard), never a hand-built `CaptureOutcome`.
#[cfg(test)]
mod loop_level_fail_closed_tests {
    use super::rcs::LAST_SCREEN_DECISION;
    use super::*;
    use crate::flashblocks::rcs::{FORCE_CREATE_ADDRESS_MISMATCH, FORCE_REALLOG_MISMATCH};
    use alloy_consensus::TxEip1559;
    use alloy_genesis::Genesis;
    use alloy_primitives::{keccak256, Address, TxKind, B256};
    use alloy_rpc_types_engine::PayloadAttributes;
    use op_alloy_consensus::OpTypedTransaction;
    use op_alloy_rpc_types_engine::OpPayloadAttributes;
    use rcs_filter::rules::load_rules;
    use rcs_filter::test_support::golden;
    use rcs_filter::Screen;
    use rcs_filter::{BufferStatus, FilterConfig, SystemClock};
    use reth_optimism_txpool::OpPooledTransaction;
    use reth_payload_util::PayloadTransactions;
    use reth_transaction_pool::test_utils::{testing_pool, MockTransaction};
    use reth_transaction_pool::TransactionOrigin;
    use revm::context::{BlockEnv, CfgEnv};
    use revm::database::{CacheDB, EmptyDB};
    use revm::state::{AccountInfo, Bytecode};
    // Bring revm's `Database` trait into scope (anonymously, to avoid shadowing the `alloy_evm::Database`
    // already in scope) so `state.basic(..)` resolves for the P1.3 sender nonce/balance reads.
    use revm::Database as _;

    /// Panic-safe RAII guard for the `FORCE_REALLOG_MISMATCH` test seam (spec §5.10.3 P2): arms the
    /// flag on construction and RESETS it on `Drop` — on success AND on a panic/unwind — so it can
    /// never leak into another test running later on the same thread.
    struct ForceMismatchGuard;
    impl ForceMismatchGuard {
        fn arm() -> Self {
            FORCE_REALLOG_MISMATCH.with(|f| f.set(true));
            Self
        }
    }
    impl Drop for ForceMismatchGuard {
        fn drop(&mut self) {
            FORCE_REALLOG_MISMATCH.with(|f| f.set(false));
        }
    }

    /// A one-shot [`PayloadTransactions`] that yields a single candidate and RECORDS every
    /// `mark_invalid(sender, nonce)` call. `PayloadTransactionsFixed::mark_invalid` is a silent
    /// no-op; this wrapper makes the loop's post-decision `best_txs.mark_invalid` step observable as
    /// SUPPORTING evidence (the Deny-vs-Drop decision itself is asserted via [`LAST_SCREEN_DECISION`]).
    struct RecordingTxs {
        tx: Option<OpPooledTransaction>,
        marked: Vec<(Address, u64)>,
    }
    impl PayloadTransactions for RecordingTxs {
        type Transaction = OpPooledTransaction;
        fn next(&mut self, _ctx: ()) -> Option<OpPooledTransaction> {
            self.tx.take()
        }
        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.marked.push((sender, nonce));
        }
    }

    /// Runtime bytecode that emits ONE real ERC20
    /// `Transfer(from = BRIDGE_ERC20, to = RECIPIENT, value = ONE_TOKEN)` log then `STOP`s. Deployed at
    /// `TOKEN_X`, so `log.address == TOKEN_X` and the log matches `RULE_SCENARIO_A`
    /// (`transfer.address == TOKEN_X && transfer.from == BRIDGE_ERC20`). `LOG3` pops
    /// `offset, size, topic0, topic1, topic2` (offset on top), so the topics are pushed in reverse.
    fn erc20_transfer_emitter_code() -> Vec<u8> {
        erc20_transfer_emitter_code_to(golden::recipient())
    }

    /// [`erc20_transfer_emitter_code`] with an explicit Transfer `to` (topic2).
    fn erc20_transfer_emitter_code_to(to: Address) -> Vec<u8> {
        let transfer_sig = keccak256("Transfer(address,address,uint256)"); // topic0
        let from_word = golden::bridge_erc20().into_word(); // topic1 (from)
        let to_word = to.into_word(); // topic2 (to)
        let value_bytes = golden::one_token().to_be_bytes::<32>();
        let mut code = Vec::new();
        code.push(0x7f); // PUSH32 value
        code.extend_from_slice(&value_bytes);
        code.extend_from_slice(&[0x60, 0x00, 0x52]); // PUSH1 0x00; MSTORE  → mem[0..32] = value
        code.push(0x7f); // PUSH32 topic2 (to)
        code.extend_from_slice(to_word.as_slice());
        code.push(0x7f); // PUSH32 topic1 (from)
        code.extend_from_slice(from_word.as_slice());
        code.push(0x7f); // PUSH32 topic0 (Transfer signature)
        code.extend_from_slice(transfer_sig.as_slice());
        code.extend_from_slice(&[0x60, 0x20, 0x60, 0x00, 0xa3, 0x00]); // PUSH1 32; PUSH1 0; LOG3; STOP
        code
    }

    /// Builds a real [`FlashblocksBuilderCtx`] with the RCS Filter enabled by `filter`: a JOVIAN EVM
    /// env at base fee 0 (hand-built, so no parent-header/fork coordination is needed) over a chain
    /// spec from the shared test genesis template pinned to chain id 1.
    fn build_ctx(filter: Arc<FilterHandle>) -> FlashblocksBuilderCtx {
        let mut genesis: Genesis =
            serde_json::from_str(include_str!("../tests/framework/artifacts/genesis.json.tmpl"))
                .expect("valid genesis template JSON");
        genesis.config.chain_id = 1;
        genesis.base_fee_per_gas = Some(0u64.into());
        let chain_spec = Arc::new(OpChainSpec::from_genesis(genesis));
        let evm_config = OpEvmConfig::optimism(chain_spec.clone());
        let mut cfg = CfgEnv::new_with_spec(OpSpecId::JOVIAN);
        cfg.chain_id = 1;
        let evm_env = EvmEnv::new(cfg, BlockEnv { gas_limit: 30_000_000, ..Default::default() });
        let payload_id = PayloadId::new([0x35; 8]);
        let rpc_attrs = OpPayloadAttributes {
            payload_attributes: PayloadAttributes {
                timestamp: 1_751_000_002,
                ..Default::default()
            },
            gas_limit: Some(30_000_000),
            ..Default::default()
        };
        let attributes =
            OpPayloadBuilderAttributes::from_rpc_attrs(B256::ZERO, payload_id, rpc_attrs)
                .expect("attrs decode");
        let config = PayloadConfig {
            parent_header: Arc::new(SealedHeader::seal_slow(alloy_consensus::Header::default())),
            parent_block_info: None,
            payload_id,
            attributes,
        };
        let block_env_attributes = OpNextBlockEnvAttributes {
            timestamp: 1_751_000_002,
            suggested_fee_recipient: Address::ZERO,
            prev_randao: B256::ZERO,
            gas_limit: 30_000_000,
            parent_beacon_block_root: None,
            extra_data: Bytes::new(),
        };
        FlashblocksBuilderCtx {
            evm_config,
            da_config: OpDAConfig::default(),
            gas_limit_config: OpGasLimitConfig::default(),
            chain_spec,
            config,
            evm_env,
            block_env_attributes,
            cancel: CancellationToken::new(),
            builder_signer: None,
            metrics: Arc::new(BuilderMetrics::default()),
            max_gas_per_txn: None,
            bridge_intercept_config: Default::default(),
            gasless_contract: None,
            gasless_block_gas_limit: None,
            filter: Some(Arc::clone(&filter)),
            // The test context pins the snapshot exactly as the real block payload job does.
            rcs_rule_snapshot: Some(filter.rule_snapshot()),
        }
    }

    #[tokio::test]
    async fn loop_level_real_reallogmismatch_denies_no_buffer_no_commit_no_receipt() {
        // Non-empty RuleSet: RULE_SCENARIO_A audits any tx whose captured stream contains an ERC20
        // Transfer with `log.address == TOKEN_X` and `from == BRIDGE_ERC20` (origin/tx_to are null in
        // the rule → not constrained).
        let rules = load_rules(1, 1, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        let filter =
            Arc::new(FilterHandle::for_test(FilterConfig::default(), rules, Arc::new(SystemClock)));
        let ctx = build_ctx(filter.clone());

        // (P1.1, option a) The candidate CALLS TOKEN_X, whose installed code emits a REAL ERC20
        // Transfer log matching RULE_SCENARIO_A — so a normal (no-mismatch) run screens to
        // AuditPending and buffers (proven by the CONTROL run at the end). This is what makes the
        // fail-closed buffer-absence meaningful: it shows `screen_tx` was SKIPPED, not that the
        // candidate could never buffer.
        let signer = crate::tests::funded_signer();
        let candidate = OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(golden::token_x()),
            value: U256::ZERO,
            ..Default::default()
        });
        let recovered = signer.sign_tx(candidate).expect("sign candidate");
        let candidate_hash: B256 = recovered.tx_hash();
        let encoded_len = recovered.encode_2718_len();
        let pooled = OpPooledTransaction::new(recovered, encoded_len);

        // Funded sender + the ERC20 Transfer-emitting contract installed at TOKEN_X.
        let mut cache = CacheDB::new(EmptyDB::default());
        cache.insert_account_info(
            signer.address,
            AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
        );
        cache.insert_account_info(
            golden::token_x(),
            AccountInfo {
                code: Some(Bytecode::new_raw(Bytes::from(erc20_transfer_emitter_code()))),
                ..Default::default()
            },
        );
        let mut state = State::builder().with_database(cache).with_bundle_update().build();

        // The txpool holds the candidate so the Deny arm's `tx_pool.remove_transaction` is a real,
        // observable pool-state change (SUPPORTING evidence — not the Deny signal; see P1.2).
        let pool = testing_pool();
        let mock = MockTransaction::legacy()
            .with_sender(signer.address)
            .with_nonce(0)
            .with_gas_price(100)
            .with_hash(candidate_hash);
        pool.add_transaction(TransactionOrigin::External, mock).await.unwrap();
        assert!(pool.get(&candidate_hash).is_some(), "candidate is in the txpool before the loop");

        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };

        // (P1.3) sender nonce/balance BEFORE the fail-closed loop.
        let before = state.basic(signer.address).expect("db read").expect("sender funded");
        let (nonce_before, balance_before) = (before.nonce, before.balance);

        // ===== FAIL-CLOSED RUN =====
        // (P2) arm the seam through a panic-safe RAII guard so a panic mid-run cannot leak the flag
        // into another test on this thread; the guard's `Drop` resets it at end of scope.
        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs = RecordingTxs { tx: Some(pooled.clone()), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let result = {
            let _guard = ForceMismatchGuard::arm();
            let r =
                ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
            // Checked INSIDE the guarded scope, BEFORE the guard's Drop also clears the flag: the loop's
            // own `finish_capture` consumed the one-shot seam (`replace(false)`), so it is already false
            // here. This is falsifiable — if the candidate never reached `finish_capture` (e.g. skipped
            // before the screen decision) the flag would still be set. (The guard additionally guarantees
            // the flag is reset on any panic/unwind, so it cannot leak to another test on this thread.)
            assert!(
                !FORCE_REALLOG_MISMATCH.with(|f| f.get()),
                "the loop's finish_capture must have consumed the one-shot mismatch seam"
            );
            r
        };

        assert!(
            matches!(result, Ok(None)),
            "loop completes without cancellation/error: {result:?}"
        );

        // (P1.2) Screen::Deny observed DIRECTLY via the decision seam — a Deny-only signal. FAILS
        // under M2: a loop returning Screen::Drop would be captured here as Drop. Deny is NEVER
        // inferred from mark_invalid/txpool removal, which Screen::Drop shares.
        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            Some(Screen::Deny),
            "the real RealLogMismatch must fail closed to Screen::Deny (not Drop) on the candidate loop"
        );

        // Supporting eviction evidence (NOT the Deny signal — Screen::Drop shares these).
        assert!(
            best_txs.marked.contains(&(signer.address, 0)),
            "the fail-closed candidate is mark_invalid'd by the loop"
        );
        assert!(
            pool.get(&candidate_hash).is_none(),
            "the fail-closed candidate is removed from the txpool"
        );

        // (retained) no execution / no receipt / zero gas / no virtual native event on this path: the
        // `continue` fires before `info.executed_transactions`/`info.receipts`/`evm.db_mut().commit`.
        assert!(info.executed_transactions.is_empty(), "fail-closed: no tx appended to the block");
        assert!(
            info.receipts.is_empty(),
            "fail-closed: no receipt pushed (commit skipped) — no virtual native event on any output"
        );
        assert_eq!(info.cumulative_gas_used, 0, "fail-closed: no gas accounted (never committed)");

        // (P1.3) no state commit observed DIRECTLY: sender nonce/balance unchanged across the loop.
        // FAILS under M3: a `commit` moved before the `continue` would bump the nonce and spend gas.
        let after = state.basic(signer.address).expect("db read").expect("sender present");
        assert_eq!(
            after.nonce, nonce_before,
            "fail-closed: sender nonce must be unchanged (no commit)"
        );
        assert_eq!(
            after.balance, balance_before,
            "fail-closed: sender balance must be unchanged (no commit)"
        );

        // (P1.1) the tx never enters the RCS pending buffer: fail-closed SKIPS `screen_tx` (the only
        // AuditPending -> BufferPool insert path), so the buffer is not increased and the candidate
        // has no entry. Meaningful because the CONTROL below proves this very candidate DOES buffer.
        assert_eq!(
            filter.buffered_len(),
            0,
            "fail-closed must not add a BufferPool entry (screen_tx skipped)"
        );
        assert!(
            filter.buffer_status(&candidate_hash).is_none(),
            "no BufferEntry may exist for the failed-closed candidate"
        );

        // ===== CONTROL RUN (no forced mismatch) — proves the SAME candidate reaches AuditPending
        // (P1.1 / M1). With no guard, the loop's finish_capture returns Complete([Transfer]) and
        // screen_tx matches RULE_SCENARIO_A → AuditPending → a BufferEntry appears. If the fail-closed
        // path had wrongly reached screen_tx (M1), the buffer-absence assertion above would have failed.
        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs_ctrl = RecordingTxs { tx: Some(pooled), marked: Vec::new() };
        let mut info_ctrl = ExecutionInfo::with_capacity(1);
        let control = ctx.execute_best_transactions(
            &mut info_ctrl,
            &mut state,
            &mut best_txs_ctrl,
            &pool,
            limits,
        );
        assert!(matches!(control, Ok(None)), "control loop completes: {control:?}");
        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            Some(Screen::AuditPending),
            "control: the SAME candidate, run without a forced mismatch, screens to AuditPending"
        );
        assert_eq!(
            filter.buffer_status(&candidate_hash),
            Some(BufferStatus::NotSubmitted),
            "control: the candidate's normal run inserts a BufferPool entry"
        );
        assert_eq!(
            filter.buffered_len(),
            1,
            "control: the candidate now occupies the pending buffer"
        );
    }

    /// A `deny` rule matching the real ERC20 Transfer emitted by [`erc20_transfer_emitter_code`].
    const RULE_DENY_BRIDGE_TRANSFER: &str = r#"{
      "id": "deny-bridge-transfer",
      "contract_address": null,
      "origin": null,
      "event_abis": {
        "transfer": {
          "type": "event", "name": "Transfer",
          "inputs": [
            { "name": "from", "type": "address", "indexed": true },
            { "name": "to", "type": "address", "indexed": true },
            { "name": "value", "type": "uint256", "indexed": false }
          ],
          "anonymous": false
        }
      },
      "condition": {
        "and": [
          { "==": [{ "var": "transfer.address" }, "0x0202020202020202020202020202020202020202"] },
          { "==": [{ "var": "transfer.from" }, "0x0101010101010101010101010101010101010101"] }
        ]
      },
      "action": "deny"
    }"#;

    /// A signed value-bearing candidate that calls `TOKEN_X` (which emits the matching Transfer),
    /// its pooled form, and a state with the funded sender and the emitter installed.
    fn deny_record_candidate(
    ) -> (Recovered<OpTransactionSigned>, OpPooledTransaction, State<CacheDB<EmptyDB>>) {
        let signer = crate::tests::funded_signer();
        let candidate = OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(golden::token_x()),
            value: U256::from(12_345u64),
            ..Default::default()
        });
        let recovered = signer.sign_tx(candidate).expect("sign candidate");
        let encoded_len = recovered.encode_2718_len();
        let pooled = OpPooledTransaction::new(recovered.clone(), encoded_len);
        let state = candidate_state(signer.address, erc20_transfer_emitter_code());
        (recovered, pooled, state)
    }

    /// A state with the funded `sender` and `token_code` installed at `TOKEN_X`.
    fn candidate_state(sender: Address, token_code: Vec<u8>) -> State<CacheDB<EmptyDB>> {
        let mut cache = CacheDB::new(EmptyDB::default());
        cache.insert_account_info(
            sender,
            AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
        );
        cache.insert_account_info(
            golden::token_x(),
            AccountInfo {
                code: Some(Bytecode::new_raw(Bytes::from(token_code))),
                ..Default::default()
            },
        );
        State::builder().with_database(cache).with_bundle_update().build()
    }

    /// Asserts the transaction identity and raw evidence of a buffered `filter_deny` record:
    /// `raw_tx` is exactly the txpool's cached EIP-2718 bytes, and from/to/nonce/value/hash are
    /// the denied transaction's.
    fn assert_record_identifies_tx(
        record: &rcs_filter::DenyRecord,
        ctx: &FlashblocksBuilderCtx,
        tx: &Recovered<OpTransactionSigned>,
        cached_raw: &Bytes,
    ) {
        let hash = format!("{:#x}", tx.tx_hash());
        assert_eq!(record.record_id, format!("filter:{}:{hash}", ctx.chain_id()));
        assert_eq!(record.record_type, "filter_deny");
        assert_eq!(record.tx_type.as_deref(), Some("normal"));
        assert_eq!(record.chain_id, ctx.chain_id());
        assert_eq!(record.block_height, Some(ctx.block_number()));
        assert_eq!(record.tx_hash.as_deref(), Some(hash.as_str()));
        assert_eq!(record.from, Some(format!("{:#x}", tx.signer()).to_ascii_lowercase()));
        assert_eq!(record.to, Some(format!("{:#x}", golden::token_x()).to_ascii_lowercase()));
        assert_eq!(record.nonce.as_deref(), Some("0"));
        assert_eq!(record.value.as_deref(), Some("12345"));
        assert_eq!(record.source_hash, None);
        assert_eq!(cached_raw.as_ref(), tx.encoded_2718().as_slice(), "cache holds the tx's 2718");
        assert_eq!(
            record.raw_tx,
            Some(format!("0x{}", alloy_primitives::hex::encode(cached_raw))),
            "raw_tx reuses the txpool's cached EIP-2718 bytes"
        );
        assert_eq!(record.raw_tx_size, Some(cached_raw.len()));
    }

    #[tokio::test]
    async fn loop_level_rule_deny_buffers_one_record_with_cached_raw_tx_and_rule_evidence() {
        let rules =
            load_rules(1, 7, vec![serde_json::from_str(RULE_DENY_BRIDGE_TRANSFER).unwrap()]);
        let filter = Arc::new(FilterHandle::for_test(
            FilterConfig { enabled: true, ..FilterConfig::default() },
            rules,
            Arc::new(SystemClock),
        ));
        let ctx = build_ctx(filter.clone());
        let (tx, pooled, mut state) = deny_record_candidate();
        // The production loop initialises this cache via `estimated_da_size` before the split.
        let cached_raw = pooled.encoded_2718().clone();
        let pool = testing_pool();
        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };

        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs = RecordingTxs { tx: Some(pooled), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let result =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);

        assert!(matches!(result, Ok(None)), "loop completes: {result:?}");
        assert!(
            matches!(
                LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
                Some(Screen::DenyWithContext(_))
            ),
            "the candidate loop takes the rule-Deny branch"
        );
        assert!(info.executed_transactions.is_empty(), "denied tx is not included");
        assert!(best_txs.marked.contains(&(tx.signer(), 0)));

        let records = filter.deny_report_buffered_records();
        assert_eq!(records.len(), 1, "exactly one deny record is buffered");
        let record = &records[0];
        assert_record_identifies_tx(record, &ctx, &tx, &cached_raw);
        assert_eq!(record.deny_type.as_deref(), Some("deny_by_rule"));
        assert_eq!(record.matched_rule_ids, Some(vec!["deny-bridge-transfer".to_owned()]));
        assert_eq!(record.rules_content_version, Some(7));
        assert_eq!(record.reason_code.as_deref(), Some("filter_rule_matched"));
        assert_eq!(record.reason.as_deref(), Some("matched rule deny-bridge-transfer"));
    }

    #[tokio::test]
    async fn loop_level_prescreen_audit_denied_drop_buffers_one_record_with_cached_raw_tx() {
        let rules = load_rules(1, 3, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        let filter = Arc::new(FilterHandle::for_test(
            FilterConfig { enabled: true, ..FilterConfig::default() },
            rules,
            Arc::new(SystemClock),
        ));
        let ctx = build_ctx(filter.clone());
        let (tx, pooled, mut state) = deny_record_candidate();
        let cached_raw = pooled.encoded_2718().clone();
        let tx_hash = tx.tx_hash();
        let pool = testing_pool();
        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };

        // First pass: the audit rule buffers the candidate for adjudication; nothing is reported.
        let mut best_txs = RecordingTxs { tx: Some(pooled.clone()), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let first =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
        assert!(matches!(first, Ok(None)), "first pass completes: {first:?}");
        assert_eq!(filter.buffer_status(&tx_hash), Some(BufferStatus::NotSubmitted));
        assert_eq!(filter.deny_report_buffered_len(), 0);

        // RCS adjudicates `denied`, which tombstones the entry with its saved audit evidence.
        filter.with_pool(|buffer| {
            let generation = buffer.get(&tx_hash).expect("buffered").generation;
            assert!(buffer
                .apply_query_status_with_reason(
                    &tx_hash,
                    generation,
                    "denied",
                    Some("audit policy rejected"),
                    &FilterConfig::default(),
                    1_751_000_003,
                )
                .is_some());
        });
        assert_eq!(filter.buffer_status(&tx_hash), Some(BufferStatus::Dropped));

        // Second pass: PreScreen drops the tombstoned candidate before simulation and reports it.
        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs = RecordingTxs { tx: Some(pooled), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let second =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
        assert!(matches!(second, Ok(None)), "second pass completes: {second:?}");
        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            None,
            "the PreScreen drop happens before simulation/screening"
        );
        assert!(info.executed_transactions.is_empty());
        assert!(best_txs.marked.contains(&(tx.signer(), 0)));

        let records = filter.deny_report_buffered_records();
        assert_eq!(records.len(), 1, "exactly one deny record is buffered");
        let record = &records[0];
        assert_record_identifies_tx(record, &ctx, &tx, &cached_raw);
        assert_eq!(record.deny_type.as_deref(), Some("deny_by_audit"));
        assert_eq!(
            record.matched_rule_ids,
            Some(vec!["risk-check-erc20-tokenx-bridge".to_owned()])
        );
        assert_eq!(record.rules_content_version, Some(3));
        assert_eq!(record.reason_code.as_deref(), Some("rcs_audit_denied"));
        assert_eq!(record.reason.as_deref(), Some("audit policy rejected"));
    }

    /// A `deny` rule for the Transfer the rogue emitter sends to `0x0909..`.
    const RULE_DENY_TRANSFER_TO_ROGUE: &str = r#"{
      "id": "deny-transfer-to-rogue",
      "event_abis": {
        "transfer": {
          "type": "event", "name": "Transfer",
          "inputs": [
            { "name": "from", "type": "address", "indexed": true },
            { "name": "to", "type": "address", "indexed": true },
            { "name": "value", "type": "uint256", "indexed": false }
          ],
          "anonymous": false
        }
      },
      "condition": { "==": [{ "var": "transfer.to" }, "0x0909090909090909090909090909090909090909"] },
      "action": "deny"
    }"#;

    /// Owner spec §4.4 on the real candidate loop: a timed-out-allow audit transaction whose
    /// re-check now hits a deny rule is excluded from the block, and the terminal Drop buffers
    /// exactly one `filter_deny` record with the saved rule evidence and the original tx's raw
    /// bytes and identity.
    #[tokio::test]
    async fn loop_level_timed_out_allow_local_deny_buffers_one_record_with_rule_evidence() {
        let rules = load_rules(
            1,
            5,
            vec![
                serde_json::from_str(golden::RULE_SCENARIO_A).unwrap(),
                serde_json::from_str(RULE_DENY_TRANSFER_TO_ROGUE).unwrap(),
            ],
        );
        assert!(rules.rejected.is_empty(), "{:?}", rules.rejected);
        let start = 1_751_000_000;
        let filter = Arc::new(FilterHandle::for_test(
            FilterConfig { enabled: true, ..FilterConfig::default() },
            rules,
            Arc::new(rcs_filter::test_support::TestClock::new(start)),
        ));
        let ctx = build_ctx(filter.clone());
        let (tx, pooled, mut state) = deny_record_candidate();
        let cached_raw = pooled.encoded_2718().clone();
        let tx_hash = tx.tx_hash();
        let pool = testing_pool();
        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };

        // First pass: the audit rule buffers the candidate; RCS then never answers and the
        // cumulative deadline releases it fail-open (TimedOutAllow).
        let mut best_txs = RecordingTxs { tx: Some(pooled.clone()), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let first =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
        assert!(matches!(first, Ok(None)), "first pass completes: {first:?}");
        assert_eq!(filter.buffer_status(&tx_hash), Some(BufferStatus::NotSubmitted));
        filter.with_pool(|buffer| {
            assert_eq!(buffer.check_timeouts(&FilterConfig::default(), start + 91).len(), 1)
        });
        assert_eq!(filter.buffer_status(&tx_hash), Some(BufferStatus::TimedOutAllow));
        assert_eq!(filter.deny_report_buffered_len(), 0);

        // Second pass: this execution's Transfer goes to the rogue recipient, so the re-check
        // against the saved snapshot matches the local deny rule.
        let mut rogue_state = candidate_state(
            tx.signer(),
            erc20_transfer_emitter_code_to(Address::repeat_byte(0x09)),
        );
        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs = RecordingTxs { tx: Some(pooled), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let second = ctx.execute_best_transactions(
            &mut info,
            &mut rogue_state,
            &mut best_txs,
            &pool,
            limits,
        );
        assert!(matches!(second, Ok(None)), "second pass completes: {second:?}");
        assert!(
            matches!(
                LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
                Some(Screen::DropWithContext(Some(_)))
            ),
            "the re-check deny reaches the builder as DropWithContext(Some(_))"
        );
        assert!(info.executed_transactions.is_empty(), "the denied tx is not included");
        assert!(info.receipts.is_empty(), "no receipt for the denied tx");
        assert!(best_txs.marked.contains(&(tx.signer(), 0)));
        assert_eq!(filter.buffer_status(&tx_hash), Some(BufferStatus::Dropped));

        let records = filter.deny_report_buffered_records();
        assert_eq!(records.len(), 1, "exactly one deny record is buffered");
        let record = &records[0];
        assert_record_identifies_tx(record, &ctx, &tx, &cached_raw);
        assert_eq!(record.deny_type.as_deref(), Some("deny_by_rule"));
        assert_eq!(record.matched_rule_ids, Some(vec!["deny-transfer-to-rogue".to_owned()]));
        assert_eq!(record.rules_content_version, Some(5));
        assert_eq!(record.reason_code.as_deref(), Some("filter_rule_matched"));
        assert_eq!(record.reason.as_deref(), Some("matched rule deny-transfer-to-rogue"));
    }

    /// Panic-safe RAII guard for the `FORCE_CREATE_ADDRESS_MISMATCH` test seam: arms the flag on
    /// construction and RESETS it on `Drop` — on success AND on a panic/unwind — so it cannot leak
    /// into another test running later on this thread.
    struct ForceCreateAddressMismatchGuard;
    impl ForceCreateAddressMismatchGuard {
        fn arm() -> Self {
            FORCE_CREATE_ADDRESS_MISMATCH.with(|f| f.set(true));
            Self
        }
    }
    impl Drop for ForceCreateAddressMismatchGuard {
        fn drop(&mut self) {
            FORCE_CREATE_ADDRESS_MISMATCH.with(|f| f.set(false));
        }
    }

    /// Runtime bytecode that performs one endowment-bearing `CREATE` and then emits a real ERC20
    /// `Transfer` log matching `RULE_SCENARIO_A`. Installed at `TOKEN_X`, so the emitted log carries
    /// `log.address == TOKEN_X` and the CONTROL run of the candidate genuinely buffers.
    fn create_then_erc20_transfer_emitter_code() -> Vec<u8> {
        // CREATE(value=1, offset=0, size=0): PUSH1 0 (size), PUSH1 0 (offset), PUSH1 1 (value), CREATE, POP
        let mut code = vec![0x60, 0x00, 0x60, 0x00, 0x60, 0x01, 0xf0, 0x50];
        code.extend_from_slice(&erc20_transfer_emitter_code());
        code
    }

    /// The `CreateAddressMismatch` fail-closed chain, driven through the ACTUAL candidate loop
    /// rather than a hand-built `CaptureOutcome`: the loop's own `RcsInspector::create_end` sees a
    /// genuinely successful CREATE whose deployed address differs from the pre-derived recipient,
    /// `finish_capture` surfaces `InvariantViolation { CreateAddressMismatch }`, and
    /// `FilterHandle::capture_failure_decision` must turn that into a Deny WITHOUT reaching
    /// `screen_tx`.
    ///
    /// Falsifiable in both directions: removing the `CreateAddressMismatch` arm from
    /// `FilterHandle::capture_failure_decision` fails to compile (the match is exhaustive), and
    /// routing the outcome to
    /// any non-Deny decision makes the `LAST_SCREEN_DECISION` assertion below fail.
    #[tokio::test]
    async fn loop_level_create_address_mismatch_denies_no_buffer_no_commit_no_receipt() {
        let rules = load_rules(1, 1, vec![serde_json::from_str(golden::RULE_SCENARIO_A).unwrap()]);
        let filter =
            Arc::new(FilterHandle::for_test(FilterConfig::default(), rules, Arc::new(SystemClock)));
        let ctx = build_ctx(filter.clone());

        let signer = crate::tests::funded_signer();
        let candidate = OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(golden::token_x()),
            value: U256::ZERO,
            ..Default::default()
        });
        let recovered = signer.sign_tx(candidate).expect("sign candidate");
        let candidate_hash: B256 = recovered.tx_hash();
        let encoded_len = recovered.encode_2718_len();
        let pooled = OpPooledTransaction::new(recovered, encoded_len);

        // Funded sender + a factory at TOKEN_X that endows a CREATE, then emits the scenario log.
        // The factory must hold at least the 1 wei it endows.
        let mut cache = CacheDB::new(EmptyDB::default());
        cache.insert_account_info(
            signer.address,
            AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
        );
        cache.insert_account_info(
            golden::token_x(),
            AccountInfo {
                balance: U256::from(1_000u64),
                code: Some(Bytecode::new_raw(Bytes::from(
                    create_then_erc20_transfer_emitter_code(),
                ))),
                ..Default::default()
            },
        );
        let mut state = State::builder().with_database(cache).with_bundle_update().build();

        let pool = testing_pool();
        let mock = MockTransaction::legacy()
            .with_sender(signer.address)
            .with_nonce(0)
            .with_gas_price(100)
            .with_hash(candidate_hash);
        pool.add_transaction(TransactionOrigin::External, mock).await.unwrap();
        assert!(pool.get(&candidate_hash).is_some(), "candidate is in the txpool before the loop");

        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };

        let before = state.basic(signer.address).expect("db read").expect("sender funded");
        let (nonce_before, balance_before) = (before.nonce, before.balance);

        // ===== FAIL-CLOSED RUN =====
        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs = RecordingTxs { tx: Some(pooled.clone()), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let result = {
            let _guard = ForceCreateAddressMismatchGuard::arm();
            let r =
                ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
            // Checked INSIDE the guarded scope, BEFORE the guard's Drop clears the flag: the loop's
            // own `create` hook consumed the one-shot seam, so it is already false here. If the
            // candidate never reached the create hook this would still be set.
            assert!(
                !FORCE_CREATE_ADDRESS_MISMATCH.with(|f| f.get()),
                "the loop's CREATE hook must have consumed the one-shot mismatch seam"
            );
            r
        };
        assert!(matches!(result, Ok(None)), "loop completes without cancellation: {result:?}");

        // The fail-closed chain ends in a DENY decision, observed directly through the decision
        // seam (never inferred from mark_invalid / txpool removal, which Screen::Drop shares).
        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            Some(Screen::Deny),
            "the real CreateAddressMismatch must fail closed to Screen::Deny on the candidate loop"
        );

        // Supporting eviction evidence.
        assert!(
            best_txs.marked.contains(&(signer.address, 0)),
            "the fail-closed candidate is mark_invalid'd by the loop"
        );
        assert!(
            pool.get(&candidate_hash).is_none(),
            "the fail-closed candidate is removed from the txpool"
        );

        // The `continue` fires before execution accounting: no block entry, no receipt, no gas.
        assert!(info.executed_transactions.is_empty(), "fail-closed: no tx appended to the block");
        assert!(info.receipts.is_empty(), "fail-closed: no receipt pushed (commit skipped)");
        assert_eq!(info.cumulative_gas_used, 0, "fail-closed: no gas accounted (never committed)");

        let after = state.basic(signer.address).expect("db read").expect("sender present");
        assert_eq!(after.nonce, nonce_before, "fail-closed: sender nonce unchanged (no commit)");
        assert_eq!(after.balance, balance_before, "fail-closed: sender balance unchanged");

        // `screen_tx` was SKIPPED: the buffer gained nothing and the candidate has no entry.
        assert_eq!(
            filter.buffered_len(),
            0,
            "fail-closed must not add a BufferPool entry (screen_tx skipped)"
        );
        assert!(
            filter.buffer_status(&candidate_hash).is_none(),
            "no BufferEntry may exist for the failed-closed candidate"
        );

        // ===== CONTROL RUN (no forced mismatch) — the SAME candidate DOES reach screen_tx =====
        // Without the seam the CREATE completes consistently, the captured stream carries the real
        // ERC20 Transfer, and RULE_SCENARIO_A matches → AuditPending → a BufferEntry appears. This
        // is what makes the buffer-absence assertion above evidence that screen_tx was skipped.
        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs_ctrl = RecordingTxs { tx: Some(pooled), marked: Vec::new() };
        let mut info_ctrl = ExecutionInfo::with_capacity(1);
        let control = ctx.execute_best_transactions(
            &mut info_ctrl,
            &mut state,
            &mut best_txs_ctrl,
            &pool,
            limits,
        );
        assert!(matches!(control, Ok(None)), "control loop completes: {control:?}");
        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            Some(Screen::AuditPending),
            "control: the SAME candidate, run without a forced mismatch, screens to AuditPending"
        );
        assert_eq!(
            filter.buffer_status(&candidate_hash),
            Some(BufferStatus::NotSubmitted),
            "control: the candidate's normal run inserts a BufferPool entry"
        );
        assert_eq!(
            filter.buffered_len(),
            1,
            "control: the candidate now occupies the pending buffer"
        );
    }

    /// A rule matching ANY native-asset `Transfer` by address alone (not by which contract emitted
    /// it), so a budget-boundary fixture can live at any factory address instead of needing to
    /// collide with `golden::token_x()`.
    const AUDIT_ANY_NATIVE_TRANSFER_RULE: &str = r#"{
        "id": "audit-any-native-transfer",
        "event_abis": {
            "transfer": {
                "type": "event", "name": "Transfer",
                "inputs": [
                    {"name": "from", "type": "address", "indexed": true},
                    {"name": "to",   "type": "address", "indexed": true},
                    {"name": "value","type": "uint256",  "indexed": false}
                ],
                "anonymous": false
            }
        },
        "condition": {"==":[{"var":"transfer.address"},"0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"]},
        "audit_types": ["native_budget_test"],
        "action": "audit"
    }"#;

    /// Runtime bytecode performing `recipients.len()` sequential 1-wei `CALL` transfers, each a
    /// distinct internal native-transfer observation, then `STOP`.
    fn native_transfers_code(recipients: &[Address]) -> Vec<u8> {
        let mut code = Vec::new();
        for dst in recipients {
            // PUSH1 0 (retSize) PUSH1 0 (retOffset) PUSH1 0 (argsSize) PUSH1 0 (argsOffset)
            // PUSH1 1 (value) PUSH20 dst GAS CALL POP
            code.extend_from_slice(&[
                0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x01, 0x73,
            ]);
            code.extend_from_slice(dst.as_slice());
            code.extend_from_slice(&[0x5a, 0xf1, 0x50]); // GAS CALL POP
        }
        code.push(0x00); // STOP
        code
    }

    /// Builds a funded sender + a factory at `factory` performing `recipients.len()` internal
    /// native transfers, a signed candidate calling it, and the pool/state needed to drive one
    /// real `execute_best_transactions` run.
    fn native_limit_candidate_fixture(
        filter: Arc<FilterHandle>,
        signer: &crate::signer::Signer,
        factory: Address,
        recipients: &[Address],
    ) -> (FlashblocksBuilderCtx, State<CacheDB<EmptyDB>>, B256, OpPooledTransaction) {
        let ctx = build_ctx(filter);
        let candidate = OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(factory),
            value: U256::ZERO,
            ..Default::default()
        });
        let recovered = signer.sign_tx(candidate).expect("sign candidate");
        let candidate_hash: B256 = recovered.tx_hash();
        let encoded_len = recovered.encode_2718_len();
        let pooled = OpPooledTransaction::new(recovered, encoded_len);

        let mut cache = CacheDB::new(EmptyDB::default());
        cache.insert_account_info(
            signer.address,
            AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
        );
        cache.insert_account_info(
            factory,
            AccountInfo {
                balance: U256::from(recipients.len() as u64), // funds the 1-wei internal transfers
                code: Some(Bytecode::new_raw(Bytes::from(native_transfers_code(recipients)))),
                ..Default::default()
            },
        );
        let state = State::builder().with_database(cache).with_bundle_update().build();
        (ctx, state, candidate_hash, pooled)
    }

    /// The native-transfer budget fail-closed chain, driven through the ACTUAL candidate loop
    /// rather than a helper's `CaptureOutcome`: the loop's own `RcsInspector` (constructed by
    /// `execute_best_transactions` straight from `FilterConfig::max_native_transfers_per_tx`, so no
    /// new production seam is needed) overflows at `limit + 1`, `finish_capture` returns
    /// `LimitExceeded`, and `FilterHandle::capture_failure_decision` must turn that into a Deny
    /// WITHOUT reaching `screen_tx`.
    ///
    /// Falsifiable: temporarily widening the `LimitExceeded` arm of
    /// `FilterHandle::capture_failure_decision` to return
    /// a non-`Deny` decision makes the `LAST_SCREEN_DECISION` assertion below fail.
    #[tokio::test]
    async fn loop_level_native_limit_exceeded_denies_no_buffer_no_commit_no_receipt() {
        let rules =
            load_rules(1, 1, vec![serde_json::from_str(AUDIT_ANY_NATIVE_TRANSFER_RULE).unwrap()]);
        let recipients = [Address::repeat_byte(0xA1), Address::repeat_byte(0xA2)];
        let factory = Address::repeat_byte(0xF9);

        // ===== FAIL-CLOSED RUN — budget 1, two observations overflow at the second =====
        let filter = Arc::new(FilterHandle::for_test(
            FilterConfig { max_native_transfers_per_tx: 1, ..Default::default() },
            rules.clone(),
            Arc::new(SystemClock),
        ));
        let signer = crate::tests::funded_signer();
        let (ctx, mut state, candidate_hash, pooled) =
            native_limit_candidate_fixture(filter.clone(), &signer, factory, &recipients);
        let pool = testing_pool();
        let mock = MockTransaction::legacy()
            .with_sender(signer.address)
            .with_nonce(0)
            .with_gas_price(100)
            .with_hash(candidate_hash);
        pool.add_transaction(TransactionOrigin::External, mock).await.unwrap();
        assert!(pool.get(&candidate_hash).is_some(), "candidate is in the txpool before the loop");

        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };
        let before = state.basic(signer.address).expect("db read").expect("sender funded");
        let (nonce_before, balance_before) = (before.nonce, before.balance);

        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs = RecordingTxs { tx: Some(pooled), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(1);
        let result =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
        assert!(matches!(result, Ok(None)), "loop completes without cancellation: {result:?}");

        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            Some(Screen::Deny),
            "the real native LimitExceeded must fail closed to Screen::Deny on the candidate loop"
        );
        assert!(
            best_txs.marked.contains(&(signer.address, 0)),
            "the fail-closed candidate is mark_invalid'd by the loop"
        );
        assert!(
            pool.get(&candidate_hash).is_none(),
            "the fail-closed candidate is removed from the txpool"
        );
        assert!(info.executed_transactions.is_empty(), "fail-closed: no tx appended to the block");
        assert!(info.receipts.is_empty(), "fail-closed: no receipt pushed (commit skipped)");
        assert_eq!(info.cumulative_gas_used, 0, "fail-closed: no gas accounted (never committed)");
        let after = state.basic(signer.address).expect("db read").expect("sender present");
        assert_eq!(after.nonce, nonce_before, "fail-closed: sender nonce unchanged (no commit)");
        assert_eq!(after.balance, balance_before, "fail-closed: sender balance unchanged");
        assert_eq!(
            filter.buffered_len(),
            0,
            "fail-closed must not add a BufferPool entry (screen_tx skipped)"
        );
        assert!(
            filter.buffer_status(&candidate_hash).is_none(),
            "no BufferEntry may exist for the fail-closed candidate"
        );

        // ===== AT-LIMIT CONTROL — budget 2, the SAME two observations do NOT deny. Guards against
        // an off-by-one: without this control a deny-at-N implementation would also pass above. =====
        let filter2 = Arc::new(FilterHandle::for_test(
            FilterConfig { max_native_transfers_per_tx: 2, ..Default::default() },
            rules,
            Arc::new(SystemClock),
        ));
        let (ctx2, mut state2, candidate_hash2, pooled2) =
            native_limit_candidate_fixture(filter2.clone(), &signer, factory, &recipients);
        let pool2 = testing_pool();
        let mock2 = MockTransaction::legacy()
            .with_sender(signer.address)
            .with_nonce(0)
            .with_gas_price(100)
            .with_hash(candidate_hash2);
        pool2.add_transaction(TransactionOrigin::External, mock2).await.unwrap();

        LAST_SCREEN_DECISION.with(|d| *d.borrow_mut() = None);
        let mut best_txs2 = RecordingTxs { tx: Some(pooled2), marked: Vec::new() };
        let mut info2 = ExecutionInfo::with_capacity(1);
        let control =
            ctx2.execute_best_transactions(&mut info2, &mut state2, &mut best_txs2, &pool2, limits);
        assert!(matches!(control, Ok(None)), "control loop completes: {control:?}");
        assert_eq!(
            LAST_SCREEN_DECISION.with(|d| d.borrow().clone()),
            Some(Screen::AuditPending),
            "control: exactly N=2 observations under budget 2 must NOT deny"
        );
        assert_eq!(
            filter2.buffer_status(&candidate_hash2),
            Some(BufferStatus::NotSubmitted),
            "control: the at-limit candidate inserts a BufferPool entry"
        );
    }

    /// A one-shot-per-slot [`PayloadTransactions`] yielding candidates from a queue in order,
    /// recording every `mark_invalid`. Used by the "loop survives a deny" test below, which needs
    /// two DISTINCT candidates from the same `execute_best_transactions` call — `RecordingTxs`
    /// only ever yields one.
    struct QueuedTxs {
        queue: std::collections::VecDeque<OpPooledTransaction>,
        marked: Vec<(Address, u64)>,
    }
    impl PayloadTransactions for QueuedTxs {
        type Transaction = OpPooledTransaction;
        fn next(&mut self, _ctx: ()) -> Option<OpPooledTransaction> {
            self.queue.pop_front()
        }
        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.marked.push((sender, nonce));
        }
    }

    /// After a budget-overflow Deny the loop must keep going: the NEXT candidate in the same
    /// `execute_best_transactions` call is screened normally and buffers, proving capture state was
    /// reset and the deny is not sticky.
    #[tokio::test]
    async fn loop_level_native_limit_deny_does_not_poison_the_next_candidate() {
        let rules =
            load_rules(1, 1, vec![serde_json::from_str(AUDIT_ANY_NATIVE_TRANSFER_RULE).unwrap()]);
        let filter = Arc::new(FilterHandle::for_test(
            FilterConfig { max_native_transfers_per_tx: 1, ..Default::default() },
            rules,
            Arc::new(SystemClock),
        ));

        // Two DISTINCT senders AND two distinct factories, each at its own nonce 0: candidate #0's
        // deny path never commits state (the loop `continue`s before any nonce bump), so a
        // same-sender nonce 1 for #1 would be invalid against the real EVM/pool nonce sequencing.
        let ctx = build_ctx(filter.clone());
        let signer0 = crate::tests::funded_signer();
        let signer1 = crate::tests::builder_signer();
        let factory0 = Address::repeat_byte(0xF9); // #0: two transfers under budget 1 → overflow
        let factory1 = Address::repeat_byte(0xFA); // #1: one transfer, exactly at budget 1 → fits

        let candidate0 = OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(factory0),
            value: U256::ZERO,
            ..Default::default()
        });
        let recovered0 = signer0.sign_tx(candidate0).expect("sign candidate 0");
        let hash0: B256 = recovered0.tx_hash();
        let len0 = recovered0.encode_2718_len();
        let pooled0 = OpPooledTransaction::new(recovered0, len0);

        let candidate1 = OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(factory1),
            value: U256::ZERO,
            ..Default::default()
        });
        let recovered1 = signer1.sign_tx(candidate1).expect("sign candidate 1");
        let hash1: B256 = recovered1.tx_hash();
        let len1 = recovered1.encode_2718_len();
        let pooled1 = OpPooledTransaction::new(recovered1, len1);

        let mut cache = CacheDB::new(EmptyDB::default());
        cache.insert_account_info(
            signer0.address,
            AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
        );
        cache.insert_account_info(
            signer1.address,
            AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
        );
        cache.insert_account_info(
            factory0,
            AccountInfo {
                balance: U256::from(2u64),
                code: Some(Bytecode::new_raw(Bytes::from(native_transfers_code(&[
                    Address::repeat_byte(0xA1),
                    Address::repeat_byte(0xA2),
                ])))),
                ..Default::default()
            },
        );
        cache.insert_account_info(
            factory1,
            AccountInfo {
                balance: U256::from(1u64),
                code: Some(Bytecode::new_raw(Bytes::from(native_transfers_code(&[
                    Address::repeat_byte(0xA3),
                ])))),
                ..Default::default()
            },
        );
        let mut state = State::builder().with_database(cache).with_bundle_update().build();

        let pool = testing_pool();
        for (sender, mock_hash) in [(signer0.address, hash0), (signer1.address, hash1)] {
            let mock = MockTransaction::legacy()
                .with_sender(sender)
                .with_nonce(0)
                .with_gas_price(100)
                .with_hash(mock_hash);
            pool.add_transaction(TransactionOrigin::External, mock).await.unwrap();
        }

        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };
        let mut best_txs = QueuedTxs {
            queue: std::collections::VecDeque::from([pooled0, pooled1]),
            marked: Vec::new(),
        };
        let mut info = ExecutionInfo::with_capacity(2);
        let result =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
        assert!(matches!(result, Ok(None)), "loop completes without cancellation: {result:?}");

        assert!(best_txs.marked.contains(&(signer0.address, 0)), "candidate #0 is mark_invalid'd");
        assert!(
            filter.buffer_status(&hash0).is_none(),
            "candidate #0 (budget-overflow) must not buffer"
        );
        assert_eq!(
            filter.buffer_status(&hash1),
            Some(BufferStatus::NotSubmitted),
            "candidate #1, screened AFTER #0's deny, buffers normally — capture state was reset \
             and the deny did not poison the loop"
        );
        assert_eq!(filter.buffered_len(), 1, "exactly #1 occupies the pending buffer");
    }
}

#[cfg(test)]
mod bridge_intercept_tests {
    use alloy_primitives::{address, LogData};
    use xlayer_bridge_intercept::{
        intercept_bridge_transaction_if_need, BridgeInterceptConfig, BridgeInterceptError,
        BRIDGE_EVENT_SIGNATURE,
    };

    const BRIDGE: alloy_primitives::Address = address!("2a3dd3eb832af982ec71669e178424b10dca2ede");
    const TOKEN: alloy_primitives::Address = address!("75231f58b43240c9718dd58b4967c5114342a86c");
    const OTHER: alloy_primitives::Address = address!("1111111111111111111111111111111111111111");
    const SENDER: alloy_primitives::Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

    // Real mainnet BridgeEvent data — same constants as intercept crate tests.
    const DATA1: &str = "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
75231f58b43240c9718dd58b4967c5114342a86c\
0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000bf7624b8a72797fe35ba1505587fc8a39705740c\
000000000000000000000000000000000000000000000000008e1bc9bf040000\
00000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000001c97";

    fn make_bridge_log(addr: alloy_primitives::Address, data_hex: &str) -> alloy_primitives::Log {
        let data_bytes = alloy_primitives::hex::decode(data_hex).expect("valid hex");
        alloy_primitives::Log {
            address: addr,
            data: LogData::new(vec![BRIDGE_EVENT_SIGNATURE], data_bytes.into())
                .expect("valid log data"),
        }
    }

    /// Wildcard mode: any log from the bridge contract must block the transaction.
    /// This exercises the same code path used in `execute_best_transactions`.
    #[test]
    fn test_wildcard_blocks_bridge_tx() {
        let config = BridgeInterceptConfig {
            enabled: true,
            bridge_contract_address: BRIDGE,
            target_token_address: TOKEN,
            wildcard: true,
        };
        let log = make_bridge_log(BRIDGE, DATA1);
        let result = intercept_bridge_transaction_if_need(&[log], SENDER, &config);
        assert!(matches!(result, Err(BridgeInterceptError::WildcardBlock { .. })));
    }

    /// Specific-token mode: only the matching token triggers interception.
    #[test]
    fn test_specific_token_blocks_bridge_tx() {
        let config = BridgeInterceptConfig {
            enabled: true,
            bridge_contract_address: BRIDGE,
            target_token_address: TOKEN,
            wildcard: false,
        };
        let log = make_bridge_log(BRIDGE, DATA1);
        let result = intercept_bridge_transaction_if_need(&[log], SENDER, &config);
        assert!(matches!(result, Err(BridgeInterceptError::TargetTokenBlock { .. })));
    }

    /// A non-target token must not be blocked in specific-token mode.
    #[test]
    fn test_non_target_token_allowed() {
        let config = BridgeInterceptConfig {
            enabled: true,
            bridge_contract_address: BRIDGE,
            target_token_address: OTHER,
            wildcard: false,
        };
        let log = make_bridge_log(BRIDGE, DATA1);
        assert!(intercept_bridge_transaction_if_need(&[log], SENDER, &config).is_ok());
    }

    /// When the feature is disabled (default config), no transaction must be blocked —
    /// verifying that the hot path has zero overhead.
    #[test]
    fn test_disabled_config_allows_all() {
        let config = BridgeInterceptConfig::default();
        let log = make_bridge_log(BRIDGE, DATA1);
        assert!(intercept_bridge_transaction_if_need(&[log], SENDER, &config).is_ok());
    }
}
