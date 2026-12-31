//! Request-local backend for simulations against one executed Flashblock.
use alloy_eips::BlockId;
use op_alloy_network::Optimism;
use reth_chain_state::BlockState;
use reth_evm::{Database, EvmEnvFor, HaltReasonFor, InspectorFor, TxEnvFor};
use reth_optimism_flashblocks::PendingFlashBlock;
use reth_optimism_primitives::{OpBlock, OpPrimitives};
use reth_optimism_rpc::OpEthApiError;
use reth_primitives_traits::RecoveredBlock;
use reth_revm::db::bal::EvmDatabaseError;
use reth_rpc_eth_api::{
    helpers::{
        bal::GetBlockAccessList, estimate::EstimateCall, pending_block::PendingEnvBuilder, Call,
        EthCall, LoadBlock, LoadPendingBlock, LoadState, LoadTransaction, SpawnBlocking, Trace,
        TraceExt,
    },
    EthApiTypes, RpcNodeCore, RpcNodeCoreExt,
};
use reth_rpc_eth_types::{builder::config::PendingBlockKind, EthStateCache, PendingBlock};
use reth_storage_api::{errors::ProviderError, StateProviderBox, StateProviderFactory};
use reth_tasks::{
    pool::{BlockingTaskGuard, BlockingTaskPool},
    Runtime,
};
use revm::context_interface::result::ResultAndState;
use std::sync::Arc;
use tokio::sync::{Mutex, Semaphore};

pub(super) trait Backend:
    EthCall<Primitives = OpPrimitives, NetworkTypes = Optimism, Error = OpEthApiError> + TraceExt
{
}
impl<A> Backend for A where
    A: EthCall<Primitives = OpPrimitives, NetworkTypes = Optimism, Error = OpEthApiError>
        + TraceExt
{
}

