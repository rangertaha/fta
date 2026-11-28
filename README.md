# fta

**fta** is a platform for **developing, testing and running trading agents**, written in Rust for Linux.

You build agents locally as binaries (or no-compile strategy bundles), iterate quickly against honest backtests, then publish them to servers that train, test and run them in shadow, paper and live modes. Servers provide agents with market data, live feeds, broker access and compute. A laptop can trade live on its own, or hand off to cloud servers so it can be turned off.

> **Status: design phase.** The architecture is documented; implementation has not started yet.

## Documentation

📖 **Design documentation: <https://rangertaha.github.io/fta/>**, also readable in [`docs/design/`](docs/design/README.md).

Start with the [overview](docs/design/README.md), which covers:
- the north star (fast, trustworthy iteration loops);
- the unified architecture (three planes, six concepts, five paths, eleven invariants);
- the deployment options.

## Highlights

- **One artifact, every mode**: the same agent binary runs in train, backtest, shadow, paper and live.
- **Honest research**: trial accounting, baselines and null tests, a robustness scorecard, a locked holdout, and a strategy lifecycle with a capital ramp and retirement rules.
- **Built for human and AI developers**: a CLI and an MCP server with the same capabilities. AIs work freely in the research plane, and humans approve anything that touches capital.
- **Safe trading plane**: one writer per account, orders committed before they reach the broker, a non-bypassable risk kernel, fail-closed behaviour, and a built-in secrets manager.
- **Scales from one laptop to a cluster**: QUIC + mTLS between servers, Raft-backed control, failover, and load-balanced and stateful services.
- **Extensible**: data providers, brokers, indicators, risk rules and more as built-in, WASM or process plugins.

## Building the docs locally

```sh
cargo install mdbook --version 0.4.40   # once
mdbook serve docs --open
```

## License

- **Core** (server, CLI, engine): [AGPL-3.0-or-later](LICENSE).
- **SDK and interfaces** (`fta-core`, `fta-proto`, `fta-ta`, `fta-spi`, `fta-agent`, `fta-testkit`, `proto/`, `wit/`): [MIT](LICENSE-MIT), so your agents, strategies and plugins can stay proprietary.

See [ADR-0002](docs/adr/0002-licensing.md).
