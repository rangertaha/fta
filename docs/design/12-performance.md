<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 15. Performance architecture: fast loops for humans and AIs
**What "performance" means here**: how quickly developers (human or AI) get trustworthy answers, *and* how fast and steady the trading plane is. Optimization is aimed at the loops (§North star): inner < 10 s, research in minutes, and a predictable trading hot path. Every fast path is **equivalence-checked against the canonical path**, and **gates always use the canonical path** (invariant 5).

### 15.1 Research execution tiers
| Tier | Engine | Speed (target) | Used for | Fidelity |
|---|---|---|---|---|
| **T1 Lab** | vectorized DataFusion/Arrow over the universe (§14.5) | years × hundreds of instruments in **seconds** | screening signals, IC, quantile returns | approximate (no fills) |
| **T2 Fast path** | **in-process runners**: `.ftab` DAG bundles and WASM nodes run inside the ftad research slice (WASM is the sandbox); native agents in **batch mode** (one process, many parameter sets, one shared data scan) | ≥ 10× faster than T3 for sweeps | sweeps, walk-forward, CPCV, the inner loop | exact simulated fills; **equivalence-checked against T3** |
| **T3 Canonical** | one sandboxed process per run, host protocol, barrier-paced (§3.3) | ≥ 1M events/s per run | **gate runs**, determinism checks, final confirmation | the exact path used in shadow, paper and live |

- **Batch mode for native agents**: the SDK runs `N` strategy instances (one per parameter set) in one process over **one data stream**. The host sends each event once, and each instance has its own simulated account and order manager. Typical sweeps run 50–200 parameter sets per process. This is opt-in per agent (`batch = true` in the manifest) and requires the agent to be free of global mutable state, which the conformance kit checks.
- **Automatic equivalence sampling**: for every sweep run on T2, a random sample of points (default 2%, at least 1) is **re-run on T3**, and any difference in fills fails the experiment with a diff. The best point is always re-run on T3 before it is reported.
- **Choosing the tier**: `fta exp run` picks T2 by default and T3 for gate and final runs. `--tier` overrides this.

### 15.2 Zero-copy data to agents
- **Shared-memory market data**:
  - in replay, ftad maps **Arrow record batches into a read-only `memfd`** shared with the agent process (or a ring buffer for live), and the host protocol carries only **barriers and batch offsets**;
  - market data is never serialized per event and never copied per agent; many agents and runs on one host share the same pages.
  - The protobuf messages of §2.5 remain the **wire format between hosts** and the fallback for agents in other languages without shared-memory support. The Rust and Python SDKs map the Arrow buffers directly, giving zero-copy `polars`/`pyarrow` views.
- **Live fan-out on one host** uses the same shared ring, one writer and many readers, with per-reader cursors. A slow reader gets conflation (`latest`) instead of blocking the writer.
- Orders, intents and control messages stay on the gRPC host protocol. They are small, and their volume is low.

