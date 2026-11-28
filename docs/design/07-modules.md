<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 8. Modules: logical, independently testable, easy to create
### 8.0 Start with 11 crates (ADR-0004)
The modules below are **logical modules**. **Implementation starts with 11 crates**, and each logical module is a Rust module (`mod`) inside one of them, with the same layering (checked at module level by `cargo xtask layers`). A module becomes its own crate only when it crosses a license boundary, needs heavy-dependency isolation, is published separately, or needs it for compile time or test isolation.
| Crate | License | Contains (logical modules) |
|---|---|---|
| `fta-core` | MIT | L0 types (ids, fixed-point, time, market data, orders, errors) |
| `fta-proto` | MIT | protobuf schemas + codecs (batch/delta, interning, Arrow envelope) |
| `fta-ta` | MIT | indicators (batch + incremental). Separate because agents need it and it must stay MIT |
| `fta-spi` | MIT | **L2 ports** (internal port traits: `Clock`, `BlobStore`, `KvStore`, …) + the public extension contracts (§7.2) |
| `fta-rpc` | MIT | **adapter layer**: gRPC client/server stubs (tonic), the Unix-socket transport, standard instance paths (ADR-0004 amendment 2) |
| `fta-agent` | MIT | **sdk layer**: Rust SDK, conformance kit, DAG/bundle runner core (agents depend on it) |
| `fta-testkit` | MIT | fakes, port contract suites, synthetic market generators |
| `fta-engine` | AGPL | **all other L1 logic**: `oms`, `risk`, `simx`, `lease`, `feed`, `sched`, `gates`, `balance`, `manifest`, `shard`, `eval`, `alloc`, `lifecycle`, `experiment`, `search` (sans-IO; uses no ports) |
| `fta-server` | AGPL | `ftad`: L3 adapters (feature-gated: `surreal`, `lake`, `raft`, `quic`, `wasm`, `shm`), L4 services, L5 API and host protocol |
| `fta-cli` | AGPL | `fta` CLI + `fta mcp` |
| `xtask` | MIT | `new`, `new-plugin`, `layers`, `affected`, `dst` |

**License rule (ADR-0002)**: MIT crates never depend on AGPL crates, and CI checks this. `fta-sim` begins as a test module of `fta-server`.

### 8.1 Principles
1. **Ports and adapters (hexagonal).** Domain logic never does I/O. It talks to **ports** (traits such as `Clock`, `Log`, `KvStore`, `BlobStore`, `Transport`, `ProcessRunner`, `BrokerGateway`, `FeedSource`, `Lake`, `SecretStore`). **Adapters** implement the ports, and only `fta-server` wires real adapters in.
2. **Sans-IO state machines for everything critical**: the order manager, risk, leases, feed arbitration, the scheduler, gates, balancing and supervision policy. They share one shape:
   ```rust
   fn handle(&mut self, now: Nanos, input: Input) -> SmallVec<[Output; 4]>   // no tokio, no clock, no network
   ```
   They are trivially unit-tested and property-tested, deterministic, and replayable from a log (§2.4).
3. **One responsibility per crate.** Each crate has a `README.md` stating its **contract** (purpose, public API, invariants, ports used), and `cargo test -p <crate>` passes on its own in < 30 s.
4. **Strict layering.** A crate may depend only on **lower** layers. Cycles and upward edges are rejected by `cargo xtask layers` in CI. Heavy dependencies (datafusion, wasmtime, openraft, quinn, surrealdb) are confined to **adapter** crates, so domain crates compile in seconds.
5. **A fake for every port, kept honest.** `fta-testkit` provides a fake for each port. Each port has a **reusable contract test suite** (`fta_testkit::contract::<port>::run(impl)`) that **both the real adapter and the fake must pass**.
6. **Whole-system deterministic simulation.** `fta-sim` runs N ftad cores, agents, brokers and feeds in one process on the sim transport and fake clock, with seeded fault injection (FoundationDB / TigerBeetle-style DST). A failing seed is replayed exactly.
7. **Creating a module is one command.** `cargo xtask new <name> --layer domain|port|adapter|service|api|app` generates:
   - `Cargo.toml` (workspace deps, layer tag in `[package.metadata.fta]`);
   - `src/lib.rs` (the state machine or port skeleton);
   - a `README.md` contract template;
   - `tests/` (unit, a proptest skeleton, a contract-test hook);
   - a registration entry for the layer check.
   
   `cargo xtask new-plugin --kind broker|provider|indicator|risk|...` does the same for plugins (§7).

