# 0004. Start with ~10 crates; split on demand

- **Status**: Accepted
- **Date**: 2026-11-28

## Context
The design defines about 56 logical modules (`docs/design/07-modules.md`). Creating that many crates up front adds build, CI and maintenance overhead before any of them has code.

## Decision
- Start with **10 crates**. The logical modules become **Rust modules** inside them, with the same layering, which `cargo xtask layers` enforces at module level.
- A module is split into its own crate only when it:
  - crosses a **license boundary**;
  - needs **isolation of heavy dependencies** (compile time);
  - must be **published separately**; or
  - its compile time or test isolation demands it.

## Consequences
The boundaries stay the same, with far less overhead. A split is a mechanical refactor, because the modules already respect the ports-and-adapters boundaries.

## Amendment (2026-11-28, M0)
The internal **port traits** (`Clock`, `BlobStore`, `KvStore`, …) live in **`fta-spi`** (MIT, layer `interface`), not in `fta-engine`. Two reasons:
- `fta-testkit` is MIT and must implement fakes for the ports, so the ports can't sit in an AGPL crate;
- domain logic in `fta-engine` is sans-IO and never uses ports; only services in `fta-server` do.

## Amendment 2 (2026-11-28, M1a): an 11th crate, `fta-rpc`, and the `adapter` layer
- gRPC stubs need `tonic`, which is not allowed in sans-IO layers, and agents need the stubs too, so they must be MIT. **`fta-rpc`** (MIT) holds:
  - the gRPC client and server stubs;
  - the Unix-socket transport;
  - the standard instance paths shared by `ftad` and `fta`.
- It sits in a new **`adapter`** layer (L3: I/O allowed). The layer order is `base < domain < interface < adapter < test < app`, enforced by `cargo xtask layers`.
- `fta-proto` keeps only the protobuf **messages** (prost, no networking). `fta-rpc` generates the service stubs against them with `extern_path`, so there is one set of message types.
- This is the split rule in action: a license boundary plus isolation of heavy dependencies.

## Amendment (2026-11-28): `fta-data`
A 12th library crate, **`fta-data`** (AGPL, adapter layer), holds the historical-data providers, the canonical `md.bars` schema, the local Delta lake and backfill. It is split out because it brings the heavy DataFusion and delta-rs stack, which the CLI and the agent SDK must never compile. Only `fta-server` depends on it.

## Amendment (2026-11-28): `fta-indicators`
A 13th library crate, **`fta-indicators`** (AGPL, domain layer, no dependencies), holds the 307-indicator library ported from the author's `massive-ta`. It stays AGPL by the owner's decision. MIT agents keep `fta-ta` in-process and reach the full library through the host. The SQL window functions live in `fta-data`, because DataFusion is not allowed in the domain layer.
