//! X Layer raw transaction policy and flashblocks-aware nonce overrides.
//!
//! Adds a `"flashblocks"` pseudo-tag to `eth_getTransactionCount` that returns
//! the account nonce as executed by the most recent flashblock, WITHOUT the
//! mempool overlay that the standard `"pending"` tag applies. Every other block
//! parameter is delegated unchanged to the upstream `EthApiServer` default.

use alloy_consensus::BlockHeader;
use alloy_eips::{eip2718::WithEncoded, BlockId};
use alloy_primitives::{Address, Bytes, B256, U256};
use jsonrpsee::{
    core::{async_trait, RpcResult},
    proc_macros::rpc,
};
use op_alloy_network::Optimism;
use op_revm::{
    transaction::OpTxTr,
    xlayer_config::{
        FEATURE_EOA_SIGN_POLICY, XLAYER_DEVNET_CHAIN_ID, XLAYER_MAINNET_CHAIN_ID,
        XLAYER_TESTNET_CHAIN_ID,
    },
    xlayer_eoa_policy::eoa_sign_disabled_at,
};
use reth_chain_state::BlockState;
use reth_evm::TxEnvFor;
use reth_optimism_evm::OpTxEnv;
use reth_optimism_primitives::OpPrimitives;
use reth_optimism_rpc::{OpEthApi, OpEthApiError};
use reth_revm::database::StateProviderDatabase;
use reth_rpc_eth_api::{
    helpers::{EthApiSpec, EthTransactions, SpawnBlocking},
    EthApiServer, FromEvmError, RpcConvert, RpcNodeCore,
};
use reth_rpc_eth_types::{utils::recover_raw_transaction, EthApiError};
use reth_rpc_server_types::result::{internal_rpc_err, ToRpcResult};
use reth_storage_api::{BlockNumReader, StateProvider, StateProviderFactory};
use reth_transaction_pool::{PoolPooledTx, TransactionOrigin};
use revm::{context::result::EVMError, context_interface::JournalTr, Journal, JournalEntry};
use tracing::warn;

/// Block tag accepted by flashblocks-aware RPC methods: either a standard
/// [`BlockId`], or the flashblocks-only pseudo-tag that returns the nonce/state
/// as executed by flashblocks so far, without overlaying mempool-pending txs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashblocksBlockId {
    /// Any standard block id/tag (`latest`, `pending`, number, hash, ...).
    Standard(BlockId),
    /// Executed-by-flashblocks state, no mempool overlay.
    Flashblocks,
}

/// The literal block-parameter string that selects the flashblocks-executed state.
const FLASHBLOCKS_TAG: &str = "flashblocks";

impl<'de> serde::Deserialize<'de> for FlashblocksBlockId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Peek the raw JSON value: the exact string `"flashblocks"` selects the
        // flashblocks pseudo-tag; anything else defers to the standard `BlockId`
        // deserializer (which rejects unknown strings as invalid params).
        let value = serde_json::Value::deserialize(deserializer)?;
        if value.as_str() == Some(FLASHBLOCKS_TAG) {
            return Ok(Self::Flashblocks);
        }
        BlockId::deserialize(value).map(Self::Standard).map_err(serde::de::Error::custom)
    }
}

/// X Layer overrides for transaction submission and flashblocks-aware nonce queries.
#[rpc(server, namespace = "eth")]
pub trait FlashblocksEthApiOverride {
    /// Reject disabled ECC senders before broadcasting or forwarding the transaction.
    #[method(name = "sendRawTransaction")]
    async fn send_raw_transaction(&self, tx: Bytes) -> RpcResult<B256>;

    /// Returns the number of transactions sent from `address` at the given block
    /// parameter, honouring the flashblocks-only `"flashblocks"` tag.
    #[method(name = "getTransactionCount")]
    async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<FlashblocksBlockId>,
    ) -> RpcResult<U256>;
}

/// Wraps [`OpEthApi`] to access chain state and delegate standard RPC behavior.
pub struct FlashblocksEthApiExt<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    eth_api: OpEthApi<N, Rpc>,
}

impl<N, Rpc> FlashblocksEthApiExt<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    /// Creates a new override wrapping the given [`OpEthApi`].
    pub fn new(eth_api: OpEthApi<N, Rpc>) -> Self {
        Self { eth_api }
    }
}

