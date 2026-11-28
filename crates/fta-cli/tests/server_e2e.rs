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

fn fta_stdin(tmp: &Path, ftad: &Path, input: &str, args: &[&str]) -> Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_fta"))
        .args(args)
        .env("FTA_INSTANCE", "e2e")
        .env("FTA_DATA_DIR", tmp.join("data"))
        .env("FTA_SOCKET", tmp.join("ftad.sock"))
        .env("FTA_FTAD_BIN", ftad)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("running fta");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn vault_survives_restart_sealed() {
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

    let init = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "vault",
            "init",
            "--shares",
            "3",
            "--threshold",
            "2",
        ],
    );
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(stdout(&init).trim()).unwrap();
    let shares: Vec<String> = v["shares"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(shares.len(), 3);

    let put = fta_stdin(
        tmp.path(),
        &ftad,
        "coinbase-key-123\n",
        &["secret", "put", "broker/coinbase/main", "--stdin"],
    );
    assert!(
        put.status.success(),
        "{}",
        String::from_utf8_lossy(&put.stderr)
    );
    let got = fta(
        tmp.path(),
        &ftad,
        &["secret", "get", "broker/coinbase/main"],
    );
    assert_eq!(stdout(&got), "coinbase-key-123");
    let ls = fta(tmp.path(), &ftad, &["secret", "ls"]);
    assert!(
        stdout(&ls).contains("broker/coinbase/main") && !stdout(&ls).contains("coinbase-key-123")
    );

    // Restart: the vault comes back sealed.
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );
    let st = fta(tmp.path(), &ftad, &["vault", "status"]);
    assert!(stdout(&st).contains("SEALED"), "{}", stdout(&st));
    let sealed = fta(
        tmp.path(),
        &ftad,
        &["secret", "get", "broker/coinbase/main"],
    );
    assert!(!sealed.status.success());
    assert!(String::from_utf8_lossy(&sealed.stderr).contains("sealed"));

    let unseal = fta_stdin(
        tmp.path(),
        &ftad,
        &format!("{}\n{}\n", shares[2], shares[0]),
        &["vault", "unseal", "--stdin"],
    );
    assert!(
        unseal.status.success(),
        "{}",
        String::from_utf8_lossy(&unseal.stderr)
    );
    assert!(stdout(&unseal).contains("unsealed"));
    assert_eq!(
        stdout(&fta(
            tmp.path(),
            &ftad,
            &["secret", "get", "broker/coinbase/main"]
        )),
        "coinbase-key-123"
    );

    // An AI principal can't read it.
    let me: serde_json::Value =
        serde_json::from_str(stdout(&fta(tmp.path(), &ftad, &["--json", "whoami"])).trim())
            .unwrap();
    let owner = me["principal"]["name"].as_str().unwrap().to_owned();
    let add = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "principal",
            "add",
            "bot",
            "--kind",
            "ai",
            "--role",
            "operator",
            "--owner",
            &owner,
        ],
    );
    let token = serde_json::from_str::<serde_json::Value>(stdout(&add).trim()).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let denied = fta_as(
        tmp.path(),
        &ftad,
        &token,
        &["secret", "get", "broker/coinbase/main"],
    );
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("human-only"));

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

