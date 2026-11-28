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

use crate::identity::{AuthenticatedBy, Identity};
use fta_core::{ContentHash, Nanos, Qty, SCALE};
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_engine::backtest::{Backtest, SimConfig, Target};
use fta_engine::synth::{self, SynthSpec};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::run_service_server::RunService;
use fta_rpc::host::v1 as hpb;
use fta_rpc::host::v1::host_service_server::{HostService, HostServiceServer};
use fta_spi::ports::{Clock, KvStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

const RUN: &str = "run/";
/// How long the agent may take to connect, and to answer each barrier.
const AGENT_TIMEOUT: Duration = Duration::from_secs(10);

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

type Out = mpsc::Sender<Result<hpb::HostMessage, Status>>;
/// An accepted agent session: its inbound stream and the outbound sender.
type Accepted = (Streaming<hpb::AgentMessage>, Out);

/// The host side of one run: hands the agent's session to the run driver.
struct HostSession {
    handoff: Mutex<Option<oneshot::Sender<Accepted>>>,
}

#[tonic::async_trait]
impl HostService for HostSession {
    type SessionStream = ReceiverStream<Result<hpb::HostMessage, Status>>;

    async fn session(
        &self,
        req: Request<Streaming<hpb::AgentMessage>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let handoff = self
            .handoff
            .lock()
            .await
            .take()
            .ok_or_else(|| Status::already_exists("this run already has an agent session"))?;
        let (tx, rx) = mpsc::channel(256);
        handoff
            .send((req.into_inner(), tx))
            .map_err(|_| Status::unavailable("run ended"))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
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
}

impl<K: KvStore, C: Clock> Clone for RunApi<K, C> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            kv: self.kv.clone(),
            data_dir: self.data_dir.clone(),
            socket_dir: self.socket_dir.clone(),
            sandbox: self.sandbox.clone(),
        }
    }
}

/// Unix socket paths must fit in `sun_path` (108 bytes on Linux, including the terminator).
const MAX_SOCKET_PATH: usize = 100;

/// Picks a private (0700) directory short enough for an agent host socket named `name`.
fn host_socket_path(socket_dir: &Path, data_dir: &Path, name: &str) -> Result<PathBuf, Status> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata(data_dir).map(|m| m.uid()).unwrap_or(0);
    let mut candidates = vec![socket_dir.join("agents")];
    if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(run).join("fta").join("agents"));
    }
    candidates.push(PathBuf::from(format!("/tmp/fta-{uid}")));
    for dir in candidates {
        let path = dir.join(name);
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            continue;
        }
        if std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .is_ok()
        {
            // Refuse a pre-existing directory that isn't ours or is open to others.
            let ok = std::fs::metadata(&dir).is_ok_and(|m| m.uid() == uid && m.mode() & 0o077 == 0);
            if ok {
                return Ok(path);
            }
        }
    }
    Err(Status::internal(
        "no private directory short enough for an agent socket",
    ))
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
}

impl StoredRun {
    fn to_pb(&self) -> pb::RunReport {
        pb::RunReport {
            run_id: self.run_id.clone(),
            kind: self.kind.clone(),
            agent: self.agent.clone(),
            agent_hash: self.agent_hash.clone(),
            dataset: self.dataset.clone(),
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

async fn recv_timeout(
    inbound: &mut Streaming<hpb::AgentMessage>,
    what: &str,
) -> Result<hpb::AgentMessage, Status> {
    match tokio::time::timeout(AGENT_TIMEOUT, inbound.message()).await {
        Err(_) => Err(Status::deadline_exceeded(format!(
            "agent did not {what} within {}s",
            AGENT_TIMEOUT.as_secs()
        ))),
        Ok(Err(s)) => Err(Status::aborted(format!(
            "agent stream failed: {}",
            s.message()
        ))),
        Ok(Ok(None)) => Err(Status::aborted(format!(
            "agent disconnected before it could {what}"
        ))),
        Ok(Ok(Some(m))) => Ok(m),
    }
}

async fn send(out: &Out, msg: hpb::host_message::Msg) -> Result<(), Status> {
    out.send(Ok(hpb::HostMessage { msg: Some(msg) }))
        .await
        .map_err(|_| Status::aborted("agent disconnected"))
}

/// Replays `bars` to the connected agent; returns the engine with its fills and equity curve.
async fn drive(
    mut inbound: Streaming<hpb::AgentMessage>,
    out: Out,
    token: &str,
    params_json: &str,
    bars: &[fta_core::Bar],
    cfg: SimConfig,
) -> Result<(String, Backtest), Status> {
    let hello = match recv_timeout(&mut inbound, "say hello").await?.msg {
        Some(hpb::agent_message::Msg::Hello(h)) => h,
        _ => return Err(Status::aborted("agent's first message must be Hello")),
    };
    if hello.token != token {
        return Err(Status::unauthenticated(
            "agent presented a wrong host token",
        ));
    }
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
        }),
    )
    .await?;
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
        let agent_path = PathBuf::from(&r.agent_path);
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
        let (dataset_name, bars) = dataset(&r.dataset)?;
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

