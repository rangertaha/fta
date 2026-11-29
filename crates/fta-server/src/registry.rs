//! The agent registry (`docs/design/02-agents.md` §3.1–3.2): published agent binaries, content
//! addressed and immutable per version.
//!
//! - Blobs live at `<data_dir>/artifacts/<sha256>` (mode 0500, written to a temp file and renamed
//!   after the hash checks out). Records live at `agent/<name>/<version>` in the state store.
//! - A version is immutable: republishing the same binary is a no-op, a different binary under the
//!   same `name@version` is refused.
//! - Only native Linux binaries (ELF) for now; `.ftab` bundles come with the bundle runner.
//! - Backtests and deployments take `name@version` (or `name` for the latest), which, unlike a
//!   server path, works for remote callers too.
//! - **Signatures**: every version is signed (Ed25519) by a key the publishing principal
//!   registered (`pubkey/<fingerprint>`), over `fta_core::hash::agent_signing_payload` (name,
//!   version, binary hash, manifest hash). The signature is checked on publish and again whenever
//!   the agent is resolved to run, so removing a key stops its versions from running.
//! - Not yet: network-wide replication (M5).

use crate::identity::Identity;
use fta_core::ContentHash;
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::registry_service_server::RegistryService;
use fta_spi::ports::{Clock, KvStore};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use tonic::{Request, Response, Status, Streaming};

const AGENT: &str = "agent/";
const PUBKEY: &str = "pubkey/";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct KeyRecord {
    principal: String,
    fingerprint: String,
    public_key: String,
    added_at_ns: i64,
}

impl KeyRecord {
    fn pb(&self) -> pb::PublisherKey {
        pb::PublisherKey {
            principal: self.principal.clone(),
            fingerprint: self.fingerprint.clone(),
            public_key: self.public_key.clone(),
            added_at_ns: self.added_at_ns,
        }
    }
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn verify(public_key_hex: &str, payload: &[u8], signature_hex: &str) -> bool {
    let (Some(pk), Some(sig)) = (hex_decode(public_key_hex), hex_decode(signature_hex)) else {
        return false;
    };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pk)
        .verify(payload, &sig)
        .is_ok()
}
/// The largest agent binary accepted.
pub const MAX_SIZE: u64 = 512 * 1024 * 1024;

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Record {
    name: String,
    version: String,
    hash: String,
    size: u64,
    publisher: String,
    published_at_ns: i64,
    manifest_toml: String,
    #[serde(default)]
    signature: String,
    #[serde(default)]
    key_fingerprint: String,
}

impl Record {
    fn payload(&self) -> Vec<u8> {
        let binary: ContentHash = self.hash.parse().unwrap_or(ContentHash::of(b""));
        fta_core::hash::agent_signing_payload(
            &self.name,
            &self.version,
            &binary,
            &ContentHash::of(self.manifest_toml.as_bytes()),
        )
    }
}

impl Record {
    fn pb(&self, existing: bool) -> pb::AgentVersion {
        pb::AgentVersion {
            name: self.name.clone(),
            version: self.version.clone(),
            hash: self.hash.clone(),
            size: self.size,
            publisher: self.publisher.clone(),
            published_at_ns: self.published_at_ns,
            manifest_toml: self.manifest_toml.clone(),
            existing,
            key_fingerprint: self.key_fingerprint.clone(),
        }
    }
}

/// The fields of `agent.toml` the registry needs.
#[derive(Debug, serde::Deserialize)]
struct Manifest {
    name: String,
    version: String,
    #[serde(default = "native")]
    kind: String,
}

fn native() -> String {
    "native".into()
}

fn valid_name(name: &str) -> bool {
    let mut b = name.bytes();
    matches!(b.next(), Some(b'a'..=b'z'))
        && name.len() <= 40
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// `1.2.3`, optionally with a pre-release suffix (`1.2.3-rc.1`).
fn valid_version(v: &str) -> bool {
    let (core, pre) = v.split_once('-').unwrap_or((v, ""));
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|c| c.is_ascii_digit()))
        && pre.len() <= 40
        && pre.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.')
        && (v.contains('-') == !pre.is_empty())
}

/// Orders versions numerically (pre-releases before their release).
fn version_key(v: &str) -> (Vec<u64>, bool, String) {
    let (core, pre) = v.split_once('-').unwrap_or((v, ""));
    (
        core.split('.').map(|p| p.parse().unwrap_or(0)).collect(),
        pre.is_empty(),
        pre.to_owned(),
    )
}

/// A resolved published agent.
pub struct Resolved {
    /// `name@version`.
    pub reference: String,
    /// The agent's name.
    pub name: String,
    /// The binary on disk.
    pub path: PathBuf,
    /// Its SHA-256.
    pub hash: String,
}

