//! The daemon lifecycle: take ownership of the data directory, serve the API on a private Unix
//! socket, shut down gracefully, and clean up.

use crate::clock::SystemClock;
use crate::config::Config;
use crate::data::{Data, DataApi};
use crate::identity::Identity;
use crate::lock::DataDirLock;
use crate::registry::{Registry, RegistryApi};
use crate::remote::{RemoteApi, TlsFiles};
use crate::runs::RunApi;
use crate::service::{AuditApi, PrincipalApi, ServerApi, ServerInfo};
use crate::supervisor::{DeploymentApi, Supervisor};
use crate::vault::{Vault, VaultApi};
use anyhow::{Context, Result, bail};
use fta_rpc::api::v1::audit_service_server::AuditServiceServer;
use fta_rpc::api::v1::auth_service_server::AuthServiceServer;
use fta_rpc::api::v1::data_service_server::DataServiceServer;
use fta_rpc::api::v1::deployment_service_server::DeploymentServiceServer;
use fta_rpc::api::v1::principal_service_server::PrincipalServiceServer;
use fta_rpc::api::v1::registry_service_server::RegistryServiceServer;
use fta_rpc::api::v1::remote_service_server::RemoteServiceServer;
use fta_rpc::api::v1::run_service_server::RunServiceServer;
use fta_rpc::api::v1::secret_service_server::SecretServiceServer;
use fta_rpc::api::v1::server_service_server::ServerServiceServer;
use fta_rpc::api::v1::vault_service_server::VaultServiceServer;
use fta_spi::ports::{Clock, KvStore};
use std::fs::{self, DirBuilder, Permissions};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Certificate, Identity as TlsIdentity, ServerTlsConfig};

/// A running server.
pub struct Running {
    socket_path: PathBuf,
    remote_addr: Option<std::net::SocketAddr>,
    metrics_addr: Option<std::net::SocketAddr>,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<Result<()>>,
}

impl Running {
    /// The client socket the server listens on.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// The bound mTLS address, if the remote listener is running.
    pub fn remote_addr(&self) -> Option<std::net::SocketAddr> {
        self.remote_addr
    }

