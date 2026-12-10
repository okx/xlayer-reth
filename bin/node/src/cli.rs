//! X Layer node CLI.
//!
//! op-reth's `Cli` is hard-wired to `OpChainSpecParser`, which knows neither the X Layer named
//! chains (`xlayer-mainnet`, `xlayer-testnet`, `xlayer-devnet`) nor the `legacyXLayerBlock`
//! genesis override. This CLI runs the same commands as op-reth's, with [`XLayerChainSpecParser`],
//! and keeps op-reth's parsing guards: unsupported upstream arguments are hidden and rejected, and
//! engine state masking stays off.
//!
//! UPSTREAM-MIRROR(copy): okx/optimism@fe438fe8 `reth_optimism_cli::{Cli, Commands, CliApp}`
//! (`rust/op-reth/crates/cli/src/{lib,commands,app}.rs`). Re-check whenever deps/optimism moves.

use clap::{Parser, Subcommand};
use eyre::eyre;
use reth_cli_commands::{
    common::CliNodeTypes,
    config_cmd, db, dump_genesis, init_cmd, init_state,
    launcher::FnLauncher,
    node::{self, NoArgs},
    p2p, prune, re_execute, stage,
};
use reth_cli_runner::CliRunner;
use reth_db::DatabaseEnv;
use reth_node_builder::{NodeBuilder, WithLaunchContext};
use reth_node_core::{
    args::{DefaultEngineValues, LogArgs, OtlpInitStatus, OtlpLogsStatus, TraceArgs},
    version::version_metadata,
};
use reth_node_metrics::recorder::install_prometheus_recorder;
use reth_optimism_chainspec::OpChainSpec;
use reth_optimism_cli::{commands::op_proofs, metrics::register_hardfork_activation_metrics};
use reth_optimism_consensus::OpBeaconConsensus;
use reth_optimism_node::{OpExecutorProvider, OpNode};
use reth_optimism_primitives::OpPrimitives;
use reth_rpc_server_types::{DefaultRpcModuleValidator, RpcModuleValidator};
use std::{ffi::OsString, fmt, future::Future, sync::Arc};
use tracing::{info, warn};
use xlayer_chainspec::XLayerChainSpecParser;

/// The X Layer node CLI.
#[derive(Debug, Parser)]
#[command(author, name = version_metadata().name_client.as_ref(), version = version_metadata().short_version.as_ref(), long_version = version_metadata().long_version.as_ref(), about = "Reth", long_about = None)]
pub(crate) struct Cli<Ext: clap::Args + fmt::Debug> {
    /// The command to run
    #[command(subcommand)]
    pub command: Commands<Ext>,

    /// The logging configuration for the CLI.
    #[command(flatten)]
    pub logs: LogArgs,

    /// The metrics configuration for the CLI.
    #[command(flatten)]
    pub traces: TraceArgs,
}

/// Commands to be executed.
#[derive(Debug, Subcommand)]
pub(crate) enum Commands<Ext: clap::Args + fmt::Debug = NoArgs> {
    /// Start the node
    #[command(name = "node")]
    Node(Box<node::NodeCommand<XLayerChainSpecParser, Ext>>),
    /// Initialize the database from a genesis file.
    #[command(name = "init")]
    Init(init_cmd::InitCommand<XLayerChainSpecParser>),
    /// Initialize the database from a state dump file.
    #[command(name = "init-state")]
    InitState(XLayerInitStateCommand),
    /// Dumps genesis block JSON configuration to stdout.
    DumpGenesis(dump_genesis::DumpGenesisCommand<XLayerChainSpecParser>),
    /// Database debugging utilities
    #[command(name = "db")]
    Db(db::Command<XLayerChainSpecParser>),
    /// Manipulate individual stages.
    #[command(name = "stage")]
    Stage(Box<stage::Command<XLayerChainSpecParser>>),
    /// P2P Debugging utilities
    #[command(name = "p2p")]
    P2P(Box<p2p::Command<XLayerChainSpecParser>>),
    /// Write config to stdout
    #[command(name = "config")]
    Config(config_cmd::Command),
    /// Prune according to the configuration without any limits
    #[command(name = "prune")]
    Prune(prune::PruneCommand<XLayerChainSpecParser>),
    /// Re-execute blocks in parallel to verify historical sync correctness.
    #[command(name = "re-execute")]
    ReExecute(re_execute::Command<XLayerChainSpecParser>),
    /// Manage storage of historical proofs in expanded trie db in fault proof window.
    ///
    /// op-reth only ships this command for its own chain spec parser, so `--chain` takes the
    /// standard OP chains or a genesis file here, not the X Layer named chains.
    #[command(name = "proofs")]
    OpProofs(op_proofs::Command),
}