/// The registry.
pub struct Registry<K: KvStore, C: Clock> {
    id: Arc<Identity<K, C>>,
    kv: Arc<K>,
    dir: PathBuf,
}

impl<K: KvStore + 'static, C: Clock + 'static> Registry<K, C> {
    /// The registry under `<data_dir>/artifacts`.
    pub fn new(id: Arc<Identity<K, C>>, kv: Arc<K>, data_dir: &std::path::Path) -> Self {
        Self {
            id,
            kv,
            dir: data_dir.join("artifacts"),
        }
    }

    async fn key(&self, fingerprint: &str) -> Result<Option<KeyRecord>, Status> {
        if fingerprint.is_empty() {
            return Ok(None);
        }
        match self
            .kv
            .get(format!("{PUBKEY}{fingerprint}").as_bytes())
            .await
            .map_err(store_err)?
        {
            Some(v) => Ok(Some(serde_json::from_slice(&v).map_err(store_err)?)),
            None => Ok(None),
        }
    }

    async fn records(&self, name: &str) -> Result<Vec<Record>, Status> {
        let prefix = if name.is_empty() {
            AGENT.to_owned()
        } else {
            format!("{AGENT}{name}/")
        };
        let mut out: Vec<Record> = self
            .kv
            .scan_prefix(prefix.as_bytes())
            .await
            .map_err(store_err)?
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect();
        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| version_key(&b.version).cmp(&version_key(&a.version)))
        });
        Ok(out)
    }

    /// Resolves `name@version` or `name` (latest) to the binary on disk.
    pub async fn resolve(&self, reference: &str) -> Result<Resolved, Status> {
        let (name, version) = match reference.split_once('@') {
            Some((n, v)) => (n, Some(v)),
            None => (reference, None),
        };
        if !valid_name(name) {
            return Err(Status::invalid_argument(format!(
                "bad agent reference {reference:?}: use name@version or name"
            )));
        }
        let records = self.records(name).await?;
        let rec = match version {
            Some(v) => records.into_iter().find(|r| r.version == v),
            None => records.into_iter().next(),
        }
        .ok_or_else(|| {
            Status::not_found(format!(
                "no published agent {reference} (fta agent versions lists them)"
            ))
        })?;
        // Re-check the signature, and that its key is still registered (removed keys revoke).
        if rec.signature.is_empty() {
            return Err(Status::failed_precondition(format!(
                "{}@{} is unsigned (published before signatures); publish it again",
                rec.name, rec.version
            )));
        }
        let key = self.key(&rec.key_fingerprint).await?.ok_or_else(|| {
            Status::permission_denied(format!(
                "{}@{} was signed with key {}, which has been removed",
                rec.name, rec.version, rec.key_fingerprint
            ))
        })?;
        if !verify(&key.public_key, &rec.payload(), &rec.signature) {
            return Err(Status::data_loss(format!(
                "{}@{}: the signature doesn't verify",
                rec.name, rec.version
            )));
        }
        let path = self.dir.join(&rec.hash);
        // Re-check the blob: it is executed.
        let bytes = std::fs::read(&path)
            .map_err(|e| Status::data_loss(format!("artifact {} is missing: {e}", rec.hash)))?;
        if ContentHash::of(&bytes).to_string() != rec.hash {
            return Err(Status::data_loss(format!(
                "artifact {} failed its integrity check",
                rec.hash
            )));
        }
        Ok(Resolved {
            reference: format!("{}@{}", rec.name, rec.version),
            name: rec.name,
            path,
            hash: rec.hash,
        })
    }

    async fn publish(
        &self,
        publisher: &str,
        header: pb::PublishHeader,
        bytes: Vec<u8>,
    ) -> Result<pb::AgentVersion, Status> {
        let manifest: Manifest = toml::from_str(&header.manifest_toml)
            .map_err(|e| Status::invalid_argument(format!("agent.toml: {e}")))?;
        if !valid_name(&manifest.name) {
            return Err(Status::invalid_argument(
                "agent.toml name: lowercase letters, digits and '-', starting with a letter",
            ));
        }
        if !valid_version(&manifest.version) {
            return Err(Status::invalid_argument(format!(
                "agent.toml version {:?}: use MAJOR.MINOR.PATCH[-pre]",
                manifest.version
            )));
        }
        if manifest.kind != "native" {
            return Err(Status::invalid_argument(format!(
                "kind {:?}: only native binaries for now",
                manifest.kind
            )));
        }
        if bytes.len() as u64 != header.size {
            return Err(Status::invalid_argument(format!(
                "received {} bytes, header said {}",
                bytes.len(),
                header.size
            )));
        }
        if !bytes.starts_with(b"\x7fELF") {
            return Err(Status::invalid_argument("not a Linux executable (ELF)"));
        }
        let hash = ContentHash::of(&bytes).to_string();
        if !header.sha256.is_empty() && header.sha256 != hash {
            return Err(Status::data_loss("the upload doesn't match its SHA-256"));
        }
        // The signature: by a key this publisher registered, over name, version, binary, manifest.
        let signer = self
            .key(&header.key_fingerprint)
            .await?
            .filter(|k| k.principal == publisher)
            .ok_or_else(|| {
                Status::permission_denied(format!(
                    "unknown publisher key {:?} for {publisher}: register it (fta publisher keys)",
                    header.key_fingerprint
                ))
            })?;
        let binary: ContentHash = hash.parse().map_err(|_| Status::internal("hash"))?;
        let payload = fta_core::hash::agent_signing_payload(
            &manifest.name,
            &manifest.version,
            &binary,
            &ContentHash::of(header.manifest_toml.as_bytes()),
        );
        if !verify(&signer.public_key, &payload, &header.signature) {
            return Err(Status::permission_denied("the signature doesn't verify"));
        }
        let key = format!("{AGENT}{}/{}", manifest.name, manifest.version);
        if let Some(v) = self.kv.get(key.as_bytes()).await.map_err(store_err)? {
            let rec: Record = serde_json::from_slice(&v).map_err(store_err)?;
            if rec.hash == hash {
                return Ok(rec.pb(true));
            }
            return Err(Status::already_exists(format!(
                "{}@{} is already published with a different binary ({}); versions are immutable: bump the version in agent.toml",
                rec.name,
                rec.version,
                &rec.hash[..12]
            )));
        }
        // Store the blob: temp file, then rename (atomic), read-only and executable.
        std::fs::create_dir_all(&self.dir).map_err(|e| Status::internal(e.to_string()))?;
        let path = self.dir.join(&hash);
        if !path.is_file() {
            let tmp = self.dir.join(format!(".{hash}.tmp"));
            std::fs::write(&tmp, &bytes).map_err(|e| Status::internal(e.to_string()))?;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o500))
                .map_err(|e| Status::internal(e.to_string()))?;
            std::fs::rename(&tmp, &path).map_err(|e| Status::internal(e.to_string()))?;
        }
        let rec = Record {
            name: manifest.name,
            version: manifest.version,
            hash,
            size: header.size,
            publisher: publisher.to_owned(),
            published_at_ns: self.id.now().raw(),
            manifest_toml: header.manifest_toml,
            signature: header.signature,
            key_fingerprint: signer.fingerprint,
        };
        self.kv
            .put(
                key.as_bytes(),
                &serde_json::to_vec(&rec).map_err(store_err)?,
            )
            .await
            .map_err(store_err)?;
        Ok(rec.pb(false))
    }
}

