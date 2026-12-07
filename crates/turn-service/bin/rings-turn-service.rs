//! Standalone CLI entrypoint for `rings-turn-service`.

use clap::Parser;
use rings_turn_service::cli::run_cli;
use rings_turn_service::cli::Cli;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    run_cli(cli).await
}
