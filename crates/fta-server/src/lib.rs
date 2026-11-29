//! `ftad`, the fta server (layer `app`, AGPL): adapters, services, the client API and the host
//! protocol, wired together. See `docs/design/README.md` §0 and `docs/design/07-modules.md`.
//!
//! - M1a: the daemon. It owns a data directory (exclusive lock), serves the client API
//!   (`fta.api.v1`) on a private Unix socket, and shuts down gracefully.
//! - M1b: the embedded SurrealDB state store, principals and roles, and the hash-chained audit
//!   log ([`identity`]).
//! - M1c: the secrets vault ([`vault`]).
//! - M1d: remote access over mTLS ([`pki`], [`remote`]).
//! - M1f: Prometheus metrics ([`metrics`]) and JSON logs.
//! - M2a: backtests of agent binaries over the host protocol ([`runs`]).

pub mod adapters;
mod agent_host;
pub mod clock;
pub mod config;
pub mod daemon;
pub mod data;
pub mod identity;
pub mod lock;
pub mod metrics;
pub mod pki;
pub mod registry;
pub mod remote;
pub mod runs;
pub mod runtime;
pub mod sandbox;
mod service;
pub mod supervisor;
pub mod vault;

/// The server version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
