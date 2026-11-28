//! Identity, authorization and audit for every API call (invariant 9, §6.1, §6.5).
//!
//! How a caller is identified:
//! 1. **Socket peer check**: the connecting process's uid (`SO_PEERCRED`) must equal the owner of
//!    the data directory. Other users are rejected before anything else, on top of the
//!    socket's 0600 permissions.
//! 2. **Token**: with `authorization: Bearer <token>`, the caller acts as the token's principal
//!    (e.g. an AI agent). Only the token's SHA-256 is stored.
//! 3. **Local owner**: otherwise, the caller is the local owner principal, created as a human
//!    `admin` on first start.
//!
//! Every call is authorized with `fta_engine::auth::authorize` and recorded in the hash-chained
//! audit log, allowed or denied.
//!
//! Known limit (M1): a process running as the same OS user can omit the token and act as the
//! owner. Human-only operations get interactive step-up authentication in M1c/M1d.

use anyhow::{Context, Result, bail};
use fta_core::{ContentHash, Nanos};
use fta_engine::audit::{self, AuditChain, AuditEntry, Outcome};
use fta_engine::auth::{self, Kind, Op, Principal, Role};
use fta_spi::ports::{Clock, KvStore};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, OnceLock, Weak};
use tokio::sync::Mutex;
use tonic::transport::server::UdsConnectInfo;
use tonic::{Request, Status};

const PRINCIPAL: &str = "principal/";
const TOKEN: &str = "token/";
const AUDIT: &str = "audit/";
const OWNER: &[u8] = b"meta/owner";

fn audit_key(seq: u64) -> Vec<u8> {
    format!("{AUDIT}{seq:020}").into_bytes()
}

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

/// How the caller was identified.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthenticatedBy {
    /// The socket peer, acting as the local owner.
    LocalOwner,
    /// A bearer token.
    Token,
    /// A client certificate (remote mTLS).
    Certificate,
}

/// Key prefix mapping a client certificate fingerprint to its principal.
pub const CERT: &str = "remote/cert/";

/// A registered client certificate.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CertRecord {
    /// The principal the certificate authenticates.
    pub principal: String,
    /// When it was issued.
    pub issued_at: Nanos,
}

impl AuthenticatedBy {
    /// Wire name.
    pub fn name(self) -> &'static str {
        match self {
            Self::LocalOwner => "local-owner",
            Self::Token => "token",
            Self::Certificate => "certificate",
        }
    }
}

/// Identity, authorization and audit, over a key-value store and a clock.
pub struct Identity<K: KvStore, C: Clock> {
    kv: Arc<K>,
    clock: Arc<C>,
    owner: String,
    data_dir_uid: u32,
    chain: Mutex<AuditChain>,
    metrics: Arc<crate::metrics::Metrics>,
    /// Weak: the vault (which implements `StepUp`) holds this `Identity`; a strong reference
    /// here would be a cycle that keeps both, and the state store, alive forever.
    step_up: OnceLock<Weak<dyn StepUp>>,
}

pub use fta_rpc::auth::OTP_HEADER;

/// Second-factor verification for human-only operations (implemented by the vault, which holds
/// the TOTP secrets).
#[tonic::async_trait]
pub trait StepUp: Send + Sync {
    /// `true` if `principal` has enrolled a second factor.
    async fn enrolled(&self, principal: &str) -> Result<bool, Status>;
    /// Checks a one-time code for `principal`; `Ok` if the principal hasn't enrolled.
    async fn check(&self, principal: &str, code: Option<&str>) -> Result<(), Status>;
}

/// The one-time code sent with a request, if any.
pub fn otp_code<T>(req: &Request<T>) -> Option<&str> {
    req.metadata()
        .get(OTP_HEADER)?
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|c| !c.is_empty())
}

/// A principal name derived from the OS user name, or `owner` if it isn't valid.
pub fn owner_name_from_env() -> String {
    let user = std::env::var("USER").unwrap_or_default().to_lowercase();
    if auth::valid_name(&user) {
        user
    } else {
        "owner".into()
    }
}

