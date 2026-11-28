//! The secrets vault service (`docs/design/05-operations-security.md` §6.6, invariant 11).
//!
//! - **Storage**: `vault/meta` (the seal; no secret) and `vault/secret/<path>` (encrypted versions)
//!   in the `KvStore`. Only ciphertext is ever stored.
//! - **Memory**: the KEK is held only while unsealed, in a [`Secret`] (zeroed when dropped), and is
//!   forgotten on `seal` and on shutdown. The server always starts **sealed**.
//! - **Access**: every call is authorized (`fta_engine::auth`): values are admin-only and
//!   human-only. Calls are audited with paths and versions, **never values**.

use crate::identity::Identity;
use crate::identity::{StepUp, otp_code};
use fta_core::Secret;
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_engine::totp;
use fta_engine::vault::{
    self, KEY_LEN, Kdf, Key, NONCE_LEN, SealConfig, SecretRecord, VaultMeta, VersionRandomness,
    shamir,
};
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::auth_service_server::AuthService;
use fta_rpc::api::v1::secret_service_server::SecretService;
use fta_rpc::api::v1::vault_service_server::VaultService;
use fta_spi::ports::{Clock, KvStore};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

const META: &[u8] = b"vault/meta";
const SECRET: &str = "vault/secret/";
/// Enrollment markers (plaintext, so enrollment is known while sealed).
const TOTP_MARK: &str = "vault/totp/";
/// Reserved secret paths for internal secrets (TOTP seeds). Not reachable via `SecretService`.
const RESERVED: &str = "fta/";
/// Largest secret value accepted (64 KiB).
pub const MAX_VALUE: usize = 64 * 1024;

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

fn random<const N: usize>() -> Result<[u8; N], Status> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b)
        .map_err(|e| Status::internal(format!("randomness unavailable: {e}")))?;
    Ok(b)
}

fn random_vec(n: usize) -> Result<Vec<u8>, Status> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b)
        .map_err(|e| Status::internal(format!("randomness unavailable: {e}")))?;
    Ok(b)
}

/// The vault: sealed or unsealed state over a key-value store.
pub struct Vault<K: KvStore, C: Clock> {
    id: Arc<Identity<K, C>>,
    kv: Arc<K>,
    kek: Mutex<Option<Key>>,
    pending: Mutex<Vec<shamir::Share>>,
    pending_totp: Mutex<HashMap<String, Secret<Vec<u8>>>>,
    last_step: Mutex<HashMap<String, i64>>,
    kdf: Kdf,
}

impl<K: KvStore, C: Clock> Vault<K, C> {
    /// A sealed vault. `kdf` is the Argon2id cost for new passphrase seals.
    pub fn new(id: Arc<Identity<K, C>>, kv: Arc<K>, kdf: Kdf) -> Self {
        Self {
            id,
            kv,
            kek: Mutex::new(None),
            pending: Mutex::new(Vec::new()),
            pending_totp: Mutex::new(HashMap::new()),
            last_step: Mutex::new(HashMap::new()),
            kdf,
        }
    }

    async fn meta(&self) -> Result<Option<VaultMeta>, Status> {
        match self.kv.get(META).await.map_err(store_err)? {
            Some(v) => serde_json::from_slice(&v).map(Some).map_err(store_err),
            None => Ok(None),
        }
    }

    async fn status(&self) -> Result<pb::VaultStatusResponse, Status> {
        let meta = self.meta().await?;
        let sealed = self.kek.lock().await.is_none();
        let provided = self.pending.lock().await.len() as u32;
        Ok(match meta.map(|m| m.seal) {
            None => pb::VaultStatusResponse {
                sealed: true,
                ..Default::default()
            },
            Some(SealConfig::Shamir { shares, threshold }) => pb::VaultStatusResponse {
                initialized: true,
                sealed,
                seal_type: "shamir".into(),
                shares: shares.into(),
                threshold: threshold.into(),
                shares_provided: provided,
            },
            Some(SealConfig::Passphrase { .. }) => pb::VaultStatusResponse {
                initialized: true,
                sealed,
                seal_type: "passphrase".into(),
                ..Default::default()
            },
        })
    }

    async fn record(
        &self,
        who: &str,
        op: Op,
        outcome: Outcome,
        detail: &str,
    ) -> Result<(), Status> {
        self.id.record(who, op.name(), outcome, detail).await
    }

