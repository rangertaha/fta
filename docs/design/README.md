# fta design

fta is a Rust, Linux-only platform for building, training, testing and running trading agents across a network of servers. These documents describe its design. Section numbers (§N.M) are global across the files in this directory.

## North star: fast iteration from idea to a successful live agent
**The purpose of fta is to make the develop → test → execute loop for trading agents and strategies fast and easy, and to make each turn of the loop trustworthy.** Every design choice is judged by whether it shortens a loop or makes its results more reliable. The cluster, failover and extensibility exist to support this loop, not the other way round.

| Loop | Cycle time target | What happens | What makes it fast and trustworthy |
|---|---|---|---|
| **1. Inner loop** (edit → result) | **< 10 s** for 1 year of 1-minute bars on one instrument | edit strategy → rebuild → backtest on a local dataset → results and a **diff against the previous run** | `fta agent dev --watch` (a resident local ftad, the dataset cached in memory, incremental rebuild), barrier-paced replay at ≥ 1M events/s, a run diff in the terminal or MCP |
| **2. Research loop** (hypothesis → evidence) | minutes | parameter sweeps, walk-forward, CPCV, training a model, comparing variants | jobs fan out on servers, experiments tracked automatically, a leaderboard, overfitting metrics (DSR, PBO) on every comparison |
| **3. Promotion loop** (candidate → live) | days | gate backtest on the holdout → paper → shadow → live | one command shows exactly which gates are missing (`fta agent promote --explain`); the same artifact in every stage, so no rewrite and no "works in backtest only" |
| **4. Feedback loop** (live → next idea) | continuous | live/paper fills, slippage, drift → back into development | **live-to-backtest replay** (`fta replay <deployment> --day 2026-11-20` reruns the recorded live day through the same artifact and explains every divergence); live trades become datasets; drift alerts open an investigation |

**Developer-experience features that serve the loops** (details in the design docs):
- **Time to first backtest < 5 minutes from install**: `fta agent new mybot --template rust` produces a runnable strategy, and `fta agent dev` backtests it immediately on the **bundled dev dataset**. No provider keys or cluster are needed.
- **Experiments and runs**:
  - every backtest, sweep and training run is recorded automatically, with params, dataset hash, artifact hash, metrics, an equity curve and trades;
  - `fta runs ls|show|compare|diff a b|tag|note`;
  - `fta runs compare` gives a metrics table, overlaid equity curves, and a **trade-level diff** (which trades appeared, disappeared or changed, and why);
  - `fta runs report <id> --html` produces a shareable report.
- **The same loop for humans and AIs**: MCP returns runs, diffs and gate status as structured data, so an AI developer can iterate autonomously within its budgets and holdout rules.
- **A strategy template library** (trend, mean reversion, breakout, pairs, meta-labeled ML) to start from.
- **Fail fast with clear messages**: manifest, config schema and conformance errors appear before a run starts; lookahead, recursive and determinism problems are flagged *in the inner loop*, not at the gate.

## Making money honestly: research discipline and strategy lifecycle (details: §13)
**Principle**: no platform guarantees profits. Markets are competitive, and most strategy ideas fail honest testing. fta exists to:
1. **make honest testing cheap**;
2. **kill false discoveries early**;
3. **keep survivors small until they prove themselves live**.

Consistent results come from a **portfolio of modest, uncorrelated, validated strategies**, managed across their whole life. This applies to human and AI developers alike, and most of all to AI developers, who can iterate (and overfit) fastest.

**Lifecycle of every strategy** (`fta strategy show <s>` shows its stage and what is needed next):
`hypothesis → research → candidate → shadow → paper → ramp → full → retired`

