//! fta domain logic (layer L1, AGPL): `docs/design/07-modules.md` §8.0.
//!
//! All pure, deterministic logic lives here as modules, each a sans-IO
//! [`StateMachine`](fta_core::StateMachine) or a set of pure functions. Modules are added in the
//! milestone that needs them (ADR-0004):
//!
//! - [`auth`] (M1b): principals, roles, the operation catalog and authorization rules.
//! - [`audit`] (M1b): the hash-chained, append-only audit log.
//! - [`backtest`] (M2a): simulated exchange, portfolio and run metrics (fills at the next open).
//! - [`synth`] (M2a): deterministic synthetic markets and the bundled dev dataset.
//! - [`totp`] (M1c2): RFC 6238 one-time codes for step-up authentication.
//! - [`vault`] (M1c): envelope encryption, seals (passphrase, Shamir) and secret records.
//!
//! Rules (checked by `cargo xtask layers` and clippy): no I/O, no async runtime, no wall-clock time.

pub mod audit;
pub mod auth;
pub mod backtest;
pub mod synth;
pub mod totp;
pub mod vault;
