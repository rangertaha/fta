//! `fta remote …`: remote access over mTLS, and the profiles that `--remote <name>` uses.
//!
//! Server side (run on the server, as an admin): `init` creates the CA and server certificate;
//! `issue` creates a client certificate bundle for a principal; `certs` / `revoke` manage them.
//! Client side (run on the laptop): `add` stores a bundle as a named profile; then
//! `fta --remote <name> …` runs any command against that server.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::remote_service_client::RemoteServiceClient;
use fta_rpc::tls::ClientTls;
use serde_json::json;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Remote-access commands.
#[derive(Subcommand, Debug)]
pub enum RemoteCmd {
    /// (server) Create the CA and server certificate. Then restart ftad with --listen.
    Init {
        /// DNS names and IPs clients will use to reach this server (repeatable).
        #[arg(long = "name")]
        names: Vec<String>,
    },
    /// (server) Issue a client certificate bundle for a principal (admin, human-only).
    Issue {
        /// Principal name.
        principal: String,
        /// Write the bundle (includes the private key) to this file, mode 0600.
        #[arg(long)]
        out: PathBuf,
    },
    /// (server) List issued client certificates.
    Certs,
    /// (server) Revoke a client certificate, effective immediately.
    Revoke {
        /// Certificate fingerprint (from `fta remote certs`).
        fingerprint: String,
    },
    /// (laptop) Save a bundle as a remote profile.
    Add {
        /// Profile name, used with --remote.
        name: String,
        /// Server address, host:port.
        #[arg(long)]
        addr: String,
        /// Bundle file from `fta remote issue`.
        #[arg(long)]
        bundle: PathBuf,
        /// Name to verify in the server certificate (default: the host part of --addr).
        #[arg(long)]
        server_name: Option<String>,
    },
    /// (laptop) List remote profiles.
    Ls,
    /// (laptop) Delete a remote profile.
    Rm {
        /// Profile name.
        name: String,
    },
}

fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(contents)?;
    Ok(())
}

fn remotes_dir() -> Result<PathBuf> {
    Ok(fta_rpc::paths::config_dir()
        .context("cannot determine a config directory: set FTA_CONFIG_DIR or HOME")?
        .join("remotes"))
}

fn valid_profile(name: &str) -> bool {
    fta_rpc::paths::valid_instance(name)
}

/// A saved remote profile.
pub struct Profile {
    /// `host:port`.
    pub addr: String,
    /// TLS credentials.
    pub tls: ClientTls,
}

/// Loads profile `name`.
pub fn load_profile(name: &str) -> Result<Profile> {
    let dir = remotes_dir()?.join(name);
    if !valid_profile(name) || !dir.is_dir() {
        bail!(
            "no remote profile named {name:?} (see `fta remote ls`; add one with `fta remote add`)"
        );
    }
    let read = |f: &str| {
        fs::read_to_string(dir.join(f)).with_context(|| format!("reading profile file {f}"))
    };
    Ok(Profile {
        addr: read("addr")?.trim().to_owned(),
        tls: ClientTls {
            ca_pem: read("ca.pem")?,
            cert_pem: read("cert.pem")?,
            key_pem: read("key.pem")?,
            server_name: read("server_name")?.trim().to_owned(),
        },
    })
}