| Mechanism | What it prevents |
|---|---|
| **Pre-registered hypothesis** + a **research journal** with negative results, searchable over MCP | re-testing dead ideas; forgetting why things failed |
| **Trial accounting** → overfitting-adjusted DSR/PBO; gates use only the adjusted numbers | "the best of 400 tries" passing as skill |
| **Baselines and null tests first** in every report (buy-and-hold, random entry at the same exposure, a shuffled-signal permutation test) | fake alpha (e.g. just being long a rising market) |
| **Robustness scorecard** (parameter plateau, regimes, start dates, Monte Carlo, OOS decay, 1.5×/2× costs, capacity, concentration) | fragile, lucky, or uncapacitated edges |
| **Costs calibrated from real fills** | edges smaller than real slippage and fees |
| **Decision logs + explain tools** (why a trade happened, why run B beat A, why live diverged), results sized for AI context | debugging blind; context overload for AI developers |
| **Shadow fleet** (many candidates on live feeds, orders recorded not sent) | slow, one-at-a-time forward testing |
| **Portfolio allocator** (rank by marginal contribution; risk parity/HRP; drawdown cap; correlation-spike de-risking) | concentrated, correlated portfolios |
| **Capital ramp** (5% → 15% → 40% → 100%, only while live results stay within the expected band; automatic step-down) | large losses on strategies that don't hold up live |
| **Retirement rules declared up front**, enforced by ftad and loosened only by a human | dead strategies kept alive on hope |
| **Survivorship-free, point-in-time data** (delisted instruments, universe membership, `ts_known` for revisions) | optimistic backtests |

When they ship: the journal, budgeted MCP outputs and decision logs in **M2**; honest evaluation and the lifecycle in **M4**; the allocator, ramp, retirement, cost calibration and survivorship-free universes in **M4c, before any live capital**; the shadow fleet as soon as there are ≥ 2 candidates.

## 0. Unified architecture (read this first)
fta is **one architecture applied at every scale**: a laptop alone, a laptop plus a cloud server, or a multi-server cluster. Everything below is built from six concepts, organized into three planes, connected by five paths, and protected by a short list of invariants.

### 0.1 The picture
```
                              DOMAIN = one standalone server, or one cluster (one Raft, one vault, one CA)
 principals                  ┌────────────────────────────────────────────────────────────────────────────┐
 human ─ fta (CLI) ──┐       │  every node runs one ftad, split into three planes                         │
 AI ──── fta mcp ────┼─mTLS─►│ ┌──────────────── RESEARCH plane (elastic · append-only · mergeable) ────┐ │
 phone ─ approvals ──┘       │ │ catalog+SQL · lab · experiments · backtests · training · shadow fleet  │ │
                             │ │ journal + evidence · datasets · local lake (backfill)                  │ │
                             │ └───────────────────────────┬────────────────────────────────────────────┘ │
                             │        promotion request (hashes + evidence) │ the only bridge             │
                             │ ┌──────────────── CONTROL plane (Raft · linearizable · fail-closed) ─────┐ │
                             │ │ desired state · gates (re-verify) · approvals queue · lifecycle        │ │
                             │ │ allocator · risk limits · kill switch · vault policy · catalog · leases│ │
                             │ └───────────────────────────┬────────────────────────────────────────────┘ │
                             │        deployments + per-deployment capital limits                         │
                             │ ┌──────────────── TRADING plane (single-writer · fail-closed · priority) ─┐ │
                             │ │ live/paper agents · order managers · risk kernel · gateways · ledger    │ │
                             │ └────────────────────────────────────────────────────────────────────────┘ │
                             │  node classes: core (votes, trades) · worker (compute) · dev (laptop)      │
                             └──────────────────────────────┬─────────────────────────────────────────────┘
                     providers / brokers / exchanges ◄──────┘  (only via plugins and gateways)
```

### 0.2 Six concepts and two dimensions
| Concept | What it is | Lives in |
|---|---|---|
| **1. Artifact** | signed, content-addressed, immutable blob + manifest: agent, plugin, model, **dataset**, snapshot, checkpoint | catalog in the control plane; blobs replicated |
| **2. Workload** | a running instance of an artifact: an agent, a plugin or a job. Sandboxed, supervised, placed, failed over, metered | research plane (jobs, shadows) or trading plane (paper/live) |
| **3. Service** | a versioned protobuf interface, consumed via the local ftad and routed by `fta-svc`. **Stateless** (balanced) or **stateful** (singleton or sharded, event-sourced, with a durability class and a `memory`/`surrealdb` backend) | all planes |
| **4. Lease** | single-writer ownership with an epoch (fencing token), granted by Raft, moved on failover | control plane, for trading-plane owners |
| **5. Desired state** | everything declared (catalog, deployments, limits, gates, allocations, kill switch); controllers reconcile actual state toward it | control plane |
| **6. Strategy** | the business entity: a version lineage + **lifecycle stage** + append-only **evidence** + **allocation**. Gates, the ramp and retirement act on it | evidence in research; stage and allocation in control; deployments in trading |