    async fn unsealed_kek(&self) -> Result<Key, Status> {
        match self.kek.lock().await.as_ref() {
            Some(k) => Ok(Secret::new(*k.expose())),
            None => Err(Status::failed_precondition(
                "the vault is sealed: run `fta vault unseal`",
            )),
        }
    }

    async fn record_of(&self, path: &str) -> Result<Option<SecretRecord>, Status> {
        match self
            .kv
            .get(format!("{SECRET}{path}").as_bytes())
            .await
            .map_err(store_err)?
        {
            Some(v) => serde_json::from_slice(&v).map(Some).map_err(store_err),
            None => Ok(None),
        }
    }

    fn check_path(path: &str) -> Result<(), Status> {
        if path.starts_with(RESERVED) {
            return Err(Status::invalid_argument(format!(
                "paths under {RESERVED} are reserved for fta's internal secrets"
            )));
        }
        if vault::valid_path(path) {
            Ok(())
        } else {
            Err(Status::invalid_argument(format!(
                "invalid secret path {path:?}: 1-8 '/'-separated segments of a-z 0-9 . _ -"
            )))
        }
    }

    /// Writes a new version of an internal secret (no reserved-path check).
    pub(crate) async fn store_internal(
        &self,
        path: &str,
        value: &[u8],
        by: &str,
    ) -> Result<(), Status> {
        let kek = self.unsealed_kek().await?;
        let mut record = self.record_of(path).await?.unwrap_or(SecretRecord {
            path: path.to_owned(),
            versions: Vec::new(),
        });
        let version = record.versions.last().map_or(1, |v| v.version + 1);
        let rnd = VersionRandomness {
            dek: Secret::new(random::<KEY_LEN>()?),
            dek_nonce: random::<NONCE_LEN>()?,
            value_nonce: random::<NONCE_LEN>()?,
        };
        record.versions.push(vault::encrypt_version(
            &kek,
            path,
            version,
            value,
            &rnd,
            self.id.now(),
            by,
        ));
        self.kv
            .put(
                format!("{SECRET}{path}").as_bytes(),
                &serde_json::to_vec(&record).map_err(store_err)?,
            )
            .await
            .map_err(store_err)
    }

    /// Reads the current version of an internal secret.
    pub(crate) async fn load_internal(
        &self,
        path: &str,
    ) -> Result<Option<Secret<Vec<u8>>>, Status> {
        let kek = self.unsealed_kek().await?;
        let Some(record) = self.record_of(path).await? else {
            return Ok(None);
        };
        let Some(v) = record.versions.last() else {
            return Ok(None);
        };
        vault::decrypt_version(&kek, path, v)
            .map(Some)
            .map_err(|_| Status::data_loss("internal secret failed integrity check"))
    }

    /// `true` if `shares` (at least the threshold) or `passphrase` reconstruct this vault's key.
    async fn proves_unseal_credentials(
        &self,
        shares: &[String],
        passphrase: &str,
    ) -> Result<bool, Status> {
        let meta = self
            .meta()
            .await?
            .ok_or_else(|| Status::failed_precondition("the vault is not initialized"))?;
        Ok(match &meta.seal {
            SealConfig::Passphrase { .. } => {
                !passphrase.is_empty() && meta.unseal_with_passphrase(passphrase.as_bytes()).is_ok()
            }
            SealConfig::Shamir { threshold, .. } => {
                let decoded: Result<Vec<shamir::Share>, _> =
                    shares.iter().map(|s| shamir::Share::decode(s)).collect();
                match decoded {
                    Ok(d) if d.len() >= usize::from(*threshold) => shamir::combine(&d)
                        .ok()
                        .and_then(|k| <[u8; KEY_LEN]>::try_from(k.as_slice()).ok())
                        .is_some_and(|k| meta.accepts(&Secret::new(k))),
                    _ => false,
                }
            }
        })
    }
}

/// The gRPC face of a [`Vault`] (both `VaultService` and `SecretService`).
pub struct VaultApi<K: KvStore, C: Clock>(pub Arc<Vault<K, C>>);

impl<K: KvStore, C: Clock> Clone for VaultApi<K, C> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<K: KvStore, C: Clock> std::ops::Deref for VaultApi<K, C> {
    type Target = Vault<K, C>;
    fn deref(&self) -> &Vault<K, C> {
        &self.0
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> VaultService for VaultApi<K, C> {
    async fn status(
        &self,
        req: Request<pb::VaultStatusRequest>,
    ) -> Result<Response<pb::VaultStatusResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::VaultStatus).await?;
        let st = Vault::status(self).await?;
        self.record(&p.name, Op::VaultStatus, Outcome::Allowed, "")
            .await?;
        Ok(Response::new(st))
    }