/// The gRPC face of [`Registry`].
pub struct RegistryApi<K: KvStore, C: Clock>(pub Arc<Registry<K, C>>);

impl<K: KvStore, C: Clock> Clone for RegistryApi<K, C> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> RegistryService for RegistryApi<K, C> {
    async fn publish(
        &self,
        req: Request<Streaming<pb::PublishRequest>>,
    ) -> Result<Response<pb::AgentVersion>, Status> {
        let r = &self.0;
        let (p, _) = r.id.authorize(&req, Op::AgentPublish).await?;
        let mut stream = req.into_inner();
        let result = async {
            let header = match stream.message().await?.and_then(|m| m.msg) {
                Some(pb::publish_request::Msg::Header(h)) => h,
                _ => {
                    return Err(Status::invalid_argument(
                        "the first message must be the header",
                    ));
                }
            };
            if header.size > MAX_SIZE {
                return Err(Status::invalid_argument(format!(
                    "agent binaries are limited to {} MiB",
                    MAX_SIZE >> 20
                )));
            }
            let mut bytes = Vec::with_capacity(header.size as usize);
            while let Some(m) = stream.message().await? {
                if let Some(pb::publish_request::Msg::Chunk(c)) = m.msg {
                    if (bytes.len() + c.len()) as u64 > header.size {
                        return Err(Status::invalid_argument(
                            "upload is larger than its header said",
                        ));
                    }
                    bytes.extend_from_slice(&c);
                }
            }
            r.publish(&p.name, header, bytes).await
        }
        .await;
        let (o, d) = match &result {
            Ok(v) => (
                Outcome::Allowed,
                format!("{}@{} {}", v.name, v.version, &v.hash[..12]),
            ),
            Err(s) => (Outcome::Failed, s.message().to_owned()),
        };
        r.id.record(&p.name, Op::AgentPublish.name(), o, &d).await?;
        result.map(Response::new)
    }

