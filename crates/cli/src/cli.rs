//! Unified Rings CLI parser composing optional `node`, `tui`, and `turn` subcommands.

use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
#[cfg(feature = "node")]
use rings_node::logging::LogLevel;

#[cfg(feature = "node")]
pub(crate) use crate::node_cli::*;

#[derive(Parser, Debug)]
#[command(about, version, author)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,

    #[cfg(feature = "node")]
    #[arg(long, default_value_t = LogLevel::default(), value_enum, env)]
    pub(crate) log_level: LogLevel,

    #[arg(
        long,
        value_enum,
        default_value = "multi-thread",
        env,
        help = "Tokio runtime scheduler for this process"
    )]
    pub(crate) runtime: RuntimeFlavor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum RuntimeFlavor {
    MultiThread,
    CurrentThread,
}

impl RuntimeFlavor {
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

#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum Command {
    #[cfg(feature = "node")]
    #[command(about = "Initializes a node with the given configuration.")]
    Init(InitCommand),
    #[cfg(feature = "node")]
    #[command(about = "Creates a new delegatee signing key.")]
    NewDelegation(NewDelegationCommand),
    #[cfg(feature = "node")]
    #[command(about = "Runs a foreground, composable Rings node.")]
    Run(Box<RunCommand>),
    #[cfg(feature = "node")]
    #[command(about = "Provides chat room-like functionality on the Rings Network.")]
    Pubsub(PubsubCommand),
    #[cfg(feature = "node")]
    #[command(about = "Connects to a remote peer.", subcommand)]
    Connect(ConnectCommand),
    #[cfg(feature = "node")]
    #[command(about = "Manages peers on the network.", subcommand)]
    Peer(PeerCommand),
    #[cfg(feature = "node")]
    #[command(about = "Sends a message to another peer.", subcommand)]
    Send(SendCommand),
    #[cfg(feature = "node")]
    #[command(about = "Registers or looks up a service on the network.", subcommand)]
    Service(ServiceCommand),
    #[cfg(feature = "node")]
    #[command(
        about = "Reads raw normalized elements of a DHT registry topic.",
        subcommand
    )]
    Registry(RegistryCommand),
    #[cfg(feature = "node")]
    #[command(
        about = "Inspects onion exit descriptors or invokes 1-stage Kleisli onion loops.",
        subcommand
    )]
    Onion(OnionCommand),
    #[cfg(feature = "node")]
    #[command(
        about = "Show information of swarm. Include transport table, successors, predecessor, and finger table."
    )]
    Inspect(InspectCommand),
    #[cfg(feature = "tui")]
    #[command(about = "Launches the interactive Rings Terminal User Interface (TUI).")]
    Tui(Box<rings_tui::config::TuiArgs>),
    #[cfg(feature = "turn")]
    #[command(
        about = "Runs the Rings TURN server, TURN overlay service, or TURN ticket client commands.",
        subcommand
    )]
    Turn(TurnSubcommand),
}

#[cfg(feature = "turn")]
#[derive(Subcommand, Debug)]
#[command(rename_all = "kebab-case")]
pub(crate) enum TurnSubcommand {
    /// Start the standalone RFC 5766 stateless TURN server (`rings-turn`).
    Server(Box<rings_turn::cli::ServerArgs>),
    /// Mint a `turn://tkt-...:<credential>@host:port` stateless AEAD lease URL from `--ticket-key`.
    Mint(rings_turn::cli::MintArgs),
    /// Overlay TURN service daemon and ticket client commands (`rings-turn-service`).
    #[command(flatten)]
    Service(rings_turn_service::cli::Commands),
}
