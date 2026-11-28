<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 5. Trading core
- **Order manager** as a deterministic state machine on the account WAL (§2.4): the FIX order lifecycle, and contingent orders (OCO, bracket) handled in the order manager. Execution algorithms (TWAP, VWAP) live in the `ExecEngine`, so they survive agent restarts.
- **Risk kernel**, using pre-trade controls in the SEC 15c3-5 / FIA style:
  - max order size and notional;
  - position and exposure limits per account **and globally**;
  - **per-deployment capital limits** (max notional, gross exposure, loss budget) **set by the allocator and the capital ramp** (§13.5). The kernel enforces them like any hard limit; the allocator can only lower them below the account and global limits, never raise them;
  - order-rate and message-rate throttles;
  - price collars against the last trade and NBBO (fat-finger protection);
  - restricted lists;
  - a daily-loss stop;
  - **cancel-on-disconnect**.
- **Kill switches**, each committed to Raft and enforced by every server:
  - `fta kill <deployment|account>`;
  - **`fta kill --all`**.
  
  A server that can't confirm the kill-switch state (no Raft majority) **fails closed** for new orders.
- **Ledger and accounting** (a `projection` of the account order logs, plus broker statements):
  - a **double-entry ledger** per account and currency covering fills, fees, funding, interest, transfers and corporate actions;
  - **multi-currency PnL** (realized and unrealized) converted at recorded FX rates;
  - a cash and margin view, and PnL attribution per agent, deployment and instrument;
  - a **daily reconcile against broker statements** (cash, positions and fees). A break raises an alert and blocks the → live gate for that account;
  - commands: `fta ledger balance|pnl|statement|reconcile`. In backtests the ledger runs on the simulated exchange's fills, so backtest PnL and live PnL are computed the same way.
- **Simulated exchange** with pluggable LEAN-style models (§12): fill, fee, slippage, latency, partial-fill and order-book queue-position models (the queue model only when L2 data exists).
- Brokers (ADR-0003): **Coinbase (Advanced Trade) first, then Kraken** (spot + futures). **Paper** = fta's simulated paper account on live venue feeds (calibrated fills, separate paper ledger), plus the venues' sandbox or demo environments for order-path tests where they exist. **Live** starts with tiny capital through the capital ramp (M4c).
