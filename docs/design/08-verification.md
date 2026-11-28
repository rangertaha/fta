<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 10. Verification

**Invariant coverage** (§0.6): each invariant has property or chaos tests, and CI fails if any invariant has no test tagged with it (`#[invariant(N)]`).
| # | Invariant | Tested by |
|---|---|---|
| 1 | One writer per account | M5b chaos suite (partitions, kills), the `fta-lease` property test *at most one valid epoch*, gateway stale-epoch rejection |
| 2 | Majority commit before broker | M5b property test *every broker order has a committed WAL intent*; M4c single-server kill -9 test |
| 3 | Agents hold no keys or sockets | M2 sandbox test (no TCP); M1 vault property test (no secret reaches an agent) |
| 4 | The kernel has the last word; rules and allocator only restrict | the `fta-risk` proptest *never enlarges*; the WASM risk-rule test; allocator limits test |
| 5 | Same artifact everywhere, reproducible | determinism gate (double runs); local vs remote dataset-hash test; `fta rerun` |
| 6 | No look-ahead | clock-bounded `Data` test; the lookahead check on a planted strategy; labels unavailable outside train |
| 7 | Holdout gate-only; every trial counted | M4b holdout tests; trial accounting (a deleted run still counts); lab evals counted; merge count exact |
| 8 | Evidence append-only, signed, re-verified | evidence merge test; a laptop-only evidence refusal; signature verification |
| 9 | AIs never approve | plane-permission tests; MCP exclusion of human-only ops; an AI can file but not approve |
| 10 | Fail closed | no quorum → no orders; sealed vault → no leases; stale feed blocks orders; kill switch with no majority |
| 11 | Secrets stay in the vault | ciphertext-only scan; redaction lint; never to `dev` nodes or agents |

- **Every milestone**: `cargo fmt --check`, `clippy -D warnings` and `cargo test --workspace`.
- **M1 secrets manager**:
  - secrets are stored only as ciphertext (checked by scanning the Raft log, snapshots and backups);
  - a sealed ftad serves no secret and takes no lease;
  - an agent process never receives a broker or provider secret (property test over the host protocol);
  - an AI principal can't read a secret value, and `fta secret get` of a broker key is absent from MCP;
  - no secret value appears in logs or traces (redaction test + lint);
  - a lease expires after its TTL, and revocation takes effect at the holder's next renewal;
  - rotation with dual-key overlap misses no orders.
- **Standalone laptop live** (M4c):
  - a laptop ftad with no cluster trades a testnet account live;
  - suspending the laptop runs the `on_suspend` policy before sleep, and the broker-side cancel-on-disconnect cancels the orders when the network drops without warning;
  - on wake it replays and reconciles before resuming;
  - registering the same account on a second domain is refused;
  - `fta net join` with live deployments is refused without `--migrate-live` or `--keep-standalone`, and `--migrate-live` hands over with no duplicate or missed orders.
- **Laptop-off test** (M4c with one cloud server; repeated in M5b with three):
  1. develop and backtest on the laptop, push to the cloud server, store broker keys in the cloud vault, deploy to paper (or testnet live);
  2. **power off the laptop** for 24 h. Trading, alerts (phone), reconcile and the ledger continue;
  3. reboot the cloud VM: it **auto-unseals via KMS**, replays its order log, reconciles and resumes with no duplicate orders;
  4. a halt sent from a phone stops trading, and resume from the phone is refused;
  5. a deploy whose dataset or model exists only on the laptop is **refused by the preflight** check.
- **Research methodology** (M4 onward):
  - **trial accounting**: 400 random-parameter variants of a no-edge strategy on a synthetic random walk. The best raw Sharpe looks good, but its DSR fails the gate. A deleted run still counts;
  - **null test**: a strategy that is just long in a rising synthetic market fails against the same-exposure random-entry baseline;
  - **robustness**: a strategy tuned to one spike in parameter space fails the stability surface, and a plateau passes;
  - **costs**: calibration from recorded paper fills changes simulated slippage, and reports record the calibration version. An edge that vanishes at 1.5× costs is flagged;
  - **journal**: a new question similar to a refuted one returns the refuted history via MCP search;
  - **compact outputs**: every MCP result stays under its size budget, with pagination;
  - **decision logs** explain each trade;
  - **shadow fleet**: 20 candidates in shadow on one server stay within resource limits, and none sends an order;
  - **allocator**: weights stay within caps; adding a strategy highly correlated with a live one gets a small allocation; a correlation spike cuts exposure;
  - **capital ramp**: live results outside the Monte Carlo band step capital down automatically, while scale-up above the threshold needs a human;
  - **retirement**: a crafted live series breaching 1.5× the backtest maximum drawdown retires the strategy, flattens it and writes a post-mortem stub.
