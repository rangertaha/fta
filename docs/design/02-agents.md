<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 3. Agents
### 3.1 Artifact
- **Native binary**: a static Linux ELF (musl recommended), in any language that speaks the host protocol. **`.ftab` bundle**: a DAG strategy, wasm nodes and optional model weights, run by the built-in runner.
- **Manifest `agent.toml`**:
  ```toml
  name = "ftagent-1"
  version = "1.2.0"
  kind = "native"                      # native | bundle
  arch = ["x86_64", "aarch64"]
  modes = ["train", "test", "live"]
  latency_class = "normal"             # normal | sensitive  (placement hint, §3.2)
  [resources]        cpu = 0.5  memory = "256MiB"  disk = "1GiB"
  [resources.train]  cpu = 8    memory = "16GiB"   gpu = 1
  [models]     uses = ["metalabel"]
  [params]     lookback  = { type = "int",   min = 5, max = 200, default = 20 }     # typed, externalized (§14.6): sweeps never rebuild
               threshold = { type = "float", min = 0.0, max = 3.0, default = 0.5 }
  [requires]   data = ["BTCUSDT.BINANCE:bar.1m"]  feeds = ["BTCUSDT.BINANCE:trades", "BTCUSDT.BINANCE:quotes"]
               brokers = ["binance"]  indicators = true  orders = true  state = true
  [exposes]    commands = ["status", "set_param"]  topics = ["signals.regime"]
  [config]     schema = "config.schema.json"
  ```
- **Identity**: `sha256(artifact)` plus the publisher's ed25519 signature over the manifest and hash. A published version is immutable.

### 3.2 Create locally → publish to the network → deploy → run
- **Local development**: `fta agent new <name> --template rust|python|bundle`, then `fta agent dev ./bin` (a local dev ftad with a simulated broker and replayed or live feeds, with hot restart). `fta test ./bin --from .. --to ..` backtests before publishing. `fta agent conformance ./bin` runs the host-protocol test kit.
- **Publish**: `fta agent publish ./bin --manifest agent.toml` signs locally and uploads through any server. The version is **committed to the catalog in Raft** (the same view on every server), and the blob is replicated.
- **Deploy (declarative, desired state in Raft)**: `fta agent deploy ftagent-1@1.2.0 --account binance-testnet [--server b] [--standby auto] [--config cfg.toml]`, or `fta apply deployments.toml` with `fta diff` to preview.
  - **Placement** (by the scheduler unless `--server` is given):
    - required: the account lease is held on, or can move to, the server; the architecture and resources fit;
    - preferred: **co-location with the ingest server for its feeds and a gateway for its broker** (required when `latency_class = "sensitive"`); otherwise the least-loaded server.
- **Supervisor (per server)**: OTP-style supervision (§12). Each instance has a restart policy (`permanent | transient | temporary`) with backoff and an intensity limit; when the limit is exceeded, the problem escalates to the deployment, which is halted and an alert is raised.
- **Sandbox**: a **system-manager systemd transient unit** per instance, giving:
  - a dedicated uid (`DynamicUser=`) and cgroups v2 limits;
  - `ProtectSystem=strict`, a private `/tmp`, a writable state dir only;
  - `NoNewPrivileges`, a seccomp allow-list and `PrivateNetwork=yes`;
  - its **own socket file**, `/run/fta/agents/<instance>.sock`, bind-mounted into the unit with `BindPaths=` (no fd inheritance), plus a per-instance token;
  - GPU device nodes via `DeviceAllow=` for train jobs only.
  
  Fallback without systemd: direct spawn with cgroups v2 plus namespaces (via `nix`), with the same limits.
- **Sandbox as implemented (M2b-1)**: agents are spawned directly into a **new user + network namespace**. They have no network at all, not even the host's `127.0.0.1`; the host socket still works because path-bound Unix sockets aren't tied to a network namespace. They also get:
  - `PR_SET_NO_NEW_PRIVS`;
  - rlimits (`RLIMIT_NOFILE` 1024, `RLIMIT_FSIZE` 1 GiB, no core dumps);
  - their own session, a cleared environment and a private working directory.
  
  `ftad` probes for the sandbox at startup: `FTA_SANDBOX=required` refuses runs if it's unavailable, and otherwise runs record `sandboxed: false`. Memory and CPU limits (cgroups v2 via systemd) come with the supervisor (M2b-2), and seccomp in M7.