### 8.2 Layers and modules
```
 L6 apps      fta-server   fta-cli (CLI + MCP)   fta-agent (SDK)
 L5 api       fta-api   fta-host
 L4 services  fta-cluster fta-state fta-vault fta-exec fta-data fta-registry fta-jobs fta-supervisor fta-svc fta-plugin fta-auth
              fta-research fta-portfolio fta-catalog fta-lab fta-debug fta-approvals fta-cache fta-runner
 L3 adapters  fta-shm fta-raft fta-net-quic fta-store fta-blob fta-lake fta-secrets fta-sandbox fta-wasm fta-telemetry
 L2 ports     fta-ports (internal)   fta-spi (public extension contracts)
 L1 domain    fta-ta fta-oms fta-risk fta-simx fta-lease fta-feed fta-sched fta-gates fta-balance fta-manifest fta-shard
              fta-eval fta-alloc fta-lifecycle fta-experiment fta-search
 L0 base      fta-core   fta-proto
 test         fta-testkit (dev-dep only)   fta-sim (DST harness)   xtask
```

| Module | Layer | Responsibility (one) | Depends on | How it is tested |
|---|---|---|---|---|
| `fta-core` | L0 | IDs, fixed-point `Price/Qty`, `Nanos`, instruments, bars/trades/quotes, orders/exec reports, errors | — | unit + proptest (fixed-point arithmetic, parsing round-trips) |
| `fta-proto` | L0 | protobuf schemas + codegen; batch/delta codecs, interning, Arrow IPC envelope | core | round-trip proptest, golden bytes, size benchmark, `buf breaking` |
| `fta-ta` | L1 | indicators, batch + incremental | core | proptest: batch == incremental; golden values vs a reference (TA-Lib) |
| `fta-oms` | L1 | per-account order state machine: seq, `cl_ord_id`, FIX lifecycle, contingent orders, reconcile/adopt logic | core | unit + proptest over random event sequences; **replay equivalence**; mutation testing |
| `fta-risk` | L1 | risk kernel + ordered rule pipeline; the restrict-only invariant | core | table tests per rule; proptest "never enlarges"; mutation testing |
| `fta-simx` | L1 | simulated exchange: matching, fill/fee/slippage/latency/queue models | core | golden scenarios; determinism proptest |
| `fta-lease` | L1 | lease/epoch/fencing rules and timing (self-expiry, grant delay, skew exclusion) | core | proptest over clock-skew and partition schedules: *at most one valid epoch* |
| `fta-feed` | L1 | A/B arbitration, gap detection, conflation, staleness | core | proptest: no gaps, no duplicates under random loss and reordering |
| `fta-sched` | L1 | placement and job scheduling: hard constraints, then scoring; admission classes | core | table tests; proptest: constraints never violated |
| `fta-gates` | L1 | promotion-gate evaluation: windows/embargo, thresholds, determinism diff, lookahead verdicts | core | table tests with crafted run manifests |
| `fta-balance` | L1 | P2C/EWMA, circuit breaker, outlier ejection, retry budget | core | proptest + deterministic load scenarios |
| `fta-shard` | L1 | shard map, key hashing, owner assignment, rebalancing plans, redirect logic, command dedupe window | core | proptest: every shard has exactly one owner per map version; minimal moves on join and leave |
| `fta-eval` | L1 | metrics (Sharpe, Sortino, Calmar, CVaR, drawdown duration, …), **trial accounting → DSR/PBO**, baselines and permutation/null tests, the robustness scorecard, cost sensitivity, capacity estimates | core | golden metric values against reference implementations; proptest on invariants; known-null datasets must produce *no edge* |
| `fta-alloc` | L1 | allocation methods (risk parity, HRP, vol targeting, capped Kelly), marginal contribution, correlation-spike detection, capital-ramp steps | core | proptest: weights within caps and summing correctly; allocation can only restrict below kernel limits |
| `fta-lifecycle` | L1 | strategy lifecycle state machine (hypothesis → retired), retirement-rule evaluation | core, gates | table tests of every transition; retirement rules fire on crafted series |
| `fta-manifest` | L1 | `agent.toml`/`plugin.toml` parsing, validation, signature verification | core | golden valid/invalid manifests; signature vectors |
| `fta-ports` | L2 | internal port traits: `Clock`, `Log`, `KvStore`, `StateStore`, `BlobStore`, `Transport`, `ProcessRunner`, `BrokerGateway`, `FeedSource`, `Lake`, `SecretStore`, `Notifier` | core, proto | — (traits only; contract suites live in testkit) |
| `fta-spi` | L2 | **public**, semver-stable extension contracts (§7.2) | core, proto | conformance suites per extension point |
| `fta-raft` | L3 | `Log` + `KvStore` ports on openraft | ports | port contract suite; Jepsen-style partition tests in `fta-sim` |
| `fta-net-quic` | L3 | `Transport` on quinn + mTLS | ports | contract suite on loopback; TLS rejection tests |
| `fta-store` | L3 | **SurrealDB ≥ 4.0** adapter (embedded SurrealKV / in-memory): `StateStore` port (mutations + applied index in one transaction, snapshot export/import, live queries) and the metadata cache | ports | `StateStore` contract suite (also passed by the in-memory backend); crash-during-apply tests; version-gate test |
| `fta-blob` | L3 | content-addressed blob store (fs, S3) | ports | contract suite (fs; S3 via MinIO in a CI service) |
| `fta-lake` | L3 | `Lake` on Delta + DataFusion; single-writer commits; pinned versions | ports | contract suite; time-travel and as-of tests |
| `fta-secrets` | L3 | crypto + seal backends (Shamir, TPM2, KMS, Vault transit, passphrase), `Secret<T>` (zeroize, mlock), storage adapters for external managers | ports | contract suite; known-answer crypto vectors; a seal/unseal round-trip; a redaction lint |
| `fta-shm` | L3 | shared-memory Arrow transport (`memfd` replay segments, single-writer/multi-reader live ring with per-reader cursors and conflation) | ports | zero-copy reads; a slow reader never blocks the writer; contents equal the gRPC path |
| `fta-sandbox` | L3 | `ProcessRunner`: systemd transient units / direct spawn, cgroups, socket binding | ports | contract suite; Linux-only sandbox escape tests (no network, no write outside the state dir) |
| `fta-wasm` | L3 | wasmtime host for WIT extensions (fuel, limits, capabilities) | ports, spi | host tests with fixture components |
| `fta-telemetry` | L3 | OTel tracing, Prometheus metrics, alert sinks | ports | exporter tests against an in-memory collector |
| `fta-cluster` | L4 | membership, metadata, catalog, leases service (wraps `fta-lease` over the `Log` port) | lease, ports | with fake `Log`/`Transport`; DST in `fta-sim` |
| `fta-state` | L4 | **stateful-service host**: runs `StatefulService` impls; event log per durability class (multi-Raft shard groups, replicated log, snapshots), replay, effects after commit, strong and bounded reads, migration | shard, lease, ports, spi | a generic test suite any `StatefulService` must pass (replay equivalence, dedupe, failover with no lost committed events); DST in `fta-sim` |
| `fta-exec` | L4 | order-manager service (oms + risk + lease over the account WAL), gateway runtime (epoch check, rate permits), fill listeners, reconcile | oms, risk, lease, ports, spi | with `FakeBroker` (scriptable venue: idempotency on/off, latency, errors, duplicate fills) |
| `fta-data` | L4 | feed manager (uses `fta-feed`), history/query service, recording | feed, ports, spi | with `FakeFeed` (sequence gaps, A/B lines) and an in-memory `Lake` |
| `fta-registry` | L4 | artifacts, models, snapshots, model stages, provenance | manifest, ports | with an in-memory blob store/log |
| `fta-jobs` | L4 | job queue, run manifests, checkpoints, gate orchestration | sched, gates, ports | with a fake runner and clock |
| `fta-supervisor` | L4 | agent/plugin instance lifecycle, OTP-style restart policy, dead-man switch | ports | with a fake `ProcessRunner`; restart-intensity tests |
| `fta-svc` | L4 | service routing: instances, load reports, admission (uses `fta-balance`) | balance, ports | with a fake transport and synthetic load |
| `fta-plugin` | L4 | plugin host: built-in registry, wasm tier (via a `fta-wasm` port), process tier (via supervisor), capabilities, hot swap | spi, manifest, ports | example plugins per tier; capability-denial tests |
| `fta-search` | L1 | adaptive search (grid, random, successive halving/Hyperband, TPE), early-stopping rules, effective-trial estimation | core | convergence on synthetic objectives; every evaluated point reported as a trial |
| `fta-experiment` | L1 | experiment spec parsing and validation, parameter-space expansion, cost estimation, verdict evaluation against `[success]`, spec versioning | core, eval | golden specs; expansion counts; verdicts on crafted results; a spec change creates a linked version |
| `fta-catalog` | L4 | the single DataFusion catalog (md/ref/derived/runs/decisions/shadow/ledger/live/research views), budgeted SQL with cost estimation, pagination, holdout-aware planning, federation | data, ports | budget refusal; holdout refusal; replica-only views for live/ledger; federation with pushdown |
| `fta-cache` | L4 | content-addressed caches: hot Arrow data tier (NVMe + RAM), feature cache, run memoization, query result cache, materialized summaries; quotas, LRU, cross-server fetch by hash | ports, registry | a key changes when any input hash changes; recalibration invalidates; gate runs bypass the cache |
| `fta-runner` | L4 | T2 fast path: in-process DAG/WASM runner and native **batch mode** orchestration; equivalence sampling against T3 | jobs, cache, shm, ports | sampled T2 == T3 fills; batch mode == individual runs |
| `fta-lab` | L4 | vectorized signal research (IC, quantile returns, decay, turnover, regimes), trial counting, `lab export --as-dag` | catalog, eval, ta | lab values == exported agent values (parity); lab evals counted as trials |
| `fta-debug` | L4 | time-travel replay to a timestamp, stepping, breakpoints, first-divergence search | jobs, state, ports | replay to T equals the recorded state; divergence found at the first differing event |
| `fta-approvals` | L4 | control-plane approvals queue, decision briefs from evidence, signed mobile approvals with 2FA, expiry, notifications | auth, research, state | an AI can file but never approve; expiry; brief contents complete |
| `fta-research` | L4 | research journal (questions, experiments, conclusions, search), trial counting per question, decision-log store and queries, explain tools, compact/paginated MCP views, shadow fleet orchestration | eval, lifecycle, state, ports | with fakes; *a deleted run still counts as a trial*; budgeted outputs stay under the size limit |
| `fta-portfolio` | L4 | allocator service per fund/portfolio, capital ramp, retirement enforcement, cost calibration from fills (`simx calibrate`) | alloc, lifecycle, eval, state, ports | with a fake ledger, fills and shadows; ramp up and down scenarios |
| `fta-auth` | L4 | principals (human/AI), roles, budgets, human-only flags, audit | ports | table tests on the permission matrix; MCP-exclusion tests |
| `fta-vault` | L4 | **secrets manager**: a `consensus` stateful service for encrypted secrets, path policies, runtime leases with TTL, rotation, the CA and node certs, audit | state, secrets, auth, ports | policy matrix tables; lease expiry and revocation; rotation overlap; *a sealed node serves nothing*; *no secret ever reaches an agent or a `dev` node* (property test) |
| `fta-api` | L5 | op definitions → gRPC services, CLI commands, MCP tools; parity check | proto, services (as traits) | parity test; snapshot tests of generated CLI help and MCP schemas |
| `fta-host` | L5 | host-protocol server for agents (mode binding, barriers, clock-bounded data) | proto, services (as traits) | agent conformance kit run against it with fake services |
| `fta-server` | L6 | `ftad`: config → wiring of real adapters into services. **No logic** | everything | multi-process e2e |
| `fta-cli` | L6 | `fta` CLI + `fta mcp` (thin client) | api (client side), proto | e2e against a test ftad |
| `fta-agent` | L6 | Rust agent SDK, LEAN-style framework, `.ftab` runner, conformance kit | core, proto, ta | conformance kit; examples |
| `fta-testkit` | test | a fake per port, contract suites, builders, fixtures, proptest strategies | ports, spi, core | self-tested: fakes pass the contract suites |
| `fta-sim` | test | DST harness (uses the in-memory `StateStore`/`Log` fakes, which pass the same contract suites; real SurrealDB/openraft get separate integration and crash tests): N server cores + agents + `FakeBroker` + `FakeFeed` on sim transport and clock, with seeded faults | L1–L4, testkit | seeded scenario suite; nightly long runs; failing seeds become regression tests |

