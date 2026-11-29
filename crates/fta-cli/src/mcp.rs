//! `fta mcp`: a Model Context Protocol server on stdio, through which AI agents use fta
//! (`docs/design/05-operations-security.md` §6.5, `11-ai-research-architecture.md` §14).
//!
//! - **Tools come from the operation catalog** (`fta_engine::auth::Op`): every operation that is
//!   not human-only is a tool, and **human-only operations are never exposed** (a parity test
//!   checks both directions).
//! - The server calls `ftad` with the caller's credentials (an AI principal's `FTA_TOKEN`, or a
//!   `--remote` certificate), so authorization and audit happen in `ftad` as for any client.
//! - Results are structured (`structuredContent`, plus the same JSON as text) and bounded.
//! - Wire format: JSON-RPC 2.0, one message per line on stdin/stdout. Logs go to stderr only.

use crate::Target;
use crate::rpc::{self, Ch};
use anyhow::{Result, bail};
use fta_engine::auth::Op;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::audit_service_client::AuditServiceClient;
use fta_rpc::api::v1::data_service_client::DataServiceClient;
use fta_rpc::api::v1::deployment_service_client::DeploymentServiceClient;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::remote_service_client::RemoteServiceClient;
use fta_rpc::api::v1::run_service_client::RunServiceClient;
use fta_rpc::api::v1::secret_service_client::SecretServiceClient;
use fta_rpc::api::v1::server_service_client::ServerServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
use fta_rpc::tonic::transport::Channel;
use serde_json::{Value, json};
use std::process::ExitCode;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// MCP protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Largest audit page a tool returns.
const MAX_AUDIT: u64 = 200;

/// The MCP tool name for an operation (`audit.list` → `audit_list`), or `None` if the operation
/// is human-only and therefore never exposed.
pub fn tool_name(op: Op) -> Option<String> {
    (!op.human_only()).then(|| op.name().replace('.', "_"))
}

fn no_args() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

