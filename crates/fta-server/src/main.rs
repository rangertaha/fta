//! `ftad` entry point.

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use tokio::signal::unix::{SignalKind, signal};

/// The fta server daemon. Runs in the foreground; `fta server start` runs it in the background.
#[derive(Parser, Debug)]
#[command(name = "ftad", version, about, long_about = None)]
struct Args {
    /// Instance name; selects the data directory and socket (several instances per machine).
    #[arg(long, env = "FTA_INSTANCE")]
    instance: Option<String>,
    /// Data directory [default: $XDG_DATA_HOME/fta/<instance> or ~/.local/share/fta/<instance>].
    #[arg(long, env = "FTA_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Client socket path [default: $XDG_RUNTIME_DIR/fta/<instance>/ftad.sock].
    #[arg(long, env = "FTA_SOCKET")]
    socket: Option<PathBuf>,
    /// Accept remote clients over mTLS on this address (e.g. `0.0.0.0:7443`). Needs
    /// `fta remote init` first.
    #[arg(long, env = "FTA_LISTEN")]
    listen: Option<String>,
    /// Log filter, e.g. `info` or `fta_server=debug`.
    #[arg(long, env = "FTA_LOG", default_value = "info")]
    log: String,
}

fn main() -> Result<()> {
    let args = Args::parse();
    fta_server::runtime::run(run(args))?
}

async fn run(args: Args) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_new(&args.log)?)
        .with_target(false)
        // Colour only on a terminal; `fta server start` sends output to a log file.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    let mut config =
        fta_server::config::Config::resolve(args.instance, args.data_dir, args.socket)?;
    config.listen = args.listen;
    let running = fta_server::daemon::start(config).await?;

    let mut term = signal(SignalKind::terminate())?;
    let mut requested = running.shutdown_requested();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("received SIGINT"),
        _ = term.recv() => tracing::info!("received SIGTERM"),
        _ = requested.wait_for(|stop| *stop) => {}
    }
    running.shutdown();
    running.wait().await
}
