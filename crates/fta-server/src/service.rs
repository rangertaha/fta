//! `fta.api.v1.ServerService`.

use fta_core::Nanos;
use fta_rpc::api::v1::server_service_server::ServerService;
use fta_rpc::api::v1::{ShutdownRequest, ShutdownResponse, StatusRequest, StatusResponse};
use fta_spi::ports::Clock;
use std::sync::Arc;
use tokio::sync::watch;
use tonic::{Request, Response, Status};

/// Static facts about the running server, reported by `Status`.
#[derive(Clone, Debug)]
pub(crate) struct ServerInfo {
    pub instance: String,
    pub data_dir: String,
    pub socket_path: String,
    pub started_at: Nanos,
}

pub(crate) struct ServerApi<C: Clock> {
    pub info: ServerInfo,
    pub clock: Arc<C>,
    pub shutdown: watch::Sender<bool>,
}

#[tonic::async_trait]
impl<C: Clock + 'static> ServerService for ServerApi<C> {
    async fn status(
        &self,
        _req: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        Ok(Response::new(StatusResponse {
            version: crate::VERSION.to_owned(),
            instance: self.info.instance.clone(),
            pid: std::process::id(),
            started_at_ns: self.info.started_at.raw(),
            now_ns: self.clock.now().raw(),
            data_dir: self.info.data_dir.clone(),
            socket_path: self.info.socket_path.clone(),
            api: fta_proto::API_PROTOCOL.to_owned(),
        }))
    }

    async fn shutdown(
        &self,
        req: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        let reason = req.into_inner().reason;
        tracing::info!(reason = %if reason.is_empty() { "client request" } else { reason.as_str() }, "shutdown requested");
        self.shutdown.send_replace(true);
        Ok(Response::new(ShutdownResponse {}))
    }
}
