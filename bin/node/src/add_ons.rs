//! X Layer node add-ons.
//!
//! op-reth dropped `OpAddOns::with_rpc_middleware` (its RPC middleware type is now fixed to
//! `Identity`), but X Layer routes pre-migration requests to the legacy chain through an RPC
//! middleware ([`xlayer_legacy_rpc::layer::LegacyRpcRouterLayer`]). [`XLayerAddOns`] takes the
//! configured parts of an [`OpAddOns`] and launches them exactly like
//! `<OpAddOns as NodeAddOns>::launch_add_ons` does, with the X Layer middleware applied first.
//!
//! UPSTREAM-MIRROR(copy): okx/optimism@fe438fe8 `reth_optimism_node::OpAddOns::launch_add_ons`
//! (`rust/op-reth/crates/node/src/node.rs`). Re-check this file whenever deps/optimism moves.

use reth::providers::CanonStateSubscriptions as _;
use reth::rpc::api::eth::helpers::config::EthConfigHandler;
use reth_chainspec::ChainSpecProvider as _;
use reth_node_api::{AddOnsContext, FullNodeComponents, NodeAddOns};
use reth_node_builder::rpc::{
    BasicEngineValidatorBuilder, EngineValidatorAddOn, EngineValidatorBuilder, EthApiBuilder,
    Identity, RethRpcAddOns, RethRpcMiddleware, RpcAddOns, RpcHandle, RpcHooks, RpcModuleContainer,
};
use reth_node_core::args::RpcStateCacheArgs;
use reth_optimism_chainspec::OpHardfork;
use reth_optimism_evm::{ConfigurePostExecEvm, OpNextBlockEnvAttributes};
use reth_optimism_forks::OpHardforks as _;
use reth_optimism_node::{
    maintain_chain_head_metrics, OpAddOns, OpEngineApiBuilder, OpEngineValidatorBuilder,
    OpNodeTypes,
};
use reth_optimism_payload_builder::config::{OpDAConfig, OpGasLimitConfig, OperatorSdmOptIn};
use reth_optimism_primitives::{OpPrimitives, OpTransactionSigned};
use reth_optimism_rpc::{
    eth::{
        capabilities::{OpEthCapabilities, OpEthCapabilitiesApiServer},
        ext::OpEthExtApi,
    },
    historical::{HistoricalRpc, HistoricalRpcClient},
    miner::{MinerApiExtServer, OpMinerExtApi},
    sdm_admin::{OpSdmAdminApi, SdmAdminApiServer},
    witness::{DebugExecutionWitnessApiServer, OpDebugPostExecApiServer, OpDebugWitnessApi},
    OpEthApiBuilder, SequencerClient,
};
use reth_optimism_txpool::OpPooledTx;
use reth_rpc_api::{DebugApiServer, EthConfigApiServer, L2EthApiExtServer};
use reth_rpc_builder::{auth::AuthRpcModule, TransportRpcModules};
use reth_rpc_server_types::RethRpcModule;
use reth_transaction_pool::TransactionPool;
use tracing::{debug, info};

/// The upstream RPC add-ons of an OP node, with a configurable RPC middleware.
type XLayerRpcAddOns<N, M> = RpcAddOns<
    N,
    OpEthApiBuilder,
    OpEngineValidatorBuilder,
    OpEngineApiBuilder,
    BasicEngineValidatorBuilder<OpEngineValidatorBuilder>,
    M,
>;

/// [`OpAddOns`] with a configurable RPC middleware.
#[derive(Debug)]
pub struct XLayerAddOns<N, M = Identity>
where
    N: FullNodeComponents,
    OpEthApiBuilder: EthApiBuilder<N>,
{
    rpc_add_ons: XLayerRpcAddOns<N, M>,
    da_config: OpDAConfig,
    gas_limit_config: OpGasLimitConfig,
    operator_sdm_opt_in: OperatorSdmOptIn,
    sequencer_url: Option<String>,
    sequencer_headers: Vec<String>,
    historical_rpc: Option<String>,
    enable_tx_conditional: bool,
}

