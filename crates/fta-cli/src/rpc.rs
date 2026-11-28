//! Connecting to ftad: the Unix socket plus the caller's token (`FTA_TOKEN`), if any.

use crate::Target;
use anyhow::{Result, anyhow};
use fta_rpc::auth::Bearer;
use fta_rpc::tonic::Status;
use fta_rpc::tonic::service::interceptor::InterceptedService;
use fta_rpc::tonic::transport::Channel;

/// A channel that attaches the caller's token to every request.
pub type Ch = InterceptedService<Channel, Bearer>;

/// Connects to the instance's socket, or `None` if no server is listening.
pub async fn try_connect(t: &Target) -> Result<Option<(Channel, Bearer)>> {
    let bearer = Bearer::from_env().map_err(|s| anyhow!("FTA_TOKEN: {}", s.message()))?;
    Ok(fta_rpc::uds::connect(&t.socket)
        .await
        .ok()
        .map(|ch| (ch, bearer)))
}

/// Connects, or fails with a helpful message if the server isn't running.
pub async fn connect(t: &Target) -> Result<(Channel, Bearer)> {
    try_connect(t).await?.ok_or_else(|| {
        anyhow!(
            "ftad (instance {}) is not running: no server on {}. Start it with `fta server start`.",
            t.instance,
            t.socket.display()
        )
    })
}

/// Turns a gRPC error into a short, human-readable error.
pub fn status_err(s: Status) -> anyhow::Error {
    use fta_rpc::tonic::Code;
    let what = match s.code() {
        Code::PermissionDenied => "permission denied",
        Code::Unauthenticated => "not authenticated",
        Code::InvalidArgument => "invalid request",
        Code::NotFound => "not found",
        Code::AlreadyExists => "already exists",
        Code::FailedPrecondition => "not allowed now",
        Code::Unavailable => "server unavailable",
        _ => "server error",
    };
    anyhow!("{what}: {}", s.message())
}