### 15.3 Content-addressed caching everywhere (determinism makes it safe)
Everything is identified by hash, so anything deterministic can be cached and reused without staleness:
| Cache | Key | Effect |
|---|---|---|
| **Hot data tier** | (table, partition, Delta version) | decoded **Arrow IPC (uncompressed or LZ4) on local NVMe**, plus an in-memory LRU. Parquet is decoded once per partition version, not once per run. Pinned datasets are pre-warmed |
| **Feature cache** | (dataset hash, feature-definition hash, params that affect the feature) | features and indicators computed once and **reused across every run and sweep point** sharing them. Sweeps that vary only trading-rule parameters skip feature computation entirely |
| **Run memoization** | (artifact, params, dataset, seed, sim-model + calibration version, fta version) | **an identical run returns instantly** from the recorded result. A cache hit is **not a new trial**, since trials are counted per distinct configuration (§13.2) |
| **Query result cache** | (normalized SQL, pinned table versions, principal's holdout scope) | repeated catalog queries and MCP summaries return instantly |
| **Materialized summaries** | run ID | metrics, scorecards and compact MCP views are computed once at run end and stored, never recomputed on read |
| **Build cache** | crate hashes | `sccache` + `mold` + prebuilt SDK artifacts for native agents. Templates have minimal dependency trees, and the inner loop rebuilds incrementally |

Caches live in the research plane (`fta-cache`), are bounded per server with LRU and quotas, can be shared between servers by hash (pulled like blobs), and are **never trusted by gates for evidence**: gate runs execute T3 fresh.

### 15.4 Smarter experiments, honestly counted
- **Adaptive search** in experiment specs (`[method] search = "grid" | "random" | "halving" | "bayes"`):
  - **successive halving / Hyperband**: run every point on a short window, keep the best fraction, extend;
  - **Bayesian optimization (TPE)** for continuous spaces;
  - **early stopping** for points that are hopeless (e.g. the drawdown bound is breached early).
  
  Typical savings are 5–20× compute against a full grid.
- **Honest accounting**: every evaluated point counts as a trial, *including partial evaluations*. Search methods are recorded, and DSR/PBO use the effective number of independent trials (estimated from the correlation of trial returns). **Adaptive search lowers cost, never the trial count.**
- **Robustness is preserved**: the scorecard's plateau check runs on the final neighbourhood of the chosen point, not only on the point itself.

### 15.5 Elastic compute
- **Jobs run where it is fastest**: `fta exp run … --where auto | local | cluster | burst`. The scheduler weighs data locality (hot cache, local lake), free CPU and GPU, and transfer cost. A laptop sends heavy sweeps to cluster `worker`s automatically and keeps the inner loop local.
- **Burst to cloud workers** (`fta.ext.compute.v1` plugin, e.g. AWS, GCP or Hetzner):
  - starts ephemeral `worker` nodes (spot or preemptible where allowed) for large sweeps or training;
  - pre-warms them with the needed datasets and feature caches by hash, and tears them down when idle;
  - is research plane only, never trading, and limited by budget (§14.7 cost estimates include burst cost).
- **Preemption-safe**: jobs checkpoint (§3.5), so a reclaimed spot worker only loses work since its last checkpoint.

### 15.6 Fast, steady trading plane
- **Separate runtimes per plane**:
  - the trading plane runs on its **own Tokio runtime with dedicated, pinned cores** (cgroup cpuset), isolated from research and control work;
  - hot-path tasks never block on disk or DNS, and never share an executor with batch work;
  - allocation-light hot paths (pre-allocated buffers, `SmallVec`, no per-order heap churn), measured with `dhat` in CI.
- **Order-log writes**:
  - **group commit** (batch intents arriving within ~200 µs into one fsync), with `io_uring` on Linux for the standalone WAL;
  - **pipelined, batched Raft appends** for the cluster;
  - per-account order managers run in parallel across cores.
- **Agent ⇄ ftad**: co-location (§3.2) plus the shared-memory market-data ring. The intent path is a single UDS hop. `latency_class = "sensitive"` agents get pinned cores next to their order manager's core.
- **Measured continuously**: per-hop latency histograms (agent → order manager → risk → log commit → gateway → broker ack) are exported to Prometheus and checked against the targets in CI benchmarks and in production alerts.

### 15.7 Fast interaction for humans and AIs
- **Resident daemon, warm state**: ftad keeps catalogs, hot partitions, compiled DAGs and loaded WASM modules warm. The CLI is a thin client with sub-100 ms responses for metadata.
- **Progressive results**: experiments stream progress and **provisional verdicts** (with uncertainty) as trials complete. `exp_wait` can return early when the verdict is already decided (e.g. clearly refuted after the first halving round). MCP subscriptions push updates instead of polling.
- **Precomputed answers**: summaries, scorecards, briefs and compact MCP views are materialized at run end (§15.3), so reads are O(1).
- **Budgeted responses**: summary-first MCP payloads (§13.3) keep AI context small *and* responses fast.
- **Profiling built in**: `fta runs profile <id>` breaks time down into agent compute, host overhead, data I/O, the simulated exchange and waiting, with a flamegraph for native agents. Agents slower than their declared `latency_class` budget are flagged in the inner loop.

### 15.8 Performance targets (added to the README table)
| Metric | Target |
|---|---|
| Sweep throughput, T2 batch mode (1-minute bars, 1 year, simple agent, 8 cores) | ≥ 500 parameter sets per minute |
| Feature-cache hit rate on a typical sweep | ≥ 90% |
| Warm vs cold first event (pinned dataset) | < 50 ms warm / < 2 s cold |
| Run memoization hit | < 100 ms to return the full result |
| Burst worker ready (image + dataset pre-warmed) | < 3 min |
| Trading hot path, agent intent → broker request (standalone) | p99 < 2 ms (tightened from 5 ms) |
| CLI metadata command | p95 < 100 ms |
| MCP summary call | p95 < 300 ms |

### 15.9 Guardrails so speed never costs trust
- T2 and caches are **equivalence-sampled against T3**, and gate runs always use T3 fresh (invariant 5).
- Run memoization and caches are keyed by **every** input hash, including the simulated-exchange calibration version, so a recalibration invalidates them automatically.
- Adaptive search and early stopping **never reduce the trial count**.
- Burst workers are research-plane only and can't hold leases, keys or trading workloads.