impl<Ext: clap::Args + fmt::Debug> Commands<Ext> {
    /// Returns the underlying chain being used for commands
    fn chain_spec(&self) -> Option<&Arc<OpChainSpec>> {
        match self {
            Self::Node(cmd) => cmd.chain_spec(),
            Self::Init(cmd) => cmd.chain_spec(),
            Self::InitState(cmd) => cmd.init_state.chain_spec(),
            Self::DumpGenesis(cmd) => cmd.chain_spec(),
            Self::Db(cmd) => cmd.chain_spec(),
            Self::Stage(cmd) => cmd.chain_spec(),
            Self::P2P(cmd) => cmd.chain_spec(),
            Self::Config(_) => None,
            Self::Prune(cmd) => cmd.chain_spec(),
            Self::ReExecute(cmd) => cmd.chain_spec(),
            Self::OpProofs(cmd) => cmd.chain_spec(),
        }
    }
}

/// Initializes the database from a state dump file.
///
/// Keeps op-reth's `--without-ovm` flag. op-reth's hardcoded OP-mainnet Bedrock header path does
/// not apply to X Layer chains, so the flag maps to upstream's `--without-evm` like it does for
/// every chain other than OP mainnet.
#[derive(Debug, Parser)]
pub(crate) struct XLayerInitStateCommand {
    #[command(flatten)]
    init_state: init_state::InitStateCommand<XLayerChainSpecParser>,

    /// Initialize the state without relying on OVM or EVM historical data (same as
    /// `--without-evm`).
    #[arg(long, default_value = "false")]
    without_ovm: bool,
}

impl XLayerInitStateCommand {
    async fn execute<N: CliNodeTypes<ChainSpec = OpChainSpec, Primitives = OpPrimitives>>(
        mut self,
        runtime: reth_tasks::Runtime,
    ) -> eyre::Result<()> {
        if self.without_ovm {
            self.init_state.without_evm = true;
        }
        self.init_state.execute::<N>(runtime).await
    }
}

impl<Ext: clap::Args + fmt::Debug> Cli<Ext> {
    /// Returns the clap command with all `DENIED_ARGS` and the state masking flag hidden from help
    /// output.
    fn command_with_denied_args_hidden() -> clap::Command {
        // Default state masking to off before clap reads the global engine defaults. If another
        // caller initialized them first, the post-parse check still rejects a nonzero value.
        let _ = DefaultEngineValues::default().with_num_state_masking_blocks(0).try_init();

        <Self as clap::CommandFactory>::command().mut_subcommands(hide_denied_args)
    }