/// Description and input schema for a tool.
fn tool_spec(op: Op) -> (&'static str, Value) {
    match op {
        Op::WhoAmI => (
            "Show which principal you are, your roles, and how you were authenticated.",
            no_args(),
        ),
        Op::ServerStatus => (
            "ftad status: version, instance, uptime, data directory.",
            no_args(),
        ),
        Op::ServerShutdown => (
            "Shut ftad down gracefully (operator role). Stops everything the server runs.",
            json!({ "type": "object", "properties": { "reason": { "type": "string" } }, "additionalProperties": false }),
        ),
        Op::PrincipalList => (
            "List principals (admin role; AI principals are never admins, so this is normally denied).",
            no_args(),
        ),
        Op::AuditList => (
            "Read the tamper-evident audit log, newest first (operator role).",
            json!({ "type": "object", "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_AUDIT, "default": 20 },
                "before_seq": { "type": "integer", "minimum": 1, "description": "Only entries older than this sequence number." } },
                "additionalProperties": false }),
        ),
        Op::AuditVerify => (
            "Verify the audit log's hash chain (operator role).",
            no_args(),
        ),
        Op::VaultStatus => (
            "Whether the secrets vault is initialized and sealed.",
            no_args(),
        ),
        Op::VaultSeal => (
            "Seal the vault (operator role): no secret can be read until a human unseals it.",
            no_args(),
        ),
        Op::SecretList => (
            "List secret paths and versions (metadata only; values are never available to AI principals).",
            json!({ "type": "object", "properties": { "prefix": { "type": "string" } }, "additionalProperties": false }),
        ),
        Op::SecretHistory => (
            "Show a secret's versions (metadata only).",
            json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"], "additionalProperties": false }),
        ),
        Op::RemoteList => (
            "List issued remote-access client certificates (operator role).",
            no_args(),
        ),
        Op::RunBacktest => (
            "Backtest an agent binary on a dataset (developer role). Fills happen at the next bar's open; the report includes return, max drawdown, Sharpe, fills and the run manifest (agent hash, dataset, params, costs).",
            json!({ "type": "object", "properties": {
                "agent_path": { "type": "string", "description": "Absolute path of the agent binary on the server's machine (local servers only)." },
                "agent_ref": { "type": "string", "description": "A published agent: name@version, or name for its latest version (see agent_read)." },
                "dataset": { "type": "string", "default": "dev", "description": "\"dev\", \"synthetic:seed=N,bars=N\", or \"lake:<SYMBOL.VENUE>:<1m|1h|1d>:<from>..<to>[@source]\"." },
                "params": { "type": "object", "description": "Strategy parameters, e.g. {\"fast\": 10, \"slow\": 40}." },
                "fee_bps": { "type": "integer", "minimum": 0, "default": 10 },
                "slippage_bps": { "type": "integer", "minimum": 0, "default": 5 },
                "gate": { "type": "boolean", "description": "A gate run on a dataset's locked test period (dataset:<name>@<n>#test); every gate run is counted against the holdout. Use #train / #val while iterating." } },
                "additionalProperties": false }),
        ),
        Op::AgentPublish => (
            "Publish an agent to the server's registry (developer role): a project directory on this machine (built in release mode, with its agent.toml) or a binary plus manifest. Versions are immutable; returns name@version for run_backtest / deploy_manage agent_ref.",
            json!({ "type": "object", "properties": {
                "path": { "type": "string", "description": "Project directory or binary, on the machine running fta mcp." },
                "manifest": { "type": "string", "description": "Path of agent.toml (default: <dir>/agent.toml)." } },
                "required": ["path"], "additionalProperties": false }),
        ),
        Op::PublisherManage => (
            "Publisher keys (Ed25519) that sign published agents: list them, or remove one of your own (versions it signed stop running). agent_publish creates and registers your key automatically.",
            json!({ "type": "object", "properties": {
                "remove": { "type": "string", "description": "Fingerprint of one of your keys to remove." } },
                "additionalProperties": false }),
        ),
        Op::AgentRead => (
            "List published agent versions (newest first), optionally for one agent.",
            json!({ "type": "object", "properties": { "name": { "type": "string" } }, "additionalProperties": false }),
        ),
        Op::RunRead => (
            "Read run reports: one run by id, or the most recent runs (newest first).",
            json!({ "type": "object", "properties": {
                "run_id": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 } },
                "additionalProperties": false }),
        ),
        Op::DeployRead => (
            "Read deployments (agents running continuously): one by name, or all; with a name and `logs: N`, also the last N log lines.",
            json!({ "type": "object", "properties": {
                "name": { "type": "string" },
                "logs": { "type": "integer", "minimum": 0, "maximum": 1000 } },
                "additionalProperties": false }),
        ),
        Op::DeployManage => (
            "Manage deployments (trader or operator role): deploy an agent binary in paper mode, or stop, start or remove a deployment.",
            json!({ "type": "object", "properties": {
                "action": { "type": "string", "enum": ["deploy", "stop", "start", "remove"] },
                "name": { "type": "string" },
                "agent_path": { "type": "string", "description": "deploy: absolute path of the agent binary on the server's machine (local servers only)." },
                "agent_ref": { "type": "string", "description": "deploy: a published agent, name@version or name (latest); pinned at deploy time." },
                "params": { "type": "object" },
                "dataset": { "type": "string", "default": "dev", "description": "deploy: dataset replayed as the live feed." },
                "bar_interval_ms": { "type": "integer", "minimum": 1, "default": 1000 } },
                "required": ["action", "name"], "additionalProperties": false }),
        ),
        Op::AgentCall => (
            "Send a command to a running agent and return its reply. Built-in commands: status, ping.",
            json!({ "type": "object", "properties": {
                "name": { "type": "string", "description": "Deployment name." },
                "command": { "type": "string" },
                "args": { "description": "Command arguments (any JSON)." } },
                "required": ["name", "command"], "additionalProperties": false }),
        ),
        Op::DataSync => (
            "Backfill historical bars from a provider into this server's lake (developer or operator role). Runs in the background, resumable; re-runs skip covered days. Returns the job; poll data_read with jobs: true. Providers and datasets: data_read with providers: true (massive: stocks/crypto/forex/indices day+minute; coinbase, kraken, binance: spot-1m/1h/1d with instruments such as BTC-USD.COINBASE, BTC-USD.KRAKEN, BTC-USDT.BINANCE; alpaca: stocks-1m/1h/1d (AAPL.US, needs a key) and crypto-1m/1h/1d (BTC-USD.ALPACA); databento: glbx/xnas/xnys/dbeq-1m/1h/1d such as ES.c.0.GLBX, cost-guarded by FTA_DATABENTO_MAX_COST). Set cancel to a job id to cancel it instead.",
            json!({ "type": "object", "properties": {
                "provider": { "type": "string", "default": "massive" },
                "dataset": { "type": "string" },
                "from": { "type": "string", "description": "YYYY-MM-DD" },
                "to": { "type": "string", "description": "YYYY-MM-DD (default today)" },
                "instruments": { "type": "array", "items": { "type": "string" }, "description": "SYMBOL.VENUE, e.g. AAPL.US, BTC-USD.CRYPTO, EUR-USD.FX, SPX.INDEX; omit for all." },
                "force": { "type": "boolean", "default": false },
                "cancel": { "type": "string", "description": "A job id to cancel." },
                "pin": { "type": "object", "description": "Instead of syncing: pin a lake selection as a reproducible dataset, {\"name\": \"btc-1d\", \"spec\": \"lake:BTC-USD.COINBASE:1d:2024-01-01..2024-12-31\"}; backtest it as dataset:<name>[@n].",
                    "properties": { "name": { "type": "string" }, "spec": { "type": "string" } }, "required": ["name", "spec"] },
                "split": { "type": "object", "description": "Instead of syncing: split a pinned dataset once, {\"name\": \"btc-1d\", \"number\": 1, \"train\": \"2024-01-01..2024-06-30\", \"val\": \"2024-07-05..2024-09-30\", \"test\": \"2024-10-05..2024-12-31\", \"embargo_days\": 3}. The test period is a locked holdout.",
                    "properties": { "name": { "type": "string" }, "number": { "type": "integer" }, "train": { "type": "string" }, "val": { "type": "string" }, "test": { "type": "string" }, "embargo_days": { "type": "integer" } }, "required": ["name", "train", "val", "test"] } },
                "additionalProperties": false }),
        ),
        Op::DataRead => (
            "Read historical data on this server: lake coverage (default), backfill jobs (jobs: true), providers (providers: true), the indicator catalog (catalog: true), a read-only SQL query (sql), or bars of one instrument (instrument + interval, optional from/to, limit, indicators such as [\"rsi:14\"]). Backtest on lake data with dataset \"lake:<SYMBOL.VENUE>:<1m|1h|1d>:<from>..<to>\".",
            json!({ "type": "object", "properties": {
                "jobs": { "type": "boolean" },
                "providers": { "type": "boolean" },
                "instrument": { "type": "string" },
                "interval": { "type": "string", "enum": ["1m", "1h", "1d"], "default": "1d" },
                "from": { "type": "string" },
                "to": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "default": 100 },
                "source": { "type": "string", "description": "A specific provider; default: the venue's preferred one." },
                "indicators": { "type": "array", "items": { "type": "string" }, "description": "Indicator columns on bars, e.g. [\"rsi:14\", \"bbands:20:2:2\", \"macd\"]; causal values." },
                "datasets": { "type": "boolean", "description": "List pinned datasets." },
                "catalog": { "type": "boolean", "description": "List the indicator catalog (307 indicators) instead; filter with search/group." },
                "search": { "type": "string" },
                "group": { "type": "string" },
                "sql": { "type": "string", "description": "A read-only SQL query over the lake: tables bars (fixed-point) and ohlcv (floats); indicators are window functions, e.g. rsi(close, 14) OVER (PARTITION BY instrument_id ORDER BY ts_event)." } },
                "additionalProperties": false }),
        ),
        // Human-only operations have no tool (see `tool_name`).
        _ => ("", no_args()),
    }
}

