<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 14. Three planes, and an architecture built for AI (and human) developers
### 14.1 The refactor: three planes, one gated bridge
The platform is split into **three planes** with different rules. **AI developers get broad autonomy in the research plane and none in the trading plane.** The only way from research to trading is a **gated, human-approved promotion**.

```
┌──────────────────────── RESEARCH PLANE (elastic, autonomous, mergeable) ───────────────────────┐
│ analytical catalog (one SQL over md.* · runs.* · decisions.* · shadow.* · ledger views · ref.*)│
│ signal lab (vectorized) · experiments · backtests · sweeps · training · shadow fleet          │
│ research journal + evidence (append-only, merged across domains) · budgets · trial accounting │
└───────────────────────────────────────────────┬────────────────────────────────────────────────┘
                                                │  the only bridge: PROMOTION REQUEST
                                                │  (artifact + model + dataset hashes + evidence + scorecard)
┌──────────────────────── CONTROL PLANE (desired state, Raft) ──▼───────────────────────────────┐
│ gates (re-verify evidence in the trading domain) · approvals queue (human-only decisions)     │
│ lifecycle · allocator decisions · risk limits · kill switch · secrets policy · catalog        │
└───────────────────────────────────────────────┬────────────────────────────────────────────────┘
                                                │  deployments + per-deployment capital limits
┌──────────────────────── TRADING PLANE (conservative, single-writer, fail-closed) ──▼──────────┐
│ live/paper agents · order managers · risk kernel · gateways · fill listeners · ledger         │
│ no research workloads · no ad-hoc queries on hot paths · strict priority class `live`         │
└──────────────────────────────────────────────────────────────────────────────────────────────┘
```
| | Research plane | Control plane | Trading plane |
|---|---|---|---|
| Consistency | append-only, eventually merged (grow-only sets) | linearizable (Raft) | linearizable per account (order log) |
| Failure mode | retry or reschedule; losing a job is cheap | fail closed | fail closed; cancel or flatten per policy |
| AI principals | **full autonomy within budgets and holdout rules** | can **request** (promotion, allocation change); can't approve | **no direct access**: read-only views (positions, PnL, fills), plus halt |
| Workloads | jobs, lab queries, shadows (priority `batch`/`interactive`) | controllers | agents in `paper`/`live`, gateways (priority `live`) |
| Data access | everything except the locked holdout (gate runs only) | metadata | only what its deployments declare |

- **Isolation**: on shared servers, research workloads run in a separate cgroup slice with CPU, memory and I/O weights below the trading slice, so a runaway sweep can't starve live trading. `core` servers can be configured **trading-only** (`role = trading`), which keeps research on `worker` and `dev` nodes.
- **The bridge**: a **promotion request** carries hashes, not trust. The control plane re-verifies it (§13.8) and queues it for **human approval** (§14.7). Everything the trading plane runs is identified by hash and was approved.

### 14.2 What I need as an AI developer, and where the architecture provides it
| Need | Architectural answer | § |
|---|---|---|
| Ask **any** analytical question, not only predefined tools | **One analytical catalog**: DataFusion over market data, runs, trades, decisions, shadows, ledger views and reference data, with budgeted SQL | 14.3 |
| Run many variants **without micromanaging** each | **Experiments as code**: a declarative spec (hypothesis, data, parameter space, tests, success criteria) submitted as a job | 14.4 |
| Screen ideas in **seconds** before writing an agent | The **signal lab**: vectorized feature, label and IC analysis, counted as trials | 14.5 |
| Iterate **without rebuilding** binaries | **Externalized, typed parameters** and **no-compile strategies** (DAG bundles, early) | 14.6 |
| Launch long work and **come back in another session** | **Async jobs with notifications**, resumable research sessions, `wait` with timeouts | 14.7 |
| Understand **why** an agent behaved as it did | Decision logs plus a **time-travel debugger** (event-sourced replay to any timestamp) | 14.8 |
| Get **human decisions** without blocking | An **approvals queue** with auto-generated decision briefs, answerable from a phone | 14.7 |
| Work alongside **other AIs and humans** without collisions | Question **claims**, shared journal, idempotent tool calls | 14.9 |
| Know what things cost **before** spending | **Cost estimates** on every job and query, against budgets | 14.4 |
| Trustworthy domain knowledge | Venue rules (fees, tick and lot sizes, hours, order types) as `ref.*` data and MCP resources | 14.3 |
| Stay **inside my context window** | Budgeted, paginated results, summaries first, explain tools (§13.3) | 13.3 |
| Be **safe to trust with autonomy** | The plane split: autonomy in research, requests-only in control, nothing direct in trading | 14.1 |