    /// Parses the CLI from the given iterator, hiding `DENIED_ARGS` from help output and
    /// returning a hard error when one is used.
    pub(crate) fn try_parse_with_denied_args_from<I, T>(itr: I) -> Result<Self, clap::error::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let mut cmd = Self::command_with_denied_args_hidden();
        let mut matches = cmd.try_get_matches_from_mut(itr)?;
        // Clap still accepts hidden arguments, so denied ones are rejected post-parse.
        if let Some(help) = find_denied_arg(&matches) {
            return Err(cmd.error(clap::error::ErrorKind::ValueValidation, help));
        }
        // Checks the effective value, so a nonzero value from the environment or from engine
        // defaults initialized elsewhere is rejected too.
        if let Some(node) = matches.subcommand_matches("node")
            && node.get_one::<u64>(STATE_MASKING_ARG).is_some_and(|blocks| *blocks != 0)
        {
            return Err(
                cmd.error(clap::error::ErrorKind::ValueValidation, STATE_MASKING_UNSUPPORTED_HELP)
            );
        }
        <Self as clap::FromArgMatches>::from_arg_matches_mut(&mut matches)
    }

    /// Like [`Self::try_parse_with_denied_args_from`], exiting with the clap error on failure.
    pub(crate) fn parse_with_denied_args_from<I, T>(itr: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        Self::try_parse_with_denied_args_from(itr).unwrap_or_else(|err| err.exit())
    }

    /// Executes the parsed command, launching the node through `launcher` for `node`.
    pub(crate) fn run<L, Fut>(mut self, launcher: L) -> eyre::Result<()>
    where
        L: FnOnce(WithLaunchContext<NodeBuilder<DatabaseEnv, OpChainSpec>>, Ext) -> Fut,
        Fut: Future<Output = eyre::Result<()>>,
    {
        let runner = CliRunner::try_default_runtime()?;

        // Add network name if available to the logs dir
        if let Some(chain_spec) = self.command.chain_spec() {
            self.logs.log_file_directory =
                self.logs.log_file_directory.join(chain_spec.chain.to_string());
        }

        let _guard = self.init_tracing(&runner)?;

        // Install the prometheus recorder to be sure to record all metrics
        install_prometheus_recorder();
        if let Some(chain_spec) = self.command.chain_spec() {
            register_hardfork_activation_metrics(chain_spec);
        }

        let components = |spec: Arc<OpChainSpec>| {
            (OpExecutorProvider::optimism(spec.clone()), Arc::new(OpBeaconConsensus::new(spec)))
        };

        match self.command {
            Commands::Node(command) => {
                // Validate RPC modules using op-reth's default validator
                if let Some(http_api) = &command.rpc.http_api {
                    DefaultRpcModuleValidator::validate_selection(http_api, "http.api")
                        .map_err(|e| eyre!("{e}"))?;
                }
                if let Some(ws_api) = &command.rpc.ws_api {
                    DefaultRpcModuleValidator::validate_selection(ws_api, "ws.api")
                        .map_err(|e| eyre!("{e}"))?;
                }

                let launcher =
                    FnLauncher::new::<XLayerChainSpecParser, Ext>(async move |builder, ext| {
                        launcher(builder, ext).await
                    });
                runner.run_command_until_exit(|ctx| command.execute(ctx, launcher))
            }
            Commands::Init(command) => {
                let runtime = runner.runtime();
                runner.run_blocking_until_ctrl_c(command.execute::<OpNode>(runtime))
            }
            Commands::InitState(command) => {
                let runtime = runner.runtime();
                runner.run_blocking_until_ctrl_c(command.execute::<OpNode>(runtime))
            }
            Commands::DumpGenesis(command) => runner.run_blocking_until_ctrl_c(command.execute()),
            Commands::Db(command) => {
                runner.run_blocking_command_until_exit(|ctx| command.execute::<OpNode>(ctx))
            }
            Commands::Stage(command) => {
                runner.run_command_until_exit(|ctx| command.execute::<OpNode, _>(ctx, components))
            }
            Commands::P2P(command) => runner.run_until_ctrl_c(command.execute::<OpNode>()),
            Commands::Config(command) => runner.run_until_ctrl_c(command.execute()),
            Commands::Prune(command) => {
                runner.run_command_until_exit(|ctx| command.execute::<OpNode>(ctx))
            }
            Commands::ReExecute(command) => {
                let runtime = runner.runtime();
                runner.run_until_ctrl_c(command.execute::<OpNode>(components, runtime))
            }
            Commands::OpProofs(command) => {
                let runtime = runner.runtime();
                runner.run_blocking_until_ctrl_c(command.execute::<OpNode>(runtime))
            }
        }
    }

    /// Initializes tracing with the configured options, returning the guard that must outlive the
    /// command.
    fn init_tracing(&mut self, runner: &CliRunner) -> eyre::Result<reth_tracing::TracingGuards> {
        let mut layers = reth_tracing::Layers::new();

        let otlp_status = runner.block_on(self.traces.init_otlp_tracing(&mut layers))?;
        let otlp_logs_status = runner.block_on(self.traces.init_otlp_logs(&mut layers))?;

        let guard = self.logs.init_tracing_with_layers(layers, false)?;
        info!(target: "reth::cli", "Initialized tracing, debug log directory: {}", self.logs.log_file_directory);

        match otlp_status {
            OtlpInitStatus::Started(endpoint) => {
                info!(target: "reth::cli", "Started OTLP {:?} tracing export to {endpoint}", self.traces.protocol);
            }
            OtlpInitStatus::NoFeature => {
                warn!(target: "reth::cli", "Provided OTLP tracing arguments do not have effect, compile with the `otlp` feature")
            }
            OtlpInitStatus::Disabled => {}
        }

        match otlp_logs_status {
            OtlpLogsStatus::Started(endpoint) => {
                info!(target: "reth::cli", "Started OTLP {:?} logs export to {endpoint}", self.traces.protocol);
            }
            OtlpLogsStatus::NoFeature => {
                warn!(target: "reth::cli", "Provided OTLP logs arguments do not have effect, compile with the `otlp-logs` feature")
            }
            OtlpLogsStatus::Disabled => {}
        }

        Ok(guard)
    }
}