#[derive(Clone)]
pub(super) struct Snapshot<A> {
    pub(super) api: A,
    pub(super) fb: PendingFlashBlock<OpPrimitives>,
}
impl<A: Backend> RpcNodeCore for Snapshot<A> {
    type Primitives = OpPrimitives;
    type Provider = A::Provider;
    type Pool = A::Pool;
    type Network = A::Network;
    type Evm = A::Evm;
    fn provider(&self) -> &Self::Provider {
        self.api.provider()
    }
    fn pool(&self) -> &Self::Pool {
        self.api.pool()
    }
    fn network(&self) -> &Self::Network {
        self.api.network()
    }
    fn evm_config(&self) -> &Self::Evm {
        self.api.evm_config()
    }
}
impl<A: Backend> EthApiTypes for Snapshot<A> {
    type Error = OpEthApiError;
    type NetworkTypes = Optimism;
    type RpcConvert = A::RpcConvert;
    fn converter(&self) -> &Self::RpcConvert {
        self.api.converter()
    }
}
impl<A: Backend> RpcNodeCoreExt for Snapshot<A> {
    fn cache(&self) -> &EthStateCache<OpPrimitives> {
        self.api.cache()
    }
}
impl<A: Backend> SpawnBlocking for Snapshot<A> {
    fn io_task_spawner(&self) -> &Runtime {
        self.api.io_task_spawner()
    }
    fn tracing_task_pool(&self) -> &BlockingTaskPool {
        self.api.tracing_task_pool()
    }
    fn tracing_task_guard(&self) -> &BlockingTaskGuard {
        self.api.tracing_task_guard()
    }
    fn blocking_io_task_guard(&self) -> &Arc<Semaphore> {
        self.api.blocking_io_task_guard()
    }
}
impl<A: Backend> LoadPendingBlock for Snapshot<A> {
    fn pending_block(&self) -> &Mutex<Option<PendingBlock<OpPrimitives>>> {
        self.api.pending_block()
    }
    fn pending_env_builder(&self) -> &dyn PendingEnvBuilder<Self::Evm> {
        self.api.pending_env_builder()
    }
    fn pending_block_kind(&self) -> PendingBlockKind {
        self.api.pending_block_kind()
    }
}
impl<A: Backend> LoadState for Snapshot<A> {
    async fn evm_env_at(
        &self,
        at: BlockId,
    ) -> Result<(EvmEnvFor<Self::Evm>, BlockId), Self::Error> {
        if at == BlockId::hash(self.fb.block().hash()) {
            return Ok((self.api.evm_env_for_header(self.fb.block().sealed_header())?, at));
        }
        self.api.evm_env_at(at).await
    }
    async fn state_at_block_id(&self, at: BlockId) -> Result<StateProviderBox, Self::Error> {
        if at == BlockId::hash(self.fb.block().hash()) {
            let anchor = self.provider().history_by_block_hash(self.fb.canonical_anchor_hash)?;
            return Ok(Box::new(BlockState::from(self.fb.pending.clone()).state_provider(anchor)));
        }
        self.api.state_at_block_id(at).await
    }
}
impl<A: Backend> LoadBlock for Snapshot<A> {
    async fn recovered_block(
        &self,
        at: BlockId,
    ) -> Result<Option<Arc<RecoveredBlock<OpBlock>>>, Self::Error> {
        if at == BlockId::hash(self.fb.block().hash()) {
            return Ok(Some(self.fb.block().clone()));
        }
        self.api.recovered_block(at).await
    }
}
impl<A: Backend> Call for Snapshot<A> {
    fn replay_transactions_until<'a, DB, I>(
        &self,
        db: &mut DB,
        evm_env: EvmEnvFor<Self::Evm>,
        transactions: I,
        target_tx_hash: alloy_primitives::B256,
    ) -> Result<usize, Self::Error>
    where
        DB: Database<Error = EvmDatabaseError<ProviderError>>
            + revm::DatabaseCommit
            + core::fmt::Debug,
        I: IntoIterator<
            Item = reth_primitives_traits::Recovered<
                &'a reth_storage_api::ProviderTx<Self::Provider>,
            >,
        >,
    {
        self.api.replay_transactions_until(db, evm_env, transactions, target_tx_hash)
    }
    fn call_gas_limit(&self) -> u64 {
        self.api.call_gas_limit()
    }
    fn max_simulate_blocks(&self) -> u64 {
        self.api.max_simulate_blocks()
    }
    fn compute_state_root_for_eth_simulate(&self) -> bool {
        self.api.compute_state_root_for_eth_simulate()
    }
    fn evm_memory_limit(&self) -> u64 {
        self.api.evm_memory_limit()
    }
    fn transact<DB>(
        &self,
        db: DB,
        env: EvmEnvFor<Self::Evm>,
        tx: TxEnvFor<Self::Evm>,
    ) -> Result<ResultAndState<HaltReasonFor<Self::Evm>>, Self::Error>
    where
        DB: Database<Error = EvmDatabaseError<ProviderError>> + std::fmt::Debug,
    {
        self.api.transact(db, env, tx)
    }
}
impl<A: Backend> Trace for Snapshot<A> {
    fn inspect<DB, I>(
        &self,
        db: DB,
        env: EvmEnvFor<Self::Evm>,
        tx: TxEnvFor<Self::Evm>,
        inspector: I,
    ) -> Result<ResultAndState<HaltReasonFor<Self::Evm>>, Self::Error>
    where
        DB: Database<Error = EvmDatabaseError<ProviderError>>,
        I: InspectorFor<Self::Evm, DB>,
    {
        self.api.inspect(db, env, tx, inspector)
    }
}
impl<A: Backend> EstimateCall for Snapshot<A> {}
impl<A: Backend> EthCall for Snapshot<A> {}
impl<A: Backend> LoadTransaction for Snapshot<A> {}
impl<A: Backend> GetBlockAccessList for Snapshot<A> {}
