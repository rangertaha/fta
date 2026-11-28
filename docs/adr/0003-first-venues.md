# 0003. First venues: Coinbase and Kraken

- **Status**: Accepted
- **Date**: 2026-11-28

## Context
The first provider and broker plugins must target venues the owner can legally use. Binance.com isn't available to US residents.

## Decision
- **Coinbase (Advanced Trade API)** is the first venue for data and execution. **Kraken (spot, plus Kraken Futures)** is second.
- **Paper trading** uses fta's **simulated paper account on live venue feeds** (calibrated simulated fills, a separate paper ledger), because full-fidelity spot testnets are limited. The M0 dependency spike verifies which sandbox or demo environments actually exist (e.g. the Coinbase Advanced Trade sandbox, the Kraken Futures demo) and uses them for order-path testing where available.
- Live trading starts with **tiny capital** through the capital ramp (§13.5).
- Broker-side safety nets are used where the venue offers them, e.g. Kraken's dead man's switch (`CancelAllOrdersAfter`).

## Consequences
Plugins are written against the Coinbase and Kraken APIs first. Examples in the design docs that use `BINANCE` are illustrative only.

## Findings from the M0 check (2026-11-28)
- **Coinbase Advanced Trade sandbox** (`api-sandbox.coinbase.com/api/v3/brokerage/…`) returns **static, mocked responses** in the production format; there is no real matching. Error cases can be triggered with an `X-Sandbox` header. **Use**: request and response format tests and error-handling tests of the Coinbase broker plugin. **Not usable** for fills, so paper trading stays on fta's simulated paper account.
- **Coinbase derivatives**: INTX perpetuals reportedly moved to a separate gateway on 2026-10-01. Spot and US futures remain on the Advanced Trade API. The first plugin targets **spot**.
- **Kraken Spot**: there is no self-service sandbox; a **UAT environment is available on request** through an account manager. **Action**: request UAT access before M4 for order-path tests.
- **Kraken Futures demo** (`demo-futures.kraken.com`): the developer docs describe it as self-service, but a support article says it was shut down and access now goes through the API team. **Action**: verify when the Kraken plugin starts. It is not on the critical path.
- **Consequence**: this confirms the paper-trading decision. Sandboxes are used for **contract tests of the broker plugins**, not for paper trading.

## Amendment (2026-11-28): Massive as the first historical-data provider
- **Massive** (formerly Polygon.io) **flat files** are the first *historical* provider, ahead of Coinbase and Kraken history. They give bulk daily files for US stocks, global crypto, forex and US indices (one gzipped CSV per dataset per day, from an S3-compatible bucket), which is the fastest way to give backtests years of real data.
- Coinbase and Kraken remain the first venues for **live feeds and execution**. Their historical clients follow.
- Massive's aggregates are consolidated across venues, so they get their own venue codes (`AAPL.US`, `BTC-USD.CRYPTO`, `EUR-USD.FX`, `SPX.INDEX`). They are never confused with a single exchange's prices (`BTC-USD.COINBASE`).