/// Upstream reth CLI arguments that op-reth does not support, as
/// `(subcommand, argument id, error shown when used)` entries. The subcommand is matched by name
/// at any nesting level; [`ANY_SUBCOMMAND`] matches every subcommand.
///
/// UPSTREAM-MIRROR(copy): okx/optimism@fe438fe8 `reth_optimism_cli::DENIED_ARGS`
const DENIED_ARGS: &[(&str, &str, &str)] = &[
    ("node", "minimal", MINIMAL_REMOVED_HELP),
    ("node", "max_bals", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "max_bals_bytes", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "cache_computed_bals", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "prewarm_bals", BAL_ARGS_UNSUPPORTED_HELP),
    // Part of the database args, which most subcommands take.
    (ANY_SUBCOMMAND, "balstore_cache_size", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "bal_parallel_execution_disabled", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "bal_parallel_state_root_disabled", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "disable_bal_batch_io", BAL_ARGS_UNSUPPORTED_HELP),
    // snap/2 syncs from block access lists, which OP blocks never carry. Part of the network
    // args, which `node`, `p2p` and `stage run` take.
    (ANY_SUBCOMMAND, "snap_v2", BAL_ARGS_UNSUPPORTED_HELP),
    ("node", "cpu_cores", CPU_CORES_UNSUPPORTED_HELP),
    ("node", "prewarm_reuse", PREWARM_REUSE_NO_EFFECT_HELP),
    ("node", "lazy_kzg_settings", LAZY_KZG_SETTINGS_NO_EFFECT_HELP),
];

/// `DENIED_ARGS` subcommand wildcard.
const ANY_SUBCOMMAND: &str = "*";

/// Returns the `DENIED_ARGS` entries that apply to the subcommand named `subcommand`.
fn denied_args_for(
    subcommand: &str,
) -> impl Iterator<Item = &'static (&'static str, &'static str, &'static str)> {
    DENIED_ARGS.iter().filter(move |(sub, _, _)| *sub == ANY_SUBCOMMAND || *sub == subcommand)
}

/// Hides `DENIED_ARGS` and the state masking flag on `cmd` and all of its nested subcommands.
fn hide_denied_args(cmd: clap::Command) -> clap::Command {
    let name = cmd.get_name().to_string();
    // `mut_subcommand`/`mut_arg` move the modified entry to the end of help output, so use the
    // order-preserving `mut_subcommands`/`mut_args` instead.
    cmd.mut_args(|arg| {
        let id = arg.get_id().as_str();
        if (name == "node" && id == STATE_MASKING_ARG)
            || denied_args_for(&name).any(|(_, arg_id, _)| *arg_id == id)
        {
            arg.hide(true)
        } else {
            arg
        }
    })
    .mut_subcommands(hide_denied_args)
}

/// Returns the error of the first `DENIED_ARGS` entry set from any source other than its default
/// (the command line or an environment variable) anywhere in the selected subcommand chain.
fn find_denied_arg(matches: &clap::ArgMatches) -> Option<&'static str> {
    let (name, sub) = matches.subcommand()?;
    denied_args_for(name)
        .find(|(_, id, _)| {
            // `value_source` panics on ids the subcommand doesn't define, so check that first.
            sub.try_get_raw(id).is_ok()
                && sub
                    .value_source(id)
                    .is_some_and(|source| source != clap::parser::ValueSource::DefaultValue)
        })
        .map(|(_, _, help)| *help)
        .or_else(|| find_denied_arg(sub))
}

/// Startup error for `--minimal`, which configures pruning (including block-body pruning) that
/// op-node derivation cannot tolerate.
const MINIMAL_REMOVED_HELP: &str = "--minimal is not supported by op-reth and has been removed.\n\nIt prunes block bodies to a fixed 10,064-block window, which breaks op-node derivation\n(op-node reads the L1-info deposit transaction from historical block bodies).\n\nFor a pruned (non-archive) node, use the supported pruning recipe instead:\n  --prune.minimum-distance <BLOCKS>\n  --prune.receipts.distance <BLOCKS>\n  --prune.account-history.distance <BLOCKS>\n  --prune.storage-history.distance <BLOCKS>\nDo NOT prune block bodies.\n\nSee https://docs.optimism.io/node-operators/guides/management/archive-node#pruning-op-reth";

/// Startup error for block access list options, which are not useful on OP chains.
const BAL_ARGS_UNSUPPORTED_HELP: &str = "Block access list options are not supported by op-reth.\n\nOP blocks do not carry EIP-7928 block access lists.";