impl<N> XLayerAddOns<N>
where
    N: FullNodeComponents,
    OpEthApiBuilder: EthApiBuilder<N>,
{
    /// Wraps configured [`OpAddOns`].
    ///
    /// `enable_tx_conditional` must be the value the [`OpAddOns`] were built with (it is not
    /// readable from them), i.e. `RollupArgs::enable_tx_conditional`.
    pub fn new(add_ons: OpAddOns<N>, enable_tx_conditional: bool) -> Self {
        let OpAddOns {
            rpc_add_ons,
            da_config,
            gas_limit_config,
            operator_sdm_opt_in,
            sequencer_url,
            sequencer_headers,
            historical_rpc,
            ..
        } = add_ons;
        Self {
            rpc_add_ons,
            da_config,
            gas_limit_config,
            operator_sdm_opt_in,
            sequencer_url,
            sequencer_headers,
            historical_rpc,
            enable_tx_conditional,
        }
    }
}

impl<N, M> XLayerAddOns<N, M>
where
    N: FullNodeComponents,
    OpEthApiBuilder: EthApiBuilder<N>,
{
    /// Configures the RPC middleware applied to all RPC requests across HTTP, `WebSocket` and IPC.
    ///
    /// See also [`RpcAddOns::with_rpc_middleware`].
    pub fn with_rpc_middleware<T>(self, rpc_middleware: T) -> XLayerAddOns<N, T> {
        let Self {
            rpc_add_ons,
            da_config,
            gas_limit_config,
            operator_sdm_opt_in,
            sequencer_url,
            sequencer_headers,
            historical_rpc,
            enable_tx_conditional,
        } = self;
        XLayerAddOns {
            rpc_add_ons: rpc_add_ons.with_rpc_middleware(rpc_middleware),
            da_config,
            gas_limit_config,
            operator_sdm_opt_in,
            sequencer_url,
            sequencer_headers,
            historical_rpc,
            enable_tx_conditional,
        }
    }
}

/// RPC methods an OP node does not serve, on any transport.
///
/// UPSTREAM-MIRROR(copy): okx/optimism@fe438fe8 `reth_optimism_node::node::UNSERVED_RPC_METHODS`
const UNSERVED_RPC_METHODS: &[&str] = &[
    "eth_getMultiProof",
    "eth_getBlockAccessListByBlockHash",
    "eth_getBlockAccessListByBlockNumber",
    "eth_getBlockAccessList",
    "eth_getBlockAccessListRaw",
    "debug_getRawBlockAccessList",
];

/// Rejects the RPC cache options that compute EIP-7928 block access lists by re-executing blocks.
///
/// UPSTREAM-MIRROR(copy): okx/optimism@fe438fe8 `reth_optimism_node::node::ensure_no_computed_bals`
fn ensure_no_computed_bals(cache: &RpcStateCacheArgs) -> eyre::Result<()> {
    eyre::ensure!(
        cache.prewarm_bals.is_none(),
        "--rpc-cache.prewarm-bals is not supported on OP chains: OP blocks carry no EIP-7928 block access lists"
    );
    eyre::ensure!(
        !cache.cache_computed_bals,
        "--rpc-cache.cache-computed-bals is not supported on OP chains: OP blocks carry no EIP-7928 block access lists"
    );
    Ok(())
}

/// Removes [`UNSERVED_RPC_METHODS`] from the http/ws/ipc modules and from the auth module.
fn remove_unserved_rpc_methods(modules: &mut TransportRpcModules, auth_module: &mut AuthRpcModule) {
    for &method in UNSERVED_RPC_METHODS {
        modules.remove_method_from_configured(method);
        auth_module.remove_auth_method(method);
    }
}

