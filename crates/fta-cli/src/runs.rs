//! `fta test` and `fta runs …`: the inner loop's backtest and run records.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::run_service_client::RunServiceClient;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::ExitCode;

/// Arguments of `fta test`.
#[derive(clap::Args, Debug)]
pub struct TestArgs {
    /// The agent: a binary (e.g. target/debug/ref-trend), or a published `name@version` / `name`.
    pub agent: PathBuf,
    /// Dataset: "dev" (bundled synthetic BTC-USD, 2 years hourly), "synthetic:seed=N,bars=N",
    /// "lake:<SYMBOL.VENUE>:<1m|1h|1d>:<from>..<to>[@source]", or a pinned "dataset:<name>[@n]".
    #[arg(long, default_value = "dev")]
    pub dataset: String,
    /// A parameter, `name=value` (repeatable); numbers are passed as numbers.
    #[arg(long = "param", short = 'p')]
    pub params: Vec<String>,
    /// Fee in basis points of notional.
    #[arg(long, default_value_t = 10)]
    pub fee_bps: u32,
    /// Slippage in basis points of price.
    #[arg(long, default_value_t = 5)]
    pub slippage_bps: u32,
    /// A gate run: evaluate on a dataset's locked test period (`--dataset dataset:<name>@<n>#test`).
    /// Every gate run counts against that holdout.
    #[arg(long)]
    pub gate: bool,
}

/// Run-record commands.
#[derive(Subcommand, Debug)]
pub enum RunsCmd {
    /// Recent runs, newest first.
    Ls {
        /// How many.
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: u32,
    },
    /// One run's report and manifest.
    Show {
        /// Run id (a unique prefix works).
        run: String,
    },
    /// Compare two runs: parameters, costs and metrics side by side.
    Diff {
        /// First run id (prefix).
        a: String,
        /// Second run id (prefix).
        b: String,
    },
}

/// Parses repeated `name=value` parameters into a JSON object (numbers and booleans typed).
pub fn parse_params(params: &[String]) -> Result<Value> {
    let mut obj = serde_json::Map::new();
    for p in params {
        let (k, v) = p
            .split_once('=')
            .with_context(|| format!("--param must be name=value, got {p:?}"))?;
        let value = serde_json::from_str::<Value>(v)
            .ok()
            .filter(|v| v.is_number() || v.is_boolean())
            .unwrap_or_else(|| Value::String(v.to_owned()));
        obj.insert(k.to_owned(), value);
    }
    Ok(Value::Object(obj))
}

/// A run report as JSON (for --json and for MCP).
pub fn report_json(r: &pb::RunReport) -> Value {
    let m = r.metrics.unwrap_or_default();
    json!({
        "run_id": r.run_id, "kind": r.kind, "agent": r.agent, "agent_hash": r.agent_hash, "dataset_hash": r.dataset_hash, "gate": r.gate, "holdout_reads": r.holdout_reads,
        "dataset": r.dataset, "params": serde_json::from_str::<Value>(&r.params_json).unwrap_or(Value::Null),
        "fee_bps": r.fee_bps, "slippage_bps": r.slippage_bps, "principal": r.principal,
        "started_at_ns": r.started_at_ns, "duration_ms": r.duration_ns / 1_000_000, "sandboxed": r.sandboxed,
        "metrics": { "bars": m.bars, "fills": m.fills, "final_equity": m.final_equity, "total_return": m.total_return,
                     "max_drawdown": m.max_drawdown, "sharpe": m.sharpe, "exposure": m.exposure, "fees": m.fees },
    })
}

fn pct(x: f64) -> String {
    format!("{:+.2}%", x * 100.0)
}

