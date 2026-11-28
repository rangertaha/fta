<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 2. Cluster: server ↔ server
### 2.0 Transport
- **Transport trait** (`fta-net::Transport`): `request(peer, proto, bytes, deadline)`, `stream(peer, proto)`, `fetch_blob(hash)`, plus peer events.
- **First implementation: QUIC + mTLS (quinn)** with a **static member list from Raft**. Each node certificate is issued by the cluster CA at `fta net join`. This fits an owner/team network with known members.
- **libp2p implementation later** (M8), for NAT traversal (relay + DCUtR) and LAN discovery (mDNS). It plugs in behind the same trait, and nothing above the trait depends on libp2p-only features.
- An **in-memory sim transport** with fault injection (drop, delay, partition) is used for tests.
- **Node classes** (set at join time and changeable by an admin): **developer laptops are not servers like the others.**
  | Class | Runs | Raft | Leases / live trading | Broker keys | Typical machine |
  |---|---|---|---|---|---|
  | `core` | everything | **voter** | yes | yes (gateway role) | always-on servers (≥ 3, or 2 + a witness) |
  | `worker` | agents, jobs, plugins, data reads | learner | paper/live agents only if an admin allows it | only if it is an allowed gateway | always-on compute and GPU boxes |
  | `dev` | the developer's own backfill, local agents, jobs | none; a client of the core servers | **never for the cluster's accounts** | **never the cluster's keys** (only its own) | developer workstation or laptop |
  - Publishing from a `dev` node succeeds only after **≥ 2 `core`/`worker` servers** hold the blob, so artifacts and datasets don't disappear when a laptop goes offline.
  - `dev` nodes rank **lowest** when peers are chosen for remote data (§4.3), and their coverage is marked `intermittent`.
  - A compromised `dev` node can't reach the cluster's broker keys, leases or Raft.
- **Standalone mode: a laptop on its own is a full server and can trade live.**
  - A laptop ftad that hasn't joined a cluster (or has left it) is a **single-node `core`**: its own Raft of one, its own vault, its own leases. It can trade **its own broker accounts live**, under the same risk kernel, gates, human approval and ledger as any server.
  - The `dev` restrictions above apply only **while it is a member of a cluster**, and only to the **cluster's** accounts and keys.
  - **One account, one trading domain.** Each broker account is registered to exactly one domain: a standalone server, or a cluster. ftad fingerprints accounts (broker + account ID + key ID) and **refuses** to register an account that is already live in another known domain, and warns when it can't check. This prevents the laptop and the cloud from trading the same account at once.
  - **Joining a cluster with live deployments**: `fta net join` refuses while the laptop has live deployments, unless you choose either:
    - `--migrate-live`: hand the accounts and deployments over to the cluster's `core` servers with a planned handover (drain → order log + state → cloud resumes). The keys move into the cloud vault and are deleted locally; or
    - `--keep-standalone <account>`: keep that account trading on the laptop as its own domain, outside the cluster.
  - **Leaving**: `fta net leave` turns a `dev` node back into a standalone server. Cluster accounts never move to a laptop implicitly; that needs an explicit `fta agent move --to <laptop> --standalone` by a human admin.
- **Several instances on one machine** (development and testing; production is one ftad per machine):
  - `ftad --instance <name>` isolates everything per instance:
    - the data dir `~/.local/share/fta/<name>/` (lake, vault, Raft, blobs);
    - the client socket `$XDG_RUNTIME_DIR/fta/<name>/ftad.sock` and agent sockets under `/run/fta/<name>/`;
    - auto-assigned QUIC and metrics ports;
    - its own node identity.
    
    A systemd template `ftad@<name>.service` runs them as services. Clients choose one with `fta --instance b …` or `FTA_INSTANCE=b`.
  - **`fta dev cluster up 3 [--witness] [--classes core,core,worker] [--sim-broker] [--sim-feed]`** starts a local cluster in seconds: N instances, a throwaway test CA, joined automatically, with simulated brokers and feeds (or testnet). Then:
    - `fta dev cluster status|logs <n>|down [--wipe]`;
    - **chaos helpers** for trying failover by hand: `fta dev cluster kill b`, `restart b`, `partition a`, `heal`, `skew b +800ms`.
  - **Safety**: instances on the same host are tagged `same_host`. The scheduler doesn't count a same-host standby as real high availability (`fta cluster status` warns about it), and **live trading on a same-host multi-instance cluster is refused**; testnet and paper only.
  - The integration and chaos suites (§10) use exactly this mechanism, so what developers try by hand is what CI tests.
