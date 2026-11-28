//! The Tokio runtime used by `ftad` (and its tests).
//!
//! SurrealDB's query engine recurses deeply, and debug builds overflow Tokio's default 2 MiB
//! worker stacks. Every runtime that touches the state store must come from here.

use std::io;

/// Stack size for runtime worker and blocking threads.
pub const THREAD_STACK_SIZE: usize = 16 * 1024 * 1024;

/// A multi-threaded runtime with stacks large enough for the embedded state store.
pub fn build() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK_SIZE)
        .thread_name("ftad-worker")
        .build()
}

/// Builds the runtime and runs `fut` **as a spawned task** on a worker thread (never on the
/// calling thread, whose stack may be small), returning its output. Use this for `main` and for
/// tests that touch the state store.
pub fn run<F>(fut: F) -> io::Result<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let rt = build()?;
    rt.block_on(async move { tokio::spawn(fut).await })
        .map_err(|e| io::Error::other(format!("task failed: {e}")))
}
