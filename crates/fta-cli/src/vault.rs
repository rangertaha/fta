//! `fta vault …` and `fta secret …`.
//!
//! Secret values and passphrases are read from a hidden prompt, from stdin (`--stdin`) or from a
//! file, and **never from command-line arguments**, which leak into shell history and `ps`.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::secret_service_client::SecretServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
use serde_json::json;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

/// Vault lifecycle.
#[derive(Subcommand, Debug)]
pub enum VaultCmd {
    /// Show whether the vault is initialized and sealed.
    Status,
    /// Initialize the vault (admin, human-only). Shamir shares are printed once.
    Init {
        /// How the vault key is protected.
        #[arg(long, value_enum, default_value = "shamir")]
        seal: SealArg,
        /// Shamir: number of shares to create.
        #[arg(long, default_value_t = 5)]
        shares: u32,
        /// Shamir: shares needed to unseal.
        #[arg(long, default_value_t = 3)]
        threshold: u32,
        /// Passphrase seal: read the passphrase from stdin instead of prompting.
        #[arg(long)]
        stdin: bool,
    },
    /// Unseal the vault: enter shares (one at a time) or the passphrase (admin/operator, human-only).
    Unseal {
        /// Read shares (one per line) or the passphrase from stdin instead of prompting.
        #[arg(long)]
        stdin: bool,
    },
    /// Seal the vault: forget the key until the next unseal.
    Seal,
}

/// Seal types.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum SealArg {
    /// K-of-N Shamir shares (default; strongest).
    Shamir,
    /// A passphrase (Argon2id); for laptops.
    Passphrase,
}

/// Secret commands.
#[derive(Subcommand, Debug)]
pub enum SecretCmd {
    /// Store a new version of a secret (admin, human-only). The value is prompted for (hidden).
    Put {
        /// Path, e.g. broker/coinbase/main.
        path: String,
        /// Read the value from stdin.
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        /// Read the value from a file.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Print a secret's value (admin, human-only). Use with care.
    Get {
        /// Path.
        path: String,
        /// A specific version (default: current).
        #[arg(long)]
        version: Option<u32>,
    },
    /// List secrets (metadata only, never values).
    Ls {
        /// Only paths with this prefix.
        prefix: Option<String>,
    },
    /// Show a secret's versions.
    History {
        /// Path.
        path: String,
    },
    /// Destroy a secret and all its versions (admin, human-only).
    Rm {
        /// Path.
        path: String,
    },
}

fn prompt_hidden(prompt: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!("no terminal to prompt on; use --stdin");
    }
    Ok(rpassword::prompt_password(prompt)?)
}

fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin()
        .read_to_string(&mut s)
        .context("reading stdin")?;
    Ok(s)
}

fn status_text(s: &pb::VaultStatusResponse) -> String {
    if !s.initialized {
        return "vault: not initialized (run `fta vault init`)".into();
    }
    let state = if s.sealed { "SEALED" } else { "unsealed" };
    if s.seal_type == "shamir" {
        let progress = if s.sealed && s.shares_provided > 0 {
            format!(" · {}/{} shares entered", s.shares_provided, s.threshold)
        } else {
            String::new()
        };
        format!(
            "vault: {state} · shamir {}-of-{}{progress}",
            s.threshold, s.shares
        )
    } else {
        format!("vault: {state} · {}", s.seal_type)
    }
}

fn status_json(s: &pb::VaultStatusResponse) -> serde_json::Value {
    json!({ "initialized": s.initialized, "sealed": s.sealed, "seal": s.seal_type,
            "shares": s.shares, "threshold": s.threshold, "shares_provided": s.shares_provided })
}