- **Lifecycle**: `Pending → Starting → Handshake → Warmup → Running → Draining → Stopped`, plus `Failed`, `Halted`, `Disconnected`. A missed heartbeat trips the **dead-man switch**, and **cancel-on-disconnect** runs per policy.
- **Upgrades with no gap**: `fta agent upgrade <a> --to 1.3.0 [--shadow 2d]`.
  - **Shadow** (optional): the new version runs next to the old one with the same feeds and state, but its intents are **recorded, not executed**. `fta agent compare` shows intent and PnL divergence.
  - **Cutover**: drain the old version → handover via a state snapshot → resume the new one (the same handover as a planned failover). `rollback` reverses it.
  - A new version or model still has to pass the promotion gates (§3.5).

### 3.3 Host protocol (agent ⇄ local ftad)
- **gRPC over the per-instance UDS.** The schema is `proto/fta/host/v1`, versioned and backward compatible within v1.
- `Hello{manifest_hash, sdk_version, token}` → `Welcome{instance_id, mode, epoch, config, capabilities, resume_state, models}`.
- **ftad binds the same APIs to different backends per mode** (`train | backtest | shadow | paper | live`; `shadow` = live feeds + calibrated simulated fills, orders recorded never sent):
  - `Feed.Subscribe`: live streams, or replay driven by the simulated clock;
  - `Data.History/Query`: **always bounded by the current clock**. In backtest and train modes, a request for data after `now` is rejected, so look-ahead is impossible through the API. Training jobs get an explicit, recorded train window;
  - `Broker.Account/Positions/Balances`: read access;
  - `Orders.SubmitIntent(seq)/Cancel/Replace` → `ExecReports`;
  - `Ta.Compute`, `State.Get/Put/Snapshot`, `Bus.Publish/Subscribe/Request`;
  - `Models.Get/Put`, `Jobs.Progress/Metric/Checkpoint`, `Telemetry.Log/Metric/Heartbeat`, `Random.Seed`.
- Inbound to the agent: `Control.Call(command, json)` and `Control.Stop`.
- **Market data transport on one host**: Arrow batches in a shared read-only `memfd` (replay) or a shared ring (live), with only barriers and offsets on the gRPC channel. Zero-copy, shared by all agents on the host (§15.2). Protobuf batches remain the cross-host and fallback format.
- **Pacing**: in backtest and train modes, events are delivered in batches up to a **sync barrier**, and the clock advances only after the agent acks the barrier. This makes runs deterministic for well-behaved agents and fast (batching avoids a round trip per event). In live and paper, events stream freely with conflation (`all` for bars, `latest` for quotes).
- Timestamps on every event: `ts_event` (exchange), `ts_recv` (ftad) and `ts_init` (object creation). Decisions use ftad time.

### 3.4 SDKs
- **Rust `fta-agent`**: `Agent::builder(name).strategy(S).run()`. `S: Strategy` has `on_start/on_bar/on_trade/on_quote/on_exec/on_command/on_stop`, and an optional `Trainer` impl. A `Ctx` exposes the resources above, and the SDK dispatches on `mode`.
- **Optional LEAN-style framework** (§12): composable `Universe → Alpha → Portfolio → Risk → Execution` models that users can mix, or ignore in favour of plain `on_bar`.
- **Python SDK** (generated stubs plus a thin wrapper), packaged as a single binary (PyInstaller, or a static python-build-standalone) so it is still "a binary".
- **Conformance kit** (`fta agent conformance`): the handshake, heartbeats, barrier acks, idempotent intents, graceful stop and resume-from-snapshot. Required to pass before publishing.

### 3.5 Train → test → live
The **same artifact hash** runs in every stage. Only the backends change.
| Stage | Command | Data / feeds | Orders | Clock |
|---|---|---|---|---|
| Train | `fta train a@1.2.0 --slot metalabel --dataset btc-eth-1m@3 [--gpu 1]` | **Pinned dataset** (§4.2), train/val splits only, labels available | disabled | sim |
| Backtest | `fta test a@1.2.0 --model metalabel@3 --dataset btc-eth-1m@3 [--gate]` | replay of the val window; the **holdout only with `--gate`** | simulated exchange | sim, barrier-paced |
| Sweep / walk-forward / CPCV | `fta test ... --sweep p.toml --walk-forward 12x3m --cpcv 6,2` | replay | simulated | sim |
| Paper | `fta agent deploy ... --account <testnet>` | live feeds | paper/testnet broker | live |
| **Shadow** | `fta shadow add a@1.2.0 --model metalabel@3` | live feeds | **calibrated simulated fills; orders recorded, never sent** | live |
| Live (**ramp**, then full) | `fta agent promote a@1.2.0 --model metalabel@3 --to live --account ...` | live feeds | live broker, **capital limited by the allocator and ramp step** | live |

