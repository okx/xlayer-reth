//! X Layer raw transaction policy and flashblocks-aware nonce overrides.
//!
//! Adds a `"flashblocks"` pseudo-tag to `eth_getTransactionCount` that returns
//! the account nonce as executed by the most recent flashblock, WITHOUT the
//! mempool overlay that the standard `"pending"` tag applies. Every other block
//! parameter is delegated unchanged to the upstream `EthApiServer` default.

use alloy_consensus::{transaction::Recovered, BlockHeader};
use alloy_eips::{eip2718::WithEncoded, BlockId};
use alloy_primitives::{Address, Bytes, B256, U256};
use alloy_rpc_types_eth::error::EthRpcErrorCode;
use jsonrpsee::{
    core::{async_trait, RpcResult},
    proc_macros::rpc,
};
use op_alloy_network::Optimism;
use op_revm::{
    transaction::OpTxTr,
    xlayer_config::{
        read_config_snapshot, FEATURE_EOA_SIGN_POLICY, XLAYER_DEVNET_CHAIN_ID,
        XLAYER_MAINNET_CHAIN_ID, XLAYER_TESTNET_CHAIN_ID,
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
    EthApiServer, FromEvmError, RpcConvert, RpcNodeCore, RpcReceipt,
};
use reth_rpc_eth_types::{utils::recover_raw_transaction, EthApiError};
use reth_rpc_server_types::result::{internal_rpc_err, ToRpcResult};
use reth_storage_api::{BlockNumReader, StateProvider, StateProviderFactory};
use reth_transaction_pool::{PoolPooledTx, TransactionOrigin};
use revm::{context::result::EVMError, context_interface::JournalTr, Journal, JournalEntry};
use std::sync::{Arc, Mutex};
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
pub trait XlayerEthApiOverride {
    /// Reject disabled ECC senders before broadcasting or forwarding the transaction.
    #[method(name = "sendRawTransaction")]
    async fn send_raw_transaction(&self, tx: Bytes) -> RpcResult<B256>;

    /// Apply the same sender policy before waiting for the receipt.
    #[method(name = "sendRawTransactionSync")]
    async fn send_raw_transaction_sync(&self, tx: Bytes) -> RpcResult<RpcReceipt<Optimism>>;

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
pub struct XlayerEthApiExt<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    eth_api: OpEthApi<N, Rpc>,
    policy: Arc<PolicyCache>,
}

impl<N, Rpc> XlayerEthApiExt<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    /// Creates a new override wrapping the given [`OpEthApi`].
    pub fn new(eth_api: OpEthApi<N, Rpc>) -> Self {
        Self { eth_api, policy: Default::default() }
    }
}

impl<N, Rpc> XlayerEthApiExt<N, Rpc>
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
    async fn validate_raw_transaction(
        &self,
        tx: &[u8],
    ) -> RpcResult<Recovered<PoolPooledTx<<OpEthApi<N, Rpc> as RpcNodeCore>::Pool>>> {
        // All current OP pooled envelopes have an ECC outer signature. EIP-7702
        // authorities use a separate feature and policy, enforced during execution.
        let recovered =
            recover_raw_transaction::<PoolPooledTx<<OpEthApi<N, Rpc> as RpcNodeCore>::Pool>>(tx)?;
        let sender = recovered.signer();
        let chain_id = EthApiSpec::chain_id(&self.eth_api).to::<u64>();
        if !is_xlayer(chain_id) {
            return Ok(recovered);
        }
        let cache = self.policy.clone();
        self.eth_api
            .spawn_blocking_io(move |api| {
                let head = api.provider().chain_info().map_err(EthApiError::from)?;
                // Pin all reads to the same canonical hash, including across reorgs.
                if cache.lookup(head.best_hash) == Some(None) {
                    return Ok(Ok(()));
                }
                let state = api
                    .provider()
                    .history_by_block_hash(head.best_hash)
                    .map_err(EthApiError::from)?;
                Ok(check_eoa_sender(
                    &cache,
                    head.best_hash,
                    StateProviderDatabase::new(state),
                    chain_id,
                    head.best_number.saturating_add(1),
                    sender,
                ))
            })
            .await
            .map_err(jsonrpsee::types::ErrorObjectOwned::from)
            .flatten()
            .inspect_err(|err| {
                if err.code() == EthRpcErrorCode::TransactionRejected.code() {
                    metrics::counter!("xlayer.rpc.eoa_sender_rejected").increment(1);
                } else {
                    metrics::counter!("xlayer.rpc.eoa_policy_errors").increment(1);
                    warn!(target: "rpc::eth", %sender, %err, "EOA policy validation failed");
                }
            })?;
        Ok(recovered)
    }
}