#[async_trait]
impl<N, Rpc> FlashblocksEthApiOverrideServer for FlashblocksEthApiExt<N, Rpc>
where
    N: RpcNodeCore<Primitives = OpPrimitives>,
    Rpc: RpcConvert<
        Network = Optimism,
        Primitives = N::Primitives,
        Error = OpEthApiError,
        Evm = N::Evm,
    >,
    OpEthApiError: FromEvmError<N::Evm>,
    TxEnvFor<N::Evm>: OpTxTr + OpTxEnv,
    OpEthApi<N, Rpc>: RpcNodeCore<Primitives = OpPrimitives> + Send + Sync + 'static,
{
    async fn send_raw_transaction(&self, tx: Bytes) -> RpcResult<B256> {
        // The OP pooled envelopes (legacy, 2930, 1559 and 7702) all use an ECC
        // outer signature. Check only its signer, never a 7702 authority or calldata.
        let recovered =
            recover_raw_transaction::<PoolPooledTx<<OpEthApi<N, Rpc> as RpcNodeCore>::Pool>>(&tx)?;
        let sender = recovered.signer();
        let chain_id = EthApiSpec::chain_id(&self.eth_api).to::<u64>();
        if matches!(
            chain_id,
            XLAYER_MAINNET_CHAIN_ID | XLAYER_TESTNET_CHAIN_ID | XLAYER_DEVNET_CHAIN_ID
        ) {
            self.eth_api
                .spawn_blocking_io(move |api| {
                    // Pin both the config and sender slots to the same canonical head.
                    let head = api.provider().chain_info().map_err(EthApiError::from)?;
                    let state = api
                        .provider()
                        .history_by_block_hash(head.best_hash)
                        .map_err(EthApiError::from)?;
                    Ok(check_eoa_sender(
                        StateProviderDatabase::new(state),
                        chain_id,
                        head.best_number.saturating_add(1),
                        sender,
                    ))
                })
                .await??;
        }
        Ok(EthTransactions::send_transaction(
            &self.eth_api,
            TransactionOrigin::External,
            WithEncoded::new(tx, recovered),
        )
        .await?)
    }

    async fn transaction_count(
        &self,
        address: Address,
        block_number: Option<FlashblocksBlockId>,
    ) -> RpcResult<U256> {
        match block_number {
            Some(FlashblocksBlockId::Flashblocks) => {
                // `pending_flashblock()` returns an `eyre::Result`, which does not
                // implement `ToRpcResult`; map it to an internal RPC error.
                let pending = self
                    .eth_api
                    .pending_flashblock()
                    .await
                    .map_err(|err| internal_rpc_err(err.to_string()))?;
                match pending {
                    // INV-1: return the flashblocks-executed nonce before any pool overlay.
                    Some(pending) => {
                        let latest_historical = self
                            .eth_api
                            .provider()
                            .history_by_block_hash(pending.block().parent_hash())
                            .to_rpc_result()?;
                        let state =
                            BlockState::from(pending.pending).state_provider(latest_historical);
                        let nonce =
                            state.account_nonce(&address).to_rpc_result()?.unwrap_or_default();
                        Ok(U256::from(nonce))
                    }
                    // INV-3: fall back to latest (never pending), with exactly one warn log.
                    None => {
                        warn!(
                            target: "rpc::eth",
                            ?address,
                            "flashblocks tag requested but no pending flashblock available, falling back to latest"
                        );
                        EthApiServer::transaction_count(
                            &self.eth_api,
                            address,
                            Some(BlockId::latest()),
                        )
                        .await
                    }
                }
            }
            // INV-2: delegate every standard block parameter unchanged.
            Some(FlashblocksBlockId::Standard(id)) => {
                EthApiServer::transaction_count(&self.eth_api, address, Some(id)).await
            }
            None => EthApiServer::transaction_count(&self.eth_api, address, None).await,
        }
    }
}

