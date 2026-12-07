//! Unified Rings Network command-line entrypoint (`rings-cli`).

#![deny(missing_docs)]
#![deny(clippy::missing_docs_in_private_items)]

#[cfg(not(any(feature = "node", feature = "tui", feature = "turn")))]
compile_error!("rings-cli requires at least one feature: `node`, `tui`, or `turn`");

use clap::Parser;
use cli::Cli;
use cli::Command;
#[cfg(feature = "turn")]
use cli::TurnSubcommand;
#[cfg(feature = "node")]
use rings_node::logging::init_logging;

/// Top-level command-line parser composing enabled feature subcommands.
mod cli;
/// Node-specific CLI argument definitions.
#[cfg(feature = "node")]
mod node_cli;
/// Node-specific subcommand execution handlers.
#[cfg(feature = "node")]
mod node_exec;

/// Parse CLI arguments, build the selected Tokio runtime, and execute the command.
fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();

    let cli = Cli::parse();
    let runtime = cli.runtime.build()?;
    runtime.block_on(run(cli))
}

/// Dispatch the top-level parsed CLI command to its feature handler.
async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        #[cfg(feature = "node")]
        Command::Node(cmd) => {
            init_logging(cli.log_level);
            cmd.run().await
        }
        #[cfg(feature = "tui")]
        Command::Tui(args) => rings_tui::run_from_args(*args)
            .await
            .map_err(|error| anyhow::anyhow!("{error}")),
        #[cfg(feature = "turn")]
        Command::Turn(cmd) => cmd.run().await,
    }
}

#[cfg(feature = "turn")]
impl TurnSubcommand {
    /// Execute this TURN subcommand.
    async fn run(self) -> anyhow::Result<()> {
        match self {
            Self::Server(args) => Ok(rings_turn::cli::run_server(*args).await?),
            Self::Mint(args) => Ok(rings_turn::cli::run_mint(&args)?),
            Self::Service(service_cmd) => rings_turn_service::cli::run_command(service_cmd).await,
        }
    }
}

/// Unit tests covering optional `tui` and `turn` CLI subcommand parsing.
#[cfg(all(test, any(feature = "tui", feature = "turn")))]
#[allow(clippy::missing_docs_in_private_items)]
mod feature_cli_tests {
    use clap::Parser;

    use super::Cli;
    use super::Command;

    #[cfg(feature = "tui")]
    #[test]
    fn tui_subcommand_parses() {
        let parsed = Cli::try_parse_from(["rings", "tui", "--config", "/tmp/rings.yaml"]);
        assert!(matches!(
            parsed,
            Ok(Cli {
                command: Command::Tui(_),
                ..
            })
        ));
    }

    #[cfg(feature = "turn")]
    #[test]
    fn turn_subcommands_parse() {
        let server = Cli::try_parse_from(["rings", "turn", "server", "--listen", "127.0.0.1:3478"]);
        assert!(matches!(
            server,
            Ok(Cli {
                command: Command::Turn(super::TurnSubcommand::Server(_)),
                ..
            })
        ));

        let lookup = Cli::try_parse_from(["rings", "turn", "lookup", "--json"]);
        assert!(matches!(
            lookup,
            Ok(Cli {
                command: Command::Turn(super::TurnSubcommand::Service(
                    rings_turn_service::cli::Commands::Lookup(_)
                )),
                ..
            })
        ));

        let ticket = Cli::try_parse_from(["rings", "turn", "ticket", "--ttl-secs", "30", "--json"]);
        assert!(matches!(
            ticket,
            Ok(Cli {
                command: Command::Turn(super::TurnSubcommand::Service(
                    rings_turn_service::cli::Commands::Ticket(_)
                )),
                ..
            })
        ));
    }
}
