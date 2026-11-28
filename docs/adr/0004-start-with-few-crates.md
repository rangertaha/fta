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
