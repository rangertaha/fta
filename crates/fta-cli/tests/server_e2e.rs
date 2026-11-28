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

fn fta_as(tmp: &Path, ftad: &Path, token: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fta"))
        .args(args)
        .env("FTA_INSTANCE", "e2e")
        .env("FTA_DATA_DIR", tmp.join("data"))
        .env("FTA_SOCKET", tmp.join("ftad.sock"))
        .env("FTA_FTAD_BIN", ftad)
        .env("FTA_TOKEN", token)
        .output()
        .expect("running fta")
}

#[test]
fn principals_tokens_and_audit() {
    let Some(ftad) = ftad_path() else {
        eprintln!("skipped: ftad not built (run `cargo test --workspace`)");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );

    let me = fta(tmp.path(), &ftad, &["--json", "whoami"]);
    let v: serde_json::Value = serde_json::from_str(stdout(&me).trim()).unwrap();
    assert_eq!(v["authenticated_by"], "local-owner");
    assert_eq!(v["principal"]["roles"][0], "admin");
    let owner = v["principal"]["name"].as_str().unwrap().to_owned();

    let add = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "principal",
            "add",
            "claude-dev",
            "--kind",
            "ai",
            "--role",
            "developer",
            "--owner",
            &owner,
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(stdout(&add).trim()).unwrap();
    let token = v["token"].as_str().unwrap().to_owned();

    let bot = fta_as(tmp.path(), &ftad, &token, &["whoami"]);
    assert!(stdout(&bot).contains("claude-dev (ai)"), "{}", stdout(&bot));
    let denied = fta_as(
        tmp.path(),
        &ftad,
        &token,
        &[
            "principal",
            "add",
            "x",
            "--kind",
            "human",
            "--role",
            "viewer",
        ],
    );
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("human-only"));

    let log = fta(tmp.path(), &ftad, &["audit", "ls", "-n", "50"]);
    let log = stdout(&log);
    assert!(
        log.contains("claude-dev") && log.contains("denied"),
        "{log}"
    );
    let verify = fta(tmp.path(), &ftad, &["audit", "verify"]);
    assert!(verify.status.success(), "{}", stdout(&verify));
    assert!(stdout(&verify).contains("hash chain intact"));

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}
