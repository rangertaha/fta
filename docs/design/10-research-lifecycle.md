<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 13. Research methodology and the strategy lifecycle
**Goal**: no platform guarantees profits. Markets are competitive, and most strategy ideas fail honest testing. fta's job is to:
1. make it **cheap to test ideas honestly**;
2. **kill false discoveries early**;
3. **size the survivors** so that inevitable failures stay small.

Consistent results come from a **portfolio of modest, uncorrelated, honestly validated strategies**, managed through their whole life, not from one brilliant agent. This section applies equally to human and AI developers, and it guards most of all against fast iteration, which is the AI developer's biggest strength and its biggest risk.

### 13.1 The strategy lifecycle (one state machine per strategy)
```
 hypothesis ─► research ─► candidate ─► shadow ─► paper ─► ramp ─► full ─► retired
     │            │            │           │         │        │       │
     └─ journal ──┴─ trials ───┴─ gates ───┴─ live evidence ──┴─ allocator + retirement rules
```
| Stage | Entered when | Evidence collected | Leaves when |
|---|---|---|---|
| **hypothesis** | `fta research new "<question>"` records the idea, rationale, expected edge source and **planned tests**, *before* any backtest | — | the first experiment runs |
| **research** | experiments run (backtests, sweeps, training) | trials counted, results journaled | promoted to candidate, or **abandoned with a recorded reason** |
| **candidate** | passes the → paper gate (§3.5) **plus** the robustness scorecard (§13.2) | holdout result, scorecard | starts shadow |
| **shadow** | runs on live feeds with intents recorded, not executed (the shadow fleet, §13.4) | live out-of-sample intents and simulated fills | ≥ N weeks consistent with the backtest's expected range |
| **paper** | the paper/testnet account (§3.5) | real fills, slippage, reconcile | the → live gate + human approval |
| **ramp** | live with **reduced capital** (§13.5) | live PnL against the expected distribution | scaled to full, or cut back |
| **full** | the allocator gives it its target weight | continuous monitoring | a **retirement rule** fires (§13.6), or a human retires it |
| **retired** | stopped and flattened, with a post-mortem in the journal | — | (terminal; a new version starts again at research) |

- The state machine is the `fta-lifecycle` crate (L1, sans-IO), stored in Raft and driven by gates and monitors.
- Commands: `fta strategy ls|show|history <s>`. MCP has the same calls. `fta strategy show` shows the stage, the evidence and what is needed to advance.

### 13.2 Honest evaluation
**Trial accounting**:
- Every backtest, sweep point (including partial evaluations from adaptive search or early stopping), lab evaluation, training run and discarded variant is **counted against its research question** automatically, including runs deleted afterwards. **A trial is a distinct configuration** (artifact, params, dataset, seed, sim version), so a run-memoization cache hit (§15.3) is not a new trial. DSR/PBO use the effective number of independent trials.
- The trial count, plus the variance across trials, feeds the **deflated Sharpe ratio (DSR)** and **PBO** (from CPCV). **Gates use only the adjusted numbers.** A report reads "Sharpe 2.1 → DSR 0.38 after 412 trials", never just "Sharpe 2.1".
- Starting a new research question to reset the count is visible in the journal, and gates flag related questions that share data and ideas.