/// Every exposed tool, as `tools/list` returns them.
pub fn tools() -> Vec<Value> {
    Op::ALL
        .iter()
        .filter_map(|&op| {
            let name = tool_name(op)?;
            let (description, schema) = tool_spec(op);
            Some(json!({ "name": name, "description": description, "inputSchema": schema }))
        })
        .collect()
}

struct Clients {
    server: ServerServiceClient<Ch>,
    principals: PrincipalServiceClient<Ch>,
    audit: AuditServiceClient<Ch>,
    vault: VaultServiceClient<Ch>,
    secrets: SecretServiceClient<Ch>,
    remote: RemoteServiceClient<Ch>,
    runs: RunServiceClient<Ch>,
    deployments: DeploymentServiceClient<Ch>,
    data: DataServiceClient<Ch>,
    registry: fta_rpc::api::v1::registry_service_client::RegistryServiceClient<Ch>,
}

impl Clients {
    fn new(ch: Channel, b: fta_rpc::auth::Bearer) -> Self {
        Self {
            server: ServerServiceClient::with_interceptor(ch.clone(), b.clone()),
            principals: PrincipalServiceClient::with_interceptor(ch.clone(), b.clone()),
            audit: AuditServiceClient::with_interceptor(ch.clone(), b.clone()),
            vault: VaultServiceClient::with_interceptor(ch.clone(), b.clone()),
            secrets: SecretServiceClient::with_interceptor(ch.clone(), b.clone()),
            remote: RemoteServiceClient::with_interceptor(ch.clone(), b.clone()),
            runs: RunServiceClient::with_interceptor(ch.clone(), b.clone()),
            deployments: DeploymentServiceClient::with_interceptor(ch.clone(), b.clone()),
            data: DataServiceClient::with_interceptor(ch.clone(), b.clone()),
            registry:
                fta_rpc::api::v1::registry_service_client::RegistryServiceClient::with_interceptor(
                    ch, b,
                ),
        }
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// Runs one tool. `Err` means the call failed (reported to the model with `isError: true`).
async fn call_tool(c: &mut Clients, name: &str, args: &Value) -> Result<Value, String> {
    let op = Op::ALL
        .into_iter()
        .find(|&op| tool_name(op).as_deref() == Some(name))
        .ok_or_else(|| format!("unknown tool {name:?}"))?;
    let e = |s: fta_rpc::tonic::Status| rpc::status_err(s).to_string();
    Ok(match op {
        Op::WhoAmI => {
            let r = c
                .principals
                .who_am_i(pb::WhoAmIRequest {})
                .await
                .map_err(e)?
                .into_inner();
            let p = r.principal.unwrap_or_default();
            json!({ "name": p.name, "kind": if p.kind == pb::PrincipalKind::Ai as i32 { "ai" } else { "human" },
                    "roles": p.roles, "owner": p.owner, "authenticated_by": r.authenticated_by })
        }
        Op::ServerStatus => {
            let s = c
                .server
                .status(pb::StatusRequest {})
                .await
                .map_err(e)?
                .into_inner();
            json!({ "version": s.version, "instance": s.instance, "pid": s.pid,
                    "uptime_ns": s.now_ns - s.started_at_ns, "api": s.api })
        }
        Op::ServerShutdown => {
            let reason = str_arg(args, "reason")
                .unwrap_or("requested over MCP")
                .to_owned();
            c.server
                .shutdown(pb::ShutdownRequest { reason })
                .await
                .map_err(e)?;
            json!({ "shutdown_requested": true })
        }
        Op::PrincipalList => {
            let list = c
                .principals
                .list(pb::ListPrincipalsRequest {})
                .await
                .map_err(e)?
                .into_inner()
                .principals;
            json!({ "principals": list.iter().map(|p| json!({ "name": p.name, "roles": p.roles, "owner": p.owner })).collect::<Vec<_>>() })
        }
        Op::AuditList => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, MAX_AUDIT) as u32;
            let before_seq = args.get("before_seq").and_then(Value::as_u64).unwrap_or(0);
            let entries = c
                .audit
                .list(pb::ListAuditRequest { limit, before_seq })
                .await
                .map_err(e)?
                .into_inner()
                .entries;
            let next = entries
                .last()
                .map(|x| x.seq)
                .filter(|_| entries.len() as u32 == limit);
            json!({
                "entries": entries.iter().map(|x| json!({ "seq": x.seq, "ts_ns": x.ts_ns, "principal": x.principal, "op": x.op,
                    "outcome": match x.outcome { 1 => "allowed", 2 => "denied", 3 => "failed", _ => "?" }, "detail": x.detail })).collect::<Vec<_>>(),
                "next_before_seq": next,
            })
        }
        Op::AuditVerify => {
            let v = c
                .audit
                .verify(pb::VerifyAuditRequest {})
                .await
                .map_err(e)?
                .into_inner();
            json!({ "ok": v.ok, "entries": v.entries, "first_bad_seq": (!v.ok).then_some(v.first_bad_seq), "reason": (!v.ok).then_some(v.reason) })
        }
        Op::VaultStatus | Op::VaultSeal => {
            let s = if op == Op::VaultSeal {
                c.vault.seal(pb::VaultSealRequest {}).await
            } else {
                c.vault.status(pb::VaultStatusRequest {}).await
            }
            .map_err(e)?
            .into_inner();
            json!({ "initialized": s.initialized, "sealed": s.sealed, "seal": s.seal_type })
        }
        Op::SecretList => {
            let prefix = str_arg(args, "prefix").unwrap_or("").to_owned();
            let list = c
                .secrets
                .list(pb::ListSecretsRequest { prefix })
                .await
                .map_err(e)?
                .into_inner()
                .secrets;
            json!({ "secrets": list.iter().map(|s| json!({ "path": s.path, "version": s.current_version, "updated_by": s.updated_by })).collect::<Vec<_>>() })
        }
        Op::SecretHistory => {
            let path = str_arg(args, "path")
                .ok_or("missing required argument: path")?
                .to_owned();
            let v = c
                .secrets
                .history(pb::SecretHistoryRequest { path })
                .await
                .map_err(e)?
                .into_inner()
                .versions;
            json!({ "versions": v.iter().map(|v| json!({ "version": v.version, "created_by": v.created_by, "created_at_ns": v.created_at_ns })).collect::<Vec<_>>() })
        }
        Op::RemoteList => {
            let certs = c
                .remote
                .list(pb::ListCertsRequest {})
                .await
                .map_err(e)?
                .into_inner()
                .certs;
            json!({ "certs": certs.iter().map(|x| json!({ "principal": x.principal, "fingerprint": x.fingerprint })).collect::<Vec<_>>() })
        }
        Op::RunBacktest => {
            let agent_path = str_arg(args, "agent_path").unwrap_or_default().to_owned();
            let agent_ref = str_arg(args, "agent_ref").unwrap_or_default().to_owned();
            if agent_path.is_empty() == agent_ref.is_empty() {
                return Err("give exactly one of agent_path and agent_ref".into());
            }
            let r = c
                .runs
                .backtest(pb::BacktestRequest {
                    agent_path,
                    agent_ref,
                    gate: args.get("gate").and_then(Value::as_bool).unwrap_or(false),
                    dataset: str_arg(args, "dataset").unwrap_or("dev").to_owned(),
                    params_json: args
                        .get("params")
                        .cloned()
                        .unwrap_or_else(|| json!({}))
                        .to_string(),
                    initial_cash: 0,
                    fee_bps: args.get("fee_bps").and_then(Value::as_u64).unwrap_or(10) as u32,
                    slippage_bps: args
                        .get("slippage_bps")
                        .and_then(Value::as_u64)
                        .unwrap_or(5) as u32,
                    use_default_costs: false,
                })
                .await
                .map_err(e)?
                .into_inner();
            crate::runs::report_json(&r)
        }
        Op::DeployRead => {
            let d = &mut c.deployments;
            let mut v = match str_arg(args, "name") {
                Some(n) => crate::deploy::deployment_json(
                    &d.get(pb::GetDeploymentRequest { name: n.to_owned() })
                        .await
                        .map_err(e)?
                        .into_inner(),
                ),
                None => {
                    let ds = d
                        .list(pb::ListDeploymentsRequest {})
                        .await
                        .map_err(e)?
                        .into_inner()
                        .deployments;
                    json!({ "deployments": ds.iter().map(crate::deploy::deployment_json).collect::<Vec<_>>() })
                }
            };
            if let (Some(n), Some(lines)) = (
                str_arg(args, "name"),
                args.get("logs").and_then(Value::as_u64),
            ) {
                let r = d
                    .logs(pb::DeploymentLogsRequest {
                        name: n.to_owned(),
                        lines: lines as u32,
                    })
                    .await
                    .map_err(e)?
                    .into_inner();
                v["logs"] = json!(r.lines);
            }
            v
        }
        Op::DeployManage => {
            let name = str_arg(args, "name")
                .ok_or("missing required argument: name")?
                .to_owned();
            let d = &mut c.deployments;
            let dep = match str_arg(args, "action").ok_or("missing required argument: action")? {
                "deploy" => {
                    d.deploy(pb::DeployRequest {
                        name,
                        agent_path: str_arg(args, "agent_path").unwrap_or_default().to_owned(),
                        agent_ref: str_arg(args, "agent_ref").unwrap_or_default().to_owned(),
                        params_json: args
                            .get("params")
                            .cloned()
                            .unwrap_or_else(|| json!({}))
                            .to_string(),
                        mode: "paper".into(),
                        dataset: str_arg(args, "dataset").unwrap_or("dev").to_owned(),
                        bar_interval_ms: args
                            .get("bar_interval_ms")
                            .and_then(Value::as_u64)
                            .unwrap_or(1000) as u32,
                    })
                    .await
                }
                "stop" => d.stop(pb::StopDeploymentRequest { name }).await,
                "start" => d.start(pb::StartDeploymentRequest { name }).await,
                "remove" => {
                    d.remove(pb::RemoveDeploymentRequest { name: name.clone() })
                        .await
                        .map_err(e)?;
                    return Ok(json!({ "removed": name }));
                }
                other => return Err(format!("unknown action {other:?}")),
            }
            .map_err(e)?
            .into_inner();
            crate::deploy::deployment_json(&dep)
        }
        Op::AgentCall => {
            let r = c
                .deployments
                .call(pb::CallAgentRequest {
                    name: str_arg(args, "name")
                        .ok_or("missing required argument: name")?
                        .to_owned(),
                    command: str_arg(args, "command")
                        .ok_or("missing required argument: command")?
                        .to_owned(),
                    args_json: args.get("args").map(Value::to_string).unwrap_or_default(),
                })
                .await
                .map_err(e)?
                .into_inner();
            serde_json::from_str(&r.result_json).unwrap_or(Value::String(r.result_json))
        }
        Op::DataSync => {
            if let Some(sp) = args.get("split") {
                let range = |k: &str| -> Result<Option<pb::DateRange>, String> {
                    let v = str_arg(sp, k).ok_or(format!("split needs {k}"))?;
                    let (a, b) = v.split_once("..").ok_or(format!("{k}: use from..to"))?;
                    Ok(Some(pb::DateRange {
                        from: a.to_owned(),
                        to: b.to_owned(),
                    }))
                };
                let d = c
                    .data
                    .split_dataset(pb::SplitDatasetRequest {
                        name: str_arg(sp, "name").ok_or("split needs name")?.to_owned(),
                        number: sp.get("number").and_then(Value::as_u64).unwrap_or(0) as u32,
                        train: range("train")?,
                        val: range("val")?,
                        test: range("test")?,
                        embargo_days: sp.get("embargo_days").and_then(Value::as_u64).unwrap_or(0)
                            as u32,
                    })
                    .await
                    .map_err(e)?
                    .into_inner();
                return Ok(crate::data::pinned_json(&d));
            }
            if let Some(pin) = args.get("pin") {
                let d = c
                    .data
                    .create_dataset(pb::CreateDatasetRequest {
                        name: str_arg(pin, "name").ok_or("pin needs name")?.to_owned(),
                        spec: str_arg(pin, "spec").ok_or("pin needs spec")?.to_owned(),
                    })
                    .await
                    .map_err(e)?
                    .into_inner();
                return Ok(crate::data::pinned_json(&d));
            }
            if let Some(id) = str_arg(args, "cancel") {
                let j = c
                    .data
                    .cancel_job(pb::CancelJobRequest { id: id.to_owned() })
                    .await
                    .map_err(e)?
                    .into_inner();
                return Ok(crate::data::job_json(&j));
            }
            let instruments = args
                .get("instruments")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let j = c
                .data
                .sync(pb::SyncRequest {
                    provider: str_arg(args, "provider").unwrap_or("massive").to_owned(),
                    dataset: str_arg(args, "dataset")
                        .ok_or("missing required argument: dataset")?
                        .to_owned(),
                    from: str_arg(args, "from")
                        .ok_or("missing required argument: from")?
                        .to_owned(),
                    to: str_arg(args, "to")
                        .map(str::to_owned)
                        .unwrap_or_else(crate::data::today),
                    instruments,
                    force: args.get("force").and_then(Value::as_bool).unwrap_or(false),
                })
                .await
                .map_err(e)?
                .into_inner();
            crate::data::job_json(&j)
        }
        Op::DataRead => {
            if args.get("jobs").and_then(Value::as_bool).unwrap_or(false) {
                let jobs = c
                    .data
                    .jobs(pb::JobsRequest { limit: 20 })
                    .await
                    .map_err(e)?
                    .into_inner()
                    .jobs;
                return Ok(
                    json!({ "jobs": jobs.iter().map(crate::data::job_json).collect::<Vec<_>>() }),
                );
            }
            if args
                .get("datasets")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let ds = c
                    .data
                    .datasets(pb::DatasetsRequest {
                        name: String::new(),
                    })
                    .await
                    .map_err(e)?
                    .into_inner()
                    .datasets;
                return Ok(
                    json!({ "datasets": ds.iter().map(crate::data::pinned_json).collect::<Vec<_>>() }),
                );
            }
            if args
                .get("catalog")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let list = c
                    .data
                    .indicators(pb::IndicatorsRequest {
                        group: str_arg(args, "group").unwrap_or_default().to_owned(),
                        search: str_arg(args, "search").unwrap_or_default().to_owned(),
                    })
                    .await
                    .map_err(e)?
                    .into_inner()
                    .indicators;
                return Ok(crate::data::indicators_json(&list));
            }
            if let Some(sql) = str_arg(args, "sql") {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .clamp(1, 5000) as u32;
                let r = c
                    .data
                    .query(pb::QueryRequest {
                        sql: sql.to_owned(),
                        limit,
                    })
                    .await
                    .map_err(e)?
                    .into_inner();
                let rows: Value = serde_json::from_str(&r.rows_json).unwrap_or(Value::Null);
                return Ok(
                    json!({ "columns": r.columns, "rows": rows, "truncated": r.total > u64::from(limit) }),
                );
            }
            if args
                .get("providers")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let ps = c
                    .data
                    .providers(pb::ProvidersRequest {})
                    .await
                    .map_err(e)?
                    .into_inner()
                    .providers;
                return Ok(json!({ "providers": ps.iter().map(|p| json!({
                    "name": p.name, "configured": p.configured,
                    "datasets": p.datasets.iter().map(|d| json!({ "name": d.name, "interval": d.interval, "venue": d.venue })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>() }));
            }
            match str_arg(args, "instrument") {
                Some(i) => {
                    let interval = str_arg(args, "interval").unwrap_or("1d");
                    let r = c
                        .data
                        .bars(pb::BarsRequest {
                            instrument_id: i.to_owned(),
                            interval: interval.to_owned(),
                            from: str_arg(args, "from").unwrap_or_default().to_owned(),
                            to: str_arg(args, "to").unwrap_or_default().to_owned(),
                            limit: args
                                .get("limit")
                                .and_then(Value::as_u64)
                                .unwrap_or(100)
                                .clamp(1, 5000) as u32,
                            source: str_arg(args, "source").unwrap_or_default().to_owned(),
                            indicators: args
                                .get("indicators")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default(),
                        })
                        .await
                        .map_err(e)?
                        .into_inner();
                    crate::data::bars_json(i, interval, &r)
                }
                None => crate::data::coverage_json(
                    &c.data
                        .coverage(pb::CoverageRequest {})
                        .await
                        .map_err(e)?
                        .into_inner()
                        .entries,
                ),
            }
        }
        Op::AgentPublish => {
            let path = std::path::PathBuf::from(
                str_arg(args, "path").ok_or("missing required argument: path")?,
            );
            let (binary, manifest) = if path.is_dir() {
                let m = str_arg(args, "manifest")
                    .map_or_else(|| path.join("agent.toml"), std::path::PathBuf::from);
                let text =
                    std::fs::read_to_string(&m).map_err(|e| format!("{}: {e}", m.display()))?;
                let v: toml::Value =
                    toml::from_str(&text).map_err(|e| format!("{}: {e}", m.display()))?;
                let name = v
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .ok_or("agent.toml has no name")?
                    .to_owned();
                (
                    crate::agent::cargo_release(&path, &name).map_err(|e| format!("{e:#}"))?,
                    m,
                )
            } else {
                (
                    path,
                    std::path::PathBuf::from(
                        str_arg(args, "manifest")
                            .ok_or("a binary needs manifest (its agent.toml)")?,
                    ),
                )
            };
            let manifest_toml = std::fs::read_to_string(&manifest)
                .map_err(|e| format!("{}: {e}", manifest.display()))?;
            let v = crate::agent::upload(
                &mut c.registry,
                &mut c.principals,
                &binary,
                manifest_toml,
                true,
            )
            .await
            .map_err(|e| format!("{e:#}"))?;
            crate::agent::version_json(&v)
        }
        Op::PublisherManage => {
            if let Some(fp) = str_arg(args, "remove") {
                c.registry
                    .remove_publisher_key(pb::RemovePublisherKeyRequest {
                        fingerprint: fp.to_owned(),
                    })
                    .await
                    .map_err(e)?;
                return Ok(json!({ "removed": fp }));
            }
            let keys = c
                .registry
                .publisher_keys(pb::PublisherKeysRequest {})
                .await
                .map_err(e)?
                .into_inner()
                .keys;
            json!({ "keys": keys.iter().map(|k| json!({ "principal": k.principal, "fingerprint": k.fingerprint })).collect::<Vec<_>>() })
        }
        Op::AgentRead => {
            let vs = c
                .registry
                .versions(pb::VersionsRequest {
                    name: str_arg(args, "name").unwrap_or_default().to_owned(),
                })
                .await
                .map_err(e)?
                .into_inner()
                .versions;
            json!({ "versions": vs.iter().map(crate::agent::version_json).collect::<Vec<_>>() })
        }
        Op::RunRead => match str_arg(args, "run_id") {
            Some(id) => crate::runs::report_json(
                &c.runs
                    .get(pb::GetRunRequest {
                        run_id: id.to_owned(),
                    })
                    .await
                    .map_err(e)?
                    .into_inner(),
            ),
            None => {
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(10)
                    .clamp(1, 50) as u32;
                let runs = c
                    .runs
                    .list(pb::ListRunsRequest { limit })
                    .await
                    .map_err(e)?
                    .into_inner()
                    .runs;
                json!({ "runs": runs.iter().map(crate::runs::report_json).collect::<Vec<_>>() })
            }
        },
        _ => return Err(format!("{name} is not available over MCP")),
    })
}

fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Handles one JSON-RPC message; `None` for notifications (no reply).
async fn handle(c: &mut Clients, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = match id {
        Some(id) => id,
        None => return None, // A notification (e.g. notifications/initialized).
    };
    Some(match method {
        "initialize" => {
            let asked = msg
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == asked)
                .copied()
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            response(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "fta", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "fta: a platform for developing, testing and running trading agents. Tools act as your fta principal; human-only operations (secret values, live approval, principals, vault init/unseal) are not available here.",
                }),
            )
        }
        "ping" => response(&id, json!({})),
        "tools/list" => response(&id, json!({ "tools": tools() })),
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(c, name, &args).await {
                Ok(data) => response(
                    &id,
                    json!({ "content": [{ "type": "text", "text": data.to_string() }], "structuredContent": data, "isError": false }),
                ),
                Err(message) => response(
                    &id,
                    json!({ "content": [{ "type": "text", "text": message }], "isError": true }),
                ),
            }
        }
        other => error(&id, -32601, &format!("method not found: {other}")),
    })
}

