//! `fta.api.v1.RunService`: backtests of agent binaries (the canonical T3 path, `12-performance.md`
//! §15.1) and the run records (`10-research-lifecycle.md` §13).
//!
//! A backtest:
//! 1. hashes the agent binary (the run manifest records the hash);
//! 2. opens a private per-run host socket and starts the agent with a **cleared environment**
//!    (only `PATH` and the `FTA_*` variables it needs);
//! 3. replays the dataset bar by bar over the host protocol (`fta.host.v1`): fills at the open,
//!    the bar, then a barrier the agent must acknowledge with its intents before time advances;
//! 4. stores the report (manifest + metrics) under `run/<id>`.
//!
//! M2a scope: local agent paths only (remote callers will publish artifacts, M2c), no sandbox yet
//! (M2b).

use crate::agent_host::{Session, Spawn, recv_timeout, send, spawn};
use crate::identity::{AuthenticatedBy, Identity};
use fta_core::{ContentHash, Nanos, Qty, SCALE};
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_engine::backtest::{Backtest, SimConfig, Target};
use fta_engine::synth::{self, SynthSpec};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::run_service_server::RunService;
use fta_rpc::host::v1 as hpb;
use fta_spi::ports::{Clock, KvStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tonic::{Request, Response, Status};

const RUN: &str = "run/";

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

/// Resolves a dataset name to bars.
pub fn dataset(name: &str) -> Result<(String, Vec<fta_core::Bar>), Status> {
    let name = if name.is_empty() { "dev" } else { name };
    let mut spec = SynthSpec::dev();
    if name != "dev" {
        let args = name.strip_prefix("synthetic:").ok_or_else(|| {
            Status::invalid_argument(format!(
                "unknown dataset {name:?}: use \"dev\" or \"synthetic:seed=<n>,bars=<n>\""
            ))
        })?;
        for kv in args.split(',').filter(|s| !s.is_empty()) {
            let (k, v) = kv
                .split_once('=')
                .ok_or_else(|| Status::invalid_argument(format!("bad dataset option {kv:?}")))?;
            let n: u64 = v
                .parse()
                .map_err(|_| Status::invalid_argument(format!("{k} must be a number")))?;
            match k {
                "seed" => spec.seed = n,
                "bars" if (1..=1_000_000).contains(&n) => spec.bars = n as usize,
                _ => {
                    return Err(Status::invalid_argument(format!(
                        "bad dataset option {kv:?}"
                    )));
                }
            }
        }
    }
    Ok((name.to_owned(), synth::bars(&spec)))
}

fn hash_file(path: &Path) -> Result<ContentHash, Status> {
    let bytes = std::fs::read(path).map_err(|e| {
        Status::invalid_argument(format!("cannot read agent {}: {e}", path.display()))
    })?;
    Ok(ContentHash::of(&bytes))
}

fn new_run_id(now: Nanos) -> Result<String, Status> {
    let mut r = [0u8; 3];
    getrandom::fill(&mut r).map_err(|e| Status::internal(e.to_string()))?;
    // Fixed-width hex of the start time: run ids sort by time.
    Ok(format!(
        "{:016x}{}",
        now.raw(),
        fta_engine::vault::hexbytes::encode(&r)
    ))
}

/// The run service.
pub struct RunApi<K: KvStore, C: Clock> {
    pub(crate) id: Arc<Identity<K, C>>,
    pub(crate) kv: Arc<K>,
    pub(crate) data_dir: PathBuf,
    /// Directory of the client socket (private, 0700): preferred home of agent host sockets.
    pub(crate) socket_dir: PathBuf,
    /// The agent sandbox (probed at startup).
    pub(crate) sandbox: crate::sandbox::Sandbox,
    /// Published agents (`agent_ref`).
    pub(crate) registry: Arc<crate::registry::Registry<K, C>>,
}

impl<K: KvStore, C: Clock> Clone for RunApi<K, C> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            kv: self.kv.clone(),
            data_dir: self.data_dir.clone(),
            socket_dir: self.socket_dir.clone(),
            sandbox: self.sandbox.clone(),
            registry: self.registry.clone(),
        }
    }
}

