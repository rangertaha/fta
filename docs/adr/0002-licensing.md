# 0002. Licensing: AGPL core, MIT SDK and interfaces

- **Status**: Accepted
- **Date**: 2026-11-28

## Context
Agents link the SDK, and plugins implement the extension interfaces. A copyleft license on those crates would force distributed agents and plugins to be open source too. The core server, however, should stay open, including when it is offered as a hosted service.

## Decision
- **AGPL-3.0-or-later** (`LICENSE`) for the core: the server, CLI, engine and services.
- **MIT** (`LICENSE-MIT`) for the SDK and interfaces: `fta-core`, `fta-proto`, `fta-ta`, `fta-spi`, `fta-agent`, `fta-testkit`, `xtask`, plus `proto/` and `wit/`.
- **MIT crates must never depend on AGPL crates.** CI checks this with the layer check.

## Consequences
Strategies and plugins can stay proprietary. Changes to the core, including those deployed as a network service, must be shared under the AGPL. Anything an agent needs at build time (indicators, for example) must live in an MIT crate.
