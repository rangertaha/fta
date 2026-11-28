//! The client API services. Every method authorizes the caller and records the outcome in the
//! audit log ([`Identity`]).

use crate::identity::Identity;
use fta_core::Nanos;
use fta_engine::audit::{AuditEntry, Outcome};
use fta_engine::auth::{Kind, Op, Principal, Role};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::audit_service_server::AuditService;
use fta_rpc::api::v1::principal_service_server::PrincipalService;
use fta_rpc::api::v1::server_service_server::ServerService;
use fta_spi::ports::{Clock, KvStore};
use std::collections::BTreeSet;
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

fn kind_to_pb(k: Kind) -> i32 {
    match k {
        Kind::Human => pb::PrincipalKind::Human as i32,
        Kind::Ai => pb::PrincipalKind::Ai as i32,
    }
}

fn kind_from_pb(v: i32) -> Result<Kind, Status> {
    match pb::PrincipalKind::try_from(v) {
        Ok(pb::PrincipalKind::Human) => Ok(Kind::Human),
        Ok(pb::PrincipalKind::Ai) => Ok(Kind::Ai),
        _ => Err(Status::invalid_argument("kind must be human or ai")),
    }
}

fn principal_to_pb(p: &Principal) -> pb::Principal {
    pb::Principal {
        name: p.name.clone(),
        kind: kind_to_pb(p.kind),
        roles: p.roles.iter().map(|r| r.name().to_owned()).collect(),
        owner: p.owner.clone().unwrap_or_default(),
        created_at_ns: p.created_at.raw(),
        disabled: p.disabled,
    }
}

fn audit_to_pb(e: &AuditEntry) -> pb::AuditEntry {
    let outcome = match e.outcome {
        Outcome::Allowed => pb::AuditOutcome::Allowed,
        Outcome::Denied => pb::AuditOutcome::Denied,
        Outcome::Failed => pb::AuditOutcome::Failed,
    };
    pb::AuditEntry {
        seq: e.seq,
        ts_ns: e.ts.raw(),
        principal: e.principal.clone(),
        op: e.op.clone(),
        outcome: outcome as i32,
        detail: e.detail.clone(),
        prev_hash: e.prev.to_string(),
        hash: e.hash.to_string(),
    }
}

/// `fta.api.v1.ServerService`.
pub(crate) struct ServerApi<K: KvStore, C: Clock> {
    pub info: ServerInfo,
    pub id: Arc<Identity<K, C>>,
    pub shutdown: watch::Sender<bool>,
}

impl<K: KvStore, C: Clock> Clone for ServerApi<K, C> {
    fn clone(&self) -> Self {
        Self {
            info: self.info.clone(),
            id: self.id.clone(),
            shutdown: self.shutdown.clone(),
        }
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> ServerService for ServerApi<K, C> {
    async fn status(
        &self,
        req: Request<pb::StatusRequest>,
    ) -> Result<Response<pb::StatusResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::ServerStatus).await?;
        self.id
            .record(&p.name, Op::ServerStatus.name(), Outcome::Allowed, "")
            .await?;
        Ok(Response::new(pb::StatusResponse {
            version: crate::VERSION.to_owned(),
            instance: self.info.instance.clone(),
            pid: std::process::id(),
            started_at_ns: self.info.started_at.raw(),
            now_ns: self.id.now().raw(),
            data_dir: self.info.data_dir.clone(),
            socket_path: self.info.socket_path.clone(),
            api: fta_proto::API_PROTOCOL.to_owned(),
        }))
    }

    async fn shutdown(
        &self,
        req: Request<pb::ShutdownRequest>,
    ) -> Result<Response<pb::ShutdownResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::ServerShutdown).await?;
        let reason = req.into_inner().reason;
        self.id
            .record(
                &p.name,
                Op::ServerShutdown.name(),
                Outcome::Allowed,
                &reason,
            )
            .await?;
        tracing::info!(principal = %p.name, reason = %reason, "shutdown requested");
        self.shutdown.send_replace(true);
        Ok(Response::new(pb::ShutdownResponse {}))
    }
}

/// `fta.api.v1.PrincipalService`.
pub(crate) struct PrincipalApi<K: KvStore, C: Clock> {
    pub id: Arc<Identity<K, C>>,
}