/// Generates a random access token (`fta_` + 64 hex characters).
fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("randomness unavailable: {e}"))?;
    Ok(format!("fta_{}", ContentHash::from_bytes(bytes)))
}

fn token_key(token: &str) -> Vec<u8> {
    format!("{TOKEN}{}", ContentHash::of(token.as_bytes())).into_bytes()
}

impl<K: KvStore, C: Clock> Identity<K, C> {
    /// Opens identity over `kv`: bootstraps the owner principal on first start and recovers the
    /// audit chain head (refusing to start if the stored log is broken).
    pub async fn open(
        kv: Arc<K>,
        clock: Arc<C>,
        data_dir: &Path,
        default_owner: &str,
        metrics: Arc<crate::metrics::Metrics>,
    ) -> Result<Self> {
        let data_dir_uid = std::fs::metadata(data_dir)
            .with_context(|| format!("reading {}", data_dir.display()))?
            .uid();

        let owner = match kv.get(OWNER).await? {
            Some(name) => String::from_utf8(name).context("owner name is not UTF-8")?,
            None => {
                let p = Principal {
                    name: default_owner.to_owned(),
                    kind: Kind::Human,
                    roles: BTreeSet::from([Role::Admin]),
                    owner: None,
                    created_at: clock.now(),
                    disabled: false,
                };
                auth::validate(&p, None).context("bootstrap owner")?;
                kv.put(
                    format!("{PRINCIPAL}{}", p.name).as_bytes(),
                    &serde_json::to_vec(&p)?,
                )
                .await?;
                kv.put(OWNER, p.name.as_bytes()).await?;
                tracing::info!(owner = %p.name, "created the local owner principal (human, admin)");
                p.name
            }
        };

        let entries = Self::load_audit(&kv).await?;
        let head = match audit::verify(&entries) {
            Ok(head) => head,
            Err(broken) => bail!("audit log is broken ({broken}); refusing to start"),
        };

        let id = Self {
            kv,
            clock,
            owner,
            data_dir_uid,
            chain: Mutex::new(head),
            metrics,
            step_up: OnceLock::new(),
        };
        id.record(&id.owner.clone(), "server.start", Outcome::Allowed, "")
            .await
            .map_err(|s| anyhow::anyhow!("{s}"))?;
        Ok(id)
    }

    async fn load_audit(kv: &K) -> Result<Vec<AuditEntry>> {
        kv.scan_prefix(AUDIT.as_bytes())
            .await?
            .into_iter()
            .map(|(_, v)| serde_json::from_slice(&v).context("corrupt audit entry"))
            .collect()
    }

    /// Appends an audit entry.
    pub async fn record(
        &self,
        principal: &str,
        op: &str,
        outcome: Outcome,
        detail: &str,
    ) -> Result<(), Status> {
        let mut chain = self.chain.lock().await;
        let mut next = *chain;
        let entry = next.append(self.clock.now(), principal, op, outcome, detail);
        let bytes = serde_json::to_vec(&entry).map_err(store_err)?;
        self.kv
            .put(&audit_key(entry.seq), &bytes)
            .await
            .map_err(store_err)?;
        *chain = next;
        self.metrics.audit_entry();
        let label = match outcome {
            Outcome::Allowed => "allowed",
            Outcome::Denied => "denied",
            Outcome::Failed => "failed",
        };
        self.metrics.request(op, label);
        Ok(())
    }

    async fn principal(&self, name: &str) -> Result<Option<Principal>, Status> {
        match self
            .kv
            .get(format!("{PRINCIPAL}{name}").as_bytes())
            .await
            .map_err(store_err)?
        {
            Some(v) => serde_json::from_slice(&v).map(Some).map_err(store_err),
            None => Ok(None),
        }
    }

