//! `fleet-connector`: the node-side iroh transport service.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use fleet_transport::config::ConnectorConfig;
use fleet_transport::{connector, key};

#[derive(Parser)]
#[command(
    name = "fleet-connector",
    version,
    about = "Deliver one fleet-agent stdio session per iroh connection"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print this node's endpoint ID (creates the key if absent)
    Id {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
    },
    /// Validate the configuration, key, allowlist and agent, then print this node's endpoint ID
    Check {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
    },
    /// Run the connector service until SIGTERM or SIGINT
    Run {
        #[arg(long, value_name = "PATH")]
        config: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Id { config } => {
            let config = match load_config(&config) {
                Ok(config) => config,
                Err(code) => return code,
            };
            match key::load_or_create(&config.key) {
                Ok(key) => {
                    println!("{}", key.public());
                    ExitCode::SUCCESS
                }
                Err(error) => config_error(error),
            }
        }
        Command::Check { config } => {
            let config = match load_config(&config) {
                Ok(config) => config,
                Err(code) => return code,
            };
            match connector::check(&config) {
                Ok(node_id) => {
                    println!("{node_id}");
                    ExitCode::SUCCESS
                }
                Err(error) => config_error(error),
            }
        }
        Command::Run { config } => {
            let config = match load_config(&config) {
                Ok(config) => config,
                Err(code) => return code,
            };
            match connector::run(config).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("fleet-connector: {error:#}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

fn load_config(path: &Path) -> Result<ConnectorConfig, ExitCode> {
    ConnectorConfig::load(path).map_err(|error| {
        eprintln!("fleet-connector: {error:#}");
        ExitCode::from(3)
    })
}

fn config_error(error: anyhow::Error) -> ExitCode {
    eprintln!("fleet-connector: {error:#}");
    ExitCode::from(3)
}