        // Private per-run host socket.
        let run_dir = self.data_dir.join("runs").join(&run_id);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&run_dir)
            .map_err(|e| Status::internal(e.to_string()))?;
        let socket = host_socket_path(
            &self.socket_dir,
            &self.data_dir,
            &format!("{}.sock", &run_id[10..]),
        )?;
        let listener = tokio::net::UnixListener::bind(&socket)
            .map_err(|e| Status::internal(format!("host socket: {e}")))?;
        let mut token_bytes = [0u8; 16];
        getrandom::fill(&mut token_bytes).map_err(|e| Status::internal(e.to_string()))?;
        let token = fta_engine::vault::hexbytes::encode(&token_bytes);
        let (handoff_tx, handoff_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let host = HostSession {
            handoff: Mutex::new(Some(handoff_tx)),
        };
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(HostServiceServer::new(host))
                .serve_with_incoming_shutdown(fta_rpc::uds::incoming(listener), async {
                    let _ = stop_rx.await;
                }),
        );

        let log = std::fs::File::create(run_dir.join("agent.log"))
            .map_err(|e| Status::internal(e.to_string()))?;
        let mut command = tokio::process::Command::new(&agent_path);
        let sandboxed = self
            .sandbox
            .apply(&mut command)
            .map_err(Status::failed_precondition)?;
        let mut child = command
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("FTA_HOST_SOCKET", &socket)
            .env("FTA_HOST_TOKEN", &token)
            .env("FTA_MODE", "backtest")
            .env("RUST_BACKTRACE", "1")
            .current_dir(&run_dir)
            .stdin(std::process::Stdio::null())
            .stdout(
                log.try_clone()
                    .map_err(|e| Status::internal(e.to_string()))?,
            )
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                Status::invalid_argument(format!(
                    "cannot start agent {}: {e}",
                    agent_path.display()
                ))
            })?;

        let result = async {
            let (inbound, out) = tokio::select! {
                h = handoff_rx => h.map_err(|_| Status::internal("host session closed"))?,
                _ = tokio::time::sleep(AGENT_TIMEOUT) => return Err(Status::deadline_exceeded("agent did not connect to the host")),
                exit = child.wait() => return Err(Status::aborted(format!("agent exited before connecting ({}); see {}", exit.map(|s| s.to_string()).unwrap_or_default(), run_dir.join("agent.log").display()))),
            };
            drive(inbound, out, &token, &params_json, &bars, cfg).await
        }
        .await;

        // Give the agent a moment to exit on Stop, then make sure it's gone.
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
        let _ = stop_tx.send(());
        let _ = server.await;
        let _ = std::fs::remove_file(&socket);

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

use std::os::unix::fs::DirBuilderExt;

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> RunService for RunApi<K, C> {
    async fn backtest(
        &self,
        req: Request<pb::BacktestRequest>,
    ) -> Result<Response<pb::RunReport>, Status> {
        let (p, by) = self.id.authorize(&req, Op::RunBacktest).await?;
        if by == AuthenticatedBy::Certificate {
            self.id
                .record(
                    &p.name,
                    Op::RunBacktest.name(),
                    Outcome::Denied,
                    "remote agent paths not allowed",
                )
                .await?;
            return Err(Status::permission_denied(
                "remote callers can't run agent binaries by path; publish the agent instead (coming in M2c)",
            ));
        }
        let r = req.into_inner();
        let detail = format!(
            "{} on {}",
            r.agent_path,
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

    #[test]
    fn host_sockets_stay_short_and_private() {
        let tmp = tempfile::tempdir().unwrap();
        let long = tmp.path().join("x".repeat(120));
        std::fs::create_dir_all(&long).unwrap();
        let p = host_socket_path(&long, tmp.path(), "abc.sock").unwrap();
        assert!(p.as_os_str().len() <= MAX_SOCKET_PATH, "{}", p.display());
        let short = host_socket_path(tmp.path(), tmp.path(), "abc.sock").unwrap();
        assert!(
            short.starts_with(tmp.path()),
            "prefers the client socket's directory"
        );
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(short.parent().unwrap())
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o077, 0);
    }
}