- **Principal** (who acts): a human (CLI, phone) or an AI (MCP), with roles, budgets, provenance and plane permissions.
- **Mode** (what a workload is bound to): `train | backtest | shadow | paper | live`. **The same artifact runs in every mode**; only the backends behind its services change.

### 0.3 Three planes
| | Research | Control | Trading |
|---|---|---|---|
| Purpose | find and validate edges fast and honestly | decide what runs, with what capital, under which limits | execute safely |
| Consistency | append-only grow-only sets, merged across domains | linearizable (Raft) | linearizable per account (order log in Raft) |
| On failure | retry or reschedule (cheap) | fail closed (no quorum → no new leases or orders) | fail closed: halt, cancel or flatten per policy, reconcile |
| AI principals | **full autonomy** within budgets and holdout rules | **request only** (approvals queue) | **no direct access** (read-only views, halt) |
| Humans | full | approve, set limits, release kill switch | operate, halt, resume |
| Resources | `batch`/`interactive` slice, may be shed | small, always reserved | `live` slice, highest priority; `core` can be trading-only |

### 0.4 Five paths
| Path | Flow | Plane(s) |
|---|---|---|
| **Control** | principal → client → ftad API (auth, audit) → Raft → controllers on each node → supervisor and scheduler | control |
| **Data** | provider plugin → normalize → local lake (backfill on the developer's server) / feed arbitration → `Feed` → agents; peers serve history on request; datasets move as artifacts | research → trading (feeds) |
| **Order** | agent intent → order manager (account lease) → risk pipeline + kernel (incl. per-deployment limits) → **order-log commit on a majority** → rate permit → gateway (epoch check) → broker; fills → arbitrated listener → order log → agent + ledger | trading |
| **Research** | lab / experiment / run → signed evidence (trials counted) → gates (re-verified in the trading domain) → **promotion request** → human approval → lifecycle stage → allocator → per-deployment limits | research → control → trading |
| **Feedback** | fills, ledger and shadow results → cost calibration, ramp and retirement monitors, drift alerts, live-to-backtest replay, post-mortems → journal → new research | trading → control → research |

### 0.5 Where things run
- **Domain**: a standalone server (e.g. a laptop on its own) or a cluster. Each broker account trades in **exactly one** domain, and research evidence **merges across domains**.
- **Node classes**:
  - `core`: votes in Raft, holds leases, runs gateways, can be trading-only;
  - `worker`: compute, jobs, shadows;
  - `dev`: a developer laptop. It never votes, never holds cluster leases or keys, and is safe to turn off.
- **Deployment options** (README): A, a standalone laptop that trades live; B, live in the cloud with the laptop off (the target); A + B, split by account. Scaling goes from 1 server → 3 `core` servers for automatic failover → plus `worker` servers for compute.

### 0.6 Invariants (never broken; each has tests in §10)
1. **One writer per broker account**, by lease with fencing. Gateways reject stale epochs.
2. **No order reaches a broker before its intent is committed on a majority** (or to the local WAL on a standalone server).
3. **Agents never hold broker or provider keys and never open network sockets.** The server is their only gateway.
4. **The risk kernel is non-bypassable and has the last word.** Risk rules and the allocator can only **restrict**.
5. **Same artifact hash in every mode**, and every run is reproducible from its manifest (artifact, params, dataset, versions, seed). **Fast paths (T2, caches, memoization) are equivalence-checked against the canonical path (T3), and gate runs always use T3 fresh** (§15).
6. **No look-ahead**: data access is bounded by the clock in every mode; labels exist only in train mode.
7. **The holdout is readable only by gate runs**, and every trial is counted.
8. **Evidence is append-only**, signed by the executing node, and re-verified by hash in the trading domain before promotion.
9. **AIs never approve**: live promotion, capital increases above thresholds, risk limits, secrets and kill-switch release are human-only.
10. **Fail closed**: no quorum, a sealed vault, unknown kill-switch state or a stale feed means no new orders.
11. **Secrets never leave the vault in readable form**, except as short-lived leases to the workloads that are allowed them. Never to agents or `dev` nodes.

### 0.7 The code mirrors the architecture
| Architecture element | Pure logic (L1, sans-IO) | Runtime service (L4) |
|---|---|---|
| Artifacts and datasets | `fta-manifest` | `fta-registry` |
| Workloads | `fta-sched` | `fta-supervisor`, `fta-jobs`, `fta-plugin` |
| Services (stateless and stateful) | `fta-balance`, `fta-shard` | `fta-svc`, `fta-state` |
| Leases and desired state | `fta-lease` | `fta-cluster` |
| Strategy (lifecycle, evidence, allocation) | `fta-lifecycle`, `fta-eval`, `fta-alloc`, `fta-experiment`, `fta-gates` | `fta-research`, `fta-portfolio`, `fta-approvals` |
| Research plane | `fta-ta`, `fta-eval`, `fta-search` | `fta-catalog`, `fta-lab`, `fta-data`, `fta-debug`, `fta-cache`, `fta-runner` (T2 fast path) |
| Trading plane | `fta-oms`, `fta-risk`, `fta-feed`, `fta-simx` | `fta-exec`, `fta-data` (feeds); `fta-shm` (shared-memory data, L3) |
| Principals and secrets | — | `fta-auth`, `fta-vault` |

Every I/O dependency is an adapter behind a port, with a fake that passes the same contract suite. `fta-sim` runs whole domains deterministically.

### 0.8 Requirements → architecture
| Requirement | Delivered by |
|---|---|
| Agents are binaries, built locally, published to the network | Artifact → catalog → replicated blobs |
| Servers train, test and run agents live | Workload × Mode |
| Servers provide data, feeds and brokers | Services backed by plugin workloads; invariant 3 |
| Clients reach agents via servers | Control path → the agent's `Control` service |
| Load-balanced services, including broker access; stateful services | Stateless balancing + stateful shards under Leases |
| Failover | Lease expiry → epoch+1 → re-placement → replay + reconcile |
| Human or AI developers | Principal × plane permissions |
| Modular, extensible | Plugins are workloads or components implementing `fta.ext.*` |
| Compact messages | protobuf everywhere, Arrow for bulk data |
| Backfill on the developer's server, peers serve history | Data path + local lakes + dataset artifacts |
| Laptop standalone or cloud, laptop can be off | Domains + node classes + deployment options |
| Make money honestly, iterate fast | Strategy + research and feedback paths + invariants 5–9 |

---

## 1. The three roles
| Role | Binary | What it does | What it never does |
|---|---|---|---|
| **Server** | `ftad` (one per machine) | Hosts agents for **training, testing and live execution**. Provides **data, live feeds, broker access**, compute (CPU/GPU), a model store, TA, state and messaging. Owns broker keys, the order managers, risk, storage and audit. Clusters with other servers | Run strategy logic in its own process |
| **Agent** | any user-named binary (`ftagent-1`, `ftagent-2`) | Trading logic in a sandboxed process launched by ftad. It talks only to its local ftad, over a Unix socket, and submits orders as *intents* | Hold broker keys, open network sockets, bypass risk |
| **Client** | `fta` (CLI) for humans and `fta mcp` (MCP stdio server) for **AI developers and operators** | The full developer loop (scaffold, dev, test, train, publish, deploy to paper), plus control, messages and data queries. **Always goes through a server** | Talk to agents or brokers directly, or approve live trading (MCP) |

```
 fta / fta mcp ──gRPC (UDS local, mTLS remote)──► ftad A ◄══ cluster (QUIC+mTLS; libp2p optional) ══► ftad B
                                                   │  ▲                                                │  ▲
                                   per-instance UDS │  │ host protocol (gRPC)           per-instance UDS │  │
                                                   ▼  │                                                ▼  │
                                              ftagent-1, ftagent-2                                ftagent-3
```
- **Client → agent**: `fta agent call ftagent-3 status` goes from the client to ftad A, then over the cluster to ftad B, then to ftagent-3. Every hop is authorized and audited, and every hop carries a **trace ID**.
- **Agent → agent**: also routed by ftad. Agents never address each other directly.

**Inside ftad** (the NautilusTrader-style split, §12, mapped to modules in §8): data engine = `fta-data`; exec engine = `fta-exec` (order managers from `fta-oms` + `fta-risk`, plus the gateway runtime); cache = `fta-store`; message bus and service routing = `fta-svc`; supervision = `fta-supervisor`; jobs = `fta-jobs`; secrets = `fta-vault`; ledger = a projection in `fta-exec`/`fta-state`; research, evidence and shadow fleet = `fta-research`; allocator, ramp and retirement = `fta-portfolio`; lifecycle and gates = `fta-lifecycle` + `fta-gates` run by `fta-jobs`. Each is a **controller that reconciles desired state** (Raft) **against actual state**.

## What ships when (read the design with this in mind)
Every section is labelled **MVP** (Phase 1, M0–M4c: one server, live), **Phase 2** (cluster, shipped on triggers), or **Later**. Build only what the current milestone needs.
| Section | MVP (Phase 1) | Phase 2 | Later |
|---|---|---|---|
| §2.0 Transport | remote CLI over mTLS; standalone push (`--to`) | QUIC cluster transport, node classes | libp2p (NAT) |
| §2.1 Raft / desired state | single-node (local WAL + state) | cluster Raft group | multi-Raft shard groups |
| §2.2 Load-balanced services | — | `fta-svc` balancing, feed sharding | hedged reads, partition-split queries |
| §2.3 Leases and fencing | local | cluster leases, epochs, gateway fencing | — |
| §2.4 Broker access | in-process order manager + gateway | stateless distributed gateways | — |
| §2.5 Wire format | ✓ | — | — |
| §2.6 Stateful services | single-node `fta-state` (memory + SurrealDB, projections) | sharding, rebalancing | multi-Raft |
| §3 Agents (3.1–3.5) | ✓ (Rust SDK, DAG runner core) | — | Python SDK and full bundles (M6) |
| §3.6 Failover | restart + replay + reconcile | automatic failover | — |
| §4 Data (4.1–4.2) | ✓ (Coinbase, Kraken) | — | more providers |
| §4.3 Remote historical data | — | ✓ | — |
| §5 Trading core | ✓ (incl. ledger, kill switches) | — | exec algos (TWAP/VWAP), more brokers |
| §6 API, ops, security | ✓ (single-node vault, AI principals) | vault replication, rolling upgrades | external secret stores |
| §7 Extensibility | built-in + process tiers, WASM tier | plugin publishing | marketplace-style ecosystem |
| §8 Modules | 10 crates (ADR-0004) | splits on demand | — |
| §13 Research and lifecycle | ✓ (shadow fleet once ≥ 2 candidates) | — | — |
| §14 Planes and AI architecture | ✓ | — | — |
| §15 Performance | T1/T2/T3, caches, trading runtime | burst compute | — |

## Reference strategy: the yardstick for every milestone
One simple, well-understood strategy is carried through the whole pipeline. **A milestone is done when the reference strategy can go one step further with it.** It isn't expected to make money; it proves the platform works end to end.
- **`ref-trend`**: an EMA(20/50) crossover with an ATR(14) stop and volatility-targeted size, on **BTC-USD (Coinbase)**, 1-hour bars, long/flat.

| Milestone | What `ref-trend` must do |
|---|---|
| M2 | scaffold → `agent dev --watch` → backtest on the bundled dev dataset → run report + diff |
| M3 | backtest on real Coinbase data backfilled locally; the lab screens its signal |
| M4 | an experiment with trial accounting, scorecard and verdict; DAG-bundle version equals the native version; paper trading on live feeds |
| M4b | a meta-label model trained and evaluated without holdout leakage |
| M4c | **live with tiny capital** via the capital ramp, on the laptop and then on one cloud server with the laptop off |
| M5b | survives a forced failover with no duplicate orders |

## Scope rule: one server first
**One server must be able to do everything, from backfill to live trading, before any cluster work starts.**
- Phase 1 (M0–M4c) delivers a single `ftad` that does it all: data, agents, train, test, paper, live, secrets, ledger. All the distributed machinery sits behind ports (`Log`, `Transport`, `StateStore`) with single-node implementations.
- **Phase 2 (cluster) milestones each ship only when their trigger fires** (a real need, or a performance target missed in a benchmark). They are not done because they are on the list.

## Deployment options
| Option | Where live trading runs | Laptop off? | Best for |
|---|---|---|---|
| **A. Laptop standalone** | the laptop's own ftad (a full single server) | trading pauses: sleep hooks cancel or flatten per policy, broker-side cancel-on-disconnect is armed, and it reconciles on wake | getting started, small accounts, trading during your own hours |
| **B. Cloud** (target) | remote cloud servers | ✓ unaffected | 24/7 strategies, anything that must keep running |
| **A + B** | some accounts on the laptop, others in the cloud | per account | experimenting live on the laptop while production runs in the cloud |

Each broker account trades in **exactly one** domain, enforced by account fingerprinting (§2.0). Moving from A to B is a planned handover (`fta net join --migrate-live`).

## Target deployment: live in the cloud, the laptop can be off
**Live trading runs on remote servers in the cloud. The developer's laptop is only for development and control, and it can be turned off at any time without affecting trading.**
```
  laptop (dev node, optional)                        cloud (always on, e.g. a VM region near the broker)
 ┌──────────────────────────┐   QUIC + mTLS (outbound   ┌──────────── core-a ────────────┐
 │ fta / fta mcp (clients)  │   from the laptop; no      │ vault (KMS auto-unseal)        │
 │ local ftad: backfill,    │══ inbound ports needed ══► │ order managers · gateways      │
 │   inner loop, backtests  │                            │ live agents · ledger · lake    │
 └──────────────────────────┘                            └──────┬─────────────────────────┘
        turn off anytime ✓                                       │ Phase 2: core-b, core-c (or + witness) → automatic failover
```
- **Develop locally** (inner and research loops on the laptop's own ftad), then **push to the cloud**: `fta agent publish` / `fta data publish` copy the artifact, model and datasets to the cloud servers, and `fta secret put` stores broker keys **directly in the cloud vault**. They never touch the laptop's disk.
- **Deploy and approve from the laptop** (`fta --server cloud-a agent promote … --to live`). From then on, **nothing running in the cloud depends on the laptop**.
- **Laptop-independence preflight**: `deploy` and `promote` to paper/live **refuse** to proceed unless everything the deployment needs is held by non-`dev` servers: the artifact, model, datasets for warmup, config, secrets, the provider plugin, and backfill coverage for warmup (or a scheduled cloud backfill). `fta agent deploy --explain` lists anything that would only be found on a `dev` node.
- **Unattended restarts**: cloud `core` servers use the **`kms` (or `tpm2`) auto-unseal**, so a rebooted VM comes back, unseals, replays its order log, reconciles with the broker and resumes trading without a human (§6.6).
- **Reaching you while the laptop is off**:
  - alerts go to the **phone** (Telegram, Pushover/ntfy, email, webhook);
  - an **emergency halt** works from any device: `fta kill …` from another machine holding your client certificate, or a **signed kill link / chat command** (Telegram bot plugin) that requires 2FA. Halt and kill are allowed this way; *resume*, live approval and risk-limit changes still need the full interactive human-only path.
- **Networking**:
  - the laptop connects **outbound** to the cloud, so it needs no inbound ports and no NAT traversal;
  - cloud servers expose one QUIC/mTLS port, restricted by a firewall allow-list or a private network (WireGuard/Tailscale);
  - broker API keys can be **IP-whitelisted** to the cloud servers' static egress IPs.
- **Placement**: pick the cloud region close to the broker or exchange (lower latency). Raft voters stay in one region (§2.1). Backups go to that cloud's object storage.
- **How it scales**:
  - **Phase 1**: laptop + **one cloud server**. Live trading works and the laptop can be off, but there is no automatic failover; a crash means restart and reconcile, with nothing lost.
  - **Phase 2**: **3 cloud `core` servers** (or 2 + a witness), giving automatic failover in < 10 s.
  - Add cloud `worker` servers for heavy training and sweeps.

## Performance targets (initial; confirmed by CI benchmarks in M3–M4)
These targets decide when the optional machinery is worth building: multi-Raft, sharding, hedged reads and partition-split queries.
| Metric | Target |
|---|---|
| **Inner loop: edit → backtest result** (1 year × 1-minute bars, one instrument, simple agent) | **< 10 s** |
| **Time to first backtest** from install (template + bundled dev dataset) | **< 5 min** |
| Bar close → intent at the order manager (local agent) | p99 < 5 ms |
| Intent → broker request sent: single server, local WAL (group commit, io_uring) / cluster, pipelined Raft on a LAN | p99 < 2 ms / < 10 ms (§15.6) |
| Orders per account (sustained / burst) | 50/s / 200/s (above most broker limits) |
| Agents per server (normal latency class, 1-minute bars) | ≥ 200 |
| Live feed fan-out per server | ≥ 50k events/s |
| Backtest replay, simple Rust agent, barrier-paced | ≥ 1M bar events/s per job |
| Local query: 1 year of 1-minute bars for one instrument | < 300 ms |
| Failover takeover (Phase 2) | < 10 s; planned failover misses no bars |
| Shadow fleet capacity (simple agents, 1-minute bars) | ≥ 50 shadows per 8-core server |
| MCP result size (default budget) | ≤ 8k tokens per call; larger results paginated |
| Evidence merge after a laptop reconnects (1,000 runs) | < 5 s |
| Sweep throughput, T2 batch mode (1-minute bars, 1 year, simple agent, 8 cores) | ≥ 500 parameter sets/min (§15.1) |
| Feature-cache hit rate on a typical sweep / run-memoization hit latency | ≥ 90% / < 100 ms |
| Warm / cold first event (pinned dataset) | < 50 ms / < 2 s |
| CLI metadata command / MCP summary call | p95 < 100 ms / < 300 ms |
| Burst worker ready (pre-warmed) | < 3 min |
| Backfill pipeline overhead (beyond the provider's rate limit) | < 10% |

## Documents in this directory
Section numbers are global: `§2.4` means section 2.4 in `01-cluster.md`.
| File | Sections | Contents |
|---|---|---|
| [`01-cluster.md`](01-cluster.md) | §2 | Cluster: transport, Raft, services, leases, broker access, wire format, stateful services |
| [`02-agents.md`](02-agents.md) | §3 | Agents: artifacts, lifecycle, host protocol, SDKs, train/test/live, failover |
| [`03-data.md`](03-data.md) | §4 | Data: feeds, backfill pipeline, canonical model, datasets, remote data |
| [`04-trading.md`](04-trading.md) | §5 | Trading core: order manager, risk, kill switches, ledger, simulated exchange |
| [`05-operations-security.md`](05-operations-security.md) | §6 | API, observability, time, upgrades, developers (human/AI), secrets manager |
| [`06-extensibility.md`](06-extensibility.md) | §7 | Modular, extensible framework: plugin tiers, extension points |
| [`07-modules.md`](07-modules.md) | §8 | Modules: layering, crates, testing, build order |
| [`08-verification.md`](08-verification.md) | §10 | Verification per milestone |
| [`09-borrowed.md`](09-borrowed.md) | §12 | Ideas borrowed from existing trading architectures |
| [`10-research-lifecycle.md`](10-research-lifecycle.md) | §13 | Research methodology and strategy lifecycle: trial accounting, baselines, robustness, journal, decision logs, shadow fleet, allocator, capital ramp, retirement |
| [`11-ai-research-architecture.md`](11-ai-research-architecture.md) | §14 | Three planes (research / control / trading), AI-developer architecture: analytical catalog + budgeted SQL, experiments as code, signal lab, typed params, async jobs + sessions + approvals queue, time-travel debugging, multi-developer coordination |
| [`12-performance.md`](12-performance.md) | §15 | Performance architecture: research execution tiers (lab / in-process fast path + batch mode / canonical), zero-copy shared-memory data, content-addressed caches and run memoization, adaptive search with honest trial counts, elastic burst compute, isolated trading runtime with group commit, progressive results, profiling |
| [`ai-developer-guide.md`](ai-developer-guide.md) | — | The architecture an AI developer needs: planes, identity, needs → features (built vs planned), workflow, guarantees, connecting via MCP, honest limits |

