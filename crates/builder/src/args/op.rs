//! Flashblock builder command arguments.
//!
//! Builder-specific configuration for the flashblock payload builder.

use crate::signer::Signer;
use alloy_primitives::Address;
use anyhow::{anyhow, Result};
use clap::Parser;
use std::path::PathBuf;

use reth_optimism_cli::commands::Commands;

/// Parameters for the flashblock builder configuration.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct BuilderArgs {
    /// Builder secret key for signing last transaction in block
    #[arg(long = "rollup.builder-secret-key", env = "BUILDER_SECRET_KEY")]
    pub builder_signer: Option<Signer>,

    /// chain block time in milliseconds
    #[arg(long = "rollup.chain-block-time", default_value = "1000", env = "CHAIN_BLOCK_TIME")]
    pub chain_block_time: u64,

    /// max gas a transaction can use
    #[arg(long = "builder.max_gas_per_txn")]
    pub max_gas_per_txn: Option<u64>,

    /// Signals whether to log pool transaction events
    #[arg(long = "builder.log-pool-transactions", default_value = "false")]
    pub log_pool_transactions: bool,

    /// How much time extra to wait for the block building job to complete and not get garbage collected
    #[arg(long = "builder.extra-block-deadline-secs", default_value = "20")]
    pub extra_block_deadline_secs: u64,

    /// Path to builder playground to automatically start up the node connected to it
    #[arg(
        long = "builder.playground",
        num_args = 0..=1,
        default_missing_value = "$HOME/.playground/devnet/",
        value_parser = expand_path,
        env = "PLAYGROUND_DIR",
    )]
    pub playground: Option<PathBuf>,
    /// Per-block gas budget for gasless transactions (in gas units).
    /// Default 60,000,000 gas. Set to 0 for unlimited (backward-compatible).
    #[arg(
        long = "builder.gasless-block-gas-limit",
        env = "BUILDER_GASLESS_BLOCK_GAS_LIMIT",
        default_value = "60000000"
    )]
    pub gasless_block_gas_limit_raw: Option<u64>,

    #[command(flatten)]
    pub flashblocks: FlashblocksArgs,

    #[command(flatten)]
    pub rcs_filter: RcsFilterArgs,
}

impl BuilderArgs {
    /// Returns the per-block gasless gas budget in raw gas.
    /// Returns `None` when 0 or unset (= unlimited).
    pub fn gasless_block_gas_limit(&self) -> Option<u64> {
        self.gasless_block_gas_limit_raw.filter(|&v| v > 0)
    }
}

impl Default for BuilderArgs {
    fn default() -> Self {
        let args = crate::args::Cli::parse_from(["dummy", "node"]);
        let Commands::Node(node_command) = args.command else { unreachable!() };
        node_command.ext
    }
}

fn expand_path(s: &str) -> Result<PathBuf> {
    shellexpand::full(s)
        .map_err(|e| anyhow!("expansion error for `{s}`: {e}"))?
        .into_owned()
        .parse()
        .map_err(|e| anyhow!("invalid path after expansion: {e}"))
}

