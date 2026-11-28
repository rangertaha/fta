//! The fta agent SDK (MIT): `docs/design/02-agents.md` §3.4.
//!
//! Agents are binaries that wrap a strategy and talk to their local `ftad` over the host protocol.
//! The SDK (`Agent::builder(..).strategy(..).run()`), the conformance kit and the DAG-bundle runner
//! core arrive in M2. It depends only on `fta-core`, `fta-proto` and `fta-ta` (checked by
//! `cargo xtask layers`).

pub use fta_core as core;

/// The SDK version, reported to `ftad` in the host-protocol handshake.
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");
