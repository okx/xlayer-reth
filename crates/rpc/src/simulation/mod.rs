//! Explicit Flashblock selectors for simulation RPCs.
mod snapshot;

use crate::eth::FlashblocksBlockId;
use alloy_eips::{eip2930::AccessListResult, BlockId};
use alloy_primitives::{Bytes, U256};
use alloy_rpc_types_eth::{
    simulate::{SimulatePayload, SimulatedBlock},
    state::{EvmOverrides, StateOverride},
    BlockOverrides, Bundle, EthCallResponse, StateContext, TransactionIndex,
};
use alloy_rpc_types_trace::geth::{GethDebugTracingCallOptions, GethTrace};
use jsonrpsee::{
    core::{async_trait, RpcResult},
    proc_macros::rpc,
};
use op_alloy_network::Optimism;
use reth_optimism_flashblocks::PendingBlockRx;
use reth_optimism_primitives::OpPrimitives;
use reth_rpc::DebugApi;
use reth_rpc_eth_api::{helpers::EthCall, types::RpcTxReq, RpcBlock};
use reth_rpc_server_types::result::internal_rpc_err;
use snapshot::{Backend, Snapshot};

type Request = RpcTxReq<Optimism>;
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulationStateContext {
    block_number: Option<FlashblocksBlockId>,
    transaction_index: Option<TransactionIndex>,
}

#[rpc(server, namespace = "eth")]
pub trait SimulationEth {
    #[method(name = "call")]
    async fn call(
        &self,
        request: Request,
        block_number: Option<FlashblocksBlockId>,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> RpcResult<Bytes>;
    #[method(name = "estimateGas")]
    async fn estimate_gas(
        &self,
        request: Request,
        block_number: Option<FlashblocksBlockId>,
        state_override: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> RpcResult<U256>;
    #[method(name = "createAccessList")]
    async fn create_access_list(
        &self,
        request: Request,
        block_number: Option<FlashblocksBlockId>,
        state_override: Option<StateOverride>,
    ) -> RpcResult<AccessListResult>;
    #[method(name = "simulateV1")]
    async fn simulate_v1(
        &self,
        opts: SimulatePayload<Request>,
        block_number: Option<FlashblocksBlockId>,
    ) -> RpcResult<Vec<SimulatedBlock<RpcBlock<Optimism>>>>;
    #[method(name = "callMany")]
    async fn call_many(
        &self,
        bundles: Vec<Bundle<Request>>,
        state_context: Option<SimulationStateContext>,
        state_override: Option<StateOverride>,
    ) -> RpcResult<Vec<Vec<EthCallResponse>>>;
}
#[rpc(server, namespace = "debug")]
pub trait SimulationDebug {
    #[method(name = "traceCall")]
    async fn trace_call(
        &self,
        request: Request,
        block_id: Option<FlashblocksBlockId>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<GethTrace>;
}

#[derive(Clone)]
pub struct SimulationRpc<A: reth_rpc_eth_api::RpcNodeCore> {
    api: A,
    frames: Option<PendingBlockRx<OpPrimitives>>,
    debug: DebugApi<A>,
}
impl<A: reth_rpc_eth_api::RpcNodeCore> SimulationRpc<A> {
    pub fn new(api: A, frames: Option<PendingBlockRx<OpPrimitives>>, debug: DebugApi<A>) -> Self {
        Self { api, frames, debug }
    }
}
fn snapshot<A: Backend>(rpc: &SimulationRpc<A>) -> RpcResult<Snapshot<A>> {
    let fb = rpc
        .frames
        .as_ref()
        .and_then(|rx| rx.borrow().clone())
        .ok_or_else(|| internal_rpc_err("no executed flashblock available"))?;
    Ok(Snapshot { api: rpc.api.clone(), fb })
}

// Pin each flashblock request to a single executed block hash. Standard selectors
// continue to use the node's original backend, including an explicit pending.
macro_rules! dispatch {
    ($this:expr,$tag:expr,|$api:ident,$id:ident| $call:expr) => {
        match $tag {
            Some(FlashblocksBlockId::Flashblocks) => {
                let $api = &snapshot($this)?;
                let $id = Some(BlockId::hash($api.fb.block().hash()));
                Ok($call.await?)
            }
            standard => {
                let $api = &$this.api;
                let $id = standard.and_then(|t| match t {
                    FlashblocksBlockId::Standard(id) => Some(id),
                    _ => None,
                });
                Ok($call.await?)
            }
        }
    };
}
#[async_trait]
impl<A: Backend> SimulationEthServer for SimulationRpc<A> {
    async fn call(
        &self,
        request: Request,
        block_number: Option<FlashblocksBlockId>,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> RpcResult<Bytes> {
        dispatch!(self, block_number, |api, id| EthCall::call(
            api,
            request,
            id,
            EvmOverrides::new(state_overrides, block_overrides)
        ))
    }
    async fn estimate_gas(
        &self,
        request: Request,
        block_number: Option<FlashblocksBlockId>,
        state_override: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> RpcResult<U256> {
        dispatch!(self, block_number, |api, id| EthCall::estimate_gas_at(
            api,
            request,
            id.unwrap_or_default(),
            EvmOverrides::new(state_override, block_overrides)
        ))
    }
    async fn create_access_list(
        &self,
        request: Request,
        block_number: Option<FlashblocksBlockId>,
        state_override: Option<StateOverride>,
    ) -> RpcResult<AccessListResult> {
        dispatch!(self, block_number, |api, id| EthCall::create_access_list_at(
            api,
            request,
            id,
            state_override
        ))
    }
    async fn simulate_v1(
        &self,
        opts: SimulatePayload<Request>,
        block_number: Option<FlashblocksBlockId>,
    ) -> RpcResult<Vec<SimulatedBlock<RpcBlock<Optimism>>>> {
        let _permit = self.api.tracing_task_guard().clone().acquire_owned().await;
        dispatch!(self, block_number, |api, id| EthCall::simulate_v1(api, opts, id))
    }
    async fn call_many(
        &self,
        bundles: Vec<Bundle<Request>>,
        state_context: Option<SimulationStateContext>,
        state_override: Option<StateOverride>,
    ) -> RpcResult<Vec<Vec<EthCallResponse>>> {
        let ctx = state_context.unwrap_or_default();
        dispatch!(self, ctx.block_number, |api, id| EthCall::call_many(
            api,
            bundles,
            Some(StateContext { block_number: id, transaction_index: ctx.transaction_index }),
            state_override
        ))
    }
}
#[async_trait]
impl<A: Backend> SimulationDebugServer for SimulationRpc<A> {
    async fn trace_call(
        &self,
        request: Request,
        block_id: Option<FlashblocksBlockId>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<GethTrace> {
        let guard = self.api.tracing_task_guard().clone();
        let _permit = guard.clone().acquire_owned().await;
        let opts = opts.unwrap_or_default();
        match block_id {
            Some(FlashblocksBlockId::Flashblocks) => {
                let snapshot = snapshot(self)?;
                let id = BlockId::hash(snapshot.fb.block().hash());
                let debug = DebugApi::new(
                    snapshot,
                    guard,
                    self.api.io_task_spawner(),
                    futures::stream::empty(),
                );
                Ok(debug.debug_trace_call(request, Some(id), opts).await?)
            }
            Some(FlashblocksBlockId::Standard(id)) => {
                Ok(self.debug.debug_trace_call(request, Some(id), opts).await?)
            }
            None => Ok(self.debug.debug_trace_call(request, None, opts).await?),
        }
    }
}
