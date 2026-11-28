//! fta wire formats (layer L0, MIT): `docs/design/01-cluster.md` §2.5.
//!
//! Protobuf **messages** generated from `proto/` (prost). gRPC service stubs live in `fta-rpc`,
//! which keeps this crate free of networking code. Batch/delta market-data codecs and the Arrow
//! IPC envelope arrive in M3.

/// Host protocol id (agent ⇄ local ftad).
pub const HOST_PROTOCOL: &str = "fta.host.v1";
/// Client API protocol id (CLI / MCP ⇄ ftad).
pub const API_PROTOCOL: &str = "fta.api.v1";
/// Cluster protocol id (ftad ⇄ ftad).
pub const CLUSTER_PROTOCOL: &str = "fta.cluster.v1";

/// The client API (`fta.api.*`).
pub mod api {
    /// Version 1 of the client API.
    #[allow(missing_docs, clippy::all)]
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/fta.api.v1.rs"));
    }
}

/// The host protocol (`fta.host.*`): agent ⇄ local ftad.
pub mod host {
    /// Version 1 of the host protocol.
    #[allow(missing_docs, clippy::all)]
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/fta.host.v1.rs"));
    }
}