impl<N, M> NodeAddOns<N> for XLayerAddOns<N, M>
where
    N: FullNodeComponents<
        Types: OpNodeTypes,
        Evm: ConfigurePostExecEvm<
            Primitives = OpPrimitives,
            NextBlockEnvCtx = OpNextBlockEnvAttributes,
        >,
        Pool: TransactionPool<Transaction: OpPooledTx<Consensus = OpTransactionSigned>>,
    >,
    OpEthApiBuilder: EthApiBuilder<N>,
    BasicEngineValidatorBuilder<OpEngineValidatorBuilder>: EngineValidatorBuilder<N>,
    M: RethRpcMiddleware,
{
    type Handle = RpcHandle<N, <OpEthApiBuilder as EthApiBuilder<N>>::EthApi>;

    async fn launch_add_ons(self, ctx: AddOnsContext<'_, N>) -> eyre::Result<Self::Handle> {
        ensure_no_computed_bals(&ctx.config.rpc.rpc_state_cache)?;

        let Self {
            rpc_add_ons,
            da_config,
            gas_limit_config,
            operator_sdm_opt_in,
            sequencer_url,
            sequencer_headers,
            enable_tx_conditional,
            historical_rpc,
        } = self;

        // Publish gas and fee metrics for the canonical head.
        ctx.node.task_executor().spawn_critical_task(
            "op chain head metrics",
            maintain_chain_head_metrics(ctx.node.provider().canonical_state_stream()),
        );

        let eth_config =
            EthConfigHandler::new(ctx.node.provider().clone(), ctx.node.evm_config().clone());

        let bedrock_block = ctx
            .node
            .provider()
            .chain_spec()
            .op_fork_activation(OpHardfork::Bedrock)
            .block_number()
            .unwrap_or_default();

        let maybe_pre_bedrock_historical_rpc = match historical_rpc {
            Some(historical_rpc) if bedrock_block > 0 => {
                info!(target: "reth::cli", %bedrock_block, ?historical_rpc, "Using historical RPC endpoint pre bedrock");
                let provider = ctx.node.provider().clone();
                let client = HistoricalRpcClient::new(&historical_rpc)?;
                Some(HistoricalRpc::new(provider, client, bedrock_block))
            }
            _ => None,
        };

        // X Layer: the configured middleware (legacy RPC routing) stays the outermost layer, as it
        // was when it was installed through `OpAddOns::with_rpc_middleware`.
        let rpc_add_ons = rpc_add_ons.option_layer_rpc_middleware(maybe_pre_bedrock_historical_rpc);

        let builder = reth_optimism_payload_builder::OpPayloadBuilder::new(
            ctx.node.pool().clone(),
            ctx.node.provider().clone(),
            ctx.node.evm_config().clone(),
        );
        // install additional OP specific rpc methods
        let debug_ext = OpDebugWitnessApi::new(
            ctx.node.provider().clone(),
            ctx.node.task_executor().clone(),
            builder,
            ctx.node.evm_config().clone(),
        );
        let miner_ext = OpMinerExtApi::new(da_config, gas_limit_config);

        let sdm_admin_ext =
            OpSdmAdminApi::new(operator_sdm_opt_in, ctx.node.provider().chain_spec());

        let sequencer_client = if let Some(url) = sequencer_url {
            Some(SequencerClient::new_with_headers(url, sequencer_headers).await?)
        } else {
            None
        };

        let tx_conditional_ext: OpEthExtApi<N::Pool, N::Provider> = OpEthExtApi::new(
            sequencer_client,
            ctx.node.pool().clone(),
            ctx.node.provider().clone(),
        );

        rpc_add_ons
            .launch_add_ons_with(ctx, move |container| {
                let RpcModuleContainer { modules, auth_module, registry } = container;

                modules.merge_if_module_configured(RethRpcModule::Eth, eth_config.into_rpc())?;
                // replaces upstream's `eth_capabilities`
                modules.add_or_replace_if_module_configured(
                    RethRpcModule::Eth,
                    OpEthCapabilities::new(registry.eth_api().clone(), bedrock_block).into_rpc(),
                )?;

                debug!(target: "reth::cli", "Installing debug payload witness rpc endpoint");
                modules.merge_if_module_configured(
                    RethRpcModule::Debug,
                    DebugExecutionWitnessApiServer::into_rpc(debug_ext.clone()),
                )?;
                modules.merge_if_module_configured(
                    RethRpcModule::Debug,
                    OpDebugPostExecApiServer::into_rpc(debug_ext.clone()),
                )?;

                // extend the miner namespace if configured in the regular http server
                modules.add_or_replace_if_module_configured(
                    RethRpcModule::Miner,
                    miner_ext.clone().into_rpc(),
                )?;

                // install the miner extension in the authenticated if configured
                if modules.module_config().contains_any(&RethRpcModule::Miner) {
                    debug!(target: "reth::cli", "Installing miner DA rpc endpoint");
                    auth_module.merge_auth_methods(miner_ext.into_rpc())?;
                }

                modules.add_or_replace_if_module_configured(
                    RethRpcModule::Admin,
                    sdm_admin_ext.clone().into_rpc(),
                )?;
                if modules.module_config().contains_any(&RethRpcModule::Admin) {
                    debug!(target: "reth::cli", "Installing admin SDM opt-in rpc endpoint");
                    auth_module.merge_auth_methods(sdm_admin_ext.into_rpc())?;
                }

                // install the debug namespace in the authenticated if configured
                if modules.module_config().contains_any(&RethRpcModule::Debug) {
                    debug!(target: "reth::cli", "Installing debug rpc endpoint");
                    auth_module.merge_auth_methods(registry.debug_api().into_rpc())?;
                }

                if enable_tx_conditional {
                    // extend the eth namespace if configured in the regular http server
                    modules.merge_if_module_configured(
                        RethRpcModule::Eth,
                        tx_conditional_ext.into_rpc(),
                    )?;
                }

                // Runs before the `extend_rpc_modules` hooks, so a method an override there
                // re-declares is put back and stays served.
                remove_unserved_rpc_methods(modules, auth_module);

                Ok(())
            })
            .await
    }
}