    async fn init(
        &self,
        req: Request<pb::VaultInitRequest>,
    ) -> Result<Response<pb::VaultInitResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::VaultInit).await?;
        if self.meta().await?.is_some() {
            self.record(
                &p.name,
                Op::VaultInit,
                Outcome::Failed,
                "already initialized",
            )
            .await?;
            return Err(Status::already_exists("the vault is already initialized"));
        }
        let kek: Key = Secret::new(random::<KEY_LEN>()?);
        let (seal, shares, detail) = match req.into_inner().seal {
            Some(pb::vault_init_request::Seal::Shamir(s)) => {
                let (n, k) = (
                    u8::try_from(s.shares).unwrap_or(0),
                    u8::try_from(s.threshold).unwrap_or(0),
                );
                if !(2..=16).contains(&n) || k < 2 || k > n {
                    return Err(Status::invalid_argument(
                        "shamir: need 2 <= threshold <= shares <= 16",
                    ));
                }
                let rnd = Secret::new(random_vec(KEY_LEN * usize::from(k - 1))?);
                let shares = shamir::split(kek.expose(), n, k, rnd.expose())
                    .map_err(|e| Status::internal(e.to_string()))?;
                let encoded: Vec<String> = shares.iter().map(shamir::Share::encode).collect();
                (
                    SealConfig::Shamir {
                        shares: n,
                        threshold: k,
                    },
                    encoded,
                    format!("shamir {k}-of-{n}"),
                )
            }
            Some(pb::vault_init_request::Seal::Passphrase(pp)) => {
                let pass = Secret::new(pp.passphrase);
                if pass.expose().chars().count() < 12 {
                    return Err(Status::invalid_argument(
                        "the passphrase must have at least 12 characters",
                    ));
                }
                let seal = vault::passphrase_seal(
                    &kek,
                    pass.expose().as_bytes(),
                    random::<16>()?,
                    self.kdf,
                    &random::<NONCE_LEN>()?,
                )
                .map_err(|e| Status::internal(e.to_string()))?;
                (seal, Vec::new(), "passphrase".to_owned())
            }
            None => {
                return Err(Status::invalid_argument(
                    "choose a seal: shamir or passphrase",
                ));
            }
        };
        let meta = VaultMeta::new(seal, &kek, &random::<NONCE_LEN>()?, self.id.now());
        self.kv
            .put(META, &serde_json::to_vec(&meta).map_err(store_err)?)
            .await
            .map_err(store_err)?;
        *self.kek.lock().await = Some(kek);
        self.id.metrics().set_vault_sealed(false);
        self.record(&p.name, Op::VaultInit, Outcome::Allowed, &detail)
            .await?;
        tracing::info!(principal = %p.name, seal = %detail, "vault initialized (unsealed)");
        Ok(Response::new(pb::VaultInitResponse {
            shares,
            status: Some(Vault::status(self).await?),
        }))
    }

    async fn unseal(
        &self,
        req: Request<pb::VaultUnsealRequest>,
    ) -> Result<Response<pb::VaultStatusResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::VaultUnseal).await?;
        let meta = self.meta().await?.ok_or_else(|| {
            Status::failed_precondition("the vault is not initialized: run `fta vault init`")
        })?;
        if self.kek.lock().await.is_some() {
            return Ok(Response::new(Vault::status(self).await?));
        }
        let outcome: Result<(), Status> = match (req.into_inner().key, &meta.seal) {
            (
                Some(pb::vault_unseal_request::Key::Passphrase(pp)),
                SealConfig::Passphrase { .. },
            ) => {
                let pass = Secret::new(pp);
                match meta.unseal_with_passphrase(pass.expose().as_bytes()) {
                    Ok(kek) => {
                        *self.kek.lock().await = Some(kek);
                        self.id.metrics().set_vault_sealed(false);
                        Ok(())
                    }
                    Err(_) => Err(Status::permission_denied("wrong passphrase")),
                }
            }
            (
                Some(pb::vault_unseal_request::Key::Share(s)),
                SealConfig::Shamir { threshold, .. },
            ) => {
                let share = shamir::Share::decode(&s)
                    .map_err(|e| Status::invalid_argument(e.to_string()))?;
                let mut pending = self.pending.lock().await;
                if pending.iter().any(|x| x.x == share.x) {
                    return Err(Status::already_exists("this share was already provided"));
                }
                pending.push(share);
                if pending.len() < usize::from(*threshold) {
                    Ok(())
                } else {
                    let combined = Secret::new(
                        shamir::combine(&pending)
                            .map_err(|e| Status::invalid_argument(e.to_string()))?,
                    );
                    pending.clear();
                    let candidate: Option<[u8; KEY_LEN]> =
                        combined.expose().as_slice().try_into().ok();
                    match candidate.map(Secret::new) {
                        Some(kek) if meta.accepts(&kek) => {
                            *self.kek.lock().await = Some(kek);
                            self.id.metrics().set_vault_sealed(false);
                            Ok(())
                        }
                        _ => Err(Status::permission_denied(
                            "these shares do not unseal this vault; start again",
                        )),
                    }
                }
            }
            _ => Err(Status::invalid_argument(
                "provide a share (shamir seal) or the passphrase (passphrase seal)",
            )),
        };
        match outcome {
            Ok(()) => {
                let st = Vault::status(self).await?;
                let detail = if st.sealed {
                    format!("share {}/{}", st.shares_provided, st.threshold)
                } else {
                    "unsealed".into()
                };
                self.record(&p.name, Op::VaultUnseal, Outcome::Allowed, &detail)
                    .await?;
                if !st.sealed {
                    tracing::info!(principal = %p.name, "vault unsealed");
                }
                Ok(Response::new(st))
            }
            Err(status) => {
                self.record(&p.name, Op::VaultUnseal, Outcome::Failed, status.message())
                    .await?;
                Err(status)
            }
        }
    }

    async fn seal(
        &self,
        req: Request<pb::VaultSealRequest>,
    ) -> Result<Response<pb::VaultStatusResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::VaultSeal).await?;
        *self.kek.lock().await = None;
        self.id.metrics().set_vault_sealed(true);
        self.pending.lock().await.clear();
        self.record(&p.name, Op::VaultSeal, Outcome::Allowed, "")
            .await?;
        tracing::info!(principal = %p.name, "vault sealed");
        Ok(Response::new(Vault::status(self).await?))
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> SecretService for VaultApi<K, C> {
    async fn put(
        &self,
        req: Request<pb::PutSecretRequest>,
    ) -> Result<Response<pb::PutSecretResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::SecretPut).await?;
        let r = req.into_inner();
        let value = Secret::new(r.value);
        let path = r.path;
        let result = async {
            Vault::<K, C>::check_path(&path)?;
            if value.expose().is_empty() || value.expose().len() > MAX_VALUE {
                return Err(Status::invalid_argument(format!(
                    "value must be 1..={MAX_VALUE} bytes"
                )));
            }
            let kek = self.unsealed_kek().await?;
            let mut record = self.record_of(&path).await?.unwrap_or(SecretRecord {
                path: path.clone(),
                versions: Vec::new(),
            });
            let version = record.versions.last().map_or(1, |v| v.version + 1);
            let rnd = VersionRandomness {
                dek: Secret::new(random::<KEY_LEN>()?),
                dek_nonce: random::<NONCE_LEN>()?,
                value_nonce: random::<NONCE_LEN>()?,
            };
            record.versions.push(vault::encrypt_version(
                &kek,
                &path,
                version,
                value.expose(),
                &rnd,
                self.id.now(),
                &p.name,
            ));
            self.kv
                .put(
                    format!("{SECRET}{path}").as_bytes(),
                    &serde_json::to_vec(&record).map_err(store_err)?,
                )
                .await
                .map_err(store_err)?;
            Ok(version)
        }
        .await;
        match result {
            Ok(version) => {
                self.record(
                    &p.name,
                    Op::SecretPut,
                    Outcome::Allowed,
                    &format!("{path} v{version}"),
                )
                .await?;
                Ok(Response::new(pb::PutSecretResponse { version }))
            }
            Err(s) => {
                self.record(
                    &p.name,
                    Op::SecretPut,
                    Outcome::Failed,
                    &format!("{path}: {}", s.message()),
                )
                .await?;
                Err(s)
            }
        }
    }

    async fn get(
        &self,
        req: Request<pb::GetSecretRequest>,
    ) -> Result<Response<pb::GetSecretResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::SecretGet).await?;
        let r = req.into_inner();
        let result: Result<(u32, Secret<Vec<u8>>), Status> = async {
            Vault::<K, C>::check_path(&r.path)?;
            let kek = self.unsealed_kek().await?;
            let record = self
                .record_of(&r.path)
                .await?
                .ok_or_else(|| Status::not_found(format!("no secret at {}", r.path)))?;
            let v = match r.version {
                0 => record.versions.last(),
                n => record.versions.iter().find(|v| v.version == n),
            }
            .ok_or_else(|| Status::not_found(format!("{} has no version {}", r.path, r.version)))?;
            let value = vault::decrypt_version(&kek, &r.path, v)
                .map_err(|_| Status::data_loss("secret failed integrity check"))?;
            Ok((v.version, value))
        }
        .await;
        match result {
            Ok((version, value)) => {
                self.record(
                    &p.name,
                    Op::SecretGet,
                    Outcome::Allowed,
                    &format!("{} v{version}", r.path),
                )
                .await?;
                Ok(Response::new(pb::GetSecretResponse {
                    value: value.expose().clone(),
                    version,
                }))
            }
            Err(s) => {
                self.record(
                    &p.name,
                    Op::SecretGet,
                    Outcome::Failed,
                    &format!("{}: {}", r.path, s.message()),
                )
                .await?;
                Err(s)
            }
        }
    }

    async fn list(
        &self,
        req: Request<pb::ListSecretsRequest>,
    ) -> Result<Response<pb::ListSecretsResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::SecretList).await?;
        let prefix = req.into_inner().prefix;
        let rows = self
            .kv
            .scan_prefix(format!("{SECRET}{prefix}").as_bytes())
            .await
            .map_err(store_err)?;
        let mut secrets = Vec::with_capacity(rows.len());
        for (_, v) in rows {
            let rec: SecretRecord = serde_json::from_slice(&v).map_err(store_err)?;
            if rec.path.starts_with(RESERVED) {
                continue;
            }
            if let Some(last) = rec.versions.last() {
                secrets.push(pb::SecretInfo {
                    path: rec.path.clone(),
                    current_version: last.version,
                    updated_at_ns: last.created_at.raw(),
                    updated_by: last.created_by.clone(),
                });
            }
        }
        self.record(&p.name, Op::SecretList, Outcome::Allowed, &prefix)
            .await?;
        Ok(Response::new(pb::ListSecretsResponse { secrets }))
    }

    async fn history(
        &self,
        req: Request<pb::SecretHistoryRequest>,
    ) -> Result<Response<pb::SecretHistoryResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::SecretHistory).await?;
        let path = req.into_inner().path;
        Vault::<K, C>::check_path(&path)?;
        let record = self
            .record_of(&path)
            .await?
            .ok_or_else(|| Status::not_found(format!("no secret at {path}")))?;
        self.record(&p.name, Op::SecretHistory, Outcome::Allowed, &path)
            .await?;
        Ok(Response::new(pb::SecretHistoryResponse {
            versions: record
                .versions
                .iter()
                .map(|v| pb::SecretVersionInfo {
                    version: v.version,
                    created_at_ns: v.created_at.raw(),
                    created_by: v.created_by.clone(),
                })
                .collect(),
        }))
    }

    async fn remove(
        &self,
        req: Request<pb::RemoveSecretRequest>,
    ) -> Result<Response<pb::RemoveSecretResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::SecretRemove).await?;
        let path = req.into_inner().path;
        Vault::<K, C>::check_path(&path)?;
        let record = self
            .record_of(&path)
            .await?
            .ok_or_else(|| Status::not_found(format!("no secret at {path}")))?;
        self.kv
            .delete(format!("{SECRET}{path}").as_bytes())
            .await
            .map_err(store_err)?;
        let n = record.versions.len() as u32;
        self.record(
            &p.name,
            Op::SecretRemove,
            Outcome::Allowed,
            &format!("{path} ({n} versions)"),
        )
        .await?;
        Ok(Response::new(pb::RemoveSecretResponse {
            versions_destroyed: n,
        }))
    }
}