### 14.3 One analytical catalog
- **Every analytical dataset is a DataFusion table in one catalog**, `fta`:
  - `md.*`, `ref.*` and `derived.*` (§4.1);
  - **`runs.*`**: runs, trades, equity curves, orders and fills, and metrics per run;
  - **`decisions.*`**: decision logs;
  - **`shadow.*`**: shadow intents and simulated fills;
  - **`ledger.*`** and **`live.*`**: read-only *views* of the trading plane's projections (positions, PnL, fills), refreshed asynchronously, **never queried on the trading hot path**;
  - **`research.*`**: questions, experiments and trial counts, read-only views of the journal;
  - **`ref.venue_rules`**: fees by tier, tick and lot sizes, order types, trading hours and rate limits per venue, maintained by the provider and broker plugins.
- **Budgeted SQL**:
  - `fta sql "…"` and MCP `sql_query(sql, budget)` return a summary (row count, schema, the first N rows, and column statistics), with **cursor pagination** and Arrow output for SDK users;
  - **cost estimation before execution** (scanned bytes and estimated time, from DataFusion's plan statistics); queries over budget are refused with a cheaper suggestion (add a date filter, sample, aggregate first);
  - **holdout-aware**: a query touching a locked holdout window is refused (§4.2);
  - research priority only; `ledger.*` and `live.*` views come from replicas, never from the owner.
- **Federation**: tables on peer servers are reachable through the same catalog (§4.3), with pushdown.
- `fta sql --explain` shows the plan, and `fta catalog ls|describe` / MCP `catalog_describe` list tables with schemas, natural keys and sample rows.

### 14.4 Experiments as code
An **experiment spec** is a pre-registered hypothesis plus its execution plan. Submitting the spec *is* the pre-registration (§13.1):
```toml
# experiments/eth-4h-momentum.toml
question   = "Does 4h momentum on ETH survive costs after 2023?"     # links to (or opens) a research question
hypothesis = "Positive 20-bar momentum predicts next-bar return; edge > 2x costs"
agent      = "ftagent-mom@0.4.0"                       # or a .ftab bundle or a lab expression (14.5)
dataset    = "eth-4h@2"   splits = "default"           # train/val; the holdout is used only by the final gate run
[params]   lookback = { range = [10, 60], step = 5 }   threshold = { values = [0.0, 0.5, 1.0] }
[method]   walk_forward = "12x3m"   cpcv = [6, 2]   seeds = 3
[tests]    baselines = true   permutation = 1000   scorecard = true   cost_multipliers = [1.0, 1.5, 2.0]
[success]  dsr_min = 0.95   pbo_max = 0.2   oos_decay_min = 0.5   plateau_required = true
[budget]   cpu_minutes = 120   max_trials = 400
```
- `fta exp plan <spec>` shows the **cost estimate**: number of trials, CPU and GPU minutes, data volume, and the budget impact. `fta exp run <spec>` submits it as a job DAG (sweeps fanned out, §3.5). `exp status|wait|results|report`.
- **Results are a verdict, not a pile of runs**: `supported | refuted | inconclusive` against the declared `[success]` criteria, plus the scorecard, the best plateau (not the best point) and the trial-adjusted metrics. Everything is written to the journal automatically.
- **Changing the spec after seeing results creates a new version**, linked to the old one, and its trials accumulate on the same question. Moving the goalposts is visible.
- MCP: `exp_plan`, `exp_run`, `exp_status`, `exp_wait(timeout)`, `exp_results`.

### 14.5 The signal lab: vectorized screening before event-driven testing
**Two-tier evaluation**: fast, approximate screening of ideas, then exact confirmation with the real artifact.
- **Tier 1, the lab** (`fta-lab`, vectorized on DataFusion and Arrow; seconds over years × universes):
  - define features and signals as **expressions** (SQL + `fta-ta` UDWFs, or Python/Polars expressions via the SDK);
  - get **IC/rank-IC** by horizon, **quantile returns**, decay curves, turnover, autocorrelation, regime breakdowns, and the cost-adjusted spread;
  - the same point-in-time and holdout rules apply, and labels are available as in train mode;
  - `fta lab eval "<signal expr>" --universe … --dataset … --horizons 1,4,24`, and MCP `lab_eval`.
- **Lab evaluations are trials.** They count toward the research question's trial total (§13.2), so screening 5,000 signals is honest about it.
- **Tier 2, confirmation**: promising signals become agents (`fta lab export --as-dag` produces a `.ftab` DAG bundle with the same feature definitions). They are then tested event-driven with the real fill models, which is the only kind of result gates accept.
- **Parity check**: the lab's vectorized signal values must equal the exported agent's incremental values on the same data (the batch == incremental test of §4).

### 14.6 Iterating without rebuilding
- **Typed, externalized parameters**: an agent declares its parameter schema in `agent.toml` (`[params] lookback = { type = "int", min = 5, max = 200, default = 20 }`). Values are supplied per run, deployment or experiment and recorded in run manifests. **Sweeps never rebuild**: one artifact hash, many parameter sets. Parameters are part of the deployment identity, so changing live parameters is a new deployment version and passes the gates.
- **No-compile strategies early**: the **`.ftab` DAG bundle runner moves to M4** (it was M6). Its scope is DAG nodes for the `fta-ta` indicators, logic, sizing and execution, plus `lab export`. WASM custom nodes and the rest of the bundle features stay in M6. This lets AI and human developers express most strategies as data, edit them in seconds, and still run the identical artifact in every mode.
- **Hot reload in the inner loop**: `fta agent dev --watch` reloads DAG bundles and parameter files without restarting the server, and rebuilds native agents incrementally.

### 14.7 Async work, sessions, notifications and approvals
- **Jobs outlive sessions**:
  - every job, experiment and lab evaluation has a durable ID, and its results persist;
  - `exp_wait(id, timeout)` / `jobs_wait` block efficiently up to a timeout, then return a progress summary;
  - **notifications** (job done, gate result, approval decided, drift alert, retirement) go to MCP resource subscriptions, the CLI (`fta inbox`), and the owner's phone.
- **Research sessions**: `fta session start "<goal>"` groups the work of one sitting (questions, experiments, notes). `fta session resume` / MCP `session_brief` returns a compact brief (what was done, what is running, what is pending, next steps), so a new AI session continues without rereading everything.
- **Approvals queue** (control plane): human-only decisions are **requests**, not blocking prompts. They cover:
  - promotion to live;
  - allocation increases above a threshold;
  - capital-ramp scale-ups above a threshold;
  - risk-limit changes;
  - secret-grant requests;
  - retirement-rule overrides.
  
  How it works:
  - an AI or human files a request with a **decision brief**, generated automatically from evidence: the scorecard, trial-adjusted metrics, shadow and paper results, the expected-range bands, the allocation impact, and the risks;
  - humans answer through `fta approvals ls|show|approve|reject` (interactive, re-authenticated) or a **signed mobile approval link with 2FA**;
  - requests expire, and decisions are audited and returned to the requester as notifications.
- **Cost transparency**: `plan`/`--dry-run` estimates on experiments, sweeps, training, lab evaluations, SQL and data pulls, against the principal's remaining budget (§6.5). Budgets can be raised by the owning human through the approvals queue.

### 14.8 Time-travel debugging
Agents, order managers and stateful services are event-sourced and deterministic in backtest (§2.6, §3.5), so **any moment of any run can be reconstructed exactly**.
- `fta debug <run> --at 2025-03-14T13:05:00Z` replays to that timestamp and exposes:
  - the agent's state snapshot, its feature values and pending orders;
  - the risk decisions, and the next N events;
  - stepping forward and back (`step`, `next-trade`, `back`), with breakpoints on conditions (`--break "position > 0 and drawdown > 0.05"`).
- `fta debug compare <run-a> <run-b> --first-divergence` finds the first event where two runs (two versions, or live versus backtest replay) differ, and shows both states side by side.
- MCP: `debug_at`, `debug_step`, `debug_first_divergence`, all returning compact structured state.

### 14.9 Many developers at once (AIs and humans)
- **Question claims**: opening or claiming a research question records an owner and an expiry. Other principals see the claim (`research_search` shows "claimed by research-bot-2 until …") and can collaborate or pick something else. Claims don't lock data; they prevent duplicated effort.
- **Shared journal and evidence**: everyone sees conclusions, so one AI's refuted idea saves another AI's budget.
- **Idempotent tool calls**: every mutating MCP and CLI call accepts a client `request_id`, and a retry with the same ID returns the original result. AI clients can retry safely after timeouts.
- **Fair sharing**: per-principal budgets plus fair-share scheduling in the research plane, so no single AI or human monopolizes compute.

### 14.10 Consequences for the rest of the design
- **§0 concepts**: unchanged (six concepts). The **planes** organize where each concept runs and under which rules, and the bridge is the Strategy's promotion (concept 6).
- **§2.2 / §3.5**: research workloads run in the research slice with `batch`/`interactive` priority. `core` servers may be trading-only.
- **§3.1 manifest**: adds `[params]` schemas. Run and deployment identity include the parameter values.
- **§6.5 AI guardrails**: expressed as plane permissions (full research, request-only control, no direct trading).
- **§8 modules**: new crates `fta-catalog`, `fta-lab`, `fta-experiment`, `fta-debug`, `fta-approvals`.
- **Milestones**:
  - M2: typed params, the catalog with budgeted SQL, async jobs and the inbox, idempotent calls, sessions;
  - M3: `runs.*` and `decisions.*` tables in the catalog, the lab (tier 1);
  - M4: experiment specs, the DAG bundle runner, time-travel debugging, the approvals queue, `lab export`, plane isolation slices;
  - M4c: trading-only `core` role, mobile approvals.
