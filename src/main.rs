//! Process entry point for Schedox, a cron scheduler for Compose containers.
//!
//! Configuration is read from the environment. Exit code 2 means the
//! configuration was rejected. Exit code 1 means Schedox stopped
//! because Docker or its own scope could not be established.

#![forbid(unsafe_code)]

mod config;
mod docker_api;
mod healthchecks;
mod identity;
mod labels;
mod plan;
mod scheduler;

use std::io::IsTerminal;
use std::process::ExitCode;

use tracing::error;

/// Loads configuration, installs the logger, and runs until the process is stopped.
#[tokio::main]
async fn main() -> ExitCode {
    let config = match config::Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Configuration: {error}");
            return ExitCode::from(2);
        }
    };

    tracing_subscriber::fmt()
        .with_max_level(config.log_level)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    if let Err(error) = scheduler::run(config).await {
        error!("{error}");
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