- **Laptop power events** (standalone live trading): the laptop can sleep, close its lid or lose Wi-Fi. A server in the cloud can't, so ftad handles these explicitly:
  - **Sleep and shutdown hooks**: a systemd-logind *delay inhibitor* gives ftad time to apply the deployment's `on_suspend` policy before the machine sleeps: `cancel` (cancel resting orders, the default), `flatten` (close positions) or `keep` (leave orders and positions, with an alert).
  - **Broker-side safety nets** where the venue offers them: cancel-on-disconnect, or dead-man "countdown cancel-all" (e.g. Binance futures `countdownCancelAll`, Deribit cancel-on-disconnect). ftad arms these, so orders are cancelled at the broker even if the laptop vanishes without warning (battery, crash).
  - **On wake**: reconnect → order-log replay → **broker reconcile** → warmup → resume. Resuming after a suspend longer than `max_resume_gap` (default 15 min) needs confirmation if the policy is `keep`.
  - `fta agent deploy … --account <live>` on a laptop shows a **one-time warning**: when the laptop is off, your positions are not managed (see the cloud deployment option).
- **Standalone remote server (Phase 1)**: before any clustering, a laptop can use a single cloud ftad as a **remote server**. `fta --server cloud-a …` works over mTLS, and `fta agent publish --to cloud-a` / `fta data publish --to cloud-a` push artifacts and datasets to it. The laptop's own ftad and the cloud ftad stay independent (no Raft between them). `fta net join` later turns them into a cluster without redeploying.
- **Membership**: `fta net init` (cluster CA, first voter), `fta net invite` → `fta net join <token>`, and `fta net revoke <node>`. Node keys live in `fta-secrets`.

### 2.1 Raft is the single source of truth (`fta-cluster`, openraft)
- A Raft group of voters (default 3; or 2 + a lightweight **witness**, `ftad --witness`) holds **all cluster metadata**:
  - members and node capabilities;
  - the **agent catalog** (published versions and signatures), deployments (desired state), jobs;
  - **leases and fencing tokens**, promotion gates, risk limits, the **global kill switch**;
  - the **per-account order write-ahead log** (§2.4).
- **Gossip carries only volatile data**: load reports (in-flight requests, CPU, queue depth, p50/p99), feed health and lag. Losing gossip degrades balancing, never correctness.
- **Each server's local SurrealDB (≥ 4.0, embedded, SurrealKV engine)** is a materialized cache and query store for cluster metadata, rebuilt from Raft plus blobs, and never authoritative for it. It is also the **state backend for the stateful services that choose `store = "surrealdb"`** (§2.6).
- **Blobs** (artifacts, models, state snapshots, checkpoints) are content-addressed and replicated (default factor 2), fetched by hash. Raft stores only their hashes.

### 2.2 Distributed, load-balanced server services (`fta-svc`)
An agent calls only its **local** ftad, which serves the request itself or forwards it to another server's instance.
| Service | Distribution |
|---|---|
| Historical **backfill** (provider → lake) | **Not distributed: runs on the developer's local server, into its own local lake** (§4) |
| Historical **reads** (`Data.*`) | Served from the local lake first. **If the local lake lacks the data, the request goes to a peer server that has it** (§4.3), routed by advertised coverage and load-balanced among holders. Pinned datasets also move as artifacts (§4.2) |
| TA compute (`Ta.Compute`) | Stateless, load-balanced |
| Models, artifacts, snapshots | Replicated blobs, nearest holder, local cache |
| Train/test jobs | Scheduled by capacity and data locality (§3.5) |
| Live feeds (`Feed.*`) | Instruments sharded across **ingest servers** by consistent hash, each with a **hot standby (A/B line arbitration**, §4) |
| **Broker gateway** | **Stateless, load-balanced** (§2.4) |
| Order manager + risk per account | **Stateful, sharded by account** (§2.6, durability `consensus`), spread across servers |
| Positions/portfolio, bar aggregation, online features, cross-account risk | **Stateful services** (§2.6) |
| Agent `State` | **Stateful service**, sharded by deployment, `replicated` durability, `surrealdb` store (§2.6), co-located with the agent |
| `Bus` routing | Local to the agent's server |

