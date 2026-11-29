//! The supervisor: deployments, agents running continuously (`docs/design/02-agents.md` §3.2,
//! "Supervisor"; Erlang/OTP-style restart policy).
//!
//! - **Desired state** is stored (`deploy/<name>`); on startup every deployment that should run is
//!   started again.
//! - **Restarts**: a crashed or unresponsive agent is restarted with exponential backoff (base
//!   `FTA_RESTART_BACKOFF_MS`, default 1 s, doubling to 30 s). More than 5 restarts within 5 minutes
//!   marks the deployment `failed` (restart intensity limit) until a human or operator starts it.
//! - **Dead-man switch**: an agent that doesn't acknowledge a barrier within `FTA_DEAD_MAN_MS`
//!   (default 10 s) is considered dead: it is killed and restarted. Pending intents are dropped
//!   (for real accounts in M4: resting orders are cancelled per policy).
//! - **Continuity**: the host holds the portfolio. A restarted agent is told its positions in the
//!   handshake, so it resumes instead of starting over.
//! - **Feed**: until real feeds (M3), `paper` deployments consume a dataset replayed as a live
//!   feed, one bar every `bar_interval_ms`, with the simulated exchange as the paper broker.

use crate::agent_host::{AGENT_TIMEOUT, AgentProcess, Session, Spawn, send, spawn};
use crate::identity::{AuthenticatedBy, Identity};
use crate::sandbox::Sandbox;
use fta_core::{DurationNs, Nanos, Qty};
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_engine::backtest::{Backtest, SimConfig, Target};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::deployment_service_server::DeploymentService;
use fta_rpc::host::v1 as hpb;
use fta_spi::ports::{Clock, KvStore};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};
use tonic::{Request, Response, Status};

const DEPLOY: &str = "deploy/";
/// Restart intensity: more than this many restarts within [`INTENSITY_WINDOW_S`] fails the deployment.
const MAX_RESTARTS: usize = 5;
const INTENSITY_WINDOW_S: i64 = 300;
/// History kept by live indicator streams (and replayed to warm them up after a restart).
const WARMUP: usize = 5_000;

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

fn env_ms(key: &str, default: u64) -> Duration {
    Duration::from_millis(
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default),
    )
}

/// A deployment's stored definition and desired state.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Spec {
    name: String,
    agent: String,
    agent_path: String,
    agent_hash: String,
    params_json: String,
    mode: String,
    dataset: String,
    bar_interval_ms: u32,
    desired: String,
    created_by: String,
    /// The published agent (`name@version`, pinned at deploy time), if from the registry.
    #[serde(default)]
    agent_ref: String,
}

/// A deployment's live status.
#[derive(Clone, Debug, Default)]
struct Live {
    state: &'static str,
    restarts: u32,
    last_error: String,
    bars: u64,
    pid: u32,
    position: i64,
    equity: f64,
    sandboxed: bool,
}

enum Control {
    Stop,
    Call {
        name: String,
        args: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
}

struct Running {
    live: Arc<std::sync::Mutex<Live>>,
    control: mpsc::Sender<Control>,
    task: tokio::task::JoinHandle<()>,
}

/// Where a deployment's agent lives on disk.
struct Paths {
    data_dir: PathBuf,
    socket_dir: PathBuf,
}

/// The supervisor and its deployments.
pub struct Supervisor<K: KvStore, C: Clock> {
    id: Arc<Identity<K, C>>,
    kv: Arc<K>,
    paths: Arc<Paths>,
    sandbox: Sandbox,
    running: Mutex<HashMap<String, Running>>,
    dead_man: Duration,
    backoff: Duration,
    registry: Arc<crate::registry::Registry<K, C>>,
}

impl<K: KvStore + 'static, C: Clock + 'static> Supervisor<K, C> {
    /// A supervisor; call [`Supervisor::restore`] to start stored deployments.
    pub fn new(
        id: Arc<Identity<K, C>>,
        kv: Arc<K>,
        data_dir: PathBuf,
        socket_dir: PathBuf,
        sandbox: Sandbox,
        registry: Arc<crate::registry::Registry<K, C>>,
    ) -> Self {
        Self {
            id,
            kv,
            paths: Arc::new(Paths {
                data_dir,
                socket_dir,
            }),
            sandbox,
            running: Mutex::new(HashMap::new()),
            dead_man: env_ms("FTA_DEAD_MAN_MS", AGENT_TIMEOUT.as_millis() as u64),
            backoff: env_ms("FTA_RESTART_BACKOFF_MS", 1_000),
            registry,
        }
    }

