//! `ftad`, the fta server (layer `app`, AGPL): adapters, services, the client API and the host
//! protocol, wired together. See `docs/design/README.md` §0 and `docs/design/07-modules.md`.
//!
//! M1a: the daemon itself. It owns a data directory (exclusive lock), serves the client API
//! (`fta.api.v1`) on a private Unix socket, and shuts down gracefully.

pub mod clock;
pub mod config;
pub mod daemon;
pub mod lock;
mod service;

/// The server version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