Balancing policies:
- `local_first`, the default;
- **power-of-two-choices on least outstanding requests** (latency EWMA) when spilling to other servers;
- `consistent_hash` for affinity;
- `weighted` for draining or for bigger servers.

Resilience and controls:
- Health checks, circuit breakers and outlier ejection; deadlines propagate on every call.
- **Retries go to another instance only for idempotent calls** (order rules: §2.4).
- **Admission control**: priority classes `live > paper > interactive > batch` (sweeps, research). Lower classes are shed first.
- Commands: `fta svc ls|instances|stats`, `fta svc drain <svc>@<server>`.

### 2.3 Leases, timing and fencing
- A broker account (and a non-trading singleton agent) is **leased to exactly one server**, with a monotonically increasing **fencing token (epoch)** stored in Raft.
- **Timing** (monotonic clocks, with skew bounded by §6.3):
  - the holder renews every **1 s**;
  - the holder **self-expires 3 s** after its last successful renewal: it stops sending to the broker and halts its agents;
  - Raft grants a new lease only **5 s + max_skew (0.5 s)** after the last renewal it recorded;
  - every broker request deadline is **≤ 1.5 s**, so a stale holder's in-flight calls are finished before the new holder starts.
- **Fencing is enforced outside the stale process**:
  - every order dispatch carries the epoch, and **gateways reject a stale epoch** against the epoch they learn from Raft;
  - a gateway that cannot reach a Raft majority **refuses order traffic**, while reads may continue;
  - the epoch is also embedded in `cl_ord_id` (§2.4), so stale-epoch orders are recognizable at reconcile.

### 2.4 Broker access: stateless gateways + a replicated order manager
```
 agent ─► local ftad ─► Order manager (account A; lease holder, epoch e)
                         1. risk kernel check
                         2. append intent to account WAL in Raft (majority ack)   ← before any broker call
                         3. take a rate-budget permit
                         4. dispatch(epoch e) ──► gateway@b|c|d (P2C, health) ──► broker API
 exec reports ◄── user-data listener (primary + hot standby) ◄── broker  [+ drop-copy reconcile]
```
- **Order manager per account** (`fta-oms` state machine, run by the `fta-exec` service): a deterministic state machine (sequencer pattern, §12) whose input log is the **account WAL in Raft**: intents, acks, exec reports, cancels.
  - **No order reaches a broker before its intent is committed on a majority**, so a failover never loses an order or reuses its sequence number.
  - Each order costs one Raft round trip of latency (~1–3 ms on a LAN), which is acceptable for this platform's latency class (not HFT).
- **`cl_ord_id`** = `base32(hash(account, epoch, seq))`, truncated to the venue's limit (e.g. 32 characters for Binance). It is deterministic, so a resend is recognized, and it encodes the epoch, so stale orders are identifiable.
- **Broker gateway** (the gateway runtime in `fta-exec`, hosting broker-connector plugins, §7): **stateless** signing and sending (REST/WS/FIX), running on many servers and load-balanced. It checks the epoch on every order call.
- **Retries**:
  - reads and cancels: retried on any gateway;
  - new orders: retried on another gateway only when the connector declares `idempotent_submit` (the broker enforces a unique client order ID, as Binance and Alpaca do). Otherwise the order manager first **queries the order by `cl_ord_id`** and resends only if the broker doesn't have it. Resends are marked as **possible duplicates** (FIX `PossDupFlag` semantics).
