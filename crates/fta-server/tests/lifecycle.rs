//! Daemon lifecycle: start, status, refusal cases, stale-socket recovery, shutdown and cleanup.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use fta_core::{DurationNs, Nanos};
use fta_rpc::api::v1::server_service_client::ServerServiceClient;
use fta_rpc::api::v1::{ShutdownRequest, StatusRequest};
use fta_server::config::Config;
use fta_server::daemon;
use fta_testkit::{ManualClock, MemKvStore};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

fn config(root: &Path, data: &str) -> Config {
    Config {
        instance: "test".into(),
        data_dir: root.join(data),
        socket_path: root.join("run").join("ftad.sock"),
        owner: "alice".into(),
        vault_kdf: fta_engine::vault::Kdf {
            m_kib: 64,
            t: 1,
            p: 1,
        },
        listen: None,
        metrics: None,
        sandbox: fta_server::sandbox::Policy::BestEffort,
    }
}

/// Runs a test body on ftad's runtime (large stacks for the embedded state store).
fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    fta_server::runtime::run(f).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn status_then_shutdown_cleans_up() {
    run(status_then_shutdown_cleans_up_body());
}

async fn status_then_shutdown_cleans_up_body() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path(), "data");
    let clock = Arc::new(ManualClock::new(Nanos::from_secs(1_800_000_000).unwrap()));
    let running = daemon::start_with(cfg.clone(), clock.clone(), Arc::new(MemKvStore::default()))
        .await
        .unwrap();

    assert_eq!(mode(&cfg.socket_path), 0o600, "socket must be owner-only");
    assert_eq!(mode(cfg.socket_path.parent().unwrap()), 0o700);
    assert_eq!(mode(&cfg.data_dir), 0o700);

    clock.advance(DurationNs::from_secs(5));
    let channel = fta_rpc::uds::connect(&cfg.socket_path).await.unwrap();
    let mut client = ServerServiceClient::new(channel);
    let st = client.status(StatusRequest {}).await.unwrap().into_inner();
    assert_eq!(st.instance, "test");
    assert_eq!(st.api, "fta.api.v1");
    assert_eq!(st.version, fta_server::VERSION);
    assert_eq!(st.pid, std::process::id());
    assert_eq!(st.started_at_ns, 1_800_000_000_000_000_000);
    assert_eq!(st.now_ns - st.started_at_ns, 5_000_000_000);
    assert_eq!(st.socket_path, cfg.socket_path.display().to_string());

    client
        .shutdown(ShutdownRequest {
            reason: "test".into(),
        })
        .await
        .unwrap();
    running.wait().await.unwrap();
    assert!(!cfg.socket_path.exists(), "socket must be removed on exit");

    // The lock is released: the same data dir can be used again.
    let again = daemon::start(cfg).await.unwrap();
    again.shutdown();
    again.wait().await.unwrap();
}

#[test]
fn refuses_a_second_server_on_the_same_data_dir_or_socket() {
    run(refuses_body());
}

async fn refuses_body() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path(), "data");
    let running = daemon::start(cfg.clone()).await.unwrap();

    let same_dir = Config {
        socket_path: tmp.path().join("other.sock"),
        ..cfg.clone()
    };
    let err = daemon::start(same_dir).await.err().unwrap().to_string();
    assert!(err.contains("already using"), "{err}");

    let same_socket = config(tmp.path(), "data2");
    let err = daemon::start(same_socket).await.err().unwrap().to_string();
    assert!(err.contains("already listening"), "{err}");

    running.shutdown();
    running.wait().await.unwrap();
}

#[test]
fn recovers_a_stale_socket_but_never_replaces_a_regular_file() {
    run(stale_socket_body());
}

async fn stale_socket_body() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path(), "data");
    std::fs::create_dir_all(cfg.socket_path.parent().unwrap()).unwrap();

    // A socket file with no server behind it (as left by a crash).
    drop(std::os::unix::net::UnixListener::bind(&cfg.socket_path).unwrap());
    assert!(cfg.socket_path.exists());
    let running = daemon::start(cfg.clone()).await.unwrap();
    fta_rpc::uds::connect(&cfg.socket_path).await.unwrap();
    running.shutdown();
    running.wait().await.unwrap();

    std::fs::write(&cfg.socket_path, b"not a socket").unwrap();
    let err = daemon::start(cfg.clone()).await.err().unwrap().to_string();
    assert!(err.contains("is not a socket"), "{err}");
    assert_eq!(std::fs::read(&cfg.socket_path).unwrap(), b"not a socket");
}
