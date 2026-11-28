//! Server configuration: which instance, where its data lives, where it listens.

use anyhow::{Context, Result, bail};
use fta_rpc::paths;
use std::path::PathBuf;

/// Resolved server configuration.
#[derive(Clone, Debug)]
pub struct Config {
    /// Instance name (`default` unless `--instance` is given).
    pub instance: String,
    /// Data directory (created if missing, mode 0700).
    pub data_dir: PathBuf,
    /// Client API socket (its directory is created with mode 0700, the socket with 0600).
    pub socket_path: PathBuf,
    /// Name for the local owner principal, used on first start only (default: `$USER`).
    pub owner: String,
    /// Argon2id cost for new passphrase seals (tests use a cheap setting).
    pub vault_kdf: fta_engine::vault::Kdf,
    /// Address for the remote mTLS listener (e.g. `0.0.0.0:7443`); off when `None`.
    pub listen: Option<String>,
    /// Address for the Prometheus `/metrics` endpoint (e.g. `127.0.0.1:9464`); off when `None`.
    pub metrics: Option<String>,
    /// Whether the agent sandbox is mandatory (`FTA_SANDBOX=required`) or best effort.
    pub sandbox: crate::sandbox::Policy,
}

impl Config {
    /// Resolves the configuration from explicit options, then environment, then defaults
    /// (`fta_rpc::paths`).
    pub fn resolve(
        instance: Option<String>,
        data_dir: Option<PathBuf>,
        socket: Option<PathBuf>,
    ) -> Result<Self> {
        let instance = instance.unwrap_or_else(|| paths::DEFAULT_INSTANCE.to_owned());
        if !paths::valid_instance(&instance) {
            bail!(
                "invalid instance name {instance:?}: use 1-32 characters from a-z, 0-9, '-' and '_'"
            );
        }
        let data_dir = match data_dir {
            Some(d) => d,
            None => paths::data_dir(&instance).context(
                "cannot determine a data directory: set --data-dir, FTA_DATA_DIR or HOME",
            )?,
        };
        let socket_path = socket.unwrap_or_else(|| paths::socket_path(&instance, &data_dir));
        Ok(Self {
            instance,
            data_dir,
            socket_path,
            owner: crate::identity::owner_name_from_env(),
            vault_kdf: fta_engine::vault::Kdf::DEFAULT,
            listen: None,
            metrics: None,
            sandbox: crate::sandbox::Policy::from_env(),
        })
    }
}
