//! `fta agent deploy | ls | status | stop | start | rm | logs | call`: deployments, agents that
//! run continuously under the server's supervisor.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Context, Result, bail};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::deployment_service_client::DeploymentServiceClient;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::ExitCode;

/// A deployment as JSON (CLI `--json` and MCP share this shape).
pub fn deployment_json(d: &pb::Deployment) -> Value {
    json!({
        "name": d.name,
        "agent": d.agent,
        "agent_path": d.agent_path,
        "agent_hash": d.agent_hash,
        "agent_ref": d.agent_ref,
        "params": serde_json::from_str::<Value>(&d.params_json).unwrap_or(Value::Null),
        "mode": d.mode,
        "dataset": d.dataset,
        "bar_interval_ms": d.bar_interval_ms,
        "desired": d.desired,
        "state": d.state,
        "restarts": d.restarts,
        "last_error": d.last_error,
        "bars": d.bars,
        "pid": d.pid,
        "position": fta_core::Qty::from_raw(d.position).to_string(),
        "equity": d.equity,
        "sandboxed": d.sandboxed,
        "created_by": d.created_by,
    })
}

fn print(d: &pb::Deployment) {
    println!("{}", d.name);
    println!(
        "  agent      {} ({})",
        d.agent,
        &d.agent_hash[..d.agent_hash.len().min(16)]
    );
    if !d.agent_ref.is_empty() {
        println!("  published  {}", d.agent_ref);
    }
    println!(
        "  mode      {} · feed {} every {} ms",
        d.mode, d.dataset, d.bar_interval_ms
    );
    println!("  state      {} (desired {})", d.state, d.desired);
    println!("  restarts   {}", d.restarts);
    if !d.last_error.is_empty() {
        println!("  last error {}", d.last_error);
    }
    println!("  bars       {}", d.bars);
    println!("  position   {}", fta_core::Qty::from_raw(d.position));
    println!("  equity     {:.2}", d.equity);
    println!("  sandbox    {}", if d.sandboxed { "yes" } else { "NO" });
}

async fn client(t: &Target) -> Result<DeploymentServiceClient<rpc::Ch>> {
    let (ch, b) = rpc::connect(t).await?;
    Ok(DeploymentServiceClient::with_interceptor(ch, b))
}

fn show(t: &Target, d: &pb::Deployment) {
    if t.json {
        println!("{}", deployment_json(d));
    } else {
        print(d);
    }
}

/// `fta agent deploy`.
pub async fn deploy(
    t: &Target,
    name: String,
    agent: PathBuf,
    params: Vec<String>,
    dataset: String,
    interval_ms: u32,
) -> Result<ExitCode> {
    let (agent_path, agent_ref) = crate::runs::agent_arg(&agent)?;
    let params_json = crate::runs::parse_params(&params)?.to_string();
    let d = client(t)
        .await?
        .deploy(pb::DeployRequest {
            name,
            agent_path,
            agent_ref,
            params_json,
            mode: "paper".into(),
            dataset,
            bar_interval_ms: interval_ms,
        })
        .await
        .map_err(status_err)?
        .into_inner();
    show(t, &d);
    Ok(ExitCode::SUCCESS)
}

/// `fta agent ls`.
pub async fn ls(t: &Target) -> Result<ExitCode> {
    let ds = client(t)
        .await?
        .list(pb::ListDeploymentsRequest {})
        .await
        .map_err(status_err)?
        .into_inner()
        .deployments;
    if t.json {
        println!(
            "{}",
            json!({ "deployments": ds.iter().map(deployment_json).collect::<Vec<_>>() })
        );
    } else if ds.is_empty() {
        println!("no deployments (fta agent deploy <name> <binary>)");
    } else {
        println!(
            "{:<20} {:<16} {:<9} {:>8} {:>8} {:>12} {:>12}",
            "NAME", "AGENT", "STATE", "RESTARTS", "BARS", "POSITION", "EQUITY"
        );
        for d in &ds {
            println!(
                "{:<20} {:<16} {:<9} {:>8} {:>8} {:>12} {:>12.2}",
                d.name,
                d.agent,
                d.state,
                d.restarts,
                d.bars,
                fta_core::Qty::from_raw(d.position).to_string(),
                d.equity
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta agent status | stop | start`.
pub async fn lifecycle(t: &Target, action: &str, name: String) -> Result<ExitCode> {
    let mut c = client(t).await?;
    let d = match action {
        "status" => c.get(pb::GetDeploymentRequest { name }).await,
        "stop" => c.stop(pb::StopDeploymentRequest { name }).await,
        "start" => c.start(pb::StartDeploymentRequest { name }).await,
        other => bail!("unknown action {other}"),
    }
    .map_err(status_err)?
    .into_inner();
    show(t, &d);
    Ok(ExitCode::SUCCESS)
}

/// `fta agent rm`.
pub async fn rm(t: &Target, name: String) -> Result<ExitCode> {
    client(t)
        .await?
        .remove(pb::RemoveDeploymentRequest { name: name.clone() })
        .await
        .map_err(status_err)?;
    if t.json {
        println!("{}", json!({ "removed": name }));
    } else {
        println!("removed {name}");
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta agent logs`.
pub async fn logs(t: &Target, name: String, lines: u32) -> Result<ExitCode> {
    let r = client(t)
        .await?
        .logs(pb::DeploymentLogsRequest { name, lines })
        .await
        .map_err(status_err)?
        .into_inner();
    if t.json {
        println!("{}", json!({ "lines": r.lines }));
    } else {
        for l in r.lines {
            println!("{l}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta agent call`.
pub async fn call(
    t: &Target,
    name: String,
    command: String,
    args: Option<String>,
) -> Result<ExitCode> {
    let args_json = match args {
        Some(a) => serde_json::from_str::<Value>(&a)
            .context("args must be JSON")?
            .to_string(),
        None => String::new(),
    };
    let r = client(t)
        .await?
        .call(pb::CallAgentRequest {
            name,
            command,
            args_json,
        })
        .await
        .map_err(status_err)?
        .into_inner();
    let v: Value = serde_json::from_str(&r.result_json).unwrap_or(Value::String(r.result_json));
    if t.json {
        println!("{v}");
    } else {
        println!("{}", serde_json::to_string_pretty(&v)?);
    }
    Ok(ExitCode::SUCCESS)
}
