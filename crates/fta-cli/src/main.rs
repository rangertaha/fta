//! `fta`: the command-line client (and, from M1e, the MCP server `fta mcp`).
//!
//! Authentication: local calls act as the server's owner; set `FTA_TOKEN` to act as another
//! principal (e.g. an AI agent's).
//!
//! A thin client of `ftad`: it never touches storage or brokers itself (`cargo xtask layers`
//! rule 6).

mod agent;
mod auth;
mod data;
mod deploy;
mod format;
mod identity;
mod mcp;
mod publisher;
mod remote;
mod rpc;
mod runs;
mod server;
mod vault;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

/// The fta command-line client.
#[derive(Parser, Debug)]
#[command(name = "fta", version, about, long_about = None)]
struct Cli {
    /// Instance name (selects the data directory and socket).
    #[arg(long, global = true, env = "FTA_INSTANCE")]
    instance: Option<String>,
    /// Data directory of the instance.
    #[arg(long, global = true, env = "FTA_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Client socket of the instance.
    #[arg(long, global = true, env = "FTA_SOCKET")]
    socket: Option<PathBuf>,
    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// Run against a remote server, using a profile from `fta remote add` (mTLS).
    #[arg(long, global = true, env = "FTA_REMOTE")]
    remote: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Manage the local ftad server.
    #[command(subcommand)]
    Server(server::ServerCmd),
    /// Show who you are to the server (set FTA_TOKEN to act as another principal).
    Whoami,
    /// Manage principals (humans and AI agents).
    #[command(subcommand)]
    Principal(identity::PrincipalCmd),
    /// Read and verify the tamper-evident audit log.
    #[command(subcommand)]
    Audit(identity::AuditCmd),
    /// Initialize, unseal and seal the secrets vault.
    #[command(subcommand)]
    Vault(vault::VaultCmd),
    /// Store and read secrets (broker and provider keys, tokens).
    #[command(subcommand)]
    Secret(vault::SecretCmd),
    /// Second factor (2FA) for human-only operations.
    #[command(subcommand)]
    Auth(auth::AuthCmd),
    /// Remote access over mTLS: set up, issue client certificates, manage profiles.
    #[command(subcommand)]
    Remote(remote::RemoteCmd),
    /// Publisher keys (Ed25519) that sign published agents.
    #[command(subcommand)]
    Publisher(publisher::PublisherCmd),
    /// Historical data: providers, backfill into the server's lake, coverage, bars.
    #[command(subcommand)]
    Data(data::DataCmd),
    /// Create agent projects and run the inner loop (`fta agent new`, `fta agent dev`).
    #[command(subcommand)]
    Agent(agent::AgentCmd),
    /// Backtest an agent binary (the inner loop): `fta test target/debug/ref-trend -p fast=10`.
    Test(runs::TestArgs),
    /// Run records: list, show, compare.
    #[command(subcommand)]
    Runs(runs::RunsCmd),
    /// Serve the Model Context Protocol on stdio, for AI agents (needs FTA_TOKEN or --remote).
    Mcp {
        /// Serve as the local owner (normally refused: give the agent its own AI principal).
        #[arg(long)]
        as_owner: bool,
    },
}

/// Resolved locations for the selected instance.
#[derive(Clone, Debug)]
pub struct Target {
    /// Instance name.
    pub instance: String,
    /// Data directory.
    pub data_dir: PathBuf,
    /// Client socket.
    pub socket: PathBuf,
    /// Whether `--data-dir` / `--socket` were given explicitly (passed through to `ftad`).
    pub explicit: (bool, bool),
    /// JSON output.
    pub json: bool,
    /// Remote profile name (`--remote`), if any.
    pub remote: Option<String>,
}

/// Exit code when the server is not running (as `systemctl status`).
pub const EXIT_NOT_RUNNING: u8 = 3;

fn resolve(cli: &Cli) -> anyhow::Result<Target> {
    use anyhow::Context;
    let instance = cli
        .instance
        .clone()
        .unwrap_or_else(|| fta_rpc::paths::DEFAULT_INSTANCE.to_owned());
    if !fta_rpc::paths::valid_instance(&instance) {
        anyhow::bail!(
            "invalid instance name {instance:?}: use 1-32 characters from a-z, 0-9, '-' and '_'"
        );
    }
    let data_dir = match &cli.data_dir {
        Some(d) => d.clone(),
        None => fta_rpc::paths::data_dir(&instance)
            .context("cannot determine a data directory: set --data-dir, FTA_DATA_DIR or HOME")?,
    };
    let socket = cli
        .socket
        .clone()
        .unwrap_or_else(|| fta_rpc::paths::socket_path(&instance, &data_dir));
    Ok(Target {
        instance,
        data_dir,
        socket,
        explicit: (cli.data_dir.is_some(), cli.socket.is_some()),
        json: cli.json,
        remote: cli.remote.clone().filter(|r| !r.is_empty()),
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = async {
        let target = resolve(&cli)?;
        match cli.command {
            Command::Server(cmd) => server::run(cmd, &target).await,
            Command::Whoami => identity::whoami(&target).await,
            Command::Principal(cmd) => identity::principal(cmd, &target).await,
            Command::Audit(cmd) => identity::audit(cmd, &target).await,
            Command::Vault(cmd) => vault::vault(cmd, &target).await,
            Command::Secret(cmd) => vault::secret(cmd, &target).await,
            Command::Auth(cmd) => auth::run(cmd, &target).await,
            Command::Remote(cmd) => remote::run(cmd, &target).await,
            Command::Mcp { as_owner } => mcp::run(&target, as_owner).await,
            Command::Test(a) => runs::test(a, &target).await,
            Command::Agent(cmd) => agent::run(cmd, &target).await,
            Command::Data(cmd) => data::run(cmd, &target).await,
            Command::Publisher(cmd) => publisher::run(cmd, &target).await,
            Command::Runs(cmd) => runs::runs(cmd, &target).await,
        }
    }
    .await;
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