- **Jobs** (`fta-jobs`):
  - sandboxed agent instances in train or backtest mode, placed by capacity, GPU and data locality;
  - priority class `batch`, which yields to live traffic;
  - checkpointed, so a preempted or crashed job resumes on another server;
  - commands: `fta jobs ls|logs|cancel|retry`.
- **Run manifest** for every job: artifact hash, model hash, Delta table versions, train/test windows, config, seed, server and fta version. `fta rerun <run-id>` repeats a run.
- **Determinism gate**: every gating backtest runs **twice** (on different servers when possible), and any difference in fills fails the gate with a diff. The SDK supplies a seeded RNG (`Random.Seed`) and a sim-aware clock. Agents that use wall-clock time or unseeded randomness are caught here.
- **Lookahead and recursive analysis** (borrowed from Freqtrade): `fta test --lookahead-check` re-runs with the data truncated at each signal and flags signals that change, and `--recursive-check` flags indicators whose values depend on how much warmup history they received.
- **Promotion gates** (enforced in ftad, stored in Raft):
  - **→ candidate** (§13): the robustness scorecard passes and the baselines and null test are beaten.
  - **→ paper** (DSR and PBO computed **after trial accounting**, §13.2):
    - a determinism-checked backtest of the same artifact + model hash;
    - the **test window strictly after the model's train window, with an embargo gap** (default 5 trading days), checked from the run manifests;
    - **thresholds per account policy**: minimum trades, deflated Sharpe ≥ X, PBO ≤ Y (from CPCV), max drawdown ≤ Z;
    - lookahead and recursive checks clean.
  - **→ live** (also requires shadow evidence, an allocator slot, declared retirement rules, and the start of the capital ramp; §13.4–13.6):
    - a paper run of ≥ N days (default 14) with a clean drop-copy reconcile;
    - live-vs-backtest slippage within tolerance;
    - risk limits configured;
    - **human approval**.
  - **Human-only operations**: `fta agent approve`, risk-limit changes, kill-switch release and net membership. They require an interactive CLI session with re-authentication (a TOTP or a hardware key). **They are not exposed as MCP tools**, and the parity test lists them as deliberate exceptions.
  - A change to the artifact or the model resets the gates.
- **Model registry stages** (MLflow-style, §12): `candidate → staging (paper) → production (live) → archived`, tied to the gates.

### 3.6 Failover: another server takes over
- Every deployment has an **active server and standby server(s)**. Standbys pre-fetch the artifact, the model, the credentials (gateway allow-list permitting) and feed subscriptions.
- **The state that matters is already in Raft**: the account WAL holds intents, orders and fills. Agent `State` is a `replicated` stateful service (§2.6) with a synchronous standby copy, so it survives the server's death.
- **Takeover**:
  1. The lease expires, following the §2.3 timing.
  2. The scheduler picks the best standby (credentials, feeds, gateway, load), and that standby gets the lease with **epoch + 1**.
  3. The new order manager **replays the account WAL** (it is a deterministic state machine), then **reconciles with the broker**:
     - it queries open orders, fills and positions;
     - it adopts orders whose `cl_ord_id` matches the account and an earlier epoch;
     - it cancels orders it can't identify, per policy;
     - it applies missing fills.
  4. The agent starts with `resume_state` (the snapshot plus WAL events after the snapshot) and continues from the next `seq`.
  5. Gateways now reject epoch `e`, the stale one.
  6. Clients see `failed over b → c`, the event is audited and a notification is sent. Target: resume in < 10 s.
- **Old server returns**: it rejoins as a standby. Failback is manual by default (`fta agent move`).
- **What else fails over**:
  - train and test jobs: resume from their checkpoint;
  - non-trading agents: restart on a standby.
- **Policy `[ha]`**: `standby`, `auto_failover`, `failback`, `max_takeover_secs`, and `on_no_standby = "halt" | "flatten"`.
- **Commands**: `fta agent failover <a> [--to c]` (planned, with no gap), `fta server drain b`, `fta cluster status|members|leases`.