- **Rate-limit budget** is owned by the order manager, which issues permits to gateways. Per-IP limits benefit from spreading across gateways; per-account limits never do.
- **Fills**:
  - the primary and standby user-data listeners are deduplicated by `exec_id`;
  - a periodic **drop-copy-style reconcile** (an independent REST poll of orders, fills and positions) compares the result with the order manager's state and alerts on any break.
- **Credentials**: held by the secrets manager (§6.6) and **leased at runtime** only to the allowed gateway servers (`fta broker gateways set <account> b,c,d`), never to `dev` nodes. Live accounts can pin gateways to whitelisted source IPs.
  - **Keys with withdrawal permission are refused** at registration and re-checked daily.
  - Paper and live keys are checked against the matching endpoints.

### 2.5 Wire format: protobuf for messages, Arrow for bulk data
**Every message on every channel is protobuf**: host protocol, client API, cluster RPC, Raft log entries (account WAL, metadata), gossip load reports and the message bus. There is no JSON or CBOR on the wire; JSON is only a CLI/MCP rendering. The stack is `prost` + `tonic`, with schemas in `proto/` and **`buf lint` + `buf breaking`** in CI so the schemas evolve compatibly within each `v1`.

How messages are kept small:
- **Fixed-point integers, not strings or doubles**: prices and quantities are `sint64` in 1e-9 units, and timestamps are `int64` nanoseconds. Zigzag varints keep small values to 1–3 bytes.
- **Interned identifiers**: a stream announces `instrument_id ↔ uint32 handle` once (`StreamHeader`), and each later event carries the 1–2 byte handle instead of `"BTCUSDT.BINANCE"`. The same applies to account, deployment and topic IDs on hot paths.
- **Batched, delta-encoded market data**: feeds and replays send `TradeBatch` / `QuoteBatch` / `BarBatch` with **packed repeated `sint64` columns**:
  - `ts` as deltas from the previous event;
  - price as deltas in ticks;
  - quantities as-is.
  
  A batch is flushed every N events or T µs (live uses a small T, replay uses a large N).
- **Compression by channel**:
  - none on latency-sensitive live streams and order messages, which are already small;
  - **zstd** (gRPC message compression) on replay batches, history, gossip, Raft snapshots and blob transfer;
  - optional zstd **dictionaries** trained per message type for small repetitive messages over the WAN.
- **Bulk query results** (`Data.Query`, history, training datasets) use **Arrow IPC record batches (zstd)** inside a protobuf `bytes` envelope. They are columnar, native to DataFusion and zero-copy for Rust and Python agents, and much smaller and faster than row-wise protobuf for large tables.
- Defaults: no `string` fields on hot paths, `optional` only where presence matters, and enums instead of text codes.

Rough sizes for one trade (estimates, to be measured in M3 with a benchmark in CI):
| Encoding | Bytes per trade |
|---|---|
| JSON | ~120 |
| Protobuf, one message per trade | ~25–30 |
| Protobuf `TradeBatch`, delta + handles | ~6–10 |
| + zstd (replay/history) | ~3–5 |

Not chosen: FlatBuffers/Cap'n Proto, or SBE (FIX Simple Binary Encoding, used by exchanges for HFT). Their zero-copy decoding matters at µs latency, which this platform doesn't target. The `Codec` trait in `fta-proto` would let a hot path switch later if profiling shows a need.

### 2.6 Stateful services
**Services can keep state.** A stateful service is a first-class pattern that core modules, plugins and agents can all use. The framework handles ownership, durability, routing, failover and rebalancing. The author writes only a **deterministic state machine** (the same sans-IO shape as §8):
```rust
// fta-spi (public) — implemented by core, plugins (process/WASM) or agents
trait StatefulService {
    type Key; type Command; type Event; type Query; type Reply; type State: Snapshot;
    fn key(cmd: &Self::Command) -> Self::Key;                                       // routing key → shard
    fn decide(state: &Self::State, now: Nanos, cmd: Self::Command) -> Result<Vec<Self::Event>>;  // validate, no side effects
    fn apply(state: &mut Self::State, ev: &Self::Event);                            // pure state transition
    fn query(state: &Self::State, q: Self::Query) -> Self::Reply;                   // reads
    fn effects(ev: &Self::Event) -> Vec<Effect>;                                    // side effects run by the host *after* commit (e.g. send to gateway)
}
```
The model is event sourcing: commands are decided, events are committed, then state is applied and effects run. **Replaying the events rebuilds the state exactly**, which is how failover and migration work.

