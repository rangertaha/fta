//! The daemon lifecycle: take ownership of the data directory, serve the API on a private Unix
//! socket, shut down gracefully, and clean up.

use crate::clock::SystemClock;
use crate::config::Config;
use crate::lock::DataDirLock;
use crate::service::{ServerApi, ServerInfo};
use anyhow::{Context, Result, bail};
use fta_rpc::api::v1::server_service_server::ServerServiceServer;
use fta_spi::ports::Clock;
use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// A running server.
pub struct Running {
    socket_path: PathBuf,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<Result<()>>,
}

impl Running {
    /// The client socket the server listens on.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Asks the server to stop (idempotent).
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// A receiver that turns `true` when a shutdown has been requested (by [`Running::shutdown`]
    /// or by a client's `Shutdown` call).
    pub fn shutdown_requested(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Waits until the server has stopped and cleaned up.
    pub async fn wait(self) -> Result<()> {
        self.task.await.context("server task panicked")?
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// Removes a stale socket left by a crashed server; refuses if a live server owns it, or if the
/// path is not a socket.
fn clear_stale_socket(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if !meta.file_type().is_socket() {
        bail!(
            "{} exists and is not a socket; refusing to replace it",
            path.display()
        );
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        bail!("another server is already listening on {}", path.display());
    }
    fs::remove_file(path).with_context(|| format!("removing stale socket {}", path.display()))?;
    tracing::warn!(socket = %path.display(), "removed stale socket from a previous run");
    Ok(())
}

/// Starts the server: locks the data directory, binds the socket and begins serving.
pub async fn start(config: Config) -> Result<Running> {
    start_with_clock(config, Arc::new(SystemClock::default())).await
}

/// Like [`start`], with an injected clock (tests use a `ManualClock`).
pub async fn start_with_clock<C: Clock + 'static>(
    config: Config,
    clock: Arc<C>,
) -> Result<Running> {
    create_private_dir(&config.data_dir)?;
    let lock = DataDirLock::acquire(&config.data_dir)?;

    let socket_dir = config
        .socket_path
        .parent()
        .context("socket path has no parent directory")?;
    create_private_dir(socket_dir)?;
    clear_stale_socket(&config.socket_path)?;
    let listener = UnixListener::bind(&config.socket_path)
        .with_context(|| format!("binding {}", config.socket_path.display()))?;
    fs::set_permissions(&config.socket_path, Permissions::from_mode(0o600))?;

    let (shutdown, mut shutdown_rx) = watch::channel(false);
    let api = ServerApi {
        info: ServerInfo {
            instance: config.instance.clone(),
            data_dir: config.data_dir.display().to_string(),
            socket_path: config.socket_path.display().to_string(),
            started_at: clock.now(),
        },
        clock,
        shutdown: shutdown.clone(),
    };

    tracing::info!(
        version = crate::VERSION,
        instance = %config.instance,
        data_dir = %config.data_dir.display(),
        socket = %config.socket_path.display(),
        lock = %lock.path().display(),
        "ftad started"
    );

    let socket_path = config.socket_path.clone();
    let cleanup_path = socket_path.clone();
    let task = tokio::spawn(async move {
        let served = tonic::transport::Server::builder()
            .add_service(ServerServiceServer::new(api))
            .serve_with_incoming_shutdown(fta_rpc::uds::incoming(listener), async move {
                // Resolves on the first `true`; an error means every sender is gone, which also
                // means stop.
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
            })
            .await;
        let _ = fs::remove_file(&cleanup_path);
        drop(lock);
        tracing::info!("ftad stopped");
        served.context("serving the client API")
    });

    Ok(Running {
        socket_path,
        shutdown,
        task,
    })
}
