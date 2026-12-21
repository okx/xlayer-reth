use reth::builder::components::PayloadServiceBuilder;
use reth_node_api::NodeTypes;
use reth_node_builder::{components::BasicPayloadServiceBuilder, BuilderContext};
use reth_optimism_evm::OpEvmConfig;
use reth_optimism_node::node::OpPayloadBuilder;
use reth_optimism_payload_builder::config::{OpDAConfig, OpGasLimitConfig};
use xlayer_bridge_intercept::BridgeInterceptConfig;
use xlayer_builder::{
    args::BuilderArgs,
    flashblocks::{BuilderConfig, FlashblocksServiceBuilder, SharedRcsFilterHandle},
    traits::{NodeBounds, PoolBounds},
};

/// Payload builder strategy for X Layer.
enum XLayerPayloadServiceBuilderInner {
    /// Uses [`FlashblocksServiceBuilder`] for sequencer nodes producing flashblocks.
    Flashblocks(Box<FlashblocksServiceBuilder>),
    /// Uses [`BasicPayloadServiceBuilder`] with [`OpPayloadBuilder`] for follower/RPC nodes.
    Default(BasicPayloadServiceBuilder<OpPayloadBuilder>),
}

/// The X Layer payload service builder that delegates to either [`FlashblocksServiceBuilder`]
/// or the default [`BasicPayloadServiceBuilder`].
pub struct XLayerPayloadServiceBuilder {
    builder: XLayerPayloadServiceBuilderInner,
    rcs_filter: Option<std::sync::Arc<SharedRcsFilterHandle>>,
}

impl XLayerPayloadServiceBuilder {
    pub fn new_with_rcs_filter(
        mut xlayer_builder_args: BuilderArgs,
        compute_pending_block: bool,
        rcs_filter: Option<std::sync::Arc<SharedRcsFilterHandle>>,
        da_config: OpDAConfig,
    ) -> eyre::Result<Self> {
        // The node owns this handle to subscribe independently to canonical engine events.
        // Avoid constructing a second filter handle from the same CLI args.
        xlayer_builder_args.rcs_filter.enabled = false;
        let mut result = Self::with_config(
            xlayer_builder_args,
            compute_pending_block,
            da_config,
            OpGasLimitConfig::default(),
        )?;
        result.rcs_filter = rcs_filter;
        Ok(result)
    }

    pub fn with_config(
        xlayer_builder_args: BuilderArgs,
        compute_pending_block: bool,
        da_config: OpDAConfig,
        gas_limit_config: OpGasLimitConfig,
    ) -> eyre::Result<Self> {
        gas_limit_config.set_gasless_block_gas_limit(
            xlayer_builder_args.gasless_block_gas_limit().unwrap_or(0),
        );
        let builder = if xlayer_builder_args.flashblocks.enabled {
            let mut builder_config = BuilderConfig::try_from(xlayer_builder_args)?;
            // Share the configuration updated by miner_setMaxDASize with the custom builder.
            builder_config.da_config = da_config;
            XLayerPayloadServiceBuilderInner::Flashblocks(Box::new(FlashblocksServiceBuilder {
                config: builder_config,
                bridge_intercept: Default::default(),
            }))
        } else {
            let payload_builder = OpPayloadBuilder::new(compute_pending_block)
                .with_da_config(da_config)
                .with_gas_limit_config(gas_limit_config);
            XLayerPayloadServiceBuilderInner::Default(BasicPayloadServiceBuilder::new(
                payload_builder,
            ))
        };

        Ok(Self { builder, rcs_filter: None })
    }

    /// Apply bridge intercept config to the flashblocks builder.
    pub fn with_bridge_config(mut self, config: BridgeInterceptConfig) -> Self {
        if let XLayerPayloadServiceBuilderInner::Flashblocks(ref mut fb) = self.builder {
            fb.with_bridge_intercept(config);
        }
        self
    }
}

impl<Node, Pool> PayloadServiceBuilder<Node, Pool, OpEvmConfig> for XLayerPayloadServiceBuilder
where
    Node: NodeBounds,
    Pool: PoolBounds,
{
    async fn spawn_payload_builder_service(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool,
        evm_config: OpEvmConfig,
    ) -> eyre::Result<reth_payload_builder::PayloadBuilderHandle<<Node::Types as NodeTypes>::Payload>>
    {
        match self.builder {
            XLayerPayloadServiceBuilderInner::Flashblocks(mut flashblocks_builder) => {
                if let Some(filter) = self.rcs_filter {
                    flashblocks_builder.config.rcs_filter = Some(filter);
                }
                // Use FlashblocksServiceBuilder
                flashblocks_builder.spawn_payload_builder_service(ctx, pool, evm_config).await
            }
            XLayerPayloadServiceBuilderInner::Default(basic_builder) => {
                // Use BasicPayloadServiceBuilder - it handles all the boilerplate!
                basic_builder.spawn_payload_builder_service(ctx, pool, evm_config).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flashblocks_builder_observes_shared_da_limits() {
        let mut args = BuilderArgs::default();
        args.flashblocks.enabled = true;
        let da_config = OpDAConfig::default();
        let service =
            XLayerPayloadServiceBuilder::new_with_rcs_filter(args, false, None, da_config.clone())
                .expect("create payload service");
        let XLayerPayloadServiceBuilderInner::Flashblocks(builder) = service.builder else {
            panic!("expected flashblocks builder");
        };

        // The miner RPC changes these same shared limits after the service is constructed.
        da_config.set_max_da_size(160_000, 2_600_000);
        assert_eq!(builder.config.da_config.max_da_tx_size(), Some(160_000));
        assert_eq!(builder.config.da_config.max_da_block_size(), Some(2_600_000));

        da_config.set_max_da_size(1_200, 1_300_000);
        assert_eq!(builder.config.da_config.max_da_tx_size(), Some(1_200));
        assert_eq!(builder.config.da_config.max_da_block_size(), Some(1_300_000));

        da_config.set_max_da_size(0, 0);
        assert_eq!(builder.config.da_config.max_da_tx_size(), None);
        assert_eq!(builder.config.da_config.max_da_block_size(), None);
    }
}
