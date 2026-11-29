<!-- fta design docs. Start with docs/design/README.md. -->

# fta for AI developers: the architecture an AI agent needs

## 1. The problem this solves

An AI agent can write, test and refine trading strategies far faster than a human. That speed cuts both ways:

| AI strength | The risk that comes with it |
|---|---|
| Runs thousands of experiments quickly | Overfitting: the best of 1,000 tries looks like skill but is luck |
| Works without pause | Can take actions with real money or real keys if allowed |
| Generates code fluently | Can't "feel" market friction (slippage, fees, liquidity) |
| Reasons over large inputs | Has a finite context window, and no memory across sessions |

The architecture is designed so the AI gets **maximum freedom where mistakes are cheap** and **no direct power where mistakes cost money**, with honest feedback in between.

## 2. The core idea: three planes, one gated bridge

```
┌──────────── RESEARCH PLANE ────────────┐   AI: full autonomy (within budgets)
│ data · backtests · experiments · lab   │   failures are cheap and retryable
│ training · shadow runs · research log  │
└───────────────────┬────────────────────┘
                    │  the only bridge: a PROMOTION REQUEST
                    │  (artifact hash + evidence, re-verified)
┌───────────────────▼──── CONTROL PLANE ─┐   AI: can only REQUEST
│ gates · approvals queue · allocator    │   humans approve
│ risk limits · kill switch · secrets    │
└───────────────────┬────────────────────┘
                    │  approved deployments + capital limits
┌───────────────────▼──── TRADING PLANE ─┐   AI: no direct access
│ live/paper agents · order managers     │   (read-only views, and halt)
│ risk kernel · broker gateways · ledger │
└────────────────────────────────────────┘
```

- **Research plane:** an AI developer can do anything here: query data, run backtests and sweeps, train models, run strategies in shadow mode. Budgets cap compute, and a locked holdout prevents peeking at test data.
- **Control plane:** an AI can *ask* for things (promote a strategy, raise an allocation), but only a human can approve.
- **Trading plane:** an AI never touches it directly. Real orders, broker keys and capital are out of its reach by construction, not by policy promises.

That separation is what makes it safe to give an AI broad autonomy (§14.1).

## 3. Identity: an AI is a principal, not the owner

- An AI acts as an **AI principal**, a named identity created by a human owner and accountable to them:
  ```
  fta principal add research-bot --kind ai --role developer --owner alice
  ```
- **How it reaches the server:**
  - locally, through MCP: `fta mcp`, with its token in `FTA_TOKEN`;
  - remotely, with a client certificate issued to its principal (mTLS).
- **`fta mcp` refuses to run as the owner.** Without a token, an AI client would inherit the human's admin identity, so it requires one.
- **Hard limits on AI principals**, enforced by the server and covered by property tests:
  - they can never hold the `admin` role;
  - they can never perform **human-only** operations: reading or writing secret values, approving live trading, changing risk limits, adding principals, initializing or unsealing the vault;
  - they can never read a secret's value; at most they can refer to it by path.
- **Every call is audited**, allowed or denied, in a **hash-chained log**. Tampering is detectable, and the server refuses to start on a broken log.

## 4. What an AI developer needs, and where the architecture provides it

