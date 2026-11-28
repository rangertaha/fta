//! In-memory fakes for the port traits.

use fta_core::{ContentHash, DurationNs, Nanos};
use fta_spi::PortError;
use fta_spi::ports::{BlobStore, Clock, KvPairs, KvStore};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

/// A clock that only moves when told to. Never goes backwards.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    /// A clock stopped at `start`.
    pub fn new(start: Nanos) -> Self {
        Self(AtomicI64::new(start.raw()))
    }

    /// Moves the clock forward by `d` (a negative `d` is ignored, so time never goes backwards).
    pub fn advance(&self, d: DurationNs) {
        let step = d.as_nanos().max(0);
        self.0.fetch_add(step, Ordering::SeqCst);
    }

    /// Sets the clock to `t` if `t` is not earlier than the current time.
    pub fn set(&self, t: Nanos) {
        self.0.fetch_max(t.raw(), Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Nanos {
        Nanos::from_raw(self.0.load(Ordering::SeqCst))
    }
}

fn poisoned() -> PortError {
    PortError::Internal("fake store mutex poisoned".into())
}

/// An in-memory content-addressed blob store.
#[derive(Debug, Default)]
pub struct MemBlobStore(Mutex<HashMap<ContentHash, Vec<u8>>>);

impl BlobStore for MemBlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<ContentHash, PortError> {
        let hash = ContentHash::of(bytes);
        self.0
            .lock()
            .map_err(|_| poisoned())?
            .entry(hash)
            .or_insert_with(|| bytes.to_vec());
        Ok(hash)
    }

    async fn get(&self, hash: &ContentHash) -> Result<Option<Vec<u8>>, PortError> {
        Ok(self.0.lock().map_err(|_| poisoned())?.get(hash).cloned())
    }

    async fn contains(&self, hash: &ContentHash) -> Result<bool, PortError> {
        Ok(self.0.lock().map_err(|_| poisoned())?.contains_key(hash))
    }
}

/// An in-memory ordered key-value store.
#[derive(Debug, Default)]
pub struct MemKvStore(Mutex<BTreeMap<Vec<u8>, Vec<u8>>>);

impl KvStore for MemKvStore {
    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, PortError> {
        Ok(self.0.lock().map_err(|_| poisoned())?.get(key).cloned())
    }

    async fn put(&self, key: &[u8], value: &[u8]) -> Result<(), PortError> {
        self.0
            .lock()
            .map_err(|_| poisoned())?
            .insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    async fn delete(&self, key: &[u8]) -> Result<bool, PortError> {
        Ok(self.0.lock().map_err(|_| poisoned())?.remove(key).is_some())
    }

    async fn scan_prefix(&self, prefix: &[u8]) -> Result<KvPairs, PortError> {
        let map = self.0.lock().map_err(|_| poisoned())?;
        Ok(map
            .range(prefix.to_vec()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }
}
