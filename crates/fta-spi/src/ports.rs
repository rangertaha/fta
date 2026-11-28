//! Port traits: every I/O dependency a service has goes through one of these.
//!
//! Async ports return `Send` futures so services can run them on any executor. Real adapters
//! live in `fta-server`; fakes and the shared contract suites live in `fta-testkit`.

use fta_core::{ContentHash, Nanos};
use std::future::Future;

/// An error from a port operation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PortError {
    /// The backing system is temporarily unavailable; the caller may retry.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The request was invalid for this port.
    #[error("invalid request: {0}")]
    Invalid(String),
    /// Stored data failed an integrity check (e.g. a blob whose hash doesn't match).
    #[error("integrity violation: {0}")]
    Integrity(String),
    /// Any other failure.
    #[error("internal: {0}")]
    Internal(String),
}

/// The source of time. Domain code receives `now` from here (or from a simulated clock), never
/// from the operating system.
///
/// Contract: successive calls never go backwards.
pub trait Clock: Send + Sync {
    /// The current time.
    fn now(&self) -> Nanos;
}

/// Content-addressed, immutable blob storage (artifacts, datasets, snapshots, checkpoints).
///
/// Contract: `put` returns the SHA-256 of the bytes and is idempotent; `get` returns exactly the
/// bytes that were stored under that hash, or `None`.
pub trait BlobStore: Send + Sync {
    /// Stores `bytes` and returns their content hash.
    fn put(&self, bytes: &[u8]) -> impl Future<Output = Result<ContentHash, PortError>> + Send;
    /// Returns the bytes stored under `hash`, or `None` if absent.
    fn get(
        &self,
        hash: &ContentHash,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, PortError>> + Send;
    /// `true` if a blob with this hash is stored.
    fn contains(&self, hash: &ContentHash) -> impl Future<Output = Result<bool, PortError>> + Send;
}

/// Key-value pairs returned by [`KvStore::scan_prefix`], sorted by key.
pub type KvPairs = Vec<(Vec<u8>, Vec<u8>)>;

/// An ordered key-value store.
///
/// Contract: `put` overwrites; `delete` reports whether the key existed; `scan_prefix` returns all
/// pairs whose key starts with the prefix, sorted by key bytes.
pub trait KvStore: Send + Sync {
    /// Returns the value for `key`, or `None`.
    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<Vec<u8>>, PortError>> + Send;
    /// Sets `key` to `value`, replacing any previous value.
    fn put(&self, key: &[u8], value: &[u8]) -> impl Future<Output = Result<(), PortError>> + Send;
    /// Removes `key`; returns `true` if it existed.
    fn delete(&self, key: &[u8]) -> impl Future<Output = Result<bool, PortError>> + Send;
    /// All pairs whose key starts with `prefix`, sorted by key.
    fn scan_prefix(&self, prefix: &[u8])
    -> impl Future<Output = Result<KvPairs, PortError>> + Send;
}