fn print_report(r: &pb::RunReport) {
    let m = r.metrics.unwrap_or_default();
    println!(
        "run {} · {} · {} on {} · {} ms",
        r.run_id,
        r.kind,
        r.agent,
        r.dataset,
        r.duration_ns / 1_000_000
    );
    println!("  params      {}", r.params_json);
    println!(
        "  costs       fee {} bps, slippage {} bps",
        r.fee_bps, r.slippage_bps
    );
    println!(
        "  return      {}   (equity {:.2} -> {:.2})",
        pct(m.total_return),
        m.initial_equity,
        m.final_equity
    );
    println!("  max dd      {:.2}%", m.max_drawdown * 100.0);
    println!("  sharpe      {:.2}", m.sharpe);
    println!(
        "  fills       {} over {} bars · exposure {:.0}% · fees {:.2}",
        m.fills,
        m.bars,
        m.exposure * 100.0,
        m.fees
    );
    println!(
        "  agent hash  {}",
        &r.agent_hash[..16.min(r.agent_hash.len())]
    );
    if r.gate {
        let warn = if r.holdout_reads > 1 {
            format!(
                "  WARNING: this holdout has now been evaluated {} times; repeated evaluation overfits it",
                r.holdout_reads
            )
        } else {
            String::new()
        };
        println!("  gate        holdout read #{}{warn}", r.holdout_reads);
    }
    if !r.dataset_hash.is_empty() {
        println!(
            "  data hash   {}",
            &r.dataset_hash[..16.min(r.dataset_hash.len())]
        );
    }
    println!(
        "  sandbox     {}",
        if r.sandboxed {
            "yes (no network, no new privileges, limits)"
        } else {
            "NO: unsandboxed run"
        }
    );
}

async fn client(t: &Target) -> Result<RunServiceClient<rpc::Ch>> {
    let (ch, b) = rpc::connect(t).await?;
    Ok(RunServiceClient::with_interceptor(ch, b))
}

/// `fta test`.
/// An agent argument: an existing file (sent as a server path), or a published reference.
/// Returns `(agent_path, agent_ref)`, one of them empty.
pub fn agent_arg(arg: &std::path::Path) -> Result<(String, String)> {
    if arg.is_file() {
        return Ok((
            std::fs::canonicalize(arg)?.display().to_string(),
            String::new(),
        ));
    }
    let s = arg.to_string_lossy();
    let name = s.split('@').next().unwrap_or_default();
    let ok = !s.contains('/')
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
    if ok {
        Ok((String::new(), s.into_owned()))
    } else {
        bail!("{s} is neither an agent binary nor a published agent (name@version)")
    }
}

pub async fn test(a: TestArgs, t: &Target) -> Result<ExitCode> {
    let (agent_path, agent_ref) = agent_arg(&a.agent)?;
    let params = parse_params(&a.params)?;
    let r = client(t)
        .await?
        .backtest(pb::BacktestRequest {
            agent_path,
            agent_ref,
            gate: a.gate,
            dataset: a.dataset,
            params_json: params.to_string(),
            initial_cash: 0,
            fee_bps: a.fee_bps,
            slippage_bps: a.slippage_bps,
            use_default_costs: false,
        })
        .await
        .map_err(status_err)?
        .into_inner();
    if t.json {
        println!("{}", report_json(&r));
    } else {
        print_report(&r);
    }
    Ok(ExitCode::SUCCESS)
}

async fn find(c: &mut RunServiceClient<rpc::Ch>, prefix: &str) -> Result<pb::RunReport> {
    let runs = c
        .list(pb::ListRunsRequest { limit: 200 })
        .await
        .map_err(status_err)?
        .into_inner()
        .runs;
    let matches: Vec<_> = runs
        .into_iter()
        .filter(|r| r.run_id.starts_with(prefix))
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap_or_default()),
        0 => bail!("no recent run matches {prefix:?}"),
        n => bail!("{n} runs match {prefix:?}; use a longer prefix"),
    }
}

