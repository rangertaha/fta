//! fta domain logic (layer L1, AGPL): `docs/design/07-modules.md` §8.0.
//!
//! All pure, deterministic logic lives here as modules, each a sans-IO
//! [`StateMachine`](fta_core::StateMachine) or a set of pure functions. Modules are added in the
//! milestone that needs them (ADR-0004):
//!
//! - [`auth`] (M1b): principals, roles, the operation catalog and authorization rules.
//! - [`audit`] (M1b): the hash-chained, append-only audit log.
//!
//! Rules (checked by `cargo xtask layers` and clippy): no I/O, no async runtime, no wall-clock time.

pub mod audit;
pub mod auth;
