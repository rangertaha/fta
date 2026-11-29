//! The fta agent SDK (MIT): `docs/design/02-agents.md` §3.4.
//!
//! An agent is a binary that wraps a [`Strategy`]. `ftad` starts it (for a backtest, paper or
//! live run) with `FTA_HOST_SOCKET` and `FTA_HOST_TOKEN` set; [`run`] connects, performs the
//! handshake and drives the strategy: bars in, intents out, fills back. Time is the host's: the
//! strategy never reads the wall clock, so the same binary behaves identically in every mode.
//!
//! ```no_run
//! use fta_agent::{Ctx, Strategy};
//! use fta_core::{Bar, Qty};
//!
//! struct BuyAndHold;
//!
//! impl Strategy for BuyAndHold {
//!     fn on_bar(&mut self, ctx: &mut Ctx, bar: &Bar) {
//!         if ctx.position(&bar.instrument_id).is_zero() {
//!             ctx.target(&bar.instrument_id, Qty::ONE, "enter");
//!         }
//!     }
//! }
//!
//! fn main() -> anyhow::Result<()> {
//!     fta_agent::run("buy-and-hold", |_ctx| BuyAndHold)
//! }
//! ```

use anyhow::{Context, Result, anyhow, bail};
use fta_core::{Bar, DurationNs, InstrumentId, Nanos, Price, Qty};
use fta_rpc::host::v1 as pb;
use fta_rpc::host::v1::host_service_client::HostServiceClient;
use std::collections::BTreeMap;

pub use fta_core as core;
pub use fta_ta as ta;

/// The SDK version, reported to `ftad` in the handshake.
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A fill of one of this agent's intents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fill {
    /// Instrument.
    pub instrument_id: InstrumentId,
    /// The intent that caused it.
    pub intent_seq: u64,
    /// +1 buy, -1 sell.
    pub side: i32,
    /// Absolute quantity.
    pub qty: Qty,
    /// Fill price.
    pub price: Price,
    /// Fee paid.
    pub fee: i64,
    /// Fill time.
    pub ts: Nanos,
}

/// What a strategy sees and does.
pub struct Ctx {
    params: serde_json::Value,
    mode: String,
    instruments: Vec<InstrumentId>,
    positions: BTreeMap<InstrumentId, Qty>,
    intents: Vec<pb::Intent>,
    next_seq: u64,
    now: Nanos,
    /// Requested indicator specs (Ta.Compute), and where each one's outputs start in `values`.
    subscriptions: Vec<String>,
    offsets: Vec<(usize, usize)>,
    columns: Vec<String>,
    values: Vec<f64>,
    subscribing: bool,
}

/// A server-side indicator subscribed with [`Ctx::indicator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ind(usize);

impl Ctx {
    fn new() -> Self {
        Self {
            subscriptions: Vec::new(),
            offsets: Vec::new(),
            columns: Vec::new(),
            values: Vec::new(),
            subscribing: false,
            params: serde_json::Value::Null,
            mode: String::new(),
            instruments: Vec::new(),
            positions: BTreeMap::new(),
            intents: Vec::new(),
            next_seq: 1,
            now: Nanos::EPOCH,
        }
    }

    /// The run mode: `backtest`, `paper`, `live`, …
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// Instruments this agent receives.
    pub fn instruments(&self) -> &[InstrumentId] {
        &self.instruments
    }

    /// The current time: the close of the latest bar (host time, never the wall clock).
    pub fn now(&self) -> Nanos {
        self.now
    }

    /// A numeric parameter, or `default`.
    pub fn param_f64(&self, name: &str, default: f64) -> f64 {
        self.params
            .get(name)
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(default)
    }

    /// A non-negative integer parameter, or `default`.
    pub fn param_usize(&self, name: &str, default: usize) -> usize {
        self.params
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .map_or(default, |v| v as usize)
    }

    /// The current position (as of the latest fill).
    pub fn position(&self, id: &InstrumentId) -> Qty {
        self.positions.get(id).copied().unwrap_or(Qty::ZERO)
    }

    /// Subscribes to a server-side indicator (Ta.Compute: all 307 `fta-indicators`, e.g.
    /// `"rsi:14"`, `"bbands:20:2:2"`, `"macd"`). Call it in [`Strategy::on_start`]; read it with
    /// [`Ctx::value`] / [`Ctx::output`] in `on_bar`. Values are causal (what was knowable at the
    /// bar's close) and identical to `fta data bars --ind` and SQL; `None` while warming up.
    pub fn indicator(&mut self, spec: &str) -> Ind {
        assert!(
            self.subscribing,
            "subscribe to indicators in Strategy::on_start"
        );
        self.subscriptions.push(spec.to_owned());
        Ind(self.subscriptions.len() - 1)
    }