fn metrics_pb(m: &fta_engine::backtest::Metrics) -> pb::RunMetrics {
    pb::RunMetrics {
        bars: m.bars,
        fills: m.fills,
        initial_equity: m.initial_equity,
        final_equity: m.final_equity,
        total_return: m.total_return,
        max_drawdown: m.max_drawdown,
        sharpe: m.sharpe,
        exposure: m.exposure,
        fees: m.fees,
    }
}

/// Stored form of a report (protobuf as JSON would need a serde bridge; keep a plain record).
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredRun {
    run_id: String,
    kind: String,
    agent: String,
    agent_hash: String,
    dataset: String,
    params_json: String,
    fee_bps: u32,
    slippage_bps: u32,
    metrics: fta_engine::backtest::Metrics,
    started_at_ns: i64,
    duration_ns: i64,
    principal: String,
    #[serde(default)]
    sandboxed: bool,
    /// SHA-256 of the bars used.
    #[serde(default)]
    dataset_hash: String,
    #[serde(default)]
    gate: bool,
    #[serde(default)]
    holdout_reads: u64,
}

impl StoredRun {
    fn to_pb(&self) -> pb::RunReport {
        pb::RunReport {
            run_id: self.run_id.clone(),
            kind: self.kind.clone(),
            agent: self.agent.clone(),
            agent_hash: self.agent_hash.clone(),
            dataset: self.dataset.clone(),
            dataset_hash: self.dataset_hash.clone(),
            gate: self.gate,
            holdout_reads: self.holdout_reads,
            params_json: self.params_json.clone(),
            fee_bps: self.fee_bps,
            slippage_bps: self.slippage_bps,
            metrics: Some(metrics_pb(&self.metrics)),
            started_at_ns: self.started_at_ns,
            duration_ns: self.duration_ns,
            principal: self.principal.clone(),
            sandboxed: self.sandboxed,
        }
    }
}

/// Replays `bars` to the connected agent; returns the engine with its fills and equity curve.
async fn drive(
    session: Session,
    params_json: &str,
    bars: &[fta_core::Bar],
    cfg: SimConfig,
) -> Result<(String, Backtest), Status> {
    let Session {
        mut inbound,
        out,
        hello,
    } = session;
    let instruments: Vec<String> = bars
        .first()
        .map(|b| vec![b.instrument_id.to_string()])
        .unwrap_or_default();
    send(
        &out,
        hpb::host_message::Msg::Welcome(hpb::Welcome {
            instance_id: String::new(),
            mode: "backtest".into(),
            params_json: params_json.to_owned(),
            instruments,
            positions: Vec::new(),
        }),
    )
    .await?;
    // Ta.Compute: the causal series over the whole run, computed once.
    let specs = crate::agent_host::await_ready(&mut inbound, &out, &hello).await?;
    let (_, columns) = fta_data::features::compute_all(&specs, bars);
    let mut bt = Backtest::new(cfg);
    for (i, bar) in bars.iter().enumerate() {
        if let Some(f) = bt.on_open(bar) {
            send(
                &out,
                hpb::host_message::Msg::Fill(hpb::Fill {
                    instrument_id: f.instrument_id.to_string(),
                    intent_seq: f.intent_seq,
                    side: f.side,
                    qty: f.qty.raw(),
                    price: f.price.raw(),
                    fee: f.fee,
                    ts_event_ns: f.ts.raw(),
                }),
            )
            .await?;
        }
        bt.on_close(bar);
        send(
            &out,
            hpb::host_message::Msg::Bar(hpb::Bar {
                instrument_id: bar.instrument_id.to_string(),
                ts_event_ns: bar.ts_event.raw(),
                interval_ns: bar.interval.as_nanos(),
                open: bar.open.raw(),
                high: bar.high.raw(),
                low: bar.low.raw(),
                close: bar.close.raw(),
                volume: bar.volume.raw(),
                indicators: columns.iter().map(|c| c[i]).collect(),
            }),
        )
        .await?;
        let seq = i as u64 + 1;
        send(
            &out,
            hpb::host_message::Msg::Barrier(hpb::Barrier {
                seq,
                ts_ns: bar.close_time().raw(),
            }),
        )
        .await?;
        let ack = loop {
            match recv_timeout(&mut inbound, "acknowledge a barrier")
                .await?
                .msg
            {
                Some(hpb::agent_message::Msg::Ack(a)) => break a,
                Some(hpb::agent_message::Msg::Log(_)) => continue,
                _ => return Err(Status::aborted("unexpected agent message")),
            }
        };
        if ack.seq != seq {
            return Err(Status::aborted(format!(
                "agent acknowledged barrier {} instead of {seq}",
                ack.seq
            )));
        }
        for intent in ack.intents {
            if intent.instrument_id != bar.instrument_id.to_string() {
                return Err(Status::invalid_argument(format!(
                    "intent for unknown instrument {}",
                    intent.instrument_id
                )));
            }
            if let Some(hpb::intent::Kind::TargetPosition(q)) = intent.kind {
                bt.submit(
                    bar.instrument_id.clone(),
                    Target {
                        seq: intent.seq,
                        qty: Qty::from_raw(q),
                        reason: intent.reason,
                    },
                );
            }
        }
    }
    let _ = send(
        &out,
        hpb::host_message::Msg::Stop(hpb::Stop {
            reason: "end of data".into(),
        }),
    )
    .await;
    Ok((hello.agent, bt))
}