| An AI needs to… | Architecture | Status |
|---|---|---|
| Use the platform through tools | `fta mcp`: tools generated from the operation catalog, with **human-only operations never exposed** (enforced by a parity test) | ✅ built (M1e) |
| Backtest a strategy quickly | `run_backtest` / `fta test`: the real agent binary over the host protocol, with a run manifest. 2 years of hourly bars take about **0.6 s** in a release build | ✅ built (M2a) |
| Trust that a result is reproducible | Deterministic replay: the same binary, data, parameters and seed give identical results. The manifest records the agent's hash and the **data hash**; pinned datasets (`fta data pin`, `--dataset dataset:<name>@n`) read a frozen Delta version. Splits: iterate on `#train`/`#val`; the `#test` holdout opens only to `--gate` runs, and every read is counted | ✅ built |
| Compare variants | `run_read`, `fta runs diff`: parameter and metric deltas | ✅ built (M2a) |
| Avoid look-ahead bugs | Fills at the next bar's open; data access bounded by the simulated clock; labels only in training mode | ✅ fills (M2a); clock-bounded data in M3 |
| Stay within its context window | Bounded, structured results (`structuredContent`), summaries first, pagination cursors | ✅ built; explain tools in M4 |
| Iterate without rebuilding | Typed, externalized parameters (`-p fast=10`); no-compile DAG strategies | ✅ params; DAG runner in M4 |
| Start a new agent and iterate | `fta agent new` scaffolds a runnable agent; `fta agent dev` rebuilds and backtests on every save and shows the delta (`--once` for scripts and AIs). Measured: first backtest **45 s** from scratch; edit → result **8 s** | ✅ built (M2c) |
| Publish an agent and use it by name | `fta agent publish <dir>` / `agent_publish`: a release build plus `agent.toml`, content-addressed, versions immutable. `fta test ref-trend@0.1.0`, `fta agent deploy bot ref-trend` (pinned to the exact version); works for remote (mTLS) callers, unlike server paths | ✅ built (M2c), Ed25519-signed (key per principal, created on first publish; removing it revokes its versions); network replication in M5 |
| Run an agent continuously and talk to it | `fta agent deploy` / `deploy_manage` (paper mode); the supervisor restarts crashes with backoff, the dead-man switch replaces hung agents, and restarted agents resume their positions. `fta agent call <name> status` / `agent_call` reaches the agent through the server | ✅ built (M2b); real feeds M3, real accounts M4 |
| Get real historical data | `fta data sync massive stocks-day --from 2024-01-01 --instruments AAPL.US` / `data_sync` backfills into the server's lake (resumable, idempotent). Providers: massive, coinbase, kraken, binance, alpaca, databento; `data_read` shows coverage, jobs and bars; backtest with `--dataset lake:AAPL.US:1d:2024-01-01..2024-12-31` | ✅ built (M3a, Massive); more providers, trades and pinned datasets next |
| Trust that data from different providers is comparable | One canonical bar contract, enforced by the engine for every provider: UTC open-time stamps aligned to the interval, daily bars at 00:00 UTC of the session date, trade-only bars (no quote or empty bars), base-unit volume, unadjusted fixed-point prices, one source per series. Checked by a cross-provider identity test and on 10.3M real Massive bars (`docs/design/03-data.md` §4.1.3) | ✅ built |
| Compute indicators without look-ahead | 307 indicators: `fta data bars … --ind rsi:14`, `fta data indicators`, read-only SQL `fta data query` with window functions; MCP `data_read` (`indicators`, `catalog`, `sql`). Every value is causal; the 3 textbook look-ahead indicators are served causally | ✅ built (M3c) |
| Use the full indicator library inside an agent | `ctx.indicator("rsi:14")` in `on_start`, `ctx.value(h)` in `on_bar`: the host computes it (Ta.Compute), causal and identical to backtest features; see `examples/rsi-revert` | ✅ built |
| Ask *any* analytical question | One SQL catalog over market data, runs, trades, decisions and ledgers, with cost estimates before running (§14.3) | M2–M3 |
| Screen ideas in seconds | Vectorized signal lab (IC, quantile returns); **every evaluation counts as a trial** (§14.5) | M3 |
| Run many variants without micromanaging | **Experiments as code**: hypothesis, parameter space, tests and success criteria in one file; the result is a verdict (§14.4) | M4 |
| Not fool itself | **Trial accounting** (deflated Sharpe, probability of overfitting); baselines and null tests first; robustness scorecard; costs calibrated from real fills (§13.2) | M4 |
| Remember across sessions | **Research journal** with negative results, searchable; **session briefs** to resume work (§13.3, §14.7) | M2–M4 |
| Understand *why* a trade happened | Decision logs, plus **time-travel debugging** (replay to any timestamp, find the first divergence between two runs) (§14.8) | M4 |
| Get human decisions without blocking | **Approvals queue** with auto-generated decision briefs, answerable from a phone with 2FA (§14.7) | M4 |
| Get forward evidence quickly | **Shadow fleet**: many candidates on live feeds at once, orders recorded but never sent (§13.4) | M5 (or once ≥ 2 candidates exist) |
| Work alongside other AIs and humans | Claims on research questions, a shared journal, idempotent calls (`request_id`), fair-share compute (§14.9) | M4–M6 |