    /// The indicator's first (or only) output at the current bar.
    pub fn value(&self, ind: Ind) -> Option<f64> {
        self.output(ind, 0)
    }

    /// One output of a multi-output indicator (e.g. `bbands`: 0 upper, 1 middle, 2 lower; see
    /// [`Ctx::columns`]).
    pub fn output(&self, ind: Ind, output: usize) -> Option<f64> {
        let (start, width) = *self.offsets.get(ind.0)?;
        if output >= width {
            return None;
        }
        self.values
            .get(start + output)
            .copied()
            .filter(|v| v.is_finite())
    }

    /// Labels of all subscribed indicator outputs, e.g. `["rsi(14)", "bbands.upper(20,2,2,0)", …]`.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Requests a target position: positive long, negative short, zero flat. The host's order
    /// manager and risk checks decide what is executed; in a backtest it fills at the next open.
    pub fn target(&mut self, id: &InstrumentId, qty: Qty, reason: impl Into<String>) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.intents.push(pb::Intent {
            seq,
            instrument_id: id.to_string(),
            kind: Some(pb::intent::Kind::TargetPosition(qty.raw())),
            reason: reason.into(),
        });
    }
}

/// A trading strategy. Implement `on_bar`; the rest is optional.
pub trait Strategy {
    /// Called once after the handshake, before the first bar.
    fn on_start(&mut self, _ctx: &mut Ctx) {}
    /// Called for every finished bar.
    fn on_bar(&mut self, ctx: &mut Ctx, bar: &Bar);
    /// Called when one of this agent's intents is filled.
    fn on_fill(&mut self, _ctx: &mut Ctx, _fill: &Fill) {}
    /// Handles a command from a client (`fta agent call <name> <command> <json>`). Return `None`
    /// for commands this strategy doesn't define; the SDK answers `status` and `ping` itself.
    fn on_command(
        &mut self,
        _ctx: &mut Ctx,
        _name: &str,
        _args: &serde_json::Value,
    ) -> Option<Result<serde_json::Value, String>> {
        None
    }
}

/// The SDK's built-in commands.
fn builtin_command(ctx: &Ctx, name: &str) -> Result<serde_json::Value, String> {
    match name {
        "ping" => Ok(serde_json::json!("pong")),
        "status" => Ok(serde_json::json!({
            "mode": ctx.mode,
            "now_ns": ctx.now.raw(),
            "params": ctx.params,
            "positions": ctx.positions.iter().map(|(k, v)| (k.to_string(), serde_json::json!(v.to_string()))).collect::<serde_json::Map<_, _>>(),
            "sdk_version": SDK_VERSION,
        })),
        other => Err(format!(
            "unknown command {other:?} (built-in: status, ping)"
        )),
    }
}

fn bar_from(b: &pb::Bar) -> Result<Bar> {
    Ok(Bar {
        instrument_id: b
            .instrument_id
            .parse()
            .map_err(|e| anyhow!("bad instrument id: {e}"))?,
        ts_event: Nanos::from_raw(b.ts_event_ns),
        interval: DurationNs::from_nanos(b.interval_ns),
        open: Price::from_raw(b.open),
        high: Price::from_raw(b.high),
        low: Price::from_raw(b.low),
        close: Price::from_raw(b.close),
        volume: Qty::from_raw(b.volume),
    })
}

/// Runs the agent: connects to the host in `FTA_HOST_SOCKET` and drives the strategy built by
/// `make` (which receives the context, with parameters, after the handshake) until the host stops
/// the run.
pub fn run<S: Strategy>(name: &str, make: impl FnOnce(&Ctx) -> S) -> Result<()> {
    let socket = std::env::var("FTA_HOST_SOCKET").context(
        "FTA_HOST_SOCKET is not set: agents are started by ftad (e.g. `fta test <agent>`)",
    )?;
    let token = std::env::var("FTA_HOST_TOKEN").unwrap_or_default();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(session(name, &socket, &token, make))
}

