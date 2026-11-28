//! `fta auth totp enroll | confirm`: the second factor for human-only operations.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::auth_service_client::AuthServiceClient;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
use serde_json::json;
use std::io::{IsTerminal, Read};
use std::process::ExitCode;

/// Authentication commands.
#[derive(Subcommand, Debug)]
pub enum AuthCmd {
    /// Second factor (TOTP) for human-only operations.
    #[command(subcommand)]
    Totp(TotpCmd),
}

/// TOTP commands.
#[derive(Subcommand, Debug)]
pub enum TotpCmd {
    /// Enroll an authenticator app. The first enrollment asks for the vault's unseal shares or
    /// passphrase; replacing a factor asks for a current code.
    Enroll {
        /// Read the proof (shares, one per line, or the passphrase) from stdin.
        #[arg(long)]
        stdin: bool,
    },
    /// Activate a pending enrollment with a code from the authenticator app.
    Confirm {
        /// The 6-digit code.
        code: String,
    },
}

fn hidden(prompt: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!("no terminal to prompt on; use --stdin");
    }
    Ok(rpassword::prompt_password(prompt)?)
}

/// `fta auth …`.
pub async fn run(cmd: AuthCmd, t: &Target) -> Result<ExitCode> {
    let AuthCmd::Totp(cmd) = cmd;
    let (ch, b) = rpc::connect(t).await?;
    let mut auth = AuthServiceClient::with_interceptor(ch.clone(), b.clone());
    match cmd {
        TotpCmd::Enroll { stdin } => {
            let me = PrincipalServiceClient::with_interceptor(ch.clone(), b.clone())
                .who_am_i(pb::WhoAmIRequest {})
                .await
                .map_err(status_err)?
                .into_inner();
            let mut req = pb::TotpEnrollRequest::default();
            if me.totp_enrolled {
                rpc::provide_otp(&b)?;
            } else {
                let st = VaultServiceClient::with_interceptor(ch, b.clone())
                    .status(pb::VaultStatusRequest {})
                    .await
                    .map_err(status_err)?
                    .into_inner();
                if !st.initialized || st.sealed {
                    bail!("the vault must be initialized and unsealed to enroll a second factor");
                }
                let mut lines: Vec<String> = if stdin {
                    let mut s = String::new();
                    std::io::stdin()
                        .read_to_string(&mut s)
                        .context("reading stdin")?;
                    s.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(str::to_owned)
                        .collect()
                } else {
                    Vec::new()
                };
                lines.reverse();
                let mut next = |prompt: &str| -> Result<String> {
                    match lines.pop() {
                        Some(l) => Ok(l),
                        None if stdin => bail!("not enough input on stdin"),
                        None => hidden(prompt),
                    }
                };
                eprintln!("First enrollment: prove you hold the vault's unseal credentials.");
                if st.seal_type == "shamir" {
                    for i in 1..=st.threshold {
                        req.shares
                            .push(next(&format!("Share {i}/{}: ", st.threshold))?);
                    }
                } else {
                    req.passphrase = next("Vault passphrase: ")?;
                }
            }
            let r = auth
                .totp_enroll(req)
                .await
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!(
                    "{}",
                    json!({ "secret_base32": r.secret_base32, "otpauth_uri": r.otpauth_uri })
                );
                return Ok(ExitCode::SUCCESS);
            }
            println!("Add this account to your authenticator app (shown once):");
            println!();
            println!("  {}", r.otpauth_uri);
            println!();
            println!("  or enter the key manually: {}", r.secret_base32);
            println!();
            if std::io::stdin().is_terminal() && !stdin {
                let code = hidden("Code from the app, to confirm: ")?;
                auth.totp_confirm(pb::TotpConfirmRequest { code })
                    .await
                    .map_err(status_err)?;
                println!("2FA enabled: human-only operations now ask for a code.");
            } else {
                println!("Then confirm with: fta auth totp confirm <code>");
            }
        }
        TotpCmd::Confirm { code } => {
            auth.totp_confirm(pb::TotpConfirmRequest { code })
                .await
                .map_err(status_err)?;
            if t.json {
                println!("{}", json!({ "totp_enrolled": true }));
            } else {
                println!("2FA enabled: human-only operations now ask for a code.");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