    async fn specs(&self) -> Result<Vec<Spec>, Status> {
        self.kv
            .scan_prefix(DEPLOY.as_bytes())
            .await
            .map_err(store_err)?
            .into_iter()
            .map(|(_, v)| serde_json::from_slice(&v).map_err(store_err))
            .collect()
    }

    async fn spec(&self, name: &str) -> Result<Spec, Status> {
        let v = self
            .kv
            .get(format!("{DEPLOY}{name}").as_bytes())
            .await
            .map_err(store_err)?
            .ok_or_else(|| Status::not_found(format!("no deployment named {name}")))?;
        serde_json::from_slice(&v).map_err(store_err)
    }

    async fn save(&self, spec: &Spec) -> Result<(), Status> {
        self.kv
            .put(
                format!("{DEPLOY}{}", spec.name).as_bytes(),
                &serde_json::to_vec(spec).map_err(store_err)?,
            )
            .await
            .map_err(store_err)
    }

    /// Starts every stored deployment whose desired state is `running`.
    pub async fn restore(&self) -> Result<(), Status> {
        for spec in self.specs().await? {
            if spec.desired == "running" {
                tracing::info!(deployment = %spec.name, "restoring deployment");
                self.launch(spec).await?;
            }
        }
        Ok(())
    }

    async fn launch(&self, spec: Spec) -> Result<(), Status> {
        let mut running = self.running.lock().await;
        if let Some(r) = running.get(&spec.name)
            && !r.task.is_finished()
        {
            return Ok(());
        }
        let (_, bars) =
            crate::data::resolve(&self.paths.data_dir, self.kv.as_ref(), &spec.dataset).await?;
        let live = Arc::new(std::sync::Mutex::new(Live {
            state: "starting",
            ..Live::default()
        }));
        let (control, rx) = mpsc::channel(16);
        let task = tokio::spawn(run_deployment(
            spec.clone(),
            bars,
            rx,
            live.clone(),
            self.paths.clone(),
            self.sandbox.clone(),
            self.id.clone(),
            self.dead_man,
            self.backoff,
        ));
        running.insert(
            spec.name.clone(),
            Running {
                live,
                control,
                task,
            },
        );
        Ok(())
    }

    async fn stop_task(&self, name: &str) {
        let r = self.running.lock().await.remove(name);
        if let Some(r) = r {
            let _ = r.control.send(Control::Stop).await;
            if tokio::time::timeout(Duration::from_secs(10), r.task)
                .await
                .is_err()
            {
                tracing::warn!(deployment = %name, "deployment did not stop within 10 s");
            }
        }
    }

    /// Stops every running deployment (server shutdown). Desired state is left unchanged.
    pub async fn shutdown(&self) {
        let names: Vec<String> = self.running.lock().await.keys().cloned().collect();
        for n in names {
            self.stop_task(&n).await;
        }
    }

    async fn view(&self, spec: Spec) -> pb::Deployment {
        let live = match self.running.lock().await.get(&spec.name) {
            Some(r) => r.live.lock().map(|l| l.clone()).unwrap_or_default(),
            None => Live {
                state: "stopped",
                ..Live::default()
            },
        };
        pb::Deployment {
            name: spec.name,
            agent: spec.agent,
            agent_path: spec.agent_path,
            agent_hash: spec.agent_hash,
            params_json: spec.params_json,
            mode: spec.mode,
            dataset: spec.dataset,
            bar_interval_ms: spec.bar_interval_ms,
            desired: spec.desired,
            state: live.state.to_owned(),
            restarts: live.restarts,
            last_error: live.last_error,
            bars: live.bars,
            pid: live.pid,
            position: live.position,
            equity: live.equity,
            sandboxed: live.sandboxed,
            created_by: spec.created_by,
            agent_ref: spec.agent_ref,
        }
    }

