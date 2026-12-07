//! Unified Rings CLI parser composing optional `node`, `tui`, and `turn` subcommands.

use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
#[cfg(feature = "node")]
use rings_node::logging::LogLevel;

#[cfg(feature = "node")]
pub(crate) use crate::node_cli::NodeCommand;

/// Top-level `rings` command-line arguments.
#[derive(Parser, Debug)]
#[command(about, version, author)]
pub(crate) struct Cli {
    /// Selected subcommand to execute.
    #[command(subcommand)]
    pub(crate) command: Command,

    /// Logging verbosity for node subcommands.
    #[cfg(feature = "node")]
    #[arg(long, default_value_t = LogLevel::default(), value_enum, env)]
    pub(crate) log_level: LogLevel,

    /// Tokio runtime scheduler flavor for this process.
    #[arg(
        long,
        value_enum,
        default_value = "multi-thread",
        env,
        help = "Tokio runtime scheduler for this process"
    )]
    pub(crate) runtime: RuntimeFlavor,
}

/// Supported Tokio runtime scheduler flavors.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum RuntimeFlavor {
    /// Multi-threaded work-stealing scheduler.
    MultiThread,
    /// Single-threaded current-thread scheduler.
    CurrentThread,
}

impl RuntimeFlavor {
    /// Build a configured Tokio runtime for this scheduler flavor.
    pub(crate) fn build(self) -> std::io::Result<tokio::runtime::Runtime> {
        match self {
            Self::MultiThread => tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build(),
            Self::CurrentThread => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
        }
    }
}

/// Top-level `rings` subcommands assembled from enabled Cargo features.
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum Command {
    /// Rings P2P node daemon and JSON-RPC client subcommands.
    #[cfg(feature = "node")]
    #[command(flatten)]
    Node(NodeCommand),
    /// Interactive terminal UI for monitoring and controlling a running node.
    #[cfg(feature = "tui")]
    #[command(about = "Launches the interactive Rings Terminal User Interface (TUI).")]
    Tui(Box<rings_tui::config::TuiArgs>),
    /// Standalone TURN server, overlay TURN service, and TURN ticket client subcommands.
    #[cfg(any(feature = "turn-server", feature = "turn-service"))]
    #[command(
        about = "Runs the Rings TURN server, TURN overlay service, or TURN ticket client commands.",
        subcommand
    )]
    Turn(TurnSubcommand),
}

/// Subcommands grouped under `rings turn`.
#[cfg(any(feature = "turn-server", feature = "turn-service"))]
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum TurnSubcommand {
    /// Start the standalone RFC 5766 stateless TURN server (`rings-turn`).
    #[cfg(feature = "turn-server")]
    Server(Box<rings_turn::cli::ServerArgs>),
    /// Mint a `turn://tkt-...:<credential>@host:port` stateless AEAD lease URL from `--ticket-key`.
    /// Only exposed when built without `turn-service`, which provides the canonical `sign` command.
    #[cfg(all(feature = "turn-server", not(feature = "turn-service")))]
    Mint(rings_turn::cli::MintArgs),
    /// Overlay TURN service daemon and ticket client commands (`rings-turn-service`).
    #[cfg(feature = "turn-service")]
    #[command(flatten)]
    Service(rings_turn_service::cli::Commands),
}
