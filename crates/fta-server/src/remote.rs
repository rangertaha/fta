//! `fta.api.v1.RemoteService`: the cluster CA and client certificates for remote mTLS access.
//! See [`crate::pki`] for the trust model.

use crate::identity::{CERT, CertRecord, Identity};
use crate::pki::{self, Ca};
use crate::vault::Vault;
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::remote_service_server::RemoteService;
use fta_spi::ports::{Clock, KvStore};
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tonic::{Request, Response, Status};

const CA_CERT: &[u8] = b"remote/ca-cert";
const CLUSTER: &[u8] = b"remote/cluster";
const CA_KEY_PATH: &str = "fta/pki/ca-key";

/// Files the mTLS listener needs, under `<data_dir>/tls/`.
pub struct TlsFiles {
    /// CA certificate (trust root for client certificates).
    pub ca: PathBuf,
    /// Server certificate.
    pub cert: PathBuf,
    /// Server private key (0600).
    pub key: PathBuf,
}

impl TlsFiles {
    /// Locations under `data_dir`.
    pub fn under(data_dir: &Path) -> Self {
        let d = data_dir.join("tls");
        Self {
            ca: d.join("ca.pem"),
            cert: d.join("server.pem"),
            key: d.join("server.key"),
        }
    }

    /// `true` if all three files exist.
    pub fn exist(&self) -> bool {
        self.ca.is_file() && self.cert.is_file() && self.key.is_file()
    }
}

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(contents.as_bytes())
}

/// The remote-access service.
pub struct RemoteApi<K: KvStore, C: Clock> {
    pub(crate) id: Arc<Identity<K, C>>,
    pub(crate) vault: Arc<Vault<K, C>>,
    pub(crate) kv: Arc<K>,
    pub(crate) data_dir: PathBuf,
    pub(crate) instance: String,
}

impl<K: KvStore, C: Clock> Clone for RemoteApi<K, C> {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            vault: self.vault.clone(),
            kv: self.kv.clone(),
            data_dir: self.data_dir.clone(),
            instance: self.instance.clone(),
        }
    }
}

impl<K: KvStore + 'static, C: Clock + 'static> RemoteApi<K, C> {
    async fn load_ca(&self) -> Result<Ca, Status> {
        let cluster = self
            .kv
            .get(CLUSTER)
            .await
            .map_err(store_err)?
            .ok_or_else(|| {
                Status::failed_precondition("remote access is not set up: run `fta remote init`")
            })?;
        let cluster = String::from_utf8(cluster).map_err(store_err)?;
        let key = self
            .vault
            .load_internal(CA_KEY_PATH)
            .await?
            .ok_or_else(|| Status::data_loss("CA key missing from the vault"))?;
        let key = std::str::from_utf8(key.expose()).map_err(internal)?;
        Ca::load(&cluster, key).map_err(internal)
    }

    async fn audited<T>(
        &self,
        who: &str,
        op: Op,
        detail: &str,
        r: Result<T, Status>,
    ) -> Result<T, Status> {
        let (outcome, d) = match &r {
            Ok(_) => (Outcome::Allowed, detail.to_owned()),
            Err(s) => (Outcome::Failed, format!("{detail}: {}", s.message())),
        };
        self.id.record(who, op.name(), outcome, &d).await?;
        r
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> RemoteService for RemoteApi<K, C> {
    async fn init(
        &self,
        req: Request<pb::RemoteInitRequest>,
    ) -> Result<Response<pb::RemoteInitResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::RemoteInit).await?;
        let mut names = req.into_inner().names;
        if names.is_empty() {
            names = vec!["localhost".into(), "127.0.0.1".into()];
        }
        let detail = names.join(",");
        let r = async {
            if self.kv.get(CA_CERT).await.map_err(store_err)?.is_some() {
                return Err(Status::already_exists("remote access is already set up"));
            }
            let mut id = [0u8; 4];
            getrandom::fill(&mut id).map_err(internal)?;
            let cluster = format!("{}-{}", self.instance, fta_engine::vault::hexbytes::encode(&id));
            let now = self.id.now();
            let ca_pem = pki::new_ca(&cluster, now).map_err(internal)?;
            let ca = Ca::load(&cluster, &ca_pem.key).map_err(internal)?;
            let server = ca.issue_server(&names, now).map_err(internal)?;

            // The CA key goes into the vault; fails (cleanly) if the vault is sealed.
            self.vault.store_internal(CA_KEY_PATH, ca_pem.key.as_bytes(), &p.name).await?;
            let files = TlsFiles::under(&self.data_dir);
            if let Some(dir) = files.ca.parent() {
                DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(internal)?;
            }
            write_private(&files.ca, &ca_pem.cert).map_err(internal)?;
            write_private(&files.cert, &server.cert).map_err(internal)?;
            write_private(&files.key, &server.key).map_err(internal)?;
            self.kv.put(CLUSTER, cluster.as_bytes()).await.map_err(store_err)?;
            self.kv.put(CA_CERT, ca_pem.cert.as_bytes()).await.map_err(store_err)?;
            tracing::info!(cluster = %cluster, names = %detail, "remote access set up; restart ftad with --listen to accept connections");
            Ok(pb::RemoteInitResponse { ca_pem: ca_pem.cert, names: names.clone() })
        }
        .await;
        self.audited(&p.name, Op::RemoteInit, &detail, r)
            .await
            .map(Response::new)
    }