fn totp_path(principal: &str) -> String {
    format!("{RESERVED}totp/{principal}")
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> StepUp for Vault<K, C> {
    async fn enrolled(&self, principal: &str) -> Result<bool, Status> {
        Ok(self
            .kv
            .get(format!("{TOTP_MARK}{principal}").as_bytes())
            .await
            .map_err(store_err)?
            .is_some())
    }

    async fn check(&self, principal: &str, code: Option<&str>) -> Result<(), Status> {
        if !self.enrolled(principal).await? {
            return Ok(());
        }
        if self.kek.lock().await.is_none() {
            return Err(Status::failed_precondition(
                "the vault is sealed, so your second factor can't be checked: run `fta vault unseal` first",
            ));
        }
        let code = code.ok_or_else(|| {
            Status::unauthenticated(
                "second factor required: send a current code from your authenticator app",
            )
        })?;
        let secret = self
            .load_internal(&totp_path(principal))
            .await?
            .ok_or_else(|| Status::data_loss("second factor enrolled but its secret is missing"))?;
        let mut last = self.last_step.lock().await;
        match totp::verify(
            secret.expose(),
            self.id.now(),
            code,
            last.get(principal).copied(),
        ) {
            Ok(step) => {
                last.insert(principal.to_owned(), step);
                Ok(())
            }
            Err(e) => Err(Status::unauthenticated(format!(
                "second factor rejected: {e}"
            ))),
        }
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> AuthService for VaultApi<K, C> {
    async fn totp_enroll(
        &self,
        req: Request<pb::TotpEnrollRequest>,
    ) -> Result<Response<pb::TotpEnrollResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::TotpEnroll).await?;
        let result = async {
            self.unsealed_kek().await?;
            if self.enrolled(&p.name).await? {
                // Replacing a factor: prove possession of the current one.
                self.check(&p.name, otp_code(&req)).await?;
            } else {
                // First enrollment: prove possession of the vault's unseal credentials, which a
                // same-user process (e.g. an AI agent) doesn't have.
                let r = req.get_ref();
                if !self.proves_unseal_credentials(&r.shares, &r.passphrase).await? {
                    return Err(Status::permission_denied(
                        "first enrollment requires the vault's unseal credentials (threshold shares or the passphrase)",
                    ));
                }
            }
            let secret = Secret::new(random_vec(20)?);
            let resp = pb::TotpEnrollResponse {
                secret_base32: totp::base32(secret.expose()),
                otpauth_uri: totp::otpauth_uri("fta", &p.name, secret.expose()),
            };
            self.pending_totp.lock().await.insert(p.name.clone(), secret);
            Ok(resp)
        }
        .await;
        match result {
            Ok(r) => {
                self.record(
                    &p.name,
                    Op::TotpEnroll,
                    Outcome::Allowed,
                    "enrollment started",
                )
                .await?;
                Ok(Response::new(r))
            }
            Err(s) => {
                self.record(&p.name, Op::TotpEnroll, Outcome::Failed, s.message())
                    .await?;
                Err(s)
            }
        }
    }

    async fn totp_confirm(
        &self,
        req: Request<pb::TotpConfirmRequest>,
    ) -> Result<Response<pb::TotpConfirmResponse>, Status> {
        let (p, _) = self.id.authorize(&req, Op::TotpEnroll).await?;
        let code = req.into_inner().code;
        let result = async {
            let pending = self
                .pending_totp
                .lock()
                .await
                .remove(&p.name)
                .ok_or_else(|| {
                    Status::failed_precondition(
                        "no enrollment in progress: run `fta auth totp enroll`",
                    )
                })?;
            let step = match totp::verify(pending.expose(), self.id.now(), &code, None) {
                Ok(s) => s,
                Err(e) => {
                    // Keep the pending secret so the user can try another code.
                    self.pending_totp
                        .lock()
                        .await
                        .insert(p.name.clone(), pending);
                    return Err(Status::invalid_argument(format!("code rejected: {e}")));
                }
            };
            self.store_internal(&totp_path(&p.name), pending.expose(), &p.name)
                .await?;
            self.kv
                .put(format!("{TOTP_MARK}{}", p.name).as_bytes(), b"1")
                .await
                .map_err(store_err)?;
            self.last_step.lock().await.insert(p.name.clone(), step);
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                self.record(
                    &p.name,
                    Op::TotpEnroll,
                    Outcome::Allowed,
                    "second factor active",
                )
                .await?;
                tracing::info!(principal = %p.name, "second factor enrolled");
                Ok(Response::new(pb::TotpConfirmResponse {}))
            }
            Err(s) => {
                self.record(&p.name, Op::TotpEnroll, Outcome::Failed, s.message())
                    .await?;
                Err(s)
            }
        }
    }
}