    async fn add_publisher_key(
        &self,
        req: Request<pb::AddPublisherKeyRequest>,
    ) -> Result<Response<pb::PublisherKey>, Status> {
        let r = &self.0;
        let (p, _) = r.id.authorize(&req, Op::PublisherManage).await?;
        let pk = req.into_inner().public_key;
        let bytes = hex_decode(&pk).filter(|b| b.len() == 32).ok_or_else(|| {
            Status::invalid_argument("public_key must be 32 bytes of hex (Ed25519)")
        })?;
        let fingerprint = fta_core::hash::key_fingerprint(&bytes);
        if let Some(existing) = r.key(&fingerprint).await? {
            if existing.principal != p.name {
                return Err(Status::already_exists(
                    "this key belongs to another principal",
                ));
            }
            return Ok(Response::new(existing.pb()));
        }
        let rec = KeyRecord {
            principal: p.name.clone(),
            fingerprint: fingerprint.clone(),
            public_key: pk,
            added_at_ns: r.id.now().raw(),
        };
        r.kv.put(
            format!("{PUBKEY}{fingerprint}").as_bytes(),
            &serde_json::to_vec(&rec).map_err(store_err)?,
        )
        .await
        .map_err(store_err)?;
        r.id.record(
            &p.name,
            Op::PublisherManage.name(),
            Outcome::Allowed,
            &format!("add key {fingerprint}"),
        )
        .await?;
        Ok(Response::new(rec.pb()))
    }

    async fn publisher_keys(
        &self,
        req: Request<pb::PublisherKeysRequest>,
    ) -> Result<Response<pb::PublisherKeysResponse>, Status> {
        let r = &self.0;
        r.id.authorize(&req, Op::AgentRead).await?;
        let keys =
            r.kv.scan_prefix(PUBKEY.as_bytes())
                .await
                .map_err(store_err)?
                .into_iter()
                .filter_map(|(_, v)| serde_json::from_slice::<KeyRecord>(&v).ok())
                .map(|k| k.pb())
                .collect();
        Ok(Response::new(pb::PublisherKeysResponse { keys }))
    }

    async fn remove_publisher_key(
        &self,
        req: Request<pb::RemovePublisherKeyRequest>,
    ) -> Result<Response<pb::RemovePublisherKeyResponse>, Status> {
        let r = &self.0;
        let (p, _) = r.id.authorize(&req, Op::PublisherManage).await?;
        let fp = req.into_inner().fingerprint;
        let key = r
            .key(&fp)
            .await?
            .ok_or_else(|| Status::not_found(format!("no publisher key {fp}")))?;
        if key.principal != p.name {
            return Err(Status::permission_denied(
                "you can only remove your own keys",
            ));
        }
        r.kv.delete(format!("{PUBKEY}{fp}").as_bytes())
            .await
            .map_err(store_err)?;
        r.id.record(
            &p.name,
            Op::PublisherManage.name(),
            Outcome::Allowed,
            &format!("remove key {fp}"),
        )
        .await?;
        Ok(Response::new(pb::RemovePublisherKeyResponse {}))
    }

    async fn versions(
        &self,
        req: Request<pb::VersionsRequest>,
    ) -> Result<Response<pb::VersionsResponse>, Status> {
        let r = &self.0;
        r.id.authorize(&req, Op::AgentRead).await?;
        let name = req.into_inner().name;
        let versions = r
            .records(&name)
            .await?
            .iter()
            .map(|x| x.pb(false))
            .collect();
        Ok(Response::new(pb::VersionsResponse { versions }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_versions() {
        assert!(valid_version("1.2.3") && valid_version("0.1.0-rc.1"));
        for bad in ["1.2", "1.2.3.4", "v1.2.3", "1.2.3-", "1..3", "1.2.x"] {
            assert!(!valid_version(bad), "{bad}");
        }
        let mut v = vec!["1.10.0", "1.2.0", "1.2.0-rc.1", "0.9.9"];
        v.sort_by_key(|x| std::cmp::Reverse(version_key(x)));
        assert_eq!(v, ["1.10.0", "1.2.0", "1.2.0-rc.1", "0.9.9"]);
        assert!(valid_name("ref-trend") && !valid_name("Ref"));
        // Ed25519 round trip with ring, as client and server use it.
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        use ring::signature::KeyPair;
        let pk: String = kp
            .public_key()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let sig: String = kp
            .sign(b"payload")
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(verify(&pk, b"payload", &sig));
        assert!(!verify(&pk, b"other", &sig));
        assert!(!verify(&pk, b"payload", "00"));
    }
}