    async fn issue(
        &self,
        req: Request<pb::IssueCertRequest>,
    ) -> Result<Response<pb::IssueCertResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::RemoteIssue).await?;
        let principal = req.into_inner().principal;
        let r = async {
            if self.id.get_principal(&principal).await?.is_none() {
                return Err(Status::not_found(format!("no principal named {principal}")));
            }
            let ca = self.load_ca().await?;
            let now = self.id.now();
            let client = ca.issue_client(&principal, now).map_err(internal)?;
            let fp = pki::fingerprint_pem(&client.cert).map_err(internal)?;
            let rec = CertRecord {
                principal: principal.clone(),
                issued_at: now,
            };
            self.kv
                .put(
                    format!("{CERT}{fp}").as_bytes(),
                    &serde_json::to_vec(&rec).map_err(store_err)?,
                )
                .await
                .map_err(store_err)?;
            let ca_pem = self
                .kv
                .get(CA_CERT)
                .await
                .map_err(store_err)?
                .unwrap_or_default();
            Ok(pb::IssueCertResponse {
                ca_pem: String::from_utf8(ca_pem).map_err(store_err)?,
                cert_pem: client.cert,
                key_pem: client.key,
                fingerprint: fp,
            })
        }
        .await;
        let detail = match &r {
            Ok(b) => format!("{principal} {}", &b.fingerprint[..16]),
            Err(_) => principal.clone(),
        };
        self.audited(&p.name, Op::RemoteIssue, &detail, r)
            .await
            .map(Response::new)
    }

    async fn revoke(
        &self,
        req: Request<pb::RevokeCertRequest>,
    ) -> Result<Response<pb::RevokeCertResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::RemoteRevoke).await?;
        let fp = req.into_inner().fingerprint.to_lowercase();
        let r = async {
            if !self
                .kv
                .delete(format!("{CERT}{fp}").as_bytes())
                .await
                .map_err(store_err)?
            {
                return Err(Status::not_found(
                    "no client certificate with that fingerprint",
                ));
            }
            Ok(pb::RevokeCertResponse {})
        }
        .await;
        self.audited(&p.name, Op::RemoteRevoke, &fp, r)
            .await
            .map(Response::new)
    }

    async fn list(
        &self,
        req: Request<pb::ListCertsRequest>,
    ) -> Result<Response<pb::ListCertsResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::RemoteList).await?;
        let mut certs = Vec::new();
        for (k, v) in self
            .kv
            .scan_prefix(CERT.as_bytes())
            .await
            .map_err(store_err)?
        {
            let rec: CertRecord = serde_json::from_slice(&v).map_err(store_err)?;
            let fp = String::from_utf8_lossy(&k[CERT.len()..]).into_owned();
            certs.push(pb::CertInfo {
                fingerprint: fp,
                principal: rec.principal,
                issued_at_ns: rec.issued_at.raw(),
            });
        }
        self.id
            .record(&p.name, Op::RemoteList.name(), Outcome::Allowed, "")
            .await?;
        Ok(Response::new(pb::ListCertsResponse { certs }))
    }
}
