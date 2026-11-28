//! fta wire formats (layer L0, MIT): `docs/design/01-cluster.md` §2.5.
//!
//! Protobuf schemas for the host protocol (agent ⇄ ftad), the client API and the cluster protocol
//! live in `proto/` and are compiled here (prost + tonic) from M1, together with the batch/delta
//! market-data codecs and the Arrow IPC envelope (M3).

/// Host protocol id (agent ⇄ local ftad).
pub const HOST_PROTOCOL: &str = "fta.host.v1";
/// Client API protocol id (CLI / MCP ⇄ ftad).
pub const API_PROTOCOL: &str = "fta.api.v1";
/// Cluster protocol id (ftad ⇄ ftad).
pub const CLUSTER_PROTOCOL: &str = "fta.cluster.v1";
