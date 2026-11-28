//! fta domain logic (layer L1, AGPL): `docs/design/07-modules.md` §8.0.
//!
//! All pure, deterministic logic lives here as modules, each a sans-IO
//! [`StateMachine`](fta_core::StateMachine) or pure function set: `oms`, `risk`, `simx`, `lease`,
//! `feed`, `sched`, `gates`, `balance`, `manifest`, `shard`, `eval`, `alloc`, `lifecycle`,
//! `experiment`, `search`. Modules are added in the milestone that needs them (ADR-0004).
//!
//! Rules (checked by `cargo xtask layers` and clippy): no I/O, no async runtime, no wall-clock time.
