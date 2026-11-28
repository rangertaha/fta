//! fta RPC (layer `adapter`, MIT).
//!
//! - [`api`]: gRPC client and server stubs for the client API (`fta.api.v1`). Message types are
//!   re-exported from `fta_proto`.
//! - [`uds`]: gRPC over Unix domain sockets (the local transport for CLI ⇄ ftad and agent ⇄ ftad).
//! - [`paths`]: standard locations of an instance's data directory and client socket, shared by
//!   `ftad` and `fta` so they always agree.
//!
//! MIT-licensed because agents link it (ADR-0002); it sits in the `adapter` layer because it does
//! network I/O (ADR-0004 amendment).

pub mod auth;
pub mod paths;
pub mod tls;
pub mod uds;

pub use tonic;

/// The client API (`fta.api.*`): service stubs plus the shared message types.
pub mod api {
    /// Version 1 of the client API.
    #[allow(missing_docs, clippy::all)]
    pub mod v1 {
        pub use fta_proto::api::v1::*;
        include!(concat!(env!("OUT_DIR"), "/fta.api.v1.rs"));
    }
}

/// The host protocol (`fta.host.*`): service stubs plus the shared message types.
pub mod host {
    /// Version 1 of the host protocol.
    #[allow(missing_docs, clippy::all)]
    pub mod v1 {
        pub use fta_proto::host::v1::*;
        include!(concat!(env!("OUT_DIR"), "/fta.host.v1.rs"));
    }
}
