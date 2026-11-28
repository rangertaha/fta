//! End to end: the real `fta` binary drives the real `ftad` binary.
//!
//! `ftad` is built by `cargo test --workspace` (and CI). When only this package is tested and
//! `ftad` hasn't been built, the test is skipped with a message.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn ftad_path() -> Option<PathBuf> {
    let fta = PathBuf::from(env!("CARGO_BIN_EXE_fta"));
    let ftad = fta.parent()?.join("ftad");
    ftad.is_file().then_some(ftad)
}

fn fta(tmp: &Path, ftad: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fta"))
        .args(args)
        .env("FTA_INSTANCE", "e2e")
        .env("FTA_DATA_DIR", tmp.join("data"))
        .env("FTA_SOCKET", tmp.join("ftad.sock"))
        .env("FTA_FTAD_BIN", ftad)
        .env("FTA_LOG", "info")
        .output()
        .expect("running fta")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn start_status_stop() {
    let Some(ftad) = ftad_path() else {
        eprintln!("skipped: ftad not built (run `cargo test --workspace`)");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();

    let before = fta(tmp.path(), &ftad, &["server", "status"]);
    assert_eq!(
        before.status.code(),
        Some(3),
        "status before start: {}",
        stdout(&before)
    );
    assert!(stdout(&before).contains("not running"));

    let start = fta(tmp.path(), &ftad, &["server", "start"]);
    assert!(
        start.status.success(),
        "start failed: {} {}",
        stdout(&start),
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(stdout(&start).contains("ftad started"));

    let st = fta(tmp.path(), &ftad, &["--json", "server", "status"]);
    assert!(st.status.success());
    let v: serde_json::Value = serde_json::from_str(stdout(&st).trim()).unwrap();
    assert_eq!(v["running"], true);
    assert_eq!(v["instance"], "e2e");
    assert_eq!(v["api"], "fta.api.v1");

    let again = fta(tmp.path(), &ftad, &["server", "start"]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("already running"));

    let stop = fta(tmp.path(), &ftad, &["server", "stop"]);
    assert!(
        stop.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(stdout(&stop).contains("ftad stopped"));

    let after = fta(tmp.path(), &ftad, &["server", "status"]);
    assert_eq!(after.status.code(), Some(3));

    let log = std::fs::read_to_string(tmp.path().join("data/logs/ftad.log")).unwrap();
    assert!(
        log.contains("ftad started") && log.contains("ftad stopped"),
        "{log}"
    );
}