/// `fta remote …`.
pub async fn run(cmd: RemoteCmd, t: &Target) -> Result<ExitCode> {
    match cmd {
        RemoteCmd::Add {
            name,
            addr,
            bundle,
            server_name,
        } => {
            if !valid_profile(&name) {
                bail!(
                    "invalid profile name {name:?}: use 1-32 characters from a-z, 0-9, '-' and '_'"
                );
            }
            let b: serde_json::Value = serde_json::from_slice(
                &fs::read(&bundle).with_context(|| format!("reading {}", bundle.display()))?,
            )
            .context("the bundle is not valid JSON")?;
            let field = |k: &str| {
                b[k].as_str()
                    .map(str::to_owned)
                    .with_context(|| format!("bundle is missing {k}"))
            };
            let host = addr
                .rsplit_once(':')
                .map(|(h, _)| h)
                .context("--addr must be host:port")?;
            let server_name =
                server_name.unwrap_or_else(|| host.trim_matches(['[', ']']).to_owned());
            let dir = remotes_dir()?.join(&name);
            DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
            write_private(&dir.join("addr"), addr.as_bytes())?;
            write_private(&dir.join("server_name"), server_name.as_bytes())?;
            write_private(&dir.join("ca.pem"), field("ca_pem")?.as_bytes())?;
            write_private(&dir.join("cert.pem"), field("cert_pem")?.as_bytes())?;
            write_private(&dir.join("key.pem"), field("key_pem")?.as_bytes())?;
            println!("saved remote {name} ({addr}, verifying {server_name})");
            println!("use it with: fta --remote {name} whoami   (or export FTA_REMOTE={name})");
            println!("you can now delete the bundle file: {}", bundle.display());
            Ok(ExitCode::SUCCESS)
        }
        RemoteCmd::Ls => {
            let dir = remotes_dir()?;
            let mut names: Vec<String> = fs::read_dir(&dir)
                .map(|it| {
                    it.filter_map(|e| e.ok())
                        .filter(|e| e.path().is_dir())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            let rows: Vec<(String, String)> = names
                .into_iter()
                .map(|n| {
                    let addr = fs::read_to_string(dir.join(&n).join("addr")).unwrap_or_default();
                    (n, addr.trim().to_owned())
                })
                .collect();
            if t.json {
                println!(
                    "{}",
                    json!(
                        rows.iter()
                            .map(|(n, a)| json!({ "name": n, "addr": a }))
                            .collect::<Vec<_>>()
                    )
                );
            } else if rows.is_empty() {
                println!("no remote profiles (add one with `fta remote add`)");
            } else {
                for (n, a) in rows {
                    println!("{n:<20} {a}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        RemoteCmd::Rm { name } => {
            let dir = remotes_dir()?.join(&name);
            if !valid_profile(&name) || !dir.is_dir() {
                bail!("no remote profile named {name:?}");
            }
            fs::remove_dir_all(&dir)?;
            println!("deleted remote profile {name}");
            Ok(ExitCode::SUCCESS)
        }
        server_cmd => {
            let (ch, b) = rpc::connect(t).await?;
            let mut c = RemoteServiceClient::with_interceptor(ch, b.clone());
            match server_cmd {
                RemoteCmd::Init { names } => {
                    let req = pb::RemoteInitRequest { names };
                    let r = crate::step_up!(b, c.init(req.clone()))
                        .map_err(status_err)?
                        .into_inner();
                    if t.json {
                        println!("{}", json!({ "names": r.names }));
                    } else {
                        println!("remote access set up for: {}", r.names.join(", "));
                        println!(
                            "restart ftad with --listen <addr> (e.g. 0.0.0.0:7443) to accept remote clients,"
                        );
                        println!(
                            "then issue client bundles with: fta remote issue <principal> --out <file>"
                        );
                    }
                }
                RemoteCmd::Issue { principal, out } => {
                    let req = pb::IssueCertRequest {
                        principal: principal.clone(),
                    };
                    let r = crate::step_up!(b, c.issue(req.clone()))
                        .map_err(status_err)?
                        .into_inner();
                    let bundle = json!({ "principal": principal, "fingerprint": r.fingerprint,
                                         "ca_pem": r.ca_pem, "cert_pem": r.cert_pem, "key_pem": r.key_pem });
                    write_private(&out, serde_json::to_string_pretty(&bundle)?.as_bytes())?;
                    if t.json {
                        println!(
                            "{}",
                            json!({ "principal": principal, "fingerprint": r.fingerprint, "bundle": out })
                        );
                    } else {
                        println!(
                            "issued a client certificate for {principal} ({})",
                            &r.fingerprint[..16]
                        );
                        println!(
                            "bundle (contains the private key): {} (mode 0600)",
                            out.display()
                        );
                        println!("copy it to the client securely, then run there:");
                        println!("  fta remote add <name> --addr <host:port> --bundle <file>");
                    }
                }
                RemoteCmd::Certs => {
                    let certs = c
                        .list(pb::ListCertsRequest {})
                        .await
                        .map_err(status_err)?
                        .into_inner()
                        .certs;
                    if t.json {
                        println!("{}", json!(certs.iter().map(|c| json!({ "fingerprint": c.fingerprint, "principal": c.principal, "issued_at_ns": c.issued_at_ns })).collect::<Vec<_>>()));
                    } else {
                        println!("{:<20} FINGERPRINT", "PRINCIPAL");
                        for c in &certs {
                            println!("{:<20} {}", c.principal, c.fingerprint);
                        }
                    }
                }
                RemoteCmd::Revoke { fingerprint } => {
                    let req = pb::RevokeCertRequest {
                        fingerprint: fingerprint.clone(),
                    };
                    crate::step_up!(b, c.revoke(req.clone())).map_err(status_err)?;
                    println!("revoked {fingerprint}");
                }
                RemoteCmd::Add { .. } | RemoteCmd::Ls | RemoteCmd::Rm { .. } => {
                    unreachable!("handled above")
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}