/// `fta mcp`.
pub async fn run(t: &Target, as_owner: bool) -> Result<ExitCode> {
    let token = std::env::var("FTA_TOKEN").ok().filter(|t| !t.is_empty());
    if t.remote.is_none() && token.is_none() && !as_owner {
        bail!(
            "refusing to serve MCP as the local owner. Create a principal for the AI agent \
             (`fta principal add <name> --kind ai --role developer --owner <you>`) and set FTA_TOKEN, \
             or pass --as-owner to override"
        );
    }
    let (ch, b) = rpc::connect(t).await?;
    let mut clients = Clients::new(ch, b);
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&mut clients, &msg).await,
            Err(_) => Some(error(&Value::Null, -32700, "parse error")),
        };
        if let Some(reply) = reply {
            out.write_all(reply.to_string().as_bytes()).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parity: every non-human-only operation is a tool with a description, and no human-only
    /// operation is a tool (invariant 9).
    #[test]
    fn tools_match_the_operation_catalog() {
        let names: Vec<String> = tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap_or_default().to_owned())
            .collect();
        for op in Op::ALL {
            let name = op.name().replace('.', "_");
            assert_eq!(names.contains(&name), !op.human_only(), "{op:?}");
        }
        for t in tools() {
            assert!(
                !t["description"].as_str().unwrap_or_default().is_empty(),
                "{t}"
            );
            assert_eq!(t["inputSchema"]["type"], "object");
        }
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with("secret_get") || n.starts_with("secret_put"))
        );
    }
}