#[async_trait]
impl<N, Rpc> XlayerEthApiOverrideServer for XlayerEthApiExt<N, Rpc>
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
        let recovered = self.validate_raw_transaction(&tx).await?;
        Ok(EthTransactions::send_transaction(
            &self.eth_api,
            TransactionOrigin::External,
            WithEncoded::new(tx, recovered),
        )
        .await?)
    }

    async fn send_raw_transaction_sync(&self, tx: Bytes) -> RpcResult<RpcReceipt<Optimism>> {
        self.validate_raw_transaction(&tx).await?;
        // Preserve OP's canonical and flashblock receipt subscriptions and timeout.
        EthApiServer::send_raw_transaction_sync(&self.eth_api, tx).await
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

fn is_xlayer(chain_id: u64) -> bool {
    matches!(chain_id, XLAYER_MAINNET_CHAIN_ID | XLAYER_TESTNET_CHAIN_ID | XLAYER_DEVNET_CHAIN_ID)
}

/// Cache just the effective policy address, including a disabled feature. Never
/// cache account decisions or failed reads. No lock is held during provider I/O.
#[derive(Default)]
struct PolicyCache(Mutex<Option<(B256, Option<Address>)>>);

impl PolicyCache {
    fn lookup(&self, hash: B256) -> Option<Option<Address>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .filter(|(key, _)| *key == hash)
            .map(|(_, policy)| policy)
    }
}

const EOA_SIGN_DISABLED: &str = "eoa sign disabled";