async fn session<S: Strategy>(
    name: &str,
    socket: &str,
    token: &str,
    make: impl FnOnce(&Ctx) -> S,
) -> Result<()> {
    let channel = fta_rpc::uds::connect(socket)
        .await
        .with_context(|| format!("connecting to the host at {socket}"))?;
    let (tx, rx) = tokio::sync::mpsc::channel::<pb::AgentMessage>(64);
    tx.send(pb::AgentMessage {
        msg: Some(pb::agent_message::Msg::Hello(pb::Hello {
            agent: name.to_owned(),
            sdk_version: SDK_VERSION.to_owned(),
            token: token.to_owned(),
            ready: true,
        })),
    })
    .await?;
    let mut inbound = HostServiceClient::new(channel)
        .session(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .map_err(|s| anyhow!("host refused the session: {}", s.message()))?
        .into_inner();

    let mut ctx = Ctx::new();
    let mut strategy: Option<S> = None;
    let mut make = Some(make);
    while let Some(msg) = inbound
        .message()
        .await
        .map_err(|s| anyhow!("host stream: {}", s.message()))?
    {
        match msg.msg {
            Some(pb::host_message::Msg::Welcome(w)) => {
                ctx.mode = w.mode;
                ctx.params =
                    serde_json::from_str(&w.params_json).unwrap_or(serde_json::Value::Null);
                ctx.instruments = w
                    .instruments
                    .iter()
                    .filter_map(|s| s.parse().ok())
                    .collect();
                let Some(make) = make.take() else {
                    bail!("duplicate welcome")
                };
                let mut s = make(&ctx);
                ctx.subscribing = true;
                s.on_start(&mut ctx);
                ctx.subscribing = false;
                strategy = Some(s);
                tx.send(pb::AgentMessage {
                    msg: Some(pb::agent_message::Msg::Ready(pb::Ready {
                        indicators: ctx.subscriptions.clone(),
                    })),
                })
                .await
                .map_err(|_| anyhow!("host closed the session"))?;
            }
            Some(pb::host_message::Msg::Subscribed(sub)) => {
                if !sub.error.is_empty() {
                    bail!("indicator subscription refused: {}", sub.error);
                }
                let mut start = 0;
                ctx.offsets = sub
                    .widths
                    .iter()
                    .map(|w| {
                        let o = (start, *w as usize);
                        start += *w as usize;
                        o
                    })
                    .collect();
                ctx.columns = sub.columns;
            }
            Some(pb::host_message::Msg::Bar(b)) => {
                let s = strategy.as_mut().context("bar before welcome")?;
                let bar = bar_from(&b)?;
                ctx.now = bar.close_time();
                ctx.values = b.indicators;
                s.on_bar(&mut ctx, &bar);
            }
            Some(pb::host_message::Msg::Fill(f)) => {
                let s = strategy.as_mut().context("fill before welcome")?;
                let id: InstrumentId = f
                    .instrument_id
                    .parse()
                    .map_err(|e| anyhow!("bad instrument id: {e}"))?;
                let pos = ctx.position(&id).raw() + i64::from(f.side) * f.qty;
                ctx.positions.insert(id.clone(), Qty::from_raw(pos));
                let fill = Fill {
                    instrument_id: id,
                    intent_seq: f.intent_seq,
                    side: f.side,
                    qty: Qty::from_raw(f.qty),
                    price: Price::from_raw(f.price),
                    fee: f.fee,
                    ts: Nanos::from_raw(f.ts_event_ns),
                };
                s.on_fill(&mut ctx, &fill);
            }
            Some(pb::host_message::Msg::Barrier(b)) => {
                let intents = std::mem::take(&mut ctx.intents);
                tx.send(pb::AgentMessage {
                    msg: Some(pb::agent_message::Msg::Ack(pb::BarrierAck {
                        seq: b.seq,
                        intents,
                    })),
                })
                .await
                .map_err(|_| anyhow!("host closed the session"))?;
            }
            Some(pb::host_message::Msg::Command(c)) => {
                let args: serde_json::Value =
                    serde_json::from_str(&c.args_json).unwrap_or(serde_json::Value::Null);
                let result = match strategy
                    .as_mut()
                    .and_then(|s| s.on_command(&mut ctx, &c.name, &args))
                {
                    Some(r) => r,
                    None => builtin_command(&ctx, &c.name),
                };
                let reply = match result {
                    Ok(v) => pb::CommandReply {
                        id: c.id,
                        ok: true,
                        result_json: v.to_string(),
                        error: String::new(),
                    },
                    Err(e) => pb::CommandReply {
                        id: c.id,
                        ok: false,
                        result_json: String::new(),
                        error: e,
                    },
                };
                tx.send(pb::AgentMessage {
                    msg: Some(pb::agent_message::Msg::Reply(reply)),
                })
                .await
                .map_err(|_| anyhow!("host closed the session"))?;
            }
            Some(pb::host_message::Msg::Stop(_)) | None => break,
        }
    }
    Ok(())
}