fn fta_env(tmp: &Path, ftad: &Path, input: &str, envs: &[(&str, &str)], args: &[&str]) -> Output {
    use std::io::Write;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_fta"));
    cmd.args(args)
        .env("FTA_INSTANCE", "e2e")
        .env("FTA_DATA_DIR", tmp.join("data"))
        .env("FTA_SOCKET", tmp.join("ftad.sock"))
        .env("FTA_FTAD_BIN", ftad)
        .env_remove("FTA_OTP")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("running fta");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[allow(clippy::disallowed_methods)] // The test computes real TOTP codes from the wall clock.
fn current_code(secret_b32: &str) -> String {
    let secret = fta_engine::totp::base32_decode(secret_b32).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let step = fta_engine::totp::step(fta_core::Nanos::from_secs(now as i64).unwrap());
    format!("{:06}", fta_engine::totp::code_at(&secret, step))
}

#[test]
fn two_factor_step_up() {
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
    let init = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "vault",
            "init",
            "--shares",
            "3",
            "--threshold",
            "2",
        ],
    );
    let shares: Vec<String> = serde_json::from_str::<serde_json::Value>(stdout(&init).trim())
        .unwrap()["shares"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect();

    let enroll = fta_env(
        tmp.path(),
        &ftad,
        &format!("{}\n{}\n", shares[0], shares[1]),
        &[],
        &["--json", "auth", "totp", "enroll", "--stdin"],
    );
    assert!(
        enroll.status.success(),
        "{}",
        String::from_utf8_lossy(&enroll.stderr)
    );
    let secret =
        serde_json::from_str::<serde_json::Value>(stdout(&enroll).trim()).unwrap()["secret_base32"]
            .as_str()
            .unwrap()
            .to_owned();
    let confirm = fta(
        tmp.path(),
        &ftad,
        &["auth", "totp", "confirm", &current_code(&secret)],
    );
    assert!(
        confirm.status.success(),
        "{}",
        String::from_utf8_lossy(&confirm.stderr)
    );
    assert!(stdout(&fta(tmp.path(), &ftad, &["whoami"])).contains("2FA on"));

    // Without a code, a human-only command is refused (and says how to provide one)...
    let no_code = fta_env(
        tmp.path(),
        &ftad,
        "v\n",
        &[],
        &["secret", "put", "broker/x", "--stdin"],
    );
    assert!(!no_code.status.success());
    assert!(
        String::from_utf8_lossy(&no_code.stderr).contains("FTA_OTP"),
        "{}",
        String::from_utf8_lossy(&no_code.stderr)
    );
    // ...and with FTA_OTP the code reaches the server: accepted, or refused as a replay of the
    // confirmation step (same 30 s window) — never "second factor required".
    let with_code = fta_env(
        tmp.path(),
        &ftad,
        "v\n",
        &[("FTA_OTP", &current_code(&secret))],
        &["secret", "put", "broker/x", "--stdin"],
    );
    let err = String::from_utf8_lossy(&with_code.stderr);
    assert!(
        with_code.status.success() || err.contains("already used"),
        "{err}"
    );

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

#[test]
fn remote_profile_over_mtls() {
    let Some(ftad) = ftad_path() else {
        eprintln!("skipped: ftad not built (run `cargo test --workspace`)");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let cfg_dir = tmp.path().join("cfg");
    let cfg = cfg_dir.to_str().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let bundle = tmp.path().join("bundle.json");

    // Server side, locally.
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );
    let init = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "vault",
            "init",
            "--shares",
            "3",
            "--threshold",
            "2",
        ],
    );
    let shares: Vec<String> = serde_json::from_str::<serde_json::Value>(stdout(&init).trim())
        .unwrap()["shares"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect();
    let rinit = fta(
        tmp.path(),
        &ftad,
        &[
            "remote",
            "init",
            "--name",
            "localhost",
            "--name",
            "127.0.0.1",
        ],
    );
    assert!(
        rinit.status.success(),
        "{}",
        String::from_utf8_lossy(&rinit.stderr)
    );
    let me: serde_json::Value =
        serde_json::from_str(stdout(&fta(tmp.path(), &ftad, &["--json", "whoami"])).trim())
            .unwrap();
    let owner = me["principal"]["name"].as_str().unwrap().to_owned();
    let issue = fta(
        tmp.path(),
        &ftad,
        &["remote", "issue", &owner, "--out", bundle.to_str().unwrap()],
    );
    assert!(
        issue.status.success(),
        "{}",
        String::from_utf8_lossy(&issue.stderr)
    );
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&bundle).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600, "the bundle holds a private key");
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());

    // Restart with the mTLS listener: it comes back sealed.
    let start = fta_env(
        tmp.path(),
        &ftad,
        "",
        &[("FTA_LISTEN", &addr)],
        &["server", "start"],
    );
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );

    // Laptop side: save the profile, then use --remote.
    let add = fta_env(
        tmp.path(),
        &ftad,
        "",
        &[("FTA_CONFIG_DIR", cfg)],
        &[
            "remote",
            "add",
            "prod",
            "--addr",
            &addr,
            "--bundle",
            bundle.to_str().unwrap(),
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let remote = |input: &str, args: &[&str]| {
        let mut full = vec!["--remote", "prod"];
        full.extend_from_slice(args);
        fta_env(tmp.path(), &ftad, input, &[("FTA_CONFIG_DIR", cfg)], &full)
    };
    let who = remote("", &["whoami"]);
    assert!(
        stdout(&who).contains("via certificate"),
        "{} {}",
        stdout(&who),
        String::from_utf8_lossy(&who.stderr)
    );
    assert!(stdout(&remote("", &["vault", "status"])).contains("SEALED"));
    let unseal = remote(
        &format!("{}\n{}\n", shares[1], shares[2]),
        &["vault", "unseal", "--stdin"],
    );
    assert!(
        unseal.status.success(),
        "{}",
        String::from_utf8_lossy(&unseal.stderr)
    );
    assert!(stdout(&remote("", &["vault", "status"])).contains("unsealed"));
    let start_remote = remote("", &["server", "start"]);
    assert!(!start_remote.status.success());
    assert!(stdout(&remote("", &["remote", "certs"])).contains(&owner));

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}