    /// The bound Prometheus metrics address, if enabled.
    pub fn metrics_addr(&self) -> Option<std::net::SocketAddr> {
        self.metrics_addr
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

/// Starts the server: locks the data directory, opens the state store (SurrealKV under
/// `<data_dir>/state`), binds the socket and begins serving.
#[cfg(feature = "surreal")]
pub async fn start(config: Config) -> Result<Running> {
    use crate::adapters::surreal::SurrealKvStore;
    let lock = prepare(&config)?;
    let kv = SurrealKvStore::open(&config.data_dir.join("state")).await?;
    serve(config, lock, Arc::new(SystemClock::default()), Arc::new(kv)).await
}

/// Like [`start`], with an injected clock and state store (tests use fakes).
pub async fn start_with<C, K>(config: Config, clock: Arc<C>, kv: Arc<K>) -> Result<Running>
where
    C: Clock + 'static,
    K: KvStore + 'static,
{
    let lock = prepare(&config)?;
    serve(config, lock, clock, kv).await
}

fn prepare(config: &Config) -> Result<DataDirLock> {
    create_private_dir(&config.data_dir)?;
    Ok(DataDirLock::acquire(&config.data_dir)?)
}

/// Every API service, cloneable so each listener gets its own router.
struct Services<K: KvStore, C: Clock> {
    server: ServerApi<K, C>,
    principals: PrincipalApi<K, C>,
    audit: AuditApi<K, C>,
    vault: VaultApi<K, C>,
    remote: RemoteApi<K, C>,
    runs: RunApi<K, C>,
    deployments: DeploymentApi<K, C>,
    data: DataApi<K, C>,
    registry: RegistryApi<K, C>,
}

impl<K: KvStore + 'static, C: Clock + 'static> Services<K, C> {
    fn router(&self, mut builder: tonic::transport::Server) -> tonic::transport::server::Router {
        builder
            .add_service(ServerServiceServer::new(self.server.clone()))
            .add_service(PrincipalServiceServer::new(self.principals.clone()))
            .add_service(AuditServiceServer::new(self.audit.clone()))
            .add_service(VaultServiceServer::new(self.vault.clone()))
            .add_service(SecretServiceServer::new(self.vault.clone()))
            .add_service(AuthServiceServer::new(self.vault.clone()))
            .add_service(RemoteServiceServer::new(self.remote.clone()))
            .add_service(RunServiceServer::new(self.runs.clone()))
            .add_service(DeploymentServiceServer::new(self.deployments.clone()))
            .add_service(DataServiceServer::new(self.data.clone()))
            .add_service(RegistryServiceServer::new(self.registry.clone()))
    }
}

/// Binds the mTLS listener if `--listen` is set and `fta remote init` has created the TLS files.
async fn bind_remote(config: &Config) -> Result<Option<(TcpListener, ServerTlsConfig)>> {
    let Some(addr) = &config.listen else {
        return Ok(None);
    };
    let files = TlsFiles::under(&config.data_dir);
    if !files.exist() {
        tracing::warn!(listen = %addr, "remote listener disabled: run `fta remote init`, then restart ftad");
        return Ok(None);
    }
    fta_rpc::tls::install_crypto_provider();
    let tls = ServerTlsConfig::new()
        .identity(TlsIdentity::from_pem(
            fs::read(&files.cert)?,
            fs::read(&files.key)?,
        ))
        .client_ca_root(Certificate::from_pem(fs::read(&files.ca)?));
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    Ok(Some((listener, tls)))
}

async fn serve<C, K>(
    config: Config,
    lock: DataDirLock,
    clock: Arc<C>,
    kv: Arc<K>,
) -> Result<Running>
where
    C: Clock + 'static,
    K: KvStore + 'static,
{
    let started_at = clock.now();
    let metrics = Arc::new(crate::metrics::Metrics::new(started_at));
    let metrics_clock: Arc<dyn Clock> = clock.clone();
    let id = Arc::new(
        Identity::open(
            kv.clone(),
            clock,
            &config.data_dir,
            &config.owner,
            metrics.clone(),
        )
        .await?,
    );
    let vault = VaultApi(Arc::new(Vault::new(
        id.clone(),
        kv.clone(),
        config.vault_kdf,
    )));
    let step_up: Arc<dyn crate::identity::StepUp> = vault.0.clone();
    id.set_step_up(&step_up);
    drop(step_up);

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
    let server_api = ServerApi {
        info: ServerInfo {
            instance: config.instance.clone(),
            data_dir: config.data_dir.display().to_string(),
            socket_path: config.socket_path.display().to_string(),
            started_at,
        },
        id: id.clone(),
        shutdown: shutdown.clone(),
    };
    let agent_socket_dir = config
        .socket_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| config.data_dir.clone());
    let sandbox = crate::sandbox::Sandbox::probe(config.sandbox, crate::sandbox::Limits::default());
    let registry = Arc::new(Registry::new(id.clone(), kv.clone(), &config.data_dir));
    let supervisor = Arc::new(Supervisor::new(
        id.clone(),
        kv.clone(),
        config.data_dir.clone(),
        agent_socket_dir.clone(),
        sandbox.clone(),
        registry.clone(),
    ));
    let data = Arc::new(Data::new(
        id.clone(),
        kv.clone(),
        vault.0.clone(),
        &config.data_dir,
    ));
    let services = Services {
        server: server_api,
        principals: PrincipalApi { id: id.clone() },
        audit: AuditApi { id: id.clone() },
        vault: vault.clone(),
        remote: RemoteApi {
            id: id.clone(),
            vault: vault.0.clone(),
            kv: kv.clone(),
            data_dir: config.data_dir.clone(),
            instance: config.instance.clone(),
        },
        runs: RunApi {
            id: id.clone(),
            kv: kv.clone(),
            data_dir: config.data_dir.clone(),
            socket_dir: agent_socket_dir,
            sandbox,
            registry: registry.clone(),
        },
        deployments: DeploymentApi(supervisor.clone()),
        data: DataApi(data.clone()),
        registry: RegistryApi(registry.clone()),
    };
    drop(vault);
    let remote = bind_remote(&config).await?;
    let remote_addr = remote.as_ref().map(|(l, _)| l.local_addr()).transpose()?;
    let metrics_listener = match &config.metrics {
        Some(addr) => Some(
            TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding metrics endpoint {addr}"))?,
        ),
        None => None,
    };
    let metrics_addr = metrics_listener
        .as_ref()
        .map(TcpListener::local_addr)
        .transpose()?;

    tracing::info!(
        version = crate::VERSION,
        instance = %config.instance,
        data_dir = %config.data_dir.display(),
        socket = %config.socket_path.display(),
        lock = %lock.path().display(),
        owner = %id.owner(),
        remote = %remote_addr.map(|a| a.to_string()).unwrap_or_else(|| "off".into()),
        metrics = %metrics_addr.map(|a| a.to_string()).unwrap_or_else(|| "off".into()),
        "ftad started"
    );

    let socket_path = config.socket_path.clone();
    let cleanup_path = socket_path.clone();
    let mut remote_rx = shutdown_rx.clone();
    if let Some(l) = metrics_listener {
        tokio::spawn(crate::metrics::serve(
            l,
            metrics,
            metrics_clock,
            shutdown_rx.clone(),
        ));
    }
    let data_worker = tokio::spawn(data.clone().worker(shutdown_rx.clone()));
    drop(data);
    if let Err(e) = supervisor.restore().await {
        tracing::error!(error = %e.message(), "restoring deployments");
    }
    let task = tokio::spawn(async move {
        let local = services
            .router(tonic::transport::Server::builder())
            .serve_with_incoming_shutdown(fta_rpc::uds::incoming(listener), async move {
                // Resolves on the first `true`; an error means every sender is gone: also stop.
                let _ = shutdown_rx.wait_for(|stop| *stop).await;
            });
        let remote_services = services;
        let remote = async move {
            let Some((tcp, tls)) = remote else {
                return Ok(());
            };
            let builder = tonic::transport::Server::builder().tls_config(tls)?;
            remote_services
                .router(builder)
                .serve_with_incoming_shutdown(TcpListenerStream::new(tcp), async move {
                    let _ = remote_rx.wait_for(|stop| *stop).await;
                })
                .await
        };
        let (local, remote) = tokio::join!(local, remote);
        supervisor.shutdown().await;
        let _ = data_worker.await;
        drop(supervisor);
        let _ = fs::remove_file(&cleanup_path);
        drop(id);
        drop(lock);
        tracing::info!("ftad stopped");
        local.context("serving the client API")?;
        remote.context("serving the remote (mTLS) API")
    });

    Ok(Running {
        socket_path,
        remote_addr,
        metrics_addr,
        shutdown,
        task,
    })
}