/// `fta vault …`.
pub async fn vault(cmd: VaultCmd, t: &Target) -> Result<ExitCode> {
    let (ch, b) = rpc::connect(t).await?;
    let mut c = VaultServiceClient::with_interceptor(ch, b.clone());
    let st = match cmd {
        VaultCmd::Status => c
            .status(pb::VaultStatusRequest {})
            .await
            .map_err(status_err)?
            .into_inner(),
        VaultCmd::Init {
            seal,
            shares,
            threshold,
            stdin,
        } => {
            let req = match seal {
                SealArg::Shamir => {
                    pb::vault_init_request::Seal::Shamir(pb::ShamirSeal { shares, threshold })
                }
                SealArg::Passphrase => {
                    let p = if stdin {
                        read_stdin()?.trim_end_matches(['\r', '\n']).to_owned()
                    } else {
                        let a = prompt_hidden("New vault passphrase (12+ characters): ")?;
                        if prompt_hidden("Repeat passphrase: ")? != a {
                            bail!("passphrases do not match");
                        }
                        a
                    };
                    pb::vault_init_request::Seal::Passphrase(pb::PassphraseSeal { passphrase: p })
                }
            };
            let r = c
                .init(pb::VaultInitRequest { seal: Some(req) })
                .await
                .map_err(status_err)?
                .into_inner();
            let st = r.status.unwrap_or_default();
            if t.json {
                println!(
                    "{}",
                    json!({ "status": status_json(&st), "shares": r.shares })
                );
                return Ok(ExitCode::SUCCESS);
            }
            println!("{}", status_text(&st));
            if !r.shares.is_empty() {
                println!();
                println!(
                    "Unseal shares: ANY {} of these {} unseal the vault. They are shown ONCE.",
                    st.threshold, st.shares
                );
                println!(
                    "Give each to a different person or store each in a different safe place, offline."
                );
                println!();
                for (i, s) in r.shares.iter().enumerate() {
                    println!("  share {}: {s}", i + 1);
                }
                println!();
                println!(
                    "After every server restart, run `fta vault unseal` and enter {} shares.",
                    st.threshold
                );
            }
            return Ok(ExitCode::SUCCESS);
        }
        VaultCmd::Unseal { stdin } => {
            let mut st = c
                .status(pb::VaultStatusRequest {})
                .await
                .map_err(status_err)?
                .into_inner();
            if !st.initialized {
                bail!("the vault is not initialized: run `fta vault init`");
            }
            let mut lines: Vec<String> = if stdin {
                read_stdin()?
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect()
            } else {
                Vec::new()
            };
            lines.reverse();
            while st.sealed {
                let key = if st.seal_type == "shamir" {
                    let s = match lines.pop() {
                        Some(s) => s,
                        None if stdin => bail!(
                            "not enough shares on stdin ({}/{} entered)",
                            st.shares_provided,
                            st.threshold
                        ),
                        None => prompt_hidden(&format!(
                            "Share {}/{}: ",
                            st.shares_provided + 1,
                            st.threshold
                        ))?,
                    };
                    pb::vault_unseal_request::Key::Share(s)
                } else {
                    let p = match lines.pop() {
                        Some(p) => p,
                        None if stdin => bail!("no passphrase on stdin"),
                        None => prompt_hidden("Vault passphrase: ")?,
                    };
                    pb::vault_unseal_request::Key::Passphrase(p)
                };
                st = c
                    .unseal(pb::VaultUnsealRequest { key: Some(key) })
                    .await
                    .map_err(status_err)?
                    .into_inner();
                if st.sealed && !t.json {
                    eprintln!("{}", status_text(&st));
                }
            }
            st
        }
        VaultCmd::Seal => c
            .seal(pb::VaultSealRequest {})
            .await
            .map_err(status_err)?
            .into_inner(),
    };
    if t.json {
        println!("{}", status_json(&st));
    } else {
        println!("{}", status_text(&st));
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta secret …`.
pub async fn secret(cmd: SecretCmd, t: &Target) -> Result<ExitCode> {
    let (ch, b) = rpc::connect(t).await?;
    let mut c = SecretServiceClient::with_interceptor(ch, b.clone());
    match cmd {
        SecretCmd::Put { path, stdin, file } => {
            let value = if let Some(f) = file {
                std::fs::read(&f).with_context(|| format!("reading {}", f.display()))?
            } else if stdin {
                read_stdin()?
                    .trim_end_matches(['\r', '\n'])
                    .as_bytes()
                    .to_vec()
            } else {
                prompt_hidden(&format!("Value for {path} (hidden): "))?.into_bytes()
            };
            let req = pb::PutSecretRequest {
                path: path.clone(),
                value,
            };
            let r = crate::step_up!(b, c.put(req.clone()))
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!("{}", json!({ "path": path, "version": r.version }));
            } else {
                println!("stored {path} version {}", r.version);
            }
        }
        SecretCmd::Get { path, version } => {
            let req = pb::GetSecretRequest {
                path: path.clone(),
                version: version.unwrap_or(0),
            };
            let r = crate::step_up!(b, c.get(req.clone()))
                .map_err(status_err)?
                .into_inner();
            if t.json {
                let value = String::from_utf8(r.value)
                    .map_err(|_| anyhow::anyhow!("value is binary; use without --json"))?;
                println!(
                    "{}",
                    json!({ "path": path, "version": r.version, "value": value })
                );
            } else {
                std::io::stdout().write_all(&r.value)?;
                if std::io::stdout().is_terminal() {
                    println!();
                }
            }
        }
        SecretCmd::Ls { prefix } => {
            let list = c
                .list(pb::ListSecretsRequest {
                    prefix: prefix.unwrap_or_default(),
                })
                .await
                .map_err(status_err)?
                .into_inner()
                .secrets;
            if t.json {
                let rows: Vec<_> = list
                    .iter()
                    .map(|s| json!({ "path": s.path, "version": s.current_version, "updated_at_ns": s.updated_at_ns, "updated_by": s.updated_by }))
                    .collect();
                println!("{}", json!(rows));
            } else {
                println!("{:<40} {:>8}  UPDATED BY", "PATH", "VERSION");
                for s in &list {
                    println!("{:<40} {:>8}  {}", s.path, s.current_version, s.updated_by);
                }
            }
        }
        SecretCmd::History { path } => {
            let v = c
                .history(pb::SecretHistoryRequest { path })
                .await
                .map_err(status_err)?
                .into_inner()
                .versions;
            if t.json {
                let rows: Vec<_> = v.iter().map(|v| json!({ "version": v.version, "created_at_ns": v.created_at_ns, "created_by": v.created_by })).collect();
                println!("{}", json!(rows));
            } else {
                for v in &v {
                    println!("v{:<4} by {}", v.version, v.created_by);
                }
            }
        }
        SecretCmd::Rm { path } => {
            let req = pb::RemoveSecretRequest { path: path.clone() };
            let r = crate::step_up!(b, c.remove(req.clone()))
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!(
                    "{}",
                    json!({ "path": path, "versions_destroyed": r.versions_destroyed })
                );
            } else {
                println!("destroyed {path} ({} versions)", r.versions_destroyed);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