    /// A remote caller: identified only by its client certificate's fingerprint, looked up on
    /// every request (so revocation is immediate).
    async fn identify_remote<T>(
        &self,
        req: &Request<T>,
    ) -> Result<(Principal, AuthenticatedBy), Status> {
        let certs = req.peer_certs().ok_or_else(|| {
            Status::unauthenticated("remote callers must present a client certificate")
        })?;
        let leaf = certs
            .first()
            .ok_or_else(|| Status::unauthenticated("empty client certificate chain"))?;
        let fp = crate::pki::fingerprint_der(leaf.as_ref());
        let rec = self
            .kv
            .get(format!("{CERT}{fp}").as_bytes())
            .await
            .map_err(store_err)?
            .ok_or_else(|| {
                Status::unauthenticated("client certificate is not registered or was revoked")
            })?;
        let rec: CertRecord = serde_json::from_slice(&rec).map_err(store_err)?;
        let p = self
            .principal(&rec.principal)
            .await?
            .ok_or_else(|| Status::unauthenticated("certificate's principal no longer exists"))?;
        Ok((p, AuthenticatedBy::Certificate))
    }

    /// Looks up a principal by name.
    pub async fn get_principal(&self, name: &str) -> Result<Option<Principal>, Status> {
        self.principal(name).await
    }

    /// Identifies the caller (see module docs): Unix-socket callers by peer uid plus token or
    /// local owner; remote callers by client certificate.
    pub async fn identify<T>(
        &self,
        req: &Request<T>,
    ) -> Result<(Principal, AuthenticatedBy), Status> {
        let Some(uds) = req.extensions().get::<UdsConnectInfo>() else {
            return self.identify_remote(req).await;
        };
        let uid = uds.peer_cred.map(|cred| cred.uid());
        match uid {
            Some(uid) if uid == self.data_dir_uid => {}
            Some(uid) => {
                return Err(Status::permission_denied(format!(
                    "uid {uid} does not own this server's data directory"
                )));
            }
            None => return Err(Status::permission_denied("caller credentials unavailable")),
        }
        if let Some(token) = fta_rpc::auth::bearer_token(req) {
            let name = self
                .kv
                .get(&token_key(token))
                .await
                .map_err(store_err)?
                .ok_or_else(|| Status::unauthenticated("unknown or revoked token"))?;
            let name = String::from_utf8(name).map_err(store_err)?;
            let p = self
                .principal(&name)
                .await?
                .ok_or_else(|| Status::unauthenticated("token's principal no longer exists"))?;
            return Ok((p, AuthenticatedBy::Token));
        }
        let owner = self
            .principal(&self.owner)
            .await?
            .ok_or_else(|| Status::internal("owner principal missing"))?;
        Ok((owner, AuthenticatedBy::LocalOwner))
    }

    /// Identifies and authorizes the caller for `op`, auditing a denial.
    pub async fn authorize<T>(
        &self,
        req: &Request<T>,
        op: Op,
    ) -> Result<(Principal, AuthenticatedBy), Status> {
        let (p, by) = match self.identify(req).await {
            Ok(x) => x,
            Err(status) => {
                self.record("?", op.name(), Outcome::Denied, status.message())
                    .await?;
                return Err(status);
            }
        };
        if let Err(denied) = auth::authorize(&p, op) {
            self.record(&p.name, op.name(), Outcome::Denied, &denied.to_string())
                .await?;
            return Err(Status::permission_denied(denied.to_string()));
        }
        if op.needs_step_up()
            && let Some(step_up) = self.step_up.get().and_then(Weak::upgrade)
            && let Err(status) = step_up.check(&p.name, otp_code(req)).await
        {
            self.record(&p.name, op.name(), Outcome::Denied, status.message())
                .await?;
            return Err(status);
        }
        Ok((p, by))
    }

    /// Installs the second-factor checker (once, at startup).
    pub fn set_step_up(&self, step_up: &Arc<dyn StepUp>) {
        let _ = self.step_up.set(Arc::downgrade(step_up));
    }