fn check_eoa_sender<DB: alloy_evm::Database>(
    cache: &PolicyCache,
    hash: B256,
    mut db: DB,
    chain_id: u64,
    block: u64,
    sender: Address,
) -> RpcResult<()> {
    let policy = match cache.lookup(hash) {
        Some(policy) => policy,
        None => {
            // Select flags with the EVM's own loader, including the chain legacy defaults
            // that replace the stored flags while explicit config (bit 0) is disabled.
            let number = U256::from(block);
            let loaded = alloy_op_evm::load_xlayer_evm_config(&mut db, chain_id, number);
            let Some(config) = loaded.xlayer_config else {
                // The loader fails closed without the cause; read again only to log it.
                let err = read_config_snapshot(&mut db, number).err();
                warn!(target: "rpc::eth", %sender, %hash, ?err, "failed to read X Layer config");
                return Err(internal_rpc_err("failed to read X Layer config"));
            };
            let (enabled, values) = config.feature_enabled(FEATURE_EOA_SIGN_POLICY);
            let policy = values
                .first()
                .map(|word| Address::from_word(*word))
                .filter(|address| enabled && !address.is_zero());
            *cache.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((hash, policy));
            policy
        }
    };
    let Some(policy) = policy else { return Ok(()) };
    let mut journal: Journal<_, JournalEntry> = Journal::new(db);
    if eoa_sign_disabled_at::<_, EVMError<DB::Error>>(&mut journal, policy, sender)
        .map_err(|err| {
            warn!(target: "rpc::eth", %sender, %policy, %hash, ?err, "failed to read EOA signing policy");
            internal_rpc_err("failed to read EOA signing policy")
        })?
    {
        return Err(jsonrpsee::types::ErrorObjectOwned::owned(
            EthRpcErrorCode::TransactionRejected.code(),
            EOA_SIGN_DISABLED,
            None::<()>,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_eoa_sender, is_xlayer, FlashblocksBlockId, PolicyCache, FLASHBLOCKS_TAG};
    use alloy_eips::BlockId;
    use serde_json::json;

    use alloy_primitives::{Address, B256, U256};
    use op_revm::{
        xlayer_config::{
            record_storage, ConfigRecord, FeatureConfig, RecordSlots, FEATURE_CONFIG_ENABLED,
            FEATURE_EOA_SIGN_POLICY, XLAYER_CONFIG_ADDRESS, XLAYER_DEVNET_CHAIN_ID,
            XLAYER_MAINNET_CHAIN_ID, XLAYER_TESTNET_CHAIN_ID,
        },
        xlayer_eoa_policy::{eoa_sign_disabled_key, ENABLED_SLOT},
    };
    use revm::database::InMemoryDB;

    const POLICY: Address = Address::repeat_byte(0x44);
    const SENDER: Address = Address::repeat_byte(0x55);
    const DEVNET: u64 = XLAYER_DEVNET_CHAIN_ID;
    const CHAINS: [u64; 3] =
        [XLAYER_DEVNET_CHAIN_ID, XLAYER_TESTNET_CHAIN_ID, XLAYER_MAINNET_CHAIN_ID];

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
    fn sender_policy_is_scoped_to_xlayer() {
        assert!(!is_xlayer(1));
        assert!(is_xlayer(XLAYER_DEVNET_CHAIN_ID));
        assert!(is_xlayer(XLAYER_MAINNET_CHAIN_ID));
        assert!(is_xlayer(XLAYER_TESTNET_CHAIN_ID));
    }

    #[test]
    fn disabled_feature_with_values_is_cached_until_head_changes() {
        let cache = PolicyCache::default();
        let mut db = policy_db(POLICY, true);
        db.insert_account_storage(
            XLAYER_CONFIG_ADDRESS,
            RecordSlots::new_config().feature_flags,
            U256::ONE << FEATURE_CONFIG_ENABLED,
        )
        .unwrap();
        check_eoa_sender(&cache, B256::ZERO, db, DEVNET, 10, SENDER).unwrap();
        assert_eq!(cache.lookup(B256::ZERO), Some(None));
        let other_head = B256::repeat_byte(1);
        let err = check_eoa_sender(&cache, other_head, policy_db(POLICY, true), DEVNET, 10, SENDER)
            .unwrap_err();
        assert_eq!(err.code(), -32003);
        assert_eq!(cache.lookup(B256::ZERO), None);
    }

    #[test]
    fn active_cache_still_checks_each_sender() {
        let cache = PolicyCache::default();
        let mut db = policy_db(POLICY, true);
        check_eoa_sender(&cache, B256::ZERO, &mut db, DEVNET, 10, Address::ZERO).unwrap();
        assert_eq!(cache.lookup(B256::ZERO), Some(Some(POLICY)));
        let err = check_eoa_sender(&cache, B256::ZERO, &mut db, DEVNET, 10, SENDER).unwrap_err();
        assert_eq!(err.code(), -32003);
    }

    /// The RPC must reject exactly when the EVM would, on every chain and for each
    /// combination of the explicit-config bit and the stored policy bit. While bit 0
    /// is clear the EVM replaces the stored flags with the chain legacy defaults.
    #[test]
    fn rejection_matches_evm_config_selection() {
        let explicit = U256::ONE << FEATURE_CONFIG_ENABLED;
        let policy_bit = U256::ONE << FEATURE_EOA_SIGN_POLICY;
        for chain_id in CHAINS {
            for flags in [U256::ZERO, policy_bit, explicit, explicit | policy_bit] {
                // The fixture disables SENDER under an enabled, non-zero POLICY.
                let mut db = policy_db(POLICY, true);
                let slot = RecordSlots::new_config().feature_flags;
                db.insert_account_storage(XLAYER_CONFIG_ADDRESS, slot, flags).unwrap();
                let evm = alloy_op_evm::load_xlayer_evm_config(&mut db, chain_id, U256::from(10));
                let config = evm.xlayer_config.unwrap();
                let evm_rejects = config.feature_enabled(FEATURE_EOA_SIGN_POLICY).0;
                let cache = PolicyCache::default();
                let result = check_eoa_sender(&cache, B256::ZERO, db, chain_id, 10, SENDER);
                assert_eq!(result.is_err(), evm_rejects, "chain {chain_id}, flags {flags}");
                if let Err(err) = result {
                    assert_eq!(err.code(), -32003);
                }
            }
        }
    }

    #[test]
    fn rejects_only_disabled_sender_from_activation_block() {
        let mut db = policy_db(POLICY, true);
        check_eoa_sender(&PolicyCache::default(), B256::ZERO, &mut db, DEVNET, 9, SENDER).unwrap();
        check_eoa_sender(
            &PolicyCache::default(),
            B256::ZERO,
            &mut db,
            DEVNET,
            10,
            Address::repeat_byte(0x66),
        )
        .unwrap();
        let err =
            check_eoa_sender(&PolicyCache::default(), B256::ZERO, &mut db, DEVNET, 10, SENDER)
                .unwrap_err();
        assert_eq!(err.code(), -32003);
        assert_eq!(err.message(), "eoa sign disabled");
    }

    #[test]
    fn skips_inactive_or_unconfigured_policy() {
        for db in [policy_db(POLICY, false), policy_db(Address::ZERO, true), InMemoryDB::default()]
        {
            check_eoa_sender(&PolicyCache::default(), B256::ZERO, db, DEVNET, 10, SENDER).unwrap();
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
        let err = check_eoa_sender(&PolicyCache::default(), B256::ZERO, db, DEVNET, 10, SENDER)
            .unwrap_err();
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