    async fn audited<T>(
        &self,
        who: &str,
        op: Op,
        detail: &str,
        r: Result<T, Status>,
    ) -> Result<T, Status> {
        let (o, d) = match &r {
            Ok(_) => (Outcome::Allowed, detail.to_owned()),
            Err(s) => (Outcome::Failed, format!("{detail}: {}", s.message())),
        };
        self.id.record(who, op.name(), o, &d).await?;
        r
    }
}

fn valid_name(name: &str) -> bool {
    let mut b = name.bytes();
    matches!(b.next(), Some(b'a'..=b'z'))
        && name.len() <= 40
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// How a run of one agent instance ended.
enum Exit {
    Stopped,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
async fn run_deployment<K: KvStore + 'static, C: Clock + 'static>(
    spec: Spec,
    bars: Vec<fta_core::Bar>,
    mut control: mpsc::Receiver<Control>,
    live: Arc<std::sync::Mutex<Live>>,
    paths: Arc<Paths>,
    sandbox: Sandbox,
    id: Arc<Identity<K, C>>,
    dead_man: Duration,
    base_backoff: Duration,
) {
    let set = |f: &dyn Fn(&mut Live)| {
        if let Ok(mut l) = live.lock() {
            f(&mut l);
        }
    };
    let work_dir = paths.data_dir.join("deploy").join(&spec.name);
    // The paper portfolio outlives agent restarts (durable across server restarts from M4).
    let mut bt = Backtest::new(SimConfig::default());
    let mut cursor: u64 = 0;
    let mut barrier_seq: u64 = 0;
    let mut restarts: VecDeque<Nanos> = VecDeque::new();
    let mut backoff = base_backoff;
    let mut instance: u32 = 0;
    loop {
        instance += 1;
        set(&|l| l.state = "starting");
        let short = format!(
            "d{}-{}",
            &spec.agent_hash[..8.min(spec.agent_hash.len())],
            instance % 1000
        );
        let spawned = spawn(Spawn {
            agent_path: std::path::Path::new(&spec.agent_path),
            work_dir: &work_dir,
            append_log: true,
            socket_dir: &paths.socket_dir,
            data_dir: &paths.data_dir,
            sandbox: &sandbox,
            mode: &spec.mode,
            id: &short,
        })
        .await;
        let bars_before = cursor;
        let exit = match spawned {
            Err(s) => Exit::Failed(s.message().to_owned()),
            Ok((mut proc, session)) => {
                set(&|l| {
                    l.state = "running";
                    l.pid = proc.pid().unwrap_or(0);
                    l.sandboxed = proc.sandboxed;
                });
                let exit = feed(
                    &spec,
                    &bars,
                    &mut proc,
                    session,
                    &mut bt,
                    &mut cursor,
                    &mut barrier_seq,
                    &mut control,
                    &live,
                    dead_man,
                )
                .await;
                proc.finish().await;
                exit
            }
        };
        set(&|l| l.pid = 0);
        let error = match exit {
            Exit::Stopped => {
                set(&|l| l.state = "stopped");
                return;
            }
            Exit::Failed(e) => e,
        };
        tracing::warn!(deployment = %spec.name, error = %error, "agent instance ended; restarting");
        let now = id.now();
        restarts.push_back(now);
        while restarts
            .front()
            .is_some_and(|t| now.raw() - t.raw() > INTENSITY_WINDOW_S * 1_000_000_000)
        {
            restarts.pop_front();
        }
        let failed = restarts.len() > MAX_RESTARTS;
        let e2 = error.clone();
        set(&|l| {
            l.restarts += 1;
            l.last_error = e2.clone();
            l.state = if failed { "failed" } else { "backoff" };
        });
        let _ = id
            .record(
                "supervisor",
                "deploy.restart",
                Outcome::Failed,
                &format!("{}: {error}", spec.name),
            )
            .await;
        if failed {
            tracing::error!(deployment = %spec.name, "restart intensity exceeded; deployment failed");
            // Stay responsive to Stop / Call until removed or restarted.
            while let Some(c) = control.recv().await {
                match c {
                    Control::Stop => {
                        set(&|l| l.state = "stopped");
                        return;
                    }
                    Control::Call { reply, .. } => {
                        let _ = reply
                            .send(Err("deployment failed (restart intensity exceeded)".into()));
                    }
                }
            }
            return;
        }
        // A healthy stretch resets the backoff.
        if cursor - bars_before > 100 {
            backoff = base_backoff;
        }
        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                c = control.recv() => match c {
                    Some(Control::Stop) | None => {
                        set(&|l| l.state = "stopped");
                        return;
                    }
                    Some(Control::Call { reply, .. }) => {
                        let _ = reply.send(Err("agent is restarting".into()));
                    }
                },
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Feeds bars to one agent instance until it fails or the deployment is stopped.
#[allow(clippy::too_many_arguments)]
async fn feed(
    spec: &Spec,
    bars: &[fta_core::Bar],
    proc: &mut AgentProcess,
    session: Session,
    bt: &mut Backtest,
    cursor: &mut u64,
    barrier_seq: &mut u64,
    control: &mut mpsc::Receiver<Control>,
    live: &Arc<std::sync::Mutex<Live>>,
    dead_man: Duration,
) -> Exit {
    let Session {
        mut inbound,
        out,
        hello,
    } = session;
    let instrument = bars.first().map(|b| b.instrument_id.clone());
    let positions = instrument
        .iter()
        .map(|i| hpb::Position {
            instrument_id: i.to_string(),
            qty: bt.position(i).raw(),
        })
        .filter(|p| p.qty != 0)
        .collect();
    let welcome = hpb::Welcome {
        instance_id: String::new(),
        mode: spec.mode.clone(),
        params_json: spec.params_json.clone(),
        instruments: instrument.iter().map(|i| i.to_string()).collect(),
        positions,
    };
    if let Err(s) = send(&out, hpb::host_message::Msg::Welcome(welcome)).await {
        return Exit::Failed(s.message().to_owned());
    }
    // Ta.Compute: live streams, warmed up on the bars before the cursor so a restarted agent has
    // warm indicators at once.
    let specs = match crate::agent_host::await_ready(&mut inbound, &out, &hello).await {
        Ok(s) => s,
        Err(s) => return Exit::Failed(s.message().to_owned()),
    };
    let mut ta = match fta_data::features::Live::new(&specs, WARMUP) {
        Ok(l) => l,
        Err(e) => return Exit::Failed(format!("{e:#}")),
    };
    if !specs.is_empty() && !bars.is_empty() {
        let n = bars.len() as u64;
        for j in cursor.saturating_sub(WARMUP as u64)..*cursor {
            ta.update(&bars[(j % n) as usize]);
        }
    }
    let mut tick = tokio::time::interval(Duration::from_millis(u64::from(
        spec.bar_interval_ms.max(1),
    )));
    let mut command_id: u64 = 0;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if bars.is_empty() {
                    continue;
                }
                let n = bars.len() as u64;
                let base = &bars[(*cursor % n) as usize];
                // Cycle the dataset forward in time so the feed never goes backwards.
                let cycle = (*cursor / n) as i64;
                let shift = DurationNs::from_nanos(base.interval.as_nanos().saturating_mul(n as i64).saturating_mul(cycle));
                let mut bar = base.clone();
                bar.ts_event = bar.ts_event.checked_add(shift).unwrap_or(bar.ts_event);
                *cursor += 1;
                if let Some(f) = bt.on_open(&bar) {
                    let fill = hpb::Fill {
                        instrument_id: f.instrument_id.to_string(),
                        intent_seq: f.intent_seq,
                        side: f.side,
                        qty: f.qty.raw(),
                        price: f.price.raw(),
                        fee: f.fee,
                        ts_event_ns: f.ts.raw(),
                    };
                    if let Err(s) = send(&out, hpb::host_message::Msg::Fill(fill)).await {
                        return Exit::Failed(s.message().to_owned());
                    }
                }
                bt.on_close(&bar);
                let b = hpb::Bar {
                    instrument_id: bar.instrument_id.to_string(),
                    ts_event_ns: bar.ts_event.raw(),
                    interval_ns: bar.interval.as_nanos(),
                    open: bar.open.raw(),
                    high: bar.high.raw(),
                    low: bar.low.raw(),
                    close: bar.close.raw(),
                    volume: bar.volume.raw(),
                    indicators: if specs.is_empty() { Vec::new() } else { ta.update(&bar) },
                };
                if let Err(s) = send(&out, hpb::host_message::Msg::Bar(b)).await {
                    return Exit::Failed(s.message().to_owned());
                }
                *barrier_seq += 1;
                let seq = *barrier_seq;
                if let Err(s) = send(&out, hpb::host_message::Msg::Barrier(hpb::Barrier { seq, ts_ns: bar.close_time().raw() })).await {
                    return Exit::Failed(s.message().to_owned());
                }
                // Dead-man switch: the agent must acknowledge in time.
                let ack = loop {
                    match tokio::time::timeout(dead_man, inbound.message()).await {
                        Err(_) => return Exit::Failed(format!("dead-man switch: agent did not acknowledge within {} ms", dead_man.as_millis())),
                        Ok(Err(s)) => return Exit::Failed(format!("agent stream failed: {}", s.message())),
                        Ok(Ok(None)) => return Exit::Failed("agent disconnected".into()),
                        Ok(Ok(Some(m))) => match m.msg {
                            Some(hpb::agent_message::Msg::Ack(a)) => break a,
                            _ => continue,
                        },
                    }
                };
                if ack.seq != seq {
                    return Exit::Failed(format!("agent acknowledged barrier {} instead of {seq}", ack.seq));
                }
                for intent in ack.intents {
                    if intent.instrument_id != bar.instrument_id.to_string() {
                        return Exit::Failed(format!("intent for unknown instrument {}", intent.instrument_id));
                    }
                    if let Some(hpb::intent::Kind::TargetPosition(q)) = intent.kind {
                        bt.submit(bar.instrument_id.clone(), Target { seq: intent.seq, qty: Qty::from_raw(q), reason: intent.reason });
                    }
                }
                if let Ok(mut l) = live.lock() {
                    l.bars = *cursor;
                    l.position = bt.position(&bar.instrument_id).raw();
                    l.equity = bt.equity_value();
                }
            }
            c = control.recv() => match c {
                Some(Control::Stop) | None => {
                    let _ = send(&out, hpb::host_message::Msg::Stop(hpb::Stop { reason: "deployment stopped".into() })).await;
                    return Exit::Stopped;
                }
                Some(Control::Call { name, args, reply }) => {
                    command_id += 1;
                    let id = command_id;
                    if let Err(s) = send(&out, hpb::host_message::Msg::Command(hpb::Command { id, name, args_json: args })).await {
                        let _ = reply.send(Err(s.message().to_owned()));
                        return Exit::Failed(s.message().to_owned());
                    }
                    let answer = loop {
                        match tokio::time::timeout(dead_man, inbound.message()).await {
                            Err(_) => return Exit::Failed("dead-man switch: agent did not answer a command".into()),
                            Ok(Ok(Some(m))) => match m.msg {
                                Some(hpb::agent_message::Msg::Reply(r)) if r.id == id => break r,
                                _ => continue,
                            },
                            Ok(_) => return Exit::Failed("agent disconnected".into()),
                        }
                    };
                    let _ = reply.send(if answer.ok { Ok(answer.result_json) } else { Err(answer.error) });
                }
            },
            exit = proc.wait() => {
                return Exit::Failed(format!("agent exited ({})", exit.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string())));
            }
        }
    }
}

/// The gRPC face of the supervisor.
pub struct DeploymentApi<K: KvStore, C: Clock>(pub Arc<Supervisor<K, C>>);

impl<K: KvStore, C: Clock> Clone for DeploymentApi<K, C> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> DeploymentService for DeploymentApi<K, C> {
    async fn deploy(
        &self,
        req: Request<pb::DeployRequest>,
    ) -> Result<Response<pb::Deployment>, Status> {
        let s = &self.0;
        let (p, by) = s.id.authorize(&req, Op::DeployManage).await?;
        let r = req.into_inner();
        let detail = format!(
            "{} {}",
            r.name,
            if r.agent_ref.is_empty() {
                &r.agent_path
            } else {
                &r.agent_ref
            }
        );
        let result = async {
            if by == AuthenticatedBy::Certificate && r.agent_ref.is_empty() {
                return Err(Status::permission_denied("remote callers can't deploy agent binaries by path; publish the agent (fta agent publish) and use agent_ref"));
            }
            if !valid_name(&r.name) {
                return Err(Status::invalid_argument("deployment names use lowercase letters, digits and '-', starting with a letter"));
            }
            if s.spec(&r.name).await.is_ok() {
                return Err(Status::already_exists(format!("deployment {} already exists", r.name)));
            }
            let mode = if r.mode.is_empty() { "paper".to_owned() } else { r.mode.clone() };
            if mode != "paper" {
                return Err(Status::invalid_argument("only paper deployments are available until real accounts (M4)"));
            }
            // A registry reference is pinned to its exact version now, so a later publish never
            // changes what this deployment runs.
            let resolved = if r.agent_ref.is_empty() { None } else { Some(s.registry.resolve(&r.agent_ref).await?) };
            let path = match &resolved {
                Some(x) => x.path.clone(),
                None => PathBuf::from(&r.agent_path),
            };
            if !path.is_absolute() || !path.is_file() {
                return Err(Status::invalid_argument("agent_path must be an absolute path to a file"));
            }
            let params: serde_json::Value = if r.params_json.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&r.params_json).map_err(|e| Status::invalid_argument(format!("params_json: {e}")))?
            };
            let dataset = if r.dataset.is_empty() { "dev".to_owned() } else { r.dataset.clone() };
            crate::data::resolve(&s.paths.data_dir, s.kv.as_ref(), &dataset).await?;
            let bytes = std::fs::read(&path).map_err(|e| Status::invalid_argument(e.to_string()))?;
            let spec = Spec {
                name: r.name.clone(),
                agent: match &resolved {
                    Some(x) => x.name.clone(),
                    None => path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
                },
                agent_path: path.display().to_string(),
                agent_ref: resolved.as_ref().map(|x| x.reference.clone()).unwrap_or_default(),
                agent_hash: fta_core::ContentHash::of(&bytes).to_string(),
                params_json: params.to_string(),
                mode,
                dataset,
                bar_interval_ms: if r.bar_interval_ms == 0 { 1_000 } else { r.bar_interval_ms },
                desired: "running".into(),
                created_by: p.name.clone(),
            };
            s.save(&spec).await?;
            s.launch(spec.clone()).await?;
            Ok(s.view(spec).await)
        }
        .await;
        s.audited(
            &p.name,
            Op::DeployManage,
            &format!("deploy {detail}"),
            result,
        )
        .await
        .map(Response::new)
    }

    async fn list(
        &self,
        req: Request<pb::ListDeploymentsRequest>,
    ) -> Result<Response<pb::ListDeploymentsResponse>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::DeployRead).await?;
        let mut deployments = Vec::new();
        for spec in s.specs().await? {
            deployments.push(s.view(spec).await);
        }
        s.id.record(&p.name, Op::DeployRead.name(), Outcome::Allowed, "list")
            .await?;
        Ok(Response::new(pb::ListDeploymentsResponse { deployments }))
    }

    async fn get(
        &self,
        req: Request<pb::GetDeploymentRequest>,
    ) -> Result<Response<pb::Deployment>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::DeployRead).await?;
        let name = req.into_inner().name;
        let spec = s.spec(&name).await?;
        s.id.record(&p.name, Op::DeployRead.name(), Outcome::Allowed, &name)
            .await?;
        Ok(Response::new(s.view(spec).await))
    }

    async fn stop(
        &self,
        req: Request<pb::StopDeploymentRequest>,
    ) -> Result<Response<pb::Deployment>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::DeployManage).await?;
        let name = req.into_inner().name;
        let result = async {
            let mut spec = s.spec(&name).await?;
            spec.desired = "stopped".into();
            s.save(&spec).await?;
            s.stop_task(&name).await;
            Ok(s.view(spec).await)
        }
        .await;
        s.audited(&p.name, Op::DeployManage, &format!("stop {name}"), result)
            .await
            .map(Response::new)
    }

    async fn start(
        &self,
        req: Request<pb::StartDeploymentRequest>,
    ) -> Result<Response<pb::Deployment>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::DeployManage).await?;
        let name = req.into_inner().name;
        let result = async {
            let mut spec = s.spec(&name).await?;
            spec.desired = "running".into();
            s.save(&spec).await?;
            // A failed deployment's task is still alive (waiting): replace it.
            s.stop_task(&name).await;
            s.launch(spec.clone()).await?;
            Ok(s.view(spec).await)
        }
        .await;
        s.audited(&p.name, Op::DeployManage, &format!("start {name}"), result)
            .await
            .map(Response::new)
    }

    async fn remove(
        &self,
        req: Request<pb::RemoveDeploymentRequest>,
    ) -> Result<Response<pb::RemoveDeploymentResponse>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::DeployManage).await?;
        let name = req.into_inner().name;
        let result = async {
            s.spec(&name).await?;
            s.stop_task(&name).await;
            s.kv.delete(format!("{DEPLOY}{name}").as_bytes())
                .await
                .map_err(store_err)?;
            Ok(pb::RemoveDeploymentResponse {})
        }
        .await;
        s.audited(&p.name, Op::DeployManage, &format!("remove {name}"), result)
            .await
            .map(Response::new)
    }

    async fn logs(
        &self,
        req: Request<pb::DeploymentLogsRequest>,
    ) -> Result<Response<pb::DeploymentLogsResponse>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::DeployRead).await?;
        let r = req.into_inner();
        s.spec(&r.name).await?;
        let n = match r.lines {
            0 => 50,
            x => x.min(1000) as usize,
        };
        let path = s
            .paths
            .data_dir
            .join("deploy")
            .join(&r.name)
            .join("agent.log");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        let lines = all[all.len().saturating_sub(n)..]
            .iter()
            .map(|l| (*l).to_owned())
            .collect();
        s.id.record(
            &p.name,
            Op::DeployRead.name(),
            Outcome::Allowed,
            &format!("logs {}", r.name),
        )
        .await?;
        Ok(Response::new(pb::DeploymentLogsResponse { lines }))
    }

    async fn call(
        &self,
        req: Request<pb::CallAgentRequest>,
    ) -> Result<Response<pb::CallAgentResponse>, Status> {
        let s = &self.0;
        let (p, _) = s.id.authorize(&req, Op::AgentCall).await?;
        let r = req.into_inner();
        let detail = format!("{} {}", r.name, r.command);
        let result = async {
            let control = s
                .running
                .lock()
                .await
                .get(&r.name)
                .map(|x| x.control.clone())
                .ok_or_else(|| {
                    Status::failed_precondition(format!("deployment {} is not running", r.name))
                })?;
            let (tx, rx) = oneshot::channel();
            let args = if r.args_json.trim().is_empty() {
                "null".to_owned()
            } else {
                r.args_json.clone()
            };
            control
                .send(Control::Call {
                    name: r.command.clone(),
                    args,
                    reply: tx,
                })
                .await
                .map_err(|_| Status::unavailable("deployment is shutting down"))?;
            match tokio::time::timeout(AGENT_TIMEOUT, rx).await {
                Ok(Ok(Ok(result_json))) => Ok(pb::CallAgentResponse { result_json }),
                Ok(Ok(Err(e))) => Err(Status::failed_precondition(e)),
                _ => Err(Status::deadline_exceeded(
                    "the agent did not answer in time",
                )),
            }
        }
        .await;
        s.audited(&p.name, Op::AgentCall, &detail, result)
            .await
            .map(Response::new)
    }
}
