//! Publisher keys: an Ed25519 key per principal, kept on the client at
//! `<config dir>/publisher/<principal>.pk8` (mode 0600), and registered with the server. Every
//! `fta agent publish` signs the version with it; the server runs only versions whose signature
//! verifies against a key the publisher still holds.

use crate::Target;
use crate::rpc::{self, Ch, status_err};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::registry_service_client::RegistryServiceClient;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::process::ExitCode;

/// Publisher-key commands.
#[derive(Subcommand, Debug)]
pub enum PublisherCmd {
    /// Every registered publisher key (and which one is yours on this machine).
    Keys,
    /// Remove one of your keys: versions signed with it stop running.
    Rm {
        /// Key fingerprint.
        fingerprint: String,
    },
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn key_path(principal: &str) -> Result<PathBuf> {
    let dir = fta_rpc::paths::config_dir()
        .context("no config directory (set FTA_CONFIG_DIR or HOME)")?
        .join("publisher");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir.join(format!("{principal}.pk8")))
}

/// This machine's key for `principal`, created on first use. Returns `(key, created, path)`.
pub fn load_or_create(principal: &str) -> Result<(Ed25519KeyPair, bool, PathBuf)> {
    let path = key_path(principal)?;
    if let Ok(bytes) = std::fs::read(&path) {
        let kp = Ed25519KeyPair::from_pkcs8(&bytes)
            .map_err(|_| anyhow::anyhow!("{} is not an Ed25519 key", path.display()))?;
        return Ok((kp, false, path));
    }
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 =
        Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| anyhow::anyhow!("generating a key"))?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    std::io::Write::write_all(&mut f, pkcs8.as_ref())?;
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("reading the new key"))?;
    Ok((kp, true, path))
}

/// The calling principal's name.
pub async fn whoami(principals: &mut PrincipalServiceClient<Ch>) -> Result<String> {
    let r = principals
        .who_am_i(pb::WhoAmIRequest {})
        .await
        .map_err(status_err)?
        .into_inner();
    Ok(r.principal
        .context("the server didn't say who you are")?
        .name)
}

/// Loads (or creates) this principal's key and makes sure the server knows it. Returns the key
/// and its fingerprint; prints a note when a key was created.
pub async fn signing_key(
    registry: &mut RegistryServiceClient<Ch>,
    principals: &mut PrincipalServiceClient<Ch>,
    quiet: bool,
) -> Result<(Ed25519KeyPair, String)> {
    let me = whoami(principals).await?;
    let (kp, created, path) = load_or_create(&me)?;
    let public = kp.public_key().as_ref().to_vec();
    let fingerprint = fta_core::hash::key_fingerprint(&public);
    let known = registry
        .publisher_keys(pb::PublisherKeysRequest {})
        .await
        .map_err(status_err)?
        .into_inner()
        .keys;
    if !known.iter().any(|k| k.fingerprint == fingerprint) {
        registry
            .add_publisher_key(pb::AddPublisherKeyRequest {
                public_key: hex(&public),
            })
            .await
            .map_err(status_err)?;
        if !quiet {
            eprintln!(
                "{} publisher key {fingerprint} for {me} ({})",
                if created {
                    "created and registered"
                } else {
                    "registered"
                },
                path.display()
            );
        }
    }
    Ok((kp, fingerprint))
}

/// Signs an agent version.
pub fn sign(
    kp: &Ed25519KeyPair,
    name: &str,
    version: &str,
    binary: &fta_core::ContentHash,
    manifest_toml: &str,
) -> String {
    let payload = fta_core::hash::agent_signing_payload(
        name,
        version,
        binary,
        &fta_core::ContentHash::of(manifest_toml.as_bytes()),
    );
    hex(kp.sign(&payload).as_ref())
}

/// `fta publisher …`.
pub async fn run(cmd: PublisherCmd, t: &Target) -> Result<ExitCode> {
    let (ch, b) = rpc::connect(t).await?;
    let mut registry = RegistryServiceClient::with_interceptor(ch.clone(), b.clone());
    let mut principals = PrincipalServiceClient::with_interceptor(ch, b);
    match cmd {
        PublisherCmd::Keys => {
            let me = whoami(&mut principals).await?;
            let mine = std::fs::read(key_path(&me)?)
                .ok()
                .and_then(|b| Ed25519KeyPair::from_pkcs8(&b).ok())
                .map(|kp| fta_core::hash::key_fingerprint(kp.public_key().as_ref()));
            let keys = registry
                .publisher_keys(pb::PublisherKeysRequest {})
                .await
                .map_err(status_err)?
                .into_inner()
                .keys;
            if t.json {
                println!(
                    "{}",
                    serde_json::json!({ "keys": keys.iter().map(|k| serde_json::json!({
                        "principal": k.principal, "fingerprint": k.fingerprint, "public_key": k.public_key,
                        "this_machine": mine.as_deref() == Some(k.fingerprint.as_str()),
                    })).collect::<Vec<_>>() })
                );
            } else if keys.is_empty() {
                println!("no publisher keys (fta agent publish creates yours)");
            } else {
                for k in &keys {
                    let here = if mine.as_deref() == Some(k.fingerprint.as_str()) {
                        "  (this machine)"
                    } else {
                        ""
                    };
                    println!("{}  {}{here}", k.fingerprint, k.principal);
                }
            }
        }
        PublisherCmd::Rm { fingerprint } => {
            if fingerprint.len() != 16 {
                bail!("fingerprints are 16 hex digits (fta publisher keys)");
            }
            registry
                .remove_publisher_key(pb::RemovePublisherKeyRequest {
                    fingerprint: fingerprint.clone(),
                })
                .await
                .map_err(status_err)?;
            println!("removed {fingerprint}: versions signed with it no longer run");
        }
    }
    Ok(ExitCode::SUCCESS)
}
