//! Standalone CLI entrypoint for `rings-turn-service`.

use clap::Parser;
use rings_turn_service::cli::run_cli;
use rings_turn_service::cli::Cli;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match run_cli(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
