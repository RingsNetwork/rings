//! Standalone CLI entrypoint for `rings-turn`.

use std::process::ExitCode;

use clap::Parser;
use rings_turn::cli::run_cli;
use rings_turn::cli::Cli;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rings-turn: {error}");
            ExitCode::FAILURE
        }
    }
}