impl<K: KvStore + 'static, C: Clock + 'static> RunApi<K, C> {
    async fn backtest_inner(
        &self,
        principal: &str,
        r: pb::BacktestRequest,
    ) -> Result<StoredRun, Status> {
        let agent_path = if r.agent_ref.is_empty() {
            PathBuf::from(&r.agent_path)
        } else {
            self.registry.resolve(&r.agent_ref).await?.path
        };
        if !agent_path.is_absolute() || !agent_path.is_file() {
            return Err(Status::invalid_argument(format!(
                "agent_path must be an absolute path to a file: {:?}",
                r.agent_path
            )));
        }
        let params: serde_json::Value = if r.params_json.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&r.params_json)
                .map_err(|e| Status::invalid_argument(format!("params_json: {e}")))?
        };
        if !params.is_object() {
            return Err(Status::invalid_argument(
                "params_json must be a JSON object",
            ));
        }
        let params_json = params.to_string();
        let (dataset_name, bars, holdout_reads) =
            crate::data::resolve_run(&self.data_dir, self.kv.as_ref(), &r.dataset, r.gate).await?;
        let dataset_hash = fta_data::bars::hash_bars(&bars).to_string();
        let cfg = SimConfig {
            initial_cash: if r.initial_cash > 0 {
                r.initial_cash
            } else {
                100_000 * SCALE
            },
            fee_bps: if r.use_default_costs { 10 } else { r.fee_bps },
            slippage_bps: if r.use_default_costs {
                5
            } else {
                r.slippage_bps
            },
        };
        let agent_hash = hash_file(&agent_path)?;
        let started = self.id.now();
        let run_id = new_run_id(started)?;

        let run_dir = self.data_dir.join("runs").join(&run_id);
        let (process, session) = spawn(Spawn {
            agent_path: &agent_path,
            work_dir: &run_dir,
            append_log: false,
            socket_dir: &self.socket_dir,
            data_dir: &self.data_dir,
            sandbox: &self.sandbox,
            mode: "backtest",
            id: &run_id[10..],
        })
        .await?;
        let sandboxed = process.sandboxed;
        let result = drive(session, &params_json, &bars, cfg).await;
        process.finish().await;

        let (agent, bt) = result?;
        let interval_s = bars
            .first()
            .map_or(3600.0, |b| b.interval.as_nanos() as f64 / 1e9);
        let metrics = bt.report(365.25 * 86_400.0 / interval_s);
        Ok(StoredRun {
            run_id,
            kind: "backtest".into(),
            agent,
            agent_hash: agent_hash.to_string(),
            dataset: dataset_name,
            dataset_hash: dataset_hash.clone(),
            gate: r.gate,
            holdout_reads: holdout_reads.unwrap_or(0),
            params_json,
            fee_bps: cfg.fee_bps,
            slippage_bps: cfg.slippage_bps,
            metrics,
            started_at_ns: started.raw(),
            duration_ns: self.id.now().raw() - started.raw(),
            principal: principal.to_owned(),
            sandboxed,
        })
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> RunService for RunApi<K, C> {
    async fn backtest(
        &self,
        req: Request<pb::BacktestRequest>,
    ) -> Result<Response<pb::RunReport>, Status> {
        let (p, by) = self.id.authorize(&req, Op::RunBacktest).await?;
        if by == AuthenticatedBy::Certificate && req.get_ref().agent_ref.is_empty() {
            self.id
                .record(
                    &p.name,
                    Op::RunBacktest.name(),
                    Outcome::Denied,
                    "remote agent paths not allowed",
                )
                .await?;
            return Err(Status::permission_denied(
                "remote callers can't run agent binaries by path; publish the agent (fta agent publish) and use agent_ref",
            ));
        }
        let r = req.into_inner();
        let detail = format!(
            "{} on {}",
            if r.agent_ref.is_empty() {
                &r.agent_path
            } else {
                &r.agent_ref
            },
            if r.dataset.is_empty() {
                "dev"
            } else {
                &r.dataset
            }
        );
        match self.backtest_inner(&p.name, r).await {
            Ok(run) => {
                self.kv
                    .put(
                        format!("{RUN}{}", run.run_id).as_bytes(),
                        &serde_json::to_vec(&run).map_err(store_err)?,
                    )
                    .await
                    .map_err(store_err)?;
                self.id
                    .record(
                        &p.name,
                        Op::RunBacktest.name(),
                        Outcome::Allowed,
                        &format!("{} {detail}", run.run_id),
                    )
                    .await?;
                Ok(Response::new(run.to_pb()))
            }
            Err(s) => {
                self.id
                    .record(
                        &p.name,
                        Op::RunBacktest.name(),
                        Outcome::Failed,
                        &format!("{detail}: {}", s.message()),
                    )
                    .await?;
                Err(s)
            }
        }
    }

    async fn list(
        &self,
        req: Request<pb::ListRunsRequest>,
    ) -> Result<Response<pb::ListRunsResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::RunRead).await?;
        let limit = match req.into_inner().limit {
            0 => 20,
            n => n.min(200) as usize,
        };
        let rows = self
            .kv
            .scan_prefix(RUN.as_bytes())
            .await
            .map_err(store_err)?;
        let runs = rows
            .iter()
            .rev()
            .take(limit)
            .map(|(_, v)| {
                serde_json::from_slice::<StoredRun>(v)
                    .map(|r| r.to_pb())
                    .map_err(store_err)
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.id
            .record(&p.name, Op::RunRead.name(), Outcome::Allowed, "list")
            .await?;
        Ok(Response::new(pb::ListRunsResponse { runs }))
    }

    async fn get(
        &self,
        req: Request<pb::GetRunRequest>,
    ) -> Result<Response<pb::RunReport>, Status> {
        let (p, _) = self.id.authorize(&req, Op::RunRead).await?;
        let id = req.into_inner().run_id;
        let v = self
            .kv
            .get(format!("{RUN}{id}").as_bytes())
            .await
            .map_err(store_err)?
            .ok_or_else(|| Status::not_found(format!("no run {id}")))?;
        let run: StoredRun = serde_json::from_slice(&v).map_err(store_err)?;
        self.id
            .record(&p.name, Op::RunRead.name(), Outcome::Allowed, &id)
            .await?;
        Ok(Response::new(run.to_pb()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datasets() {
        assert_eq!(dataset("").unwrap().1.len(), 17_520);
        let (name, bars) = dataset("synthetic:seed=3,bars=100").unwrap();
        assert_eq!(
            (name.as_str(), bars.len()),
            ("synthetic:seed=3,bars=100", 100)
        );
        assert_eq!(
            bars,
            dataset("synthetic:seed=3,bars=100").unwrap().1,
            "deterministic"
        );
        for bad in [
            "prices.csv",
            "synthetic:bars=0",
            "synthetic:colour=blue",
            "synthetic:seed=x",
        ] {
            assert!(dataset(bad).is_err(), "{bad}");
        }
    }
}