**Mandatory baselines and null tests** (every report, shown *before* the strategy's own metrics):
- benchmarks: buy-and-hold, the same exposure with random entry and exit (Monte Carlo), and simple momentum or mean-reversion on the same universe;
- **permutation test**: shuffle the signals against returns (block-bootstrapped, to keep autocorrelation) and compute where the strategy falls in the null distribution, as a p-value;
- **"No edge" banner**: if the strategy doesn't beat its null at the declared significance level, the report says so first.

**Robustness scorecard** (required by the → candidate gate; thresholds per account policy):
| Check | What it shows |
|---|---|
| Parameter stability surface | performance across a neighbourhood of parameters: **a plateau passes, a spike fails** |
| Regime and period breakdown | results by year, volatility regime and trend/range regime: is the edge everywhere, or in one lucky period? |
| Start-date sensitivity | rolling start dates: is the result path-dependent? |
| Monte Carlo of trades | resampled and reordered trades: drawdown and ruin-probability distributions |
| OOS decay ratio | out-of-sample Sharpe divided by in-sample Sharpe (≥ 0.5 is a typical bar) |
| Cost sensitivity | the edge at 1×, 1.5× and 2× the calibrated costs |
| Capacity | estimated capital before market impact erodes half the edge, from volume, spread and impact models |
| Concentration | the share of PnL from the top 1%, 5% and 10% of trades, and per instrument |

**Costs calibrated from real fills**:
- Paper, shadow and live fills feed back into the simulated-exchange parameters (slippage by spread, volatility, size and time of day; fees by tier; funding; latency).
- `fta simx calibrate --venue BINANCE` fits the models, and backtests record which **calibration version** they used.
- Until enough fills exist, conservative defaults apply, flagged as `uncalibrated` in reports.

**Metrics beyond Sharpe** in every report: Sortino, Calmar, max drawdown *and its duration*, tail measures (CVaR 95/99), turnover, exposure, hit rate, payoff ratio, profit factor, average holding time, and beta and correlation to the benchmark.

### 13.3 Research memory and AI-developer ergonomics
**Research journal** (a `surrealdb` stateful service; graph: question → experiments → runs → conclusions):
- Every question has a hypothesis, the planned tests, the linked experiments and runs (automatic), notes, and a **conclusion** (`supported | refuted | inconclusive`) with a reason.
- **Negative results are first-class**: refuted ideas stay searchable, with *why* they failed.
- Search: `fta research search "momentum 4h ETH"`, and MCP `research_search` (semantic + keyword) returns prior questions, conclusions and links. **An AI developer is expected to search before starting**, and a new question that closely matches a refuted one shows that history.
- Post-mortems for retired strategies are written into the journal (§13.6).

**Compact, structured results for AI context limits**:
- **Every MCP result is budgeted**: summaries by default, with paginated detail behind cursors (`run_trades(run, cursor, filter)`).
- Distributions and quantiles instead of raw rows. "Top-N" views (worst trades, biggest drawdowns, regimes) include the feature values at the decision.
- Charts come back as **data series plus a one-line description**, not images, unless an image is asked for.
- **Explain tools**:
  - `run_explain_diff(a, b)` attributes a metric difference to periods, instruments, trade groups and parameter changes;
  - `run_explain_trade(run, trade)` gives the decision-log context;
  - `deployment_explain_divergence(dep, day)` compares live with backtest (§3.5 replay).
- A **research brief** resource (`fta://research/<question>`) is a one-page current state of a question, for resuming work in a new session.

**Decision logs** (SDK):
- Each intent records `DecisionRecord{ts, inputs: features used, signal, model output, influence applied, rule or branch taken, reason}`.
- Size is bounded: a declared feature subset, compressed and columnar (Arrow), and sampled for high-frequency agents.
- The records are queryable through `fta runs decisions <run> --where …` and MCP. They power trade explanations and the live-vs-backtest divergence analysis.

### 13.4 Shadow fleet
- Many candidates run **in shadow at once** on live feeds: intents are recorded, never executed, and fills are simulated with the **calibrated** models.
- Shadows are cheap, batch-priority workloads that share feed fan-out. A server can host dozens.
- This produces weeks of **true out-of-sample, live-data evidence in parallel**, so promotion chooses among candidates with real forward records instead of waiting for one at a time.
- Shadow results feed the allocator's estimates (expected return, volatility, correlation) before a strategy has any capital.
- Commands: `fta shadow add <agent@v> [--model …]`, `fta shadow ls|compare`, `fta shadow promote <id> --to paper`.

### 13.5 Portfolio allocator and capital ramp
**Portfolio allocator** (a stateful service; one per fund or portfolio):
- **Candidates are ranked by portfolio contribution, not standalone Sharpe**:
  - marginal Sharpe and drawdown reduction when the strategy is added;
  - correlation with the strategies already live, using shadow and paper returns, not only backtest returns.
- Allocation methods are pluggable (`fta.ext.allocator.v1`): **risk parity, HRP (hierarchical risk parity), volatility targeting, capped Kelly fractions**, with per-strategy, per-venue and per-asset caps.
- **Portfolio risk controls**: a total drawdown cap (de-risk everything at X%), a correlation spike detector (cut exposure when strategies start moving together), and gross/net exposure limits. These feed the risk kernel as limits. The allocator can only *restrict* below the kernel's limits, never exceed them.
- Rebalancing on a schedule and on events. Changes above a threshold need human approval. Every allocation change is audited and explained ("cut S3 from 12% to 6%: correlation with S1 rose to 0.8").

**Capital ramp** (every newly live strategy):
- It starts at a small fraction of its target allocation (default 5%, minimum notional per venue).
- **Scale-up steps** (e.g. 5% → 15% → 40% → 100%) require live results inside the backtest's expected range (live PnL, drawdown and slippage within the Monte Carlo bands) for a minimum period and number of trades at each step.
- **Automatic scale-down**: results outside the band cut it back one step, and a severe breach drops it to the minimum and alerts.
- Scale-ups above a capital threshold need human approval; scale-downs never do.

### 13.6 Retirement rules (declared up front)
- At promotion to live, each strategy **declares its retirement rules**, defaulted from account policy, which ftad enforces:
  - drawdown > *k* × the backtest maximum drawdown (default *k* = 1.5);
  - rolling live Sharpe below the 5th percentile of its expected distribution for N weeks;
  - live/backtest divergence beyond tolerance (from the replay checks) for N days;
  - an edge-decay trend (rolling OOS performance declining beyond a slope threshold);
  - a capacity breach (the allocation exceeds the estimated capacity).
- **A firing rule moves the strategy to ramp-down, then retired** (flatten per policy), alerts the owner, and writes a post-mortem stub to the journal (metrics, which rule fired, divergence analysis).
- Overriding a rule is human-only, time-limited and audited. Rules can be tightened at any time, but loosened only by a human.

### 13.7 Data needed for honest research (see §4)
- **Survivorship-free, point-in-time universes**:
  - delisted and dead instruments are kept;
  - historical index and universe membership (`ref.universe_membership` with valid_from/to);
  - venue outages and trading halts are recorded (`ref.venue_status`);
  - for crypto: delisted pairs, dead coins, and venue-specific listing dates.
  
  `Universe` selections are always as-of, so a backtest in 2021 sees only what existed in 2021.
- **Broader data through provider plugins**:
  - funding rates and basis;
  - open interest and liquidations;
  - order-book imbalance and depth;
  - on-chain metrics;
  - fundamentals and earnings;
  - economic and event calendars;
  - optional news and sentiment.
  
  All of it goes through the same canonical pipeline (§4.1), with point-in-time `ts_known` for revised or late-arriving data, so look-ahead through revisions is impossible.

### 13.8 Architecture: where research data lives, and how it moves between domains
**Evidence is append-only and mergeable.** This lets developers work offline on a laptop, a standalone laptop, or a cloud cluster without losing or resetting research history.
- **Records**: research questions, experiments, runs, trial counts, conclusions, shadow records and lifecycle events are **append-only entries** with globally unique IDs (UUIDv7) and the author principal. There are no in-place updates: a conclusion is a new entry that supersedes an older one.
- **Merge rule**: entries are unioned by ID. Trial counts per research question are the **count of distinct run IDs**, so merging can never double-count or lose a trial. Conflicting conclusions from different domains both remain and are shown as a conflict for a human or AI to resolve. This is effectively a grow-only set (a CRDT).
- **Sync**:
  - a laptop that is a `dev` member of a cluster syncs its journal and evidence **both ways** whenever it is connected, and works offline in between;
  - a standalone laptop can `fta research push|pull --to <cluster>` explicitly;
  - the cluster's copy lives in a `consensus`-durability service (§2.6, `surrealdb` store).
- **Trust in evidence from elsewhere**:
  - each run manifest and its metrics are **signed by the server that executed the run** (node key) and the principal that requested it;
  - **gate-critical runs** (holdout gate runs, the determinism re-run) **execute in, or are re-verified by, the domain that will trade**. A cloud cluster never promotes a strategy on a laptop's word alone; it re-runs the gate backtest on the same dataset hash and requires identical results.
- **Where outputs are stored**:
  - run metadata, metrics, scorecards and journal entries go in the research service (SurrealDB);
  - **bulk outputs** (trades, equity curves, decision logs, shadow intents) go in **Arrow/Parquet `runs.*` tables in the executing server's local lake**, with the same Delta versioning, and are **published as blobs** (content-addressed) when the run is referenced by a gate, a strategy or another domain;
  - retention: gate-referenced and strategy-referenced runs are kept for the strategy's life plus 1 year, and ad-hoc runs for 90 days (configurable). Trial *counts* are kept forever, even when run outputs are pruned.

### 13.9 What this changes elsewhere
- **Gates** (§3.5):
  - → candidate requires the robustness scorecard;
  - → paper uses the DSR/PBO **after trial accounting**;
  - → live requires the shadow evidence, plus an allocator slot and declared retirement rules.
- **Run reports** (§3.5, the north star in README.md): the baselines, null test and cost sensitivity come first.
- **Modules** (§8): see the new crates in §8.2.
- **AI guardrails** (§6.5): research search before new questions, trial budgets per question, and journal entries required for conclusions.