**Placement shapes**:
| Shape | Ownership | Examples |
|---|---|---|
| **Singleton** | One owner cluster-wide (a lease) | cross-account risk aggregator, global exposure, the scheduler leader |
| **Sharded by key** | `key → shard` (consistent hash over a fixed number of shards, default 256), **one owner per shard** (a lease per shard), shards spread across servers | order manager (key = account), positions and portfolio (account, portfolio), bar aggregator (instrument), online feature store (instrument × feature), agent `State` (deployment), a plugin's own state |
| **Stateless** | none; balanced (§2.2) | TA compute, history reads, gateways |

**Durability classes** (declared per service; the trade-off between safety and throughput):
| Class | Write is acknowledged when | Loss on owner crash | Use for |
|---|---|---|---|
| `consensus` | committed by a **Raft majority** | none | orders, fills, positions, risk limits |
| `replicated` | appended locally and acknowledged by **≥ 1 standby** (synchronous), plus snapshots | none unless both copies are lost | portfolio, agent state, online features |
| `snapshot` | in memory; snapshot to blobs every N s, plus a local log | up to N s, then rebuilt from upstream (e.g. feeds) | bar aggregation, caches, derived analytics |
| `ephemeral` | in memory only | everything; rebuilt from sources | dedupe windows, session caches |
| **`projection`** | never written directly; **derived by replaying another service's committed log** (e.g. the account order log) | nothing; rebuilt from the source log + snapshot | **positions, portfolio, ledger** (CQRS read models of the order log) |

**State backends (chosen per service)**: durability (above) and storage are independent choices.
| Backend | What it is | Use when | Services using it |
|---|---|---|---|
| `memory` (default) | The pure in-memory `State` from the state machine, plus a binary snapshot to blobs | small, hot, latency-critical state; access only by key | **order manager** (per account), feed arbitration, bar aggregation, dedupe windows, rate budgets |
| **`surrealdb`** | **SurrealDB ≥ 4.0**, embedded in ftad with the SurrealKV on-disk engine (or the in-memory engine for `snapshot`/`ephemeral`). One namespace per service, one database per shard | large or **queryable** state: ad-hoc SurrealQL queries, secondary indexes, **graph relations**, **live queries** (change streams) | **positions and portfolio** (fund → portfolio → sleeve → account → position as a graph), **agent `State`**, run results and reports, model-registry metadata, principals and budgets, audit log query store |

How the `surrealdb` backend works:
- **Replication stays in `fta-state`**: each shard's committed event log (Raft shard group for `consensus`, the replicated log for `replicated`) is **applied into SurrealDB** on the owner and on every standby or follower. SurrealDB is the state machine's storage, not its replication protocol. This keeps leases, epochs, fencing and failover uniform across both backends.
- **The state machine stays pure**: with this backend, `apply` returns **mutations as data** (`Upsert{table, id, record}`, `Delete`, `Relate{from, edge, to}`) instead of changing an in-memory struct. The host commits the mutations **together with the applied log index in one SurrealDB transaction**, so a crash can never apply an event twice or skip one.
- **Reads**:
  - `query` can be typed, or **SurrealQL** restricted to the shard's database;
  - `strong` reads run on the owner;
  - `bounded` reads run on a replica's SurrealDB whose applied index is fresh enough.
