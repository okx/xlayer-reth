//! Inspector EVM state isolation: a candidate that fails mid-execution must not leak its partial
//! journal (caller nonce / balance deduction) into the next candidate of the same flashblock.
//!
//! With the RCS Filter enabled the builder runs an Inspector EVM, whose `inspect_tx` returns on
//! error before finalizing the journal. The builder loop reuses that EVM for later candidates, so
//! the A/B test below runs the same failing-7702 + valid-tx sequence without (A) and with (B) the
//! filter and requires identical outcomes.

use alloy_consensus::{TxEip1559, TxEip7702};
use alloy_eips::eip7702::Authorization;
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, TxKind, B256, U256};
use op_alloy_consensus::OpTypedTransaction;
use op_revm::xlayer_config::{
    record_storage, ConfigRecord, FeatureConfig, RecordSlots, FEATURE_CONFIG_ENABLED,
    FEATURE_EIP7702_AUTHORITY_GUARD, XLAYER_CONFIG_ADDRESS, XLAYER_DEVNET_CHAIN_ID,
};
use op_revm::xlayer_eoa_policy::{eoa_sign_disabled_key, ENABLED_SLOT};
use reth_optimism_txpool::OpPooledTransaction;
use reth_revm::State;
use reth_transaction_pool::test_utils::testing_pool;
use revm::database::{CacheDB, EmptyDB};
use revm::state::AccountInfo;
use revm::Database;
use xlayer_builder::flashblocks::test_seams::{
    ExecutionInfo, LoopSeams, Signer, TransactionLimits,
};

use crate::fixtures::*;

const POLICY: Address = Address::repeat_byte(0xEE);
const BLOCK_NUMBER: u64 = 1;

/// Yields its candidates in order and records every `mark_invalid(sender, nonce)` call.
struct TwoTxs {
    txs: std::collections::VecDeque<OpPooledTransaction>,
    marked: Vec<(Address, u64)>,
}

impl reth_payload_util::PayloadTransactions for TwoTxs {
    type Transaction = OpPooledTransaction;
    fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
        self.txs.pop_front()
    }
    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.marked.push((sender, nonce));
    }
}

fn signer(byte: u8) -> Signer {
    Signer::try_from_secret(B256::repeat_byte(byte)).expect("valid secret key")
}

fn pooled(signer: &Signer, tx: OpTypedTransaction) -> (OpPooledTransaction, B256) {
    let recovered = signer.sign_tx(tx).expect("sign tx");
    let hash = recovered.tx_hash();
    let len = recovered.encode_2718_len();
    (OpPooledTransaction::new(recovered, len), hash)
}

/// A chain-195 state with the EIP-7702 authority guard enabled and `disabled_authority` disabled
/// in the EOA policy contract, plus the two funded senders.
fn xlayer_state(senders: &[Address], disabled_authority: Address) -> State<CacheDB<EmptyDB>> {
    let mut cache = CacheDB::new(EmptyDB::default());
    for sender in senders {
        cache.insert_account_info(
            *sender,
            AccountInfo { balance: U256::from(10u128.pow(18)), ..Default::default() },
        );
    }

    let record = ConfigRecord {
        feature_flags: (U256::from(1) << FEATURE_CONFIG_ENABLED)
            | (U256::from(1) << FEATURE_EIP7702_AUTHORITY_GUARD),
        feature_configs: vec![FeatureConfig {
            id: FEATURE_EIP7702_AUTHORITY_GUARD,
            config_values: vec![POLICY.into_word()],
        }],
        effective_block: U256::from(BLOCK_NUMBER),
    };
    cache.insert_account_info(XLAYER_CONFIG_ADDRESS, AccountInfo::default());
    for (slot, value) in record_storage(RecordSlots::new_config(), &record) {
        cache.insert_account_storage(XLAYER_CONFIG_ADDRESS, slot, value).expect("config slot");
    }

    cache.insert_account_info(POLICY, AccountInfo::default());
    cache
        .insert_account_storage(POLICY, U256::from_be_bytes(ENABLED_SLOT.0), U256::from(1))
        .expect("policy enabled");
    cache
        .insert_account_storage(
            POLICY,
            U256::from_be_bytes(eoa_sign_disabled_key(disabled_authority).0),
            U256::from(1),
        )
        .expect("authority disabled");
    State::builder().with_database(cache).with_bundle_update().build()
}