fn check_eoa_sender<DB: alloy_evm::Database>(
    mut db: DB,
    chain_id: u64,
    block: u64,
    sender: Address,
) -> RpcResult<()> {
    let config = alloy_op_evm::load_xlayer_evm_config(&mut db, chain_id, U256::from(block))
        .xlayer_config
        .ok_or_else(|| internal_rpc_err("failed to read X Layer config"))?;
    let (enabled, values) = config.feature_enabled(FEATURE_EOA_SIGN_POLICY);
    let Some(policy) = values
        .first()
        .map(|word| Address::from_word(*word))
        .filter(|address| enabled && !address.is_zero())
    else {
        return Ok(());
    };
    let mut journal: Journal<_, JournalEntry> = Journal::new(db);
    if eoa_sign_disabled_at::<_, EVMError<DB::Error>>(&mut journal, policy, sender)
        .map_err(|_| internal_rpc_err("failed to read EOA signing policy"))?
    {
        return Err(jsonrpsee::types::ErrorObjectOwned::owned(
            -32003,
            "eoa sign disabled",
            None::<()>,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{FlashblocksBlockId, FLASHBLOCKS_TAG};
    use alloy_eips::BlockId;
    use serde_json::json;

    use super::check_eoa_sender;
    use alloy_primitives::{Address, U256};
    use op_revm::{
        xlayer_config::{
            record_storage, ConfigRecord, FeatureConfig, RecordSlots, FEATURE_CONFIG_ENABLED,
            FEATURE_EOA_SIGN_POLICY, XLAYER_CONFIG_ADDRESS, XLAYER_DEVNET_CHAIN_ID,
        },
        xlayer_eoa_policy::{eoa_sign_disabled_key, ENABLED_SLOT},
    };
    use revm::database::InMemoryDB;

    const POLICY: Address = Address::repeat_byte(0x44);
    const SENDER: Address = Address::repeat_byte(0x55);

    fn policy_db(policy: Address, enabled: bool) -> InMemoryDB {
        let mut db = InMemoryDB::default();
        let record = ConfigRecord {
            feature_flags: (U256::ONE << FEATURE_CONFIG_ENABLED)
                | (U256::ONE << FEATURE_EOA_SIGN_POLICY),
            feature_configs: vec![FeatureConfig {
                id: FEATURE_EOA_SIGN_POLICY,
                config_values: vec![policy.into_word()],
            }],
            effective_block: U256::from(10),
        };
        for (slot, value) in record_storage(RecordSlots::new_config(), &record) {
            db.insert_account_storage(XLAYER_CONFIG_ADDRESS, slot, value).unwrap();
        }
        db.insert_account_storage(policy, ENABLED_SLOT.into(), U256::from(u8::from(enabled)))
            .unwrap();
        db.insert_account_storage(policy, eoa_sign_disabled_key(SENDER).into(), U256::ONE).unwrap();
        db
    }

    #[test]
    fn rejects_only_disabled_sender_from_activation_block() {
        let mut db = policy_db(POLICY, true);
        check_eoa_sender(&mut db, XLAYER_DEVNET_CHAIN_ID, 9, SENDER).unwrap();
        check_eoa_sender(&mut db, XLAYER_DEVNET_CHAIN_ID, 10, Address::repeat_byte(0x66)).unwrap();
        let err = check_eoa_sender(&mut db, XLAYER_DEVNET_CHAIN_ID, 10, SENDER).unwrap_err();
        assert_eq!(err.code(), -32003);
        assert_eq!(err.message(), "eoa sign disabled");
    }

    #[test]
    fn skips_inactive_or_unconfigured_policy() {
        for db in [policy_db(POLICY, false), policy_db(Address::ZERO, true), InMemoryDB::default()]
        {
            check_eoa_sender(db, XLAYER_DEVNET_CHAIN_ID, 10, SENDER).unwrap();
        }
    }

    #[test]
    fn malformed_config_fails_closed_as_internal_error() {
        let mut db = policy_db(POLICY, true);
        db.insert_account_storage(
            XLAYER_CONFIG_ADDRESS,
            RecordSlots::new_config().config_word_count,
            U256::MAX,
        )
        .unwrap();
        let err = check_eoa_sender(db, XLAYER_DEVNET_CHAIN_ID, 10, SENDER).unwrap_err();
        assert_eq!(err.code(), -32603);
    }

    #[test]
    fn deserializes_flashblocks_tag_to_flashblocks_variant() {
        let parsed: FlashblocksBlockId = serde_json::from_value(json!(FLASHBLOCKS_TAG)).unwrap();
        assert_eq!(parsed, FlashblocksBlockId::Flashblocks);
    }

    #[test]
    fn deserializes_standard_string_tags_to_standard_variant() {
        for tag in ["latest", "earliest", "pending", "safe", "finalized"] {
            let parsed: FlashblocksBlockId = serde_json::from_value(json!(tag)).unwrap();
            assert!(
                matches!(parsed, FlashblocksBlockId::Standard(_)),
                "tag {tag} should deserialize to Standard"
            );
        }
    }

    #[test]
    fn deserializes_hex_block_number_to_standard_variant() {
        let parsed: FlashblocksBlockId = serde_json::from_value(json!("0x1a")).unwrap();
        assert_eq!(parsed, FlashblocksBlockId::Standard(BlockId::from(0x1au64)));
    }

    #[test]
    fn deserializes_block_hash_object_to_standard_variant() {
        let hash = "0x0000000000000000000000000000000000000000000000000000000000000001";
        let parsed: FlashblocksBlockId =
            serde_json::from_value(json!({ "blockHash": hash })).unwrap();
        assert!(matches!(parsed, FlashblocksBlockId::Standard(_)));
    }

    #[test]
    fn rejects_unsupported_and_wrong_case_strings() {
        // Unsupported string, wrong-case tag, and a bare (non-hex-string) number
        // must all fail deserialization -> JSON-RPC "invalid params".
        assert!(serde_json::from_value::<FlashblocksBlockId>(json!("foobar")).is_err());
        assert!(serde_json::from_value::<FlashblocksBlockId>(json!("Flashblocks")).is_err());
        assert!(serde_json::from_value::<FlashblocksBlockId>(json!(123)).is_err());
    }
}