    /// `true` if `principal` has enrolled a second factor.
    pub async fn totp_enrolled(&self, principal: &str) -> Result<bool, Status> {
        match self.step_up.get().and_then(Weak::upgrade) {
            Some(s) => s.enrolled(principal).await,
            None => Ok(false),
        }
    }

    /// All principals, sorted by name.
    pub async fn list(&self) -> Result<Vec<Principal>, Status> {
        self.kv
            .scan_prefix(PRINCIPAL.as_bytes())
            .await
            .map_err(store_err)?
            .into_iter()
            .map(|(_, v)| serde_json::from_slice(&v).map_err(store_err))
            .collect()
    }

    /// Creates a principal and returns it with its new token.
    pub async fn add(
        &self,
        name: &str,
        kind: Kind,
        roles: BTreeSet<Role>,
        owner: Option<String>,
    ) -> Result<(Principal, String), Status> {
        if self.principal(name).await?.is_some() {
            return Err(Status::already_exists(format!(
                "principal {name} already exists"
            )));
        }
        let owner_kind = match &owner {
            Some(o) => self.principal(o).await?.map(|p| p.kind),
            None => None,
        };
        let p = Principal {
            name: name.to_owned(),
            kind,
            roles,
            owner,
            created_at: self.clock.now(),
            disabled: false,
        };
        auth::validate(&p, owner_kind).map_err(|e| Status::invalid_argument(e.to_string()))?;
        let token = new_token().map_err(store_err)?;
        self.kv
            .put(
                format!("{PRINCIPAL}{name}").as_bytes(),
                &serde_json::to_vec(&p).map_err(store_err)?,
            )
            .await
            .map_err(store_err)?;
        self.kv
            .put(&token_key(&token), name.as_bytes())
            .await
            .map_err(store_err)?;
        Ok((p, token))
    }

    /// Removes a principal and every token that maps to it. The owner can't be removed, and
    /// neither can a human who still owns AI principals.
    pub async fn remove(&self, name: &str) -> Result<(), Status> {
        if name == self.owner {
            return Err(Status::failed_precondition(
                "the local owner cannot be removed",
            ));
        }
        if self.principal(name).await?.is_none() {
            return Err(Status::not_found(format!("no principal named {name}")));
        }
        let owned: Vec<String> = self
            .list()
            .await?
            .into_iter()
            .filter(|p| p.owner.as_deref() == Some(name))
            .map(|p| p.name)
            .collect();
        if !owned.is_empty() {
            return Err(Status::failed_precondition(format!(
                "{name} still owns AI principals: {}",
                owned.join(", ")
            )));
        }
        for (k, v) in self
            .kv
            .scan_prefix(TOKEN.as_bytes())
            .await
            .map_err(store_err)?
        {
            if v == name.as_bytes() {
                self.kv.delete(&k).await.map_err(store_err)?;
            }
        }
        self.kv
            .delete(format!("{PRINCIPAL}{name}").as_bytes())
            .await
            .map_err(store_err)?;
        Ok(())
    }

    /// Audit entries, newest first.
    pub async fn audit_list(
        &self,
        limit: usize,
        before_seq: u64,
    ) -> Result<Vec<AuditEntry>, Status> {
        let mut entries = Self::load_audit(&self.kv).await.map_err(store_err)?;
        if before_seq > 0 {
            entries.retain(|e| e.seq < before_seq);
        }
        entries.reverse();
        entries.truncate(limit);
        Ok(entries)
    }

    /// Verifies the stored chain: `(entries, first broken entry)`.
    pub async fn audit_verify(&self) -> Result<(u64, Option<audit::Broken>), Status> {
        let entries = Self::load_audit(&self.kv).await.map_err(store_err)?;
        let n = entries.len() as u64;
        Ok((n, audit::verify(&entries).err()))
    }

    /// The metrics registry.
    pub fn metrics(&self) -> &crate::metrics::Metrics {
        &self.metrics
    }

    /// The owner principal's name.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Current time from the clock.
    pub fn now(&self) -> Nanos {
        self.clock.now()
    }
}