/// Parameters for Flashblocks configuration
/// The names in the struct are prefixed with `flashblocks` to avoid conflicts
/// with the standard block building configuration since these args are flattened
/// into the main `BuilderArgs` struct with the other rollup/node args.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct FlashblocksArgs {
    /// When set to true, the builder will build flashblocks
    /// and will build standard blocks at the chain block time.
    ///
    /// The default value will change in the future once the flashblocks
    /// feature is stable.
    #[arg(
        // For X Layer
        id = "flashblocks.enabled",
        long = "flashblocks.enabled",
        default_value = "false",
        env = "ENABLE_FLASHBLOCKS"
    )]
    pub enabled: bool,

    /// The port that we bind to for the websocket server that provides flashblocks
    #[arg(long = "flashblocks.port", env = "FLASHBLOCKS_WS_PORT", default_value = "1111")]
    pub flashblocks_port: u16,

    /// The address that we bind to for the websocket server that provides flashblocks
    #[arg(long = "flashblocks.addr", env = "FLASHBLOCKS_WS_ADDR", default_value = "127.0.0.1")]
    pub flashblocks_addr: String,

    /// flashblock block time in milliseconds
    #[arg(long = "flashblocks.block-time", default_value = "250", env = "FLASHBLOCK_BLOCK_TIME")]
    pub flashblocks_block_time: u64,

    /// Whether to disable state root calculation for each flashblock
    #[arg(
        long = "flashblocks.disable-state-root",
        default_value = "false",
        env = "FLASHBLOCKS_DISABLE_STATE_ROOT"
    )]
    pub flashblocks_disable_state_root: bool,

    /// Whether to disable async state root calculation on full payload resolution
    #[arg(
        long = "flashblocks.disable-async-calculate-state-root",
        default_value = "false",
        env = "FLASHBLOCKS_DISABLE_ASYNC_CALCULATE_STATE_ROOT"
    )]
    pub flashblocks_disable_async_calculate_state_root: bool,

    /// Flashblocks number contract address
    ///
    /// This is the address of the contract that will be used to increment the flashblock number.
    /// If set a builder tx will be added to the start of every flashblock instead of the regular builder tx.
    #[arg(
        long = "flashblocks.number-contract-address",
        env = "FLASHBLOCK_NUMBER_CONTRACT_ADDRESS"
    )]
    pub flashblocks_number_contract_address: Option<Address>,

    /// Offset in milliseconds for when to send flashblocks.
    /// Positive values send late, negative values send early.
    /// Example: -20 sends 20ms early, 20 sends 20ms late.
    #[arg(
        long = "flashblocks.send-offset-ms",
        env = "FLASHBLOCK_SEND_OFFSET_MS",
        default_value = "0",
        allow_hyphen_values = true
    )]
    pub flashblocks_send_offset_ms: i64,

    /// Time in milliseconds to build the last flashblock early before the end of the slot
    /// This serves as a buffer time to account for the last flashblock being delayed
    /// at the end of the slot due to processing the final block
    #[arg(
        long = "flashblocks.end-buffer-ms",
        env = "FLASHBLOCK_END_BUFFER_MS",
        default_value = "0"
    )]
    pub flashblocks_end_buffer_ms: u64,

    /// Flashblocks p2p configuration
    #[command(flatten)]
    pub p2p: FlashblocksP2pArgs,

    /// Maximum number of concurrent WebSocket subscribers
    #[arg(
        long = "flashblocks.ws-subscriber-limit",
        env = "FLASHBLOCK_WS_SUBSCRIBER_LIMIT",
        default_value = "256"
    )]
    pub ws_subscriber_limit: Option<u16>,

    /// Enable replay from the persistence file on startup
    #[arg(
        long = "flashblocks.replay-from-persistence-file",
        env = "FLASHBLOCKS_REPLAY_FROM_PERSISTENCE_FILE",
        default_value = "false"
    )]
    pub replay_from_persistence_file: bool,
}

impl Default for FlashblocksArgs {
    fn default() -> Self {
        let args = crate::args::Cli::parse_from(["dummy", "node"]);
        let Commands::Node(node_command) = args.command else { unreachable!() };
        node_command.ext.flashblocks
    }
}