impl<N, M> RethRpcAddOns<N> for XLayerAddOns<N, M>
where
    N: FullNodeComponents<
        Types: OpNodeTypes,
        Evm: ConfigurePostExecEvm<
            Primitives = OpPrimitives,
            NextBlockEnvCtx = OpNextBlockEnvAttributes,
        >,
        Pool: TransactionPool<Transaction: OpPooledTx<Consensus = OpTransactionSigned>>,
    >,
    OpEthApiBuilder: EthApiBuilder<N>,
    BasicEngineValidatorBuilder<OpEngineValidatorBuilder>: EngineValidatorBuilder<N>,
    M: RethRpcMiddleware,
{
    type EthApi = <OpEthApiBuilder as EthApiBuilder<N>>::EthApi;

    fn hooks_mut(&mut self) -> &mut RpcHooks<N, Self::EthApi> {
        self.rpc_add_ons.hooks_mut()
    }
}

impl<N, M> EngineValidatorAddOn<N> for XLayerAddOns<N, M>
where
    N: FullNodeComponents<Types: OpNodeTypes>,
    OpEthApiBuilder: EthApiBuilder<N>,
    BasicEngineValidatorBuilder<OpEngineValidatorBuilder>: EngineValidatorBuilder<N>,
    M: Send,
{
    type ValidatorBuilder = BasicEngineValidatorBuilder<OpEngineValidatorBuilder>;

    fn engine_validator_builder(&self) -> Self::ValidatorBuilder {
        EngineValidatorAddOn::engine_validator_builder(&self.rpc_add_ons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computed_bal_cache_options_are_rejected() {
        assert!(ensure_no_computed_bals(&RpcStateCacheArgs::default()).is_ok());

        let prewarm =
            RpcStateCacheArgs { prewarm_bals: Some(Default::default()), ..Default::default() };
        assert!(ensure_no_computed_bals(&prewarm).is_err());

        let cache = RpcStateCacheArgs { cache_computed_bals: true, ..Default::default() };
        assert!(ensure_no_computed_bals(&cache).is_err());
    }
}