- **Performance architecture** (§15; benchmarks in CI, regressions over 10% fail):
  - **tiers**: equivalence sampling catches a planted T2/T3 difference; the best sweep point is always re-run on T3; batch mode equals individual runs; gate runs bypass all caches;
  - **zero-copy**: shared-memory data equals the gRPC path; 50 agents read one ring without copies; a stalled reader doesn't block the writer;
  - **caches**: a second identical run returns from memoization in < 100 ms and adds no trial; changing the sim calibration invalidates it; feature-cache hit ≥ 90% on a trading-rule-only sweep;
  - **adaptive search**: halving reaches the grid's best plateau with ≤ 25% of the compute, and every partial evaluation counts as a trial;
  - **elastic**: a burst worker is ready in < 3 min, checkpointed jobs survive spot reclamation, and burst nodes can't take leases or keys;
  - **trading plane**: hot-path p99 < 2 ms standalone while a 500-point sweep saturates the research slice;
  - **interaction**: CLI metadata p95 < 100 ms, MCP summary p95 < 300 ms; a provisional verdict streams before the experiment ends.
- **AI-developer architecture** (§14):
  - **planes**: an AI principal can run lab, SQL, experiments and shadows, but every call into the trading plane (place an order, change a limit, approve) is refused. A runaway sweep in the research slice doesn't move live p99 latency;
  - **catalog**: one SQL query joins `runs.trades` with `md.bars` and `decisions.*`; a query over budget is refused with a cheaper suggestion; holdout windows are refused;
  - **experiments**: `exp plan` estimates within 20% of actual cost; `exp run` returns a verdict against `[success]`; editing the spec after results creates a linked version whose trials accumulate;
  - **lab**: 5,000 screened signals add 5,000 trials, and `lab export` parity holds;
  - **params**: a 400-point sweep uses one artifact hash and no rebuilds;
  - **async**: `exp_wait` returns on completion or timeout; a new session's `session_brief` lists running and finished work;
  - **debugging**: `debug --at` reconstructs the exact state, and `first-divergence` pinpoints a planted difference;
  - **approvals**: a promotion request gets a complete brief; mobile approval with 2FA works; an expired request can't be approved;
  - **coordination**: retried mutating calls with the same `request_id` are applied once, and claims are visible to other principals.
- **Architecture consistency** (M4 onward):
  - an evidence merge test: the laptop runs 300 trials offline while the cluster runs 200 on the same question. After sync, the count is exactly 500, and a second sync changes nothing;
  - conflicting conclusions are surfaced, not overwritten;
  - a gate on the cloud **refuses** laptop-only evidence until its own re-run on the same dataset hash matches;
  - a deployment's notional can't exceed its allocator/ramp limit, and the allocator can't raise a limit above the account limit;
  - a `shadow`-mode instance can't reach a gateway, enforced by the host-protocol mode binding.
- **Iteration loops** (from M2, measured in CI on every release):
  - time to first backtest from a clean install is < 5 min;
  - the inner loop (edit → rebuild → backtest → diff) is < 10 s for 1 year of 1-minute bars;
  - `fta runs diff` attributes every changed trade;
  - `fta replay` of a recorded paper day through the same artifact reproduces its intents, or lists each divergence with a cause (fill-model mismatch, latency, data difference);
  - `fta agent promote --explain` lists exactly the unmet gates.
- **M2**:
  - Publish → deploy → `fta agent call` returns JSON. `kill -9` the agent and it restarts per policy; exceeding the restart intensity halts the deployment.
  - An agent can't open a TCP socket. Unsigned or unknown-key artifacts are rejected. The conformance kit passes on the examples.
- **M3**:
  - the wire benchmark shows a trade batch at ≤ 10 bytes/trade before compression, and a protobuf round-trip test covers every message;
  - `buf breaking` fails on an incompatible schema change.
- **M3** (data): kill the local ftad mid-backfill and restart it; the backfill resumes from its partition checkpoints with no duplicate or missing rows. Concurrent backfills stay under the provider's rate limit. A backtest-mode request for data after sim-`now` is rejected. Batch and incremental indicators are equal. An as-of join returns the instrument definition valid at that date.
- **M4**:
  - two runs of the same manifest produce identical fills, and an agent that uses wall-clock time fails the determinism gate;
  - a planted look-ahead strategy fails `--lookahead-check`;
  - an over-limit order, a fat-finger price and a restricted symbol are rejected;
  - a withdrawal-enabled key is refused;
  - a resent intent produces no duplicate order;
  - a broken reconcile raises an alert.
- **M4 ledger and projections**:
  - positions, portfolio and ledger rebuilt from the order log equal the live projection (replay test);
  - double entry always balances per currency (property test);
  - the backtest ledger and the live ledger compute PnL identically for the same fills;
  - a planted broker-statement break raises an alert and blocks the → live gate;
  - `memory` and `surrealdb` backends produce identical state for the same log.
- **M4c live on one server**: `kill -9` ftad while an order is in flight. After restart, WAL replay plus broker reconcile gives exactly one order and correct positions. The backup/restore drill reproduces every run. The paper soak test completes with a clean reconcile.
- **M4b data DX**:
  - a train job can't read the test window, and a non-gate backtest can't read the holdout;
  - every holdout access shows up in the gate report;
  - labels are unavailable outside train mode;
  - the same dataset hash gives identical results on the developer's local server and on a remote server (after automatic publish and fetch);
  - features computed in batch for training equal the live incremental features;
  - `fta.data.load()` returns a polars frame whose content hash matches the dataset.
