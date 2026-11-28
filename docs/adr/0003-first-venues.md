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