Outside `crates/`:
- `plugins/`: first-party plugins depending only on `fta-spi` + `fta-core`;
- `examples/`: agents and out-of-tree plugins, built in a separate workspace;
- `proto/`, `wit/`, `sdk/python/`;
- `xtask/`: `new`, `new-plugin`, `layers`, `affected`, `dst`.

### 8.3 Enforced rules (CI)
- **Layering** (`cargo xtask layers`, reading `[package.metadata.fta] layer`):
  - no upward edges;
  - L1 crates may not depend on `tokio`, any network/storage crate, or `std::time::SystemTime`/`Instant` (a clippy `disallowed-methods` list);
  - services (L4) depend on **ports**, never on adapters;
  - only L6 wires adapters;
  - `fta-agent` stays at `core + proto + ta`;
  - plugins use only `fta-spi` + `fta-core`.
- **Per-crate gates**:
  - `cargo test -p <crate>` passes standalone;
  - L1 line coverage ≥ 90%;
  - **cargo-mutants** weekly on `fta-oms`, `fta-risk` and `fta-lease`;
  - `cargo-deny` (licenses, advisories), `cargo-udeps`, and public API diffs on `fta-spi`/`fta-agent` (`cargo-semver-checks`).
- **Fast feedback**: `cargo nextest` with `xtask affected` (only changed crates and their dependents) on PRs, and the full suite plus nightly DST on `main`.

### 8.4 Build order (each step produces testable modules)
1. `fta-core`, `fta-proto`, `fta-ports`, `fta-testkit` (fakes + contract suites), `xtask`.
2. Pure domain crates, in parallel: `fta-ta`, `fta-oms`, `fta-risk`, `fta-simx`, `fta-lease`, `fta-feed`, `fta-sched`, `fta-gates`, `fta-balance`, `fta-manifest`. These are fully testable before any I/O exists.
3. Adapters, each proven against its port contract suite.
4. Services, tested with fakes, then in `fta-sim`.
5. `fta-api`/`fta-host`, then the L6 apps and e2e tests.

This order maps onto the milestones in §9. For example, M4 needs `fta-oms`, `fta-risk` and `fta-simx` from step 2, plus `fta-exec` and `fta-jobs` from step 4.