#[test]
fn a_failed_7702_candidate_does_not_leak_state_into_the_next_candidate() {
    let failed_signer = signer(0x11);
    let valid_signer = signer(0x22);
    let authority = signer(0x33);
    let chain_id = XLAYER_DEVNET_CHAIN_ID;

    // The authority is disabled by the policy, so the tx fails AFTER the caller's nonce bump.
    let authorization = Authorization {
        chain_id: U256::from(chain_id),
        address: Address::repeat_byte(0xAB),
        nonce: 0,
    };
    let signature = authority.sign_message(authorization.signature_hash()).expect("sign auth");
    let (failed_tx, _) = pooled(
        &failed_signer,
        OpTypedTransaction::Eip7702(TxEip7702 {
            chain_id,
            nonce: 0,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: Address::repeat_byte(0x44),
            authorization_list: vec![authorization.into_signed(signature)],
            ..Default::default()
        }),
    );
    let (valid_tx, valid_hash) = pooled(
        &valid_signer,
        OpTypedTransaction::Eip1559(TxEip1559 {
            chain_id,
            nonce: 0,
            gas_limit: 100_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(Address::repeat_byte(0x55)),
            value: U256::from(1),
            ..Default::default()
        }),
    );

    let mut bundles = Vec::new();
    for with_rcs_filter in [false, true] {
        let filter = with_rcs_filter.then(|| filter_with(Vec::new(), test_config()));
        let mut ctx = ctx_with(filter, Vec::new());
        ctx.evm_env.cfg_env.chain_id = chain_id;
        ctx.evm_env.block_env.number = U256::from(BLOCK_NUMBER);

        let mut state =
            xlayer_state(&[failed_signer.address, valid_signer.address], authority.address);
        let pool = testing_pool();
        let limits =
            TransactionLimits { block_gas: 30_000_000, block_da: None, block_da_footprint: None };
        let mut best_txs =
            TwoTxs { txs: vec![failed_tx.clone(), valid_tx.clone()].into(), marked: Vec::new() };
        let mut info = ExecutionInfo::with_capacity(2);

        let result =
            ctx.execute_best_transactions(&mut info, &mut state, &mut best_txs, &pool, limits);
        assert!(
            matches!(result, Ok(None)),
            "loop completes (rcs_filter={with_rcs_filter}): {result:?}"
        );
        assert_eq!(
            best_txs.marked,
            vec![(failed_signer.address, 0)],
            "failed 7702 candidate must be marked invalid (rcs_filter={with_rcs_filter})"
        );
        assert_eq!(
            info.executed_transactions.iter().map(|tx| tx.tx_hash()).collect::<Vec<_>>(),
            vec![valid_hash],
            "only the valid tx may be packaged (rcs_filter={with_rcs_filter})"
        );

        let failed_account = state.basic(failed_signer.address).unwrap().unwrap();
        assert_eq!(
            failed_account.nonce, 0,
            "failed 7702 tx leaked nonce (rcs_filter={with_rcs_filter})"
        );
        assert_eq!(
            failed_account.balance,
            U256::from(10u128.pow(18)),
            "failed 7702 tx leaked balance (rcs_filter={with_rcs_filter})"
        );
        assert_eq!(state.basic(valid_signer.address).unwrap().unwrap().nonce, 1);

        state.merge_transitions(reth_revm::db::states::bundle_state::BundleRetention::Reverts);
        let bundle = state.take_bundle();
        assert!(
            !bundle.state.contains_key(&failed_signer.address),
            "failed sender must not appear in the BundleState (rcs_filter={with_rcs_filter})"
        );
        let mut touched: Vec<_> = bundle.state.keys().copied().collect();
        touched.sort_unstable();
        bundles.push(touched);
    }

    assert_eq!(bundles[0], bundles[1], "rcs_filter must not change the committed accounts");
}
