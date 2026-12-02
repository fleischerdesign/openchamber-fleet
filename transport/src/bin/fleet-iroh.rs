//! `fleet-iroh`: the controller-side iroh transport helper.
//!
//! `connect` is a spawned mode: protocol bytes on stdin/stdout, agent stderr and helper
//! diagnostics on stderr. On failure it prints exactly one `fleet-iroh: <slug>: <message>` line
//! and exits with the documented status.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use clap::{Parser, Subcommand};
use fleet_transport::client::{ClientConfig, HelperError, HelperResult, run_connect};
use fleet_transport::config::RelaySetting;
use fleet_transport::key;
use iroh::EndpointId;

#[derive(Parser)]
#[command(
    name = "fleet-iroh",
    version,
    about = "Bridge local stdio to one fleet-agent session over iroh"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print this controller's endpoint ID (creates the key if absent)
    Id {
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
    },
    /// Dial one node and bridge stdin/stdout to its agent session
    Connect {
        /// Node endpoint ID as 64 lowercase hex characters
        #[arg(long, value_name = "HEX64")]
        node: String,
        /// Existing controller key file (mode must not grant group/other access)
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// n0, disabled, or a custom http(s) relay URL
        #[arg(long, default_value = "n0", value_name = "n0|disabled|URL")]
        relay: String,
        /// Direct UDP address hint; repeatable
        #[arg(long = "addr", value_name = "IP:PORT")]
        addr: Vec<String>,
        /// Deadline for the QUIC handshake
        #[arg(
            long = "connect-timeout-ms",
            default_value_t = 10_000,
            value_name = "MS"
        )]
        connect_timeout_ms: u64,
    },
}

#[tokio::main]
async fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            use clap::error::ErrorKind;
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                print!("{error}");
                std::process::exit(0);
            }
            let message = error.to_string();
            let first = message.lines().next().unwrap_or("invalid command line");
            eprintln!("fleet-iroh: usage: {first}");
            std::process::exit(2);
        }
    };
    let result = match cli.command {
        Command::Id { key } => run_id(&key),
        Command::Connect {
            node,
            key,
            relay,
            addr,
            connect_timeout_ms,
        } => run_connect_cli(node, key, relay, addr, connect_timeout_ms).await,
    };
    // `tokio::io::stdin` uses a blocking pool thread. Returning from `main` would wait for that
    // thread even after the session ended, so exit explicitly once the bridge has flushed.
    match result {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            if fleet_transport::client::stderr_trailing_partial() {
                eprintln!();
            }
            eprintln!(
                "fleet-iroh: {}: {}",
                error.slug,
                fleet_transport::client::sanitize_diagnostic(&error.message)
            );
            std::process::exit(i32::from(error.exit));
        }
    }
}

fn run_id(path: &Path) -> HelperResult<()> {
    let key =
        key::load_or_create(path).map_err(|error| HelperError::config(format!("{error:#}")))?;
    println!("{}", key.public());
    Ok(())
}

async fn run_connect_cli(
    node: String,
    key_path: PathBuf,
    relay: String,
    addrs: Vec<String>,
    connect_timeout_ms: u64,
) -> HelperResult<()> {
    let node = parse_node(&node)?;
    let relay = RelaySetting::parse(&relay).map_err(HelperError::config)?;
    let addrs = addrs
        .iter()
        .map(|value| {
            SocketAddr::from_str(value)
                .map_err(|error| HelperError::config(format!("invalid --addr {value:?}: {error}")))
        })
        .collect::<HelperResult<Vec<_>>>()?;
    if connect_timeout_ms == 0 {
        return Err(HelperError::config(
            "--connect-timeout-ms must be greater than zero",
        ));
    }
    let key = key::load_existing_strict(&key_path)
        .map_err(|error| HelperError::config(format!("{error:#}")))?;

    let mut config = ClientConfig::new(node, key);
    config.relay = relay;
    config.addrs = addrs;
    config.connect_timeout = Duration::from_millis(connect_timeout_ms);
    run_connect(config).await
}

fn parse_node(value: &str) -> HelperResult<EndpointId> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HelperError::config(format!(
            "--node must be 64 hex characters, got {value:?}"
        )));
    }
    value
        .parse::<EndpointId>()
        .map_err(|error| HelperError::config(format!("invalid --node: {error}")))
}