/// Startup error for `--cpu-cores`, which op-reth does not use to size its runtime.
const CPU_CORES_UNSUPPORTED_HELP: &str = "--cpu-cores is not supported by op-reth yet.\n\nop-reth does not size its runtime from it, so it would enable the CPU-gated state root task\nwithout sizing the thread pools to match. Give the node more CPUs instead.";

/// Startup error for `--engine.prewarm-reuse`; see the `ConfigureEvm` impl of `OpEvmConfig`.
const PREWARM_REUSE_NO_EFFECT_HELP: &str = "--engine.prewarm-reuse has no effect on op-reth.\n\nOP block execution never reuses prewarm results: it adds per-transaction fee and post-exec\nwork that a speculative prewarm result does not capture.";

/// Startup error for `--debug.lazy-kzg-settings`: op-reth's pool never loads KZG settings eagerly.
const LAZY_KZG_SETTINGS_NO_EFFECT_HELP: &str = "--debug.lazy-kzg-settings has no effect on op-reth.\n\nop-reth's transaction pool does not accept blob transactions, so it never loads the KZG\ntrusted setup on startup.";

/// Argument id of upstream `--engine.num-state-masking-blocks`.
///
/// op-reth runs with state masking off: it defaults the flag to 0, hides it, and rejects any
/// nonzero value from the command line or `RETH_ENGINE_NUM_STATE_MASKING_BLOCKS`. Unlike
/// `DENIED_ARGS`, an explicit 0 stays accepted. See [`STATE_MASKING_UNSUPPORTED_HELP`].
const STATE_MASKING_ARG: &str = "num_state_masking_blocks";

/// Startup error for a nonzero state masking window.
const STATE_MASKING_UNSUPPORTED_HELP: &str = "--engine.num-state-masking-blocks must be 0 on op-reth.\n\nState masking leaves the on-disk state trie behind the persisted tip. After an unclean shutdown\nwith masking on, op-reth releases before reth v2.6.0 cannot open the datadir, and upstream\nstill has open bugs in the masked-trie code paths.";

#[cfg(test)]
mod tests {
    use super::*;
    use reth_optimism_node::args::RollupArgs;

    type TestCli = Cli<RollupArgs>;

    fn parse(args: &[&str]) -> Result<TestCli, clap::error::Error> {
        TestCli::try_parse_with_denied_args_from(args)
    }

    #[test]
    fn parses_xlayer_named_chains() {
        for chain in ["xlayer-mainnet", "xlayer-testnet", "xlayer-devnet"] {
            let cli = parse(&["xlayer-reth-node", "node", "--chain", chain]).unwrap();
            let Commands::Node(cmd) = &cli.command else { panic!("expected node command") };
            assert_eq!(cmd.chain.chain().id(), cli.command.chain_spec().unwrap().chain().id());
        }
        let cli = parse(&["xlayer-reth-node", "node", "--chain", "xlayer-mainnet"]).unwrap();
        assert_eq!(cli.command.chain_spec().unwrap().chain().id(), 196);
    }

    #[test]
    fn state_masking_defaults_to_off() {
        let cli = parse(&["xlayer-reth-node", "node"]).unwrap();
        let Commands::Node(cmd) = cli.command else { panic!("expected node command") };
        assert_eq!(cmd.engine.num_state_masking_blocks, 0);

        // An explicit 0 stays accepted.
        assert!(
            parse(&["xlayer-reth-node", "node", "--engine.num-state-masking-blocks", "0"]).is_ok()
        );
    }

    #[test]
    fn nonzero_state_masking_is_rejected() {
        let err = parse(&["xlayer-reth-node", "node", "--engine.num-state-masking-blocks", "30"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("must be 0 on op-reth"), "{err}");
    }

    #[test]
    fn denied_args_are_rejected() {
        let err = parse(&["xlayer-reth-node", "node", "--minimal"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("--minimal is not supported by op-reth"), "{err}");
    }

    #[test]
    fn init_state_keeps_without_ovm() {
        let cli = parse(&[
            "xlayer-reth-node",
            "init-state",
            "--chain",
            "xlayer-testnet",
            "--without-ovm",
            "state.jsonl",
        ])
        .unwrap();
        let Commands::InitState(cmd) = cli.command else { panic!("expected init-state command") };
        assert!(cmd.without_ovm);
        assert_eq!(cmd.init_state.chain_spec().unwrap().chain().id(), 1952);
    }
}