- **Live queries** (`LIVE SELECT`) become **change streams**: clients, MCP and agents can watch positions or agent state through the `Watch` API, routed like any service.
- **Snapshots**: an export of the shard's database to a content-addressed blob, plus the applied index. A new owner imports the latest snapshot and replays the log after it.
- **Version policy**: `surrealdb` crate `>= 4.0, < 5` in `[workspace.dependencies]`. ftad checks the embedded engine version at startup and refuses anything below 4.0. 4.x datastores are created fresh; there is no migration from 3.x, since this is a new project.
- **Risk management for a new major version**: SurrealDB 4.0 shipped in November 2026.
  - Before M1, **verify** the official release notes and that a 4.x `surrealdb` crate exists on crates.io with the SurrealKV engine for embedded use.
  - Pin a **minor version**. Every upgrade must pass the `StateStore` contract suite plus the crash-during-apply tests.
  - **Order-critical state never depends on it**: the order manager uses `memory` and Raft.
  - Everything stored in SurrealDB can be rebuilt from logs, so the `memory` backend (or another adapter) can replace it.
- Plugins and agents can choose the backend in their service manifest (`store = "surrealdb"`), and `fta svc query <svc> --shard n "SELECT …"` runs ad-hoc SurrealQL (read-only, audited).

**Raft groups: one group first, multi-Raft later.** Initially a **single Raft group** holds the metadata *and* the `consensus`-class logs, including the per-account order logs (§2.1). Shard groups (multi-Raft, as in CockroachDB and TiKV: 16–64 groups each holding a range of shards, which openraft supports) are added **only when the performance targets (README.md) show the single group limiting commit latency or throughput**. The `Log` port hides the difference, so services don't change.

**Routing and consistency**:
- `fta-svc` routes a command by `key → shard → current owner`, taken from the metadata group's shard map and cached locally.
- A request that reaches a non-owner gets **`Redirect{owner, epoch}`**, and the cache refreshes.
- **Per-key ordering** is guaranteed: one owner, commands applied in log order.
- **Reads**:
  - `strong`: served by the owner, after its last committed index;
  - `bounded(staleness)`: served by a standby or follower replica whose lag is below the bound. This is how position reads scale out (§2.4).
- **Idempotency**: every command carries a `command_id`, and the owner deduplicates within a window, so client retries are safe.

**Failover and rebalancing**:
- These are the **same mechanism as agents** (§3.6). The shard's lease expires (or is handed over in a planned move), the new owner gets epoch + 1, replays from the last snapshot plus the log, and only then accepts commands.
- **Effects carry the epoch**, and receivers (for example gateways) reject stale epochs.
- **Rebalancing** moves shards by planned handover: a short pause per shard, with no data loss. It is triggered by server join, drain or load skew, and the owner map's version increases with each move.
- **Co-location**: shards with the same key affinity (an account's order manager, its positions, and the agents trading it) are placed together to avoid network hops (`affinity = "account"`).

**Declared like any other service** (plugin or agent manifest):
```toml
[[service]]
implements = "x.acme.portfolio.v1"
state      = { shape = "sharded", key = "portfolio_id", shards = 256, durability = "replicated", standby = 1, store = "surrealdb" }
reads      = "bounded(500ms)"
affinity   = "account"
```
Commands: `fta svc shards <svc>` (owner, epoch, lag, size per shard), `fta svc rebalance <svc>`, `fta svc snapshot <svc> [--shard n]`.

**In backtest and train modes**, every stateful service runs **in-process on the `memory` backend**, driven by the simulated clock. This keeps runs deterministic and fast, with no Raft and no SurrealDB. The same state machine code runs in all modes, and a test checks that the `memory` and `surrealdb` backends produce identical state for the same event log.

**How existing parts become instances of this one pattern**:
- the order manager = sharded by account, `consensus`, `memory` store;
- positions, portfolio and ledger = **projections of the account order log** (sharded by account, `projection`, `surrealdb` store). There is **one source of truth**, the order log, so positions can't drift from orders;
- agent `State` = sharded by deployment, `replicated`, `surrealdb` store;
- each server's lake has exactly one writer, the server itself, so no lease is needed; durability is provided by Delta;
- feed arbitration state = `ephemeral`;
- the scheduler = singleton.