## 5. The workflow

1. **Search** the research journal: has this idea been tried, and what killed it?
2. **Pre-register** the hypothesis: an experiment spec with its success criteria, before running anything.
3. **Screen** quickly in the signal lab. This is cheap, but every evaluation is counted.
4. **Build** the agent: a small Rust strategy (`on_bar` → `ctx.target(...)`) or a DAG bundle.
5. **Backtest** the real binary. Results are deterministic and carry a manifest.
6. **Validate honestly**: trial-adjusted metrics, baselines and null tests, the robustness scorecard, cost sensitivity, and the locked holdout (gate runs only).
7. **Shadow, then paper**: forward evidence on live data, with no capital at risk.
8. **Request promotion**: a decision brief goes to a human. **Humans approve live trading.**
9. **Ramp**: capital starts small (5%) and grows only while live results stay in the expected range.
10. **Retire** when the pre-declared rules fire. A post-mortem goes into the journal for the next idea.

## 6. Guarantees an AI can rely on (and can't break)

These are the invariants of §0.6, enforced by the system and covered by tests:

1. **One writer per broker account:** no duplicate orders, even across failover.
2. **No order reaches a broker before it's durably recorded.**
3. **Agents hold no keys and open no network connections.** The server is their only gateway.
4. **The risk kernel has the last word.** Risk rules and the allocator can only *restrict*.
5. **The same artifact runs in every mode**, and every run is reproducible.
6. **No look-ahead.**
7. **The holdout is readable only by gate runs, and every trial is counted.**
8. **Evidence is append-only, signed and re-verified** before promotion.
9. **AIs never approve** capital, limits, secrets or membership.
10. **Fail closed**: a sealed vault, lost quorum or unknown kill-switch state means no new orders.
11. **Secrets never leave the vault** in readable form, except as short-lived leases to the workloads allowed them. Never to agents or AI principals.

## 7. Connecting an AI agent today

```bash
# Backfill real data and backtest on it:
fta data sync massive stocks-day --from 2024-01-01 --instruments AAPL.US
fta test target/debug/ref-trend --dataset lake:AAPL.US:1d:2024-01-01..2024-12-31

# Create and iterate on an agent:
fta agent new my-bot && cd my-bot && fta agent dev --once

# Run it continuously (paper) and talk to it:
fta agent deploy bot target/debug/my-bot -p fast=10
fta agent call bot status

# Once, as the human owner:
fta server start
fta vault init                     # store the unseal shares safely
fta auth totp enroll               # 2FA for human-only operations
fta principal add research-bot --kind ai --role developer --owner <you>
# → prints FTA_TOKEN for the agent (shown once)
```

MCP client configuration (works with any MCP client):

```json
{ "mcpServers": { "fta": { "command": "fta", "args": ["mcp"],
    "env": { "FTA_TOKEN": "fta_…" } } } }
```

Tools available to an AI developer today include:
- `whoami`, `server_status`;
- `run_backtest`, `run_read`;
- `audit_list`, `audit_verify` (operator role);
- `secret_list`, `vault_status` (metadata only);
- `vault_seal`, `server_shutdown` (operator role; restrictive actions only).

## 8. Honest limits

- **No platform guarantees profits.** fta's job is to make honest testing cheap, kill false discoveries early, and keep survivors small until they prove themselves.
- **Same-user processes are a known gap.** Before the owner enrolls 2FA, any process running as the same OS user can act as the owner. Enroll 2FA right after `fta vault init`. Running `ftad` as a dedicated OS user comes later (M4c/M7).
- **Agents aren't sandboxed yet.** Agent processes get a cleared environment and a private socket, but OS-level isolation (no network, resource limits) arrives in M2b.
- **Data is synthetic for now.** Market data is the bundled dev dataset; real Coinbase and Kraken data arrives in M3.
- **1-minute data needs the fast path.** Each bar currently costs about 32 µs, round trip included, so 1-minute data is slower than the < 10 s inner-loop target. The batched T2 fast path in M4 is what closes that gap.