impl<K: KvStore, C: Clock> Clone for PrincipalApi<K, C> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
        }
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> PrincipalService for PrincipalApi<K, C> {
    async fn who_am_i(
        &self,
        req: Request<pb::WhoAmIRequest>,
    ) -> Result<Response<pb::WhoAmIResponse>, Status> {
        let (p, by) = self.id.authorize(&req, Op::WhoAmI).await?;
        self.id
            .record(&p.name, Op::WhoAmI.name(), Outcome::Allowed, by.name())
            .await?;
        Ok(Response::new(pb::WhoAmIResponse {
            principal: Some(principal_to_pb(&p)),
            authenticated_by: by.name().to_owned(),
            totp_enrolled: self.id.totp_enrolled(&p.name).await?,
        }))
    }

    async fn list(
        &self,
        req: Request<pb::ListPrincipalsRequest>,
    ) -> Result<Response<pb::ListPrincipalsResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::PrincipalList).await?;
        let all = self.id.list().await?;
        self.id
            .record(&p.name, Op::PrincipalList.name(), Outcome::Allowed, "")
            .await?;
        Ok(Response::new(pb::ListPrincipalsResponse {
            principals: all.iter().map(principal_to_pb).collect(),
        }))
    }

    async fn add(
        &self,
        req: Request<pb::AddPrincipalRequest>,
    ) -> Result<Response<pb::AddPrincipalResponse>, Status> {
        let (caller, _) = self.id.authorize(&req, Op::PrincipalAdd).await?;
        let r = req.into_inner();
        let kind_name = match pb::PrincipalKind::try_from(r.kind) {
            Ok(pb::PrincipalKind::Human) => "human",
            Ok(pb::PrincipalKind::Ai) => "ai",
            _ => "?",
        };
        let detail = format!(
            "name={} kind={kind_name} roles={} owner={}",
            r.name,
            r.roles.join(","),
            r.owner
        );
        let result = async {
            let kind = kind_from_pb(r.kind)?;
            let roles = r
                .roles
                .iter()
                .map(|s| {
                    Role::parse(s)
                        .ok_or_else(|| Status::invalid_argument(format!("unknown role {s:?}")))
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
            let owner = (!r.owner.is_empty()).then(|| r.owner.clone());
            self.id.add(&r.name, kind, roles, owner).await
        }
        .await;
        match result {
            Ok((p, token)) => {
                self.id
                    .record(
                        &caller.name,
                        Op::PrincipalAdd.name(),
                        Outcome::Allowed,
                        &detail,
                    )
                    .await?;
                Ok(Response::new(pb::AddPrincipalResponse {
                    principal: Some(principal_to_pb(&p)),
                    token,
                }))
            }
            Err(status) => {
                let d = format!("{detail}: {}", status.message());
                self.id
                    .record(&caller.name, Op::PrincipalAdd.name(), Outcome::Failed, &d)
                    .await?;
                Err(status)
            }
        }
    }

    async fn remove(
        &self,
        req: Request<pb::RemovePrincipalRequest>,
    ) -> Result<Response<pb::RemovePrincipalResponse>, Status> {
        let (caller, _) = self.id.authorize(&req, Op::PrincipalRemove).await?;
        let name = req.into_inner().name;
        match self.id.remove(&name).await {
            Ok(()) => {
                self.id
                    .record(
                        &caller.name,
                        Op::PrincipalRemove.name(),
                        Outcome::Allowed,
                        &name,
                    )
                    .await?;
                Ok(Response::new(pb::RemovePrincipalResponse {}))
            }
            Err(status) => {
                let d = format!("{name}: {}", status.message());
                self.id
                    .record(
                        &caller.name,
                        Op::PrincipalRemove.name(),
                        Outcome::Failed,
                        &d,
                    )
                    .await?;
                Err(status)
            }
        }
    }
}

/// `fta.api.v1.AuditService`.
pub(crate) struct AuditApi<K: KvStore, C: Clock> {
    pub id: Arc<Identity<K, C>>,
}

impl<K: KvStore, C: Clock> Clone for AuditApi<K, C> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
        }
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> AuditService for AuditApi<K, C> {
    async fn list(
        &self,
        req: Request<pb::ListAuditRequest>,
    ) -> Result<Response<pb::ListAuditResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::AuditList).await?;
        let r = req.into_inner();
        let limit = match r.limit {
            0 => 50,
            n => n.min(1000) as usize,
        };
        // Read first, then record, so the listing shows the log as it was when asked.
        let entries = self.id.audit_list(limit, r.before_seq).await?;
        self.id
            .record(&p.name, Op::AuditList.name(), Outcome::Allowed, "")
            .await?;
        Ok(Response::new(pb::ListAuditResponse {
            entries: entries.iter().map(audit_to_pb).collect(),
        }))
    }

    async fn verify(
        &self,
        req: Request<pb::VerifyAuditRequest>,
    ) -> Result<Response<pb::VerifyAuditResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::AuditVerify).await?;
        let (n, broken) = self.id.audit_verify().await?;
        self.id
            .record(&p.name, Op::AuditVerify.name(), Outcome::Allowed, "")
            .await?;
        Ok(Response::new(match broken {
            None => pb::VerifyAuditResponse {
                ok: true,
                entries: n,
                first_bad_seq: 0,
                reason: String::new(),
            },
            Some(b) => pb::VerifyAuditResponse {
                ok: false,
                entries: n,
                first_bad_seq: b.seq,
                reason: b.reason.to_owned(),
            },
        }))
    }
}
