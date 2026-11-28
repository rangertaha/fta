//! `fta whoami`, `fta principal …`, `fta audit …`.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::audit_service_client::AuditServiceClient;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use serde_json::json;
use std::process::ExitCode;

/// Principal management.
#[derive(Subcommand, Debug)]
pub enum PrincipalCmd {
    /// List principals (admin).
    Ls,
    /// Create a principal and print its access token, shown once (admin, human-only).
    Add {
        /// Name: lowercase letters, digits, '-', '_', '.', starting with a letter.
        name: String,
        /// Human or AI.
        #[arg(long, value_enum)]
        kind: KindArg,
        /// Roles (repeatable or comma-separated): viewer, operator, developer, trader, admin.
        #[arg(long = "role", required = true, value_delimiter = ',')]
        roles: Vec<String>,
        /// The accountable human (required for AI principals).
        #[arg(long)]
        owner: Option<String>,
    },
    /// Remove a principal and revoke its tokens (admin, human-only).
    Rm {
        /// Principal name.
        name: String,
    },
}

/// Human or AI.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum KindArg {
    /// A person.
    Human,
    /// An AI agent.
    Ai,
}

/// Audit-log commands.
#[derive(Subcommand, Debug)]
pub enum AuditCmd {
    /// Show entries, newest first.
    Ls {
        /// Number of entries.
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: u32,
        /// Show entries before this sequence number.
        #[arg(long)]
        before: Option<u64>,
    },
    /// Verify the whole hash chain. Exits with code 1 if the log has been tampered with.
    Verify,
}

fn kind_name(k: i32) -> &'static str {
    match pb::PrincipalKind::try_from(k) {
        Ok(pb::PrincipalKind::Human) => "human",
        Ok(pb::PrincipalKind::Ai) => "ai",
        _ => "?",
    }
}

fn principal_json(p: &pb::Principal) -> serde_json::Value {
    json!({
        "name": p.name, "kind": kind_name(p.kind), "roles": p.roles,
        "owner": (!p.owner.is_empty()).then_some(&p.owner),
        "created_at_ns": p.created_at_ns, "disabled": p.disabled,
    })
}

fn outcome_name(o: i32) -> &'static str {
    match pb::AuditOutcome::try_from(o) {
        Ok(pb::AuditOutcome::Allowed) => "allowed",
        Ok(pb::AuditOutcome::Denied) => "denied",
        Ok(pb::AuditOutcome::Failed) => "failed",
        _ => "?",
    }
}

async fn principals(
    t: &Target,
) -> Result<(PrincipalServiceClient<rpc::Ch>, fta_rpc::auth::Bearer)> {
    let (ch, b) = rpc::connect(t).await?;
    Ok((PrincipalServiceClient::with_interceptor(ch, b.clone()), b))
}

