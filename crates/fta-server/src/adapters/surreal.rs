//! SurrealDB 4.x (embedded) as a [`KvStore`] (ADR-0005; `docs/design/01-cluster.md` §2.6).
//!
//! Layout: table `kv`, one record per key, id `kv:⟨k<hex key>⟩`, fields `k` (hex key, uniquely
//! indexed) and `v` (hex value). Hex keeps byte order under string comparison, so
//! `scan_prefix` is an index range scan. M1 stores small records; a richer `StateStore` with
//! native types follows in M4.

use fta_spi::PortError;
use fta_spi::ports::{KvPairs, KvStore};
use std::path::Path;
use surrealdb::Surreal;
use surrealdb::engine::local::{Db, Mem, SurrealKv};

/// A SurrealDB-backed key-value store.
#[derive(Clone)]
pub struct SurrealKvStore {
    db: Surreal<Db>,
}

fn err(e: surrealdb::Error) -> PortError {
    PortError::Unavailable(format!("surrealdb: {e}"))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex(s: &str) -> Result<Vec<u8>, PortError> {
    if !s.len().is_multiple_of(2) {
        return Err(PortError::Integrity(format!("odd-length hex {s:?}")));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|_| PortError::Integrity(format!("bad hex {s:?}")))
        })
        .collect()
}

/// Record ids are never empty: prefix the hex key with `k`.
fn record_id(key: &[u8]) -> String {
    format!("k{}", hex(key))
}

impl SurrealKvStore {
    /// Opens (or creates) an on-disk store at `path` (SurrealKV engine).
    ///
    /// SurrealDB releases its file lock asynchronously after the last handle is dropped, so an
    /// immediate reopen in the same process (restart, tests) can briefly see the lock as held;
    /// `open` retries that case for up to 5 s. Concurrent use by two servers is prevented
    /// earlier, by the data-directory lock.
    pub async fn open(path: &Path) -> Result<Self, PortError> {
        let location = path.to_string_lossy().into_owned();
        let mut attempt = 0;
        loop {
            match Surreal::new::<SurrealKv>(location.as_str()).await {
                Ok(db) => return Self::init(db).await,
                Err(e) if attempt < 100 && e.to_string().contains("already locked") => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => return Err(err(e)),
            }
        }
    }

    /// An in-memory store (tests, backtests).
    pub async fn memory() -> Result<Self, PortError> {
        let db = Surreal::new::<Mem>(()).await.map_err(err)?;
        Self::init(db).await
    }

    async fn init(db: Surreal<Db>) -> Result<Self, PortError> {
        db.use_ns("fta").use_db("state").await.map_err(err)?;
        db.query(
            "DEFINE TABLE IF NOT EXISTS kv SCHEMALESS;
             DEFINE INDEX IF NOT EXISTS kv_k ON kv FIELDS k UNIQUE;",
        )
        .await
        .map_err(err)?
        .check()
        .map_err(err)?;
        Ok(Self { db })
    }
}

impl KvStore for SurrealKvStore {
    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, PortError> {
        let mut res = self
            .db
            .query("SELECT VALUE v FROM ONLY type::record('kv', $id)")
            .bind(("id", record_id(key)))
            .await
            .map_err(err)?;
        let v: Option<String> = res.take(0).map_err(err)?;
        v.map(|h| unhex(&h)).transpose()
    }

    async fn put(&self, key: &[u8], value: &[u8]) -> Result<(), PortError> {
        self.db
            .query("UPSERT type::record('kv', $id) SET k = $k, v = $v RETURN NONE")
            .bind(("id", record_id(key)))
            .bind(("k", hex(key)))
            .bind(("v", hex(value)))
            .await
            .map_err(err)?
            .check()
            .map_err(err)?;
        Ok(())
    }

    async fn delete(&self, key: &[u8]) -> Result<bool, PortError> {
        let mut res = self
            .db
            .query("DELETE type::record('kv', $id) RETURN BEFORE")
            .bind(("id", record_id(key)))
            .await
            .map_err(err)?;
        let before: Vec<surrealdb::types::Value> = res.take(0).map_err(err)?;
        Ok(!before.is_empty())
    }

    async fn scan_prefix(&self, prefix: &[u8]) -> Result<KvPairs, PortError> {
        // Every hex string starting with `lo` sorts within [lo, lo + "g"), since 'g' > 'f'.
        let lo = hex(prefix);
        let hi = format!("{lo}g");
        let mut res = self
            .db
            .query("SELECT VALUE [k, v] FROM kv WHERE k >= $lo AND k < $hi ORDER BY k")
            .bind(("lo", lo))
            .bind(("hi", hi))
            .await
            .map_err(err)?;
        let rows: Vec<Vec<String>> = res.take(0).map_err(err)?;
        rows.into_iter()
            .map(|row| match row.as_slice() {
                [k, v] => Ok((unhex(k)?, unhex(v)?)),
                _ => Err(PortError::Integrity("malformed kv row".into())),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract suite is synchronous (`pollster`); SurrealDB needs a Tokio context, so it runs
    /// on a blocking thread inside the runtime.
    async fn run_contract(make: impl Fn() -> SurrealKvStore + Send + 'static) {
        tokio::task::spawn_blocking(move || fta_testkit::contract::kv_store(make))
            .await
            .expect("contract suite panicked");
    }

    /// Runs `f` on a runtime with large stacks (see `crate::runtime`).
    fn on_runtime<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
        crate::runtime::run(f).expect("runtime");
    }

    #[test]
    fn memory_engine_passes_kv_contract() {
        on_runtime(async {
            let rt = tokio::runtime::Handle::current();
            run_contract(move || rt.block_on(SurrealKvStore::memory()).expect("open mem")).await;
        });
    }

    #[test]
    fn surrealkv_engine_passes_kv_contract_and_persists() {
        on_runtime(surrealkv_contract_and_persistence());
    }

    async fn surrealkv_contract_and_persistence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().to_path_buf();
        let rt = tokio::runtime::Handle::current();
        let n = std::sync::atomic::AtomicU32::new(0);
        run_contract(move || {
            let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            rt.block_on(SurrealKvStore::open(&base.join(format!("db{i}"))))
                .expect("open surrealkv")
        })
        .await;

        // Data survives closing and reopening the store.
        let path = dir.path().join("persist");
        {
            let s = SurrealKvStore::open(&path).await.expect("open");
            s.put(b"principal/alice", b"{}").await.expect("put");
        }
        let s = SurrealKvStore::open(&path).await.expect("reopen");
        assert_eq!(
            s.get(b"principal/alice").await.expect("get").as_deref(),
            Some(&b"{}"[..])
        );
    }
}
