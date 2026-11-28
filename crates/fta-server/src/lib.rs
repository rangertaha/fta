//! `ftad`, the fta server (layer L6, AGPL): adapters (L3), services (L4), the API and host
//! protocol (L5), and wiring (L6). See `docs/design/README.md` §0 and `docs/design/07-modules.md`.
//!
//! Adapters are added per milestone behind cargo features; each must pass its port's contract
//! suite from `fta-testkit`.

/// The server version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