/// `fta whoami`.
pub async fn whoami(t: &Target) -> Result<ExitCode> {
    let r = principals(t)
        .await?
        .0
        .who_am_i(pb::WhoAmIRequest {})
        .await
        .map_err(status_err)?
        .into_inner();
    let p = r.principal.unwrap_or_default();
    if t.json {
        println!(
            "{}",
            json!({ "principal": principal_json(&p), "authenticated_by": r.authenticated_by, "totp_enrolled": r.totp_enrolled })
        );
    } else {
        let owner = if p.owner.is_empty() {
            String::new()
        } else {
            format!(" · owner {}", p.owner)
        };
        println!(
            "{} ({}) · roles {}{} · via {} · 2FA {}",
            p.name,
            kind_name(p.kind),
            p.roles.join(","),
            owner,
            r.authenticated_by,
            if r.totp_enrolled {
                "on"
            } else if p.kind == pb::PrincipalKind::Human as i32 {
                "off (run `fta auth totp enroll`)"
            } else {
                "n/a"
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta principal …`.
pub async fn principal(cmd: PrincipalCmd, t: &Target) -> Result<ExitCode> {
    let (mut c, bearer) = principals(t).await?;
    match cmd {
        PrincipalCmd::Ls => {
            let list = c
                .list(pb::ListPrincipalsRequest {})
                .await
                .map_err(status_err)?
                .into_inner()
                .principals;
            if t.json {
                println!(
                    "{}",
                    json!(list.iter().map(principal_json).collect::<Vec<_>>())
                );
            } else {
                println!("{:<24} {:<6} {:<28} OWNER", "NAME", "KIND", "ROLES");
                for p in &list {
                    println!(
                        "{:<24} {:<6} {:<28} {}",
                        p.name,
                        kind_name(p.kind),
                        p.roles.join(","),
                        p.owner
                    );
                }
            }
        }
        PrincipalCmd::Add {
            name,
            kind,
            roles,
            owner,
        } => {
            let kind = match kind {
                KindArg::Human => pb::PrincipalKind::Human,
                KindArg::Ai => pb::PrincipalKind::Ai,
            };
            let req = pb::AddPrincipalRequest {
                name,
                kind: kind as i32,
                roles,
                owner: owner.unwrap_or_default(),
            };
            let r = crate::step_up!(bearer, c.add(req.clone()))
                .map_err(status_err)?
                .into_inner();
            let p = r.principal.unwrap_or_default();
            if t.json {
                println!(
                    "{}",
                    json!({ "principal": principal_json(&p), "token": r.token })
                );
            } else {
                println!(
                    "created {} ({}) with roles {}",
                    p.name,
                    kind_name(p.kind),
                    p.roles.join(",")
                );
                println!();
                println!("  token: {}", r.token);
                println!();
                println!(
                    "This token is shown once and only its hash is stored. To act as {}:",
                    p.name
                );
                println!("  export FTA_TOKEN={}", r.token);
            }
        }
        PrincipalCmd::Rm { name } => {
            let req = pb::RemovePrincipalRequest { name: name.clone() };
            crate::step_up!(bearer, c.remove(req.clone())).map_err(status_err)?;
            if t.json {
                println!("{}", json!({ "removed": name }));
            } else {
                println!("removed {name} and revoked its tokens");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta audit …`.
pub async fn audit(cmd: AuditCmd, t: &Target) -> Result<ExitCode> {
    let (ch, b) = rpc::connect(t).await?;
    let mut c = AuditServiceClient::with_interceptor(ch, b);
    match cmd {
        AuditCmd::Ls { limit, before } => {
            let entries = c
                .list(pb::ListAuditRequest {
                    limit,
                    before_seq: before.unwrap_or(0),
                })
                .await
                .map_err(status_err)?
                .into_inner()
                .entries;
            if t.json {
                let rows: Vec<_> = entries
                    .iter()
                    .map(|e| json!({ "seq": e.seq, "ts_ns": e.ts_ns, "principal": e.principal, "op": e.op,
                                     "outcome": outcome_name(e.outcome), "detail": e.detail, "hash": e.hash }))
                    .collect();
                println!("{}", json!(rows));
            } else {
                println!(
                    "{:>6}  {:<20} {:<18} {:<8} DETAIL",
                    "SEQ", "PRINCIPAL", "OP", "OUTCOME"
                );
                for e in &entries {
                    println!(
                        "{:>6}  {:<20} {:<18} {:<8} {}",
                        e.seq,
                        e.principal,
                        e.op,
                        outcome_name(e.outcome),
                        e.detail
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        AuditCmd::Verify => {
            let v = c
                .verify(pb::VerifyAuditRequest {})
                .await
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!(
                    "{}",
                    json!({ "ok": v.ok, "entries": v.entries, "first_bad_seq": (!v.ok).then_some(v.first_bad_seq), "reason": (!v.ok).then_some(&v.reason) })
                );
            } else if v.ok {
                println!("audit log OK: {} entries, hash chain intact", v.entries);
            } else {
                println!(
                    "audit log BROKEN at entry {}: {}",
                    v.first_bad_seq, v.reason
                );
            }
            if v.ok {
                Ok(ExitCode::SUCCESS)
            } else {
                bail!("audit log verification failed")
            }
        }
    }
}