- **M4b**: a backtest overlapping the train window (or inside the embargo) can't pass the → paper gate. A killed train job resumes from its checkpoint.
- **M5a local cluster**: `fta dev cluster up 3` starts 3 instances on one machine with isolated data dirs, sockets and ports. `kill`, `partition` and `skew` trigger the expected failover and fencing behaviour. Live trading on the same-host cluster is refused.
- **M5a node classes**: a `dev` node can't vote, take a lease, or receive a broker key. Publishing from a `dev` node returns only after 2 non-`dev` servers hold the blob. Vault leases work across nodes.
- **M5a/M5c**: with 3 servers, publishing on A makes the version visible on C immediately (read from Raft). Stopping A still lets C deploy from B's blob. Wrong-CA and revoked peers are refused. A node with too much clock skew is excluded from leases. Placement co-locates a `sensitive` agent with its feed and gateway.
- **M5b failover chaos suite** (on real processes, and on the sim transport with fault injection):
  - `kill -9` the active server while an order is in flight: there is **exactly one** order at the broker, and the agent resumes from the next `seq` in < 10 s;
  - **partition** the active server: it self-expires before the new lease starts, and its gateway calls with the stale epoch are rejected;
  - a returning stale server can't trade;
  - planned failover misses no bars;
  - `fta kill --all` stops every server, and a server without a majority fails closed;
  - a property test over random kill and partition schedules checks two invariants: *at most one epoch dispatching per account*, and *every order at the broker has a committed WAL intent*.
- **M5c remote historical data**:
  - a server without BTC 1m data serves a query by fetching it from the peer that has it, and the response names the peer and its Delta version;
  - a query spanning two holders is split and merged in `ts_event` order;
  - pushdown sends only the requested columns and rows;
  - a `redistributable = false` source is refused across servers;
  - a remote read of a project's holdout window is refused;
  - when the holder is down, the query fails over to another holder, or fails with a clear message.
- **M5d stateful services**:
  - a sample sharded service (a counter keyed by id) is killed on a shard owner. With `consensus` and `replicated`, **no acknowledged write is lost**; with `snapshot`, the loss is ≤ the snapshot interval;
  - during rebalancing, no shard has two owners in the same map version, and requests to the old owner are redirected;
  - a retried command with the same `command_id` is applied once;
  - **SurrealDB backend**: killing the owner between the event commit and the SurrealDB apply leads to exactly-once application on recovery (the applied index is in the same transaction). A standby's SurrealDB answers `bounded` reads. A `LIVE SELECT` watcher on positions receives every fill update across a failover, with no gaps. ftad refuses to start with an engine below 4.0;
  - `bounded(500ms)` reads never return data older than the bound;
  - orders on different accounts commit in parallel across shard groups (throughput scales with the number of groups).
- **M5d load balancing**:
  - Overloading one server spills requests to the others, and live traffic keeps its p99 while batch work is shed.
  - Killing a gateway mid-submit leaves exactly one order, both with `idempotent_submit` and without (query first). The rate budget holds across all gateways.
  - Killing a feed's A line causes no gap or duplicate, because the B line continues.
- **Extensibility** (from M2, extended through M6):
  - each tier's example plugin builds out-of-tree against `fta-spi` only and passes its conformance suite;
  - the core works with the Coinbase plugins replaced by Kraken ones through config alone;
  - **license boundary**: no MIT crate depends on an AGPL crate (`cargo xtask layers`);
  - a WASM risk rule that tries to **increase** an order is rejected by the host;
  - a WASM sim model with non-determinism fails the determinism gate;
  - a crashing process plugin is circuit-broken and disabled, and the core stays up;
  - a plugin without a `network` grant can't connect out;
  - a plugin-contributed op appears in both the CLI and MCP, and a human-only op it declares is absent from MCP;
  - hot swapping a WASM indicator mid-run takes effect without restarting ftad.
- **M4 AI developer end-to-end test** (guardrails ship in M4; the plugin and Python parts in M6): a scripted MCP client acting as an AI principal does `agent_new` → build → `agent_conformance` → `test` → `train` → `agent_publish` → `agent_deploy` to paper. It is refused for: live promotion, `approve`, risk-limit changes, and exceeding its GPU budget. The artifact shows `author_kind = ai`, and the → live gate stays blocked until a human runs `fta agent review`.
- **M6**: the Python example passes the conformance kit. Shadow mode records intents but executes none. Upgrade cutover misses no bars. MCP can't call `approve` or change risk limits.
- **Benchmarks** (M3–M4, then on every release): the performance-target table in README.md is measured in CI. A regression beyond 10% fails the build, and a missed target opens the trigger for the matching Phase 2 milestone.
- **M7**: a backup is restored onto a fresh cluster and every run reproduces. A rolling upgrade across 3 nodes completes with agents running.