/// `fta runs …`.
pub async fn runs(cmd: RunsCmd, t: &Target) -> Result<ExitCode> {
    let mut c = client(t).await?;
    match cmd {
        RunsCmd::Ls { limit } => {
            let runs = c
                .list(pb::ListRunsRequest { limit })
                .await
                .map_err(status_err)?
                .into_inner()
                .runs;
            if t.json {
                println!(
                    "{}",
                    json!(runs.iter().map(report_json).collect::<Vec<_>>())
                );
            } else {
                println!(
                    "{:<22} {:<12} {:<10} {:>9} {:>8} {:>7} {:>6}  PARAMS",
                    "RUN", "AGENT", "DATASET", "RETURN", "MAX DD", "SHARPE", "FILLS"
                );
                for r in &runs {
                    let m = r.metrics.unwrap_or_default();
                    println!(
                        "{:<22} {:<12} {:<10} {:>9} {:>7.2}% {:>7.2} {:>6}  {}",
                        r.run_id,
                        r.agent,
                        r.dataset,
                        pct(m.total_return),
                        m.max_drawdown * 100.0,
                        m.sharpe,
                        m.fills,
                        r.params_json
                    );
                }
            }
        }
        RunsCmd::Show { run } => {
            let r = find(&mut c, &run).await?;
            if t.json {
                println!("{}", report_json(&r));
            } else {
                print_report(&r);
            }
        }
        RunsCmd::Diff { a, b } => {
            let (ra, rb) = (find(&mut c, &a).await?, find(&mut c, &b).await?);
            let (ma, mb) = (
                ra.metrics.unwrap_or_default(),
                rb.metrics.unwrap_or_default(),
            );
            if t.json {
                println!(
                    "{}",
                    json!({ "a": report_json(&ra), "b": report_json(&rb) })
                );
                return Ok(ExitCode::SUCCESS);
            }
            let same_agent = if ra.agent_hash == rb.agent_hash {
                "same binary"
            } else {
                "DIFFERENT binaries"
            };
            println!("{:<14} {:>22} {:>22}", "", ra.run_id, rb.run_id);
            println!(
                "{:<14} {:>22} {:>22}   ({same_agent})",
                "agent", ra.agent, rb.agent
            );
            let same_data = if ra.dataset_hash == rb.dataset_hash {
                "same data"
            } else {
                "DIFFERENT data"
            };
            println!(
                "{:<14} {:>22} {:>22}   ({same_data})",
                "dataset", ra.dataset, rb.dataset
            );
            println!(
                "{:<14} {:>22} {:>22}",
                "costs (bps)",
                format!("{}/{}", ra.fee_bps, ra.slippage_bps),
                format!("{}/{}", rb.fee_bps, rb.slippage_bps)
            );
            let pa: Value = serde_json::from_str(&ra.params_json).unwrap_or(Value::Null);
            let pb_: Value = serde_json::from_str(&rb.params_json).unwrap_or(Value::Null);
            let mut keys: Vec<&String> = pa
                .as_object()
                .into_iter()
                .flat_map(|o| o.keys())
                .chain(pb_.as_object().into_iter().flat_map(|o| o.keys()))
                .collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                let (va, vb) = (
                    pa.get(k).map(Value::to_string).unwrap_or("-".into()),
                    pb_.get(k).map(Value::to_string).unwrap_or("-".into()),
                );
                let mark = if va != vb { "  *" } else { "" };
                println!("{:<14} {:>22} {:>22}{mark}", format!("param {k}"), va, vb);
            }
            let row = |name: &str, x: String, y: String, d: String| {
                println!("{name:<14} {x:>22} {y:>22}   {d}")
            };
            row(
                "return",
                pct(ma.total_return),
                pct(mb.total_return),
                pct(mb.total_return - ma.total_return),
            );
            row(
                "max dd",
                format!("{:.2}%", ma.max_drawdown * 100.0),
                format!("{:.2}%", mb.max_drawdown * 100.0),
                format!("{:+.2}pp", (mb.max_drawdown - ma.max_drawdown) * 100.0),
            );
            row(
                "sharpe",
                format!("{:.2}", ma.sharpe),
                format!("{:.2}", mb.sharpe),
                format!("{:+.2}", mb.sharpe - ma.sharpe),
            );
            row(
                "fills",
                ma.fills.to_string(),
                mb.fills.to_string(),
                format!("{:+}", mb.fills as i64 - ma.fills as i64),
            );
            row(
                "fees",
                format!("{:.2}", ma.fees),
                format!("{:.2}", mb.fees),
                format!("{:+.2}", mb.fees - ma.fees),
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}