/// RCS Filter (rule-driven transaction risk-control interception) configuration.
/// Flattened into [`BuilderArgs`]. The master switch and timeouts are read once at startup.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct RcsFilterArgs {
    /// Master switch. `false` fully bypasses filtering.
    #[arg(
        id = "rcs-filter.enabled",
        long = "rcs-filter.enabled",
        default_value = "false",
        env = "RCS_FILTER_ENABLED"
    )]
    pub enabled: bool,

    /// RCS REST base URL. Required when the switch is enabled.
    #[arg(id = "rcs-filter.rcs-base-url", long = "rcs-filter.rcs-base-url", env = "RCS_BASE_URL")]
    pub rcs_base_url: Option<String>,

    /// TCP connect timeout for RCS requests in milliseconds.
    #[arg(
        long = "rcs-filter.connect-timeout-ms",
        env = "RCS_CONNECT_TIMEOUT_MS",
        default_value = "1000"
    )]
    pub connect_timeout_ms: u64,

    /// Total RCS request timeout, including response body, in milliseconds.
    #[arg(
        long = "rcs-filter.request-timeout-ms",
        env = "RCS_REQUEST_TIMEOUT_MS",
        default_value = "3000"
    )]
    pub request_timeout_ms: u64,

    /// Initial worker retry delay in milliseconds.
    #[arg(
        long = "rcs-filter.retry-initial-backoff-ms",
        env = "RCS_RETRY_INITIAL_BACKOFF_MS",
        default_value = "200"
    )]
    pub retry_initial_backoff_ms: u64,

    /// Maximum worker retry delay in milliseconds.
    #[arg(
        long = "rcs-filter.retry-max-backoff-ms",
        env = "RCS_RETRY_MAX_BACKOFF_MS",
        default_value = "5000"
    )]
    pub retry_max_backoff_ms: u64,

    /// Batch-submit accumulation window in milliseconds.
    #[arg(long = "rcs-filter.batch-window-ms", default_value = "200")]
    pub batch_window_ms: u64,

    /// Independent Deny / Force Tx interception report switch, effective only with
    /// `--rcs-filter.enabled`. Defaults to `true`; only an explicit `false` stops reporting
    /// (screening, submit, query and settlement are unaffected). A bare flag means `true`.
    #[arg(
        id = "rcs-filter.deny-report-enabled",
        long = "rcs-filter.deny-report-enabled",
        env = "RCS_DENY_REPORT_ENABLED",
        default_value_t = true,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    pub deny_report_enabled: bool,

    /// Ordinary Deny report accumulation window in milliseconds.
    #[arg(long = "rcs-filter.deny-report-window-ms", default_value = "1000")]
    pub deny_report_window_ms: u64,

    /// Maximum Deny records sent in one batch.
    #[arg(long = "rcs-filter.deny-report-max-records", default_value = "100")]
    pub deny_report_max_records: usize,

    /// Maximum serialized Deny batch size in bytes.
    #[arg(long = "rcs-filter.deny-report-max-bytes", default_value = "4194304")]
    pub deny_report_max_bytes: usize,

    /// Maximum Deny records retained in memory.
    #[arg(long = "rcs-filter.deny-buffer-max-records", default_value = "10000")]
    pub deny_buffer_max_records: usize,

    /// Maximum serialized Deny records retained in memory, in bytes.
    #[arg(long = "rcs-filter.deny-buffer-max-bytes", default_value = "67108864")]
    pub deny_buffer_max_bytes: usize,

    /// Raw transaction byte cap; larger records retain size without raw transaction contents.
    #[arg(long = "rcs-filter.deny-record-max-raw-tx-bytes", default_value = "1048576")]
    pub deny_record_max_raw_tx_bytes: usize,

    /// Maximum number of independent block-height submit groups in flight at once.
    #[arg(
        long = "rcs-filter.submit-max-concurrency",
        env = "RCS_SUBMIT_MAX_CONCURRENCY",
        default_value = "1"
    )]
    pub submit_max_concurrency: usize,

    /// Submitted confirmation timeout in seconds.
    #[arg(long = "rcs-filter.submitted-confirmation-timeout-seconds", default_value = "8")]
    pub submitted_confirmation_timeout_seconds: u64,

    /// Pending risk-module unresponsive timeout in seconds.
    #[arg(long = "rcs-filter.risk-module-unresponsive-timeout-seconds", default_value = "20")]
    pub risk_module_unresponsive_timeout_seconds: u64,

    /// Cumulative fail-open/fail-close fallback timeout in seconds.
    #[arg(long = "rcs-filter.total-retry-timeout-seconds", default_value = "90")]
    pub total_retry_timeout_seconds: u64,

    /// Rules-version poll interval in milliseconds.
    #[arg(long = "rcs-filter.rules-version-poll-interval-ms", default_value = "2000")]
    pub rules_version_poll_interval_ms: u64,

    /// Retention of a terminal buffer-pool tombstone before eviction, in seconds.
    #[arg(long = "rcs-filter.terminal-entry-retention-seconds", default_value = "300")]
    pub terminal_entry_retention_seconds: u64,

    /// Maximum internal native-transfer observation candidates collected per transaction during
    /// simulation. Must be `>= 1`; `0` is a startup error even when the filter is disabled.
    #[arg(
        long = "rcs-filter.max-native-transfers-per-tx",
        env = "RCS_MAX_NATIVE_TRANSFERS_PER_TX",
        default_value = "10000"
    )]
    pub max_native_transfers_per_tx: usize,

    /// Maximum complete event bindings evaluated across all rules per transaction. Must be `>= 1`;
    /// `0` is a startup error even when the filter is disabled.
    #[arg(
        long = "rcs-filter.max-event-bindings-per-tx",
        env = "RCS_MAX_EVENT_BINDINGS_PER_TX",
        default_value = "10000"
    )]
    pub max_event_bindings_per_tx: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct FlashblocksP2pArgs {
    /// Enable libp2p networking for flashblock propagation
    #[arg(
        long = "flashblocks.p2p_enabled",
        env = "FLASHBLOCK_P2P_ENABLED",
        default_value = "false"
    )]
    pub p2p_enabled: bool,

    /// Port for the flashblocks p2p node
    #[arg(long = "flashblocks.p2p_port", env = "FLASHBLOCK_P2P_PORT", default_value = "9009")]
    pub p2p_port: u16,

    /// Path to the file containing a hex-encoded libp2p private key.
    /// If the file does not exist, a new key will be generated.
    #[arg(long = "flashblocks.p2p_private_key_file", env = "FLASHBLOCK_P2P_PRIVATE_KEY_FILE")]
    pub p2p_private_key_file: Option<String>,

    /// Comma-separated list of multiaddrs of known Flashblocks peers
    /// Example: "/ip4/104.131.131.82/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ,/ip4/104.131.131.82/udp/4001/quic-v1/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ"
    #[arg(long = "flashblocks.p2p_known_peers", env = "FLASHBLOCK_P2P_KNOWN_PEERS")]
    pub p2p_known_peers: Option<String>,

    /// Maximum number of peers for the flashblocks p2p node
    #[arg(
        long = "flashblocks.p2p_max_peer_count",
        env = "FLASHBLOCK_P2P_MAX_PEER_COUNT",
        default_value = "50"
    )]
    pub p2p_max_peer_count: u32,

    /// Optional flag to send the full payload to peers
    #[arg(
        long = "flashblocks.p2p_send_full_payload",
        env = "FLASHBLOCK_P2P_SEND_FULL_PAYLOAD",
        default_value = "false"
    )]
    pub p2p_send_full_payload: bool,

    /// Optional flag to process the full payload received by peers
    #[arg(
        long = "flashblocks.p2p_process_full_payload",
        env = "FLASHBLOCK_P2P_PROCESS_FULL_PAYLOAD",
        default_value = "false"
    )]
    pub p2p_process_full_payload: bool,
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use clap::{CommandFactory, Parser};
    use reth_optimism_cli::commands::Commands;

    #[test]
    fn rcs_submit_concurrency_cli_metadata_has_default_and_env() {
        let command = crate::args::Cli::command();
        let node = command.find_subcommand("node").unwrap();
        let argument = node
            .get_arguments()
            .find(|argument| argument.get_long() == Some("rcs-filter.submit-max-concurrency"))
            .unwrap();
        assert_eq!(argument.get_default_values(), [OsStr::new("1")]);
        assert_eq!(argument.get_env(), Some(OsStr::new("RCS_SUBMIT_MAX_CONCURRENCY")));
    }

    #[test]
    fn rcs_submit_concurrency_cli_override_is_parsed() {
        let args = crate::args::Cli::parse_from([
            "dummy",
            "node",
            "--rcs-filter.submit-max-concurrency",
            "4",
        ]);
        let Commands::Node(node) = args.command else { unreachable!() };
        assert_eq!(node.ext.rcs_filter.submit_max_concurrency, 4);
    }

    #[test]
    fn rcs_deny_report_switch_cli_metadata_defaults_on_with_env() {
        let command = crate::args::Cli::command();
        let node = command.find_subcommand("node").unwrap();
        let argument = node
            .get_arguments()
            .find(|argument| argument.get_long() == Some("rcs-filter.deny-report-enabled"))
            .unwrap();
        assert_eq!(argument.get_default_values(), [OsStr::new("true")]);
        assert_eq!(argument.get_env(), Some(OsStr::new("RCS_DENY_REPORT_ENABLED")));
    }

    #[test]
    fn rcs_deny_report_switch_is_on_unless_explicitly_false() {
        let parse = |extra: &[&str]| {
            let args = crate::args::Cli::parse_from(["dummy", "node"].iter().chain(extra));
            let Commands::Node(node) = args.command else { unreachable!() };
            node.ext.rcs_filter.deny_report_enabled
        };
        assert!(parse(&[]), "absent flag keeps reporting on");
        assert!(parse(&["--rcs-filter.deny-report-enabled"]), "bare flag means true");
        assert!(parse(&["--rcs-filter.deny-report-enabled=true"]));
        assert!(!parse(&["--rcs-filter.deny-report-enabled=false"]));
        assert!(!parse(&["--rcs-filter.deny-report-enabled", "false"]));
    }
}
