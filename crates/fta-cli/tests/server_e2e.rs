//! End to end: the real `fta` binary drives the real `ftad` binary.
//!
//! `ftad` is built by `cargo test --workspace` (and CI). When only this package is tested and
//! `ftad` hasn't been built, the test is skipped with a message.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Skips an end-to-end test whose binaries aren't built, or fails it when `FTA_E2E_REQUIRED` is
/// set (CI builds every binary first, so a skip there would hide a broken test).
fn skip(what: &str) {
    if std::env::var_os("FTA_E2E_REQUIRED").is_some() {
        panic!(
            "{what} not built, but FTA_E2E_REQUIRED is set: run `cargo build --workspace --bins` first"
        );
    }
    eprintln!("skipped: {what} not built (run `cargo build --workspace --bins`)");
}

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
        .env("FTA_CONFIG_DIR", tmp.join("config"))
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
        skip("ftad");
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
        .env("FTA_CONFIG_DIR", tmp.join("config"))
        .env("FTA_FTAD_BIN", ftad)
        .env("FTA_TOKEN", token)
        .output()
        .expect("running fta")
}

#[test]
fn principals_tokens_and_audit() {
    let Some(ftad) = ftad_path() else {
        skip("ftad");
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
        .env("FTA_CONFIG_DIR", tmp.join("config"))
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
        skip("ftad");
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
        .env("FTA_CONFIG_DIR", tmp.join("config"))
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
        skip("ftad");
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
        skip("ftad");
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

#[test]
fn mcp_server_for_ai_agents() {
    let Some(ftad) = ftad_path() else {
        skip("ftad");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );

    // Without a token, `fta mcp` refuses to act as the local owner.
    let refused = fta_env(tmp.path(), &ftad, "", &[], &["mcp"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("refusing to serve MCP as the local owner")
    );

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
            "agent",
            "--kind",
            "ai",
            "--role",
            "developer,operator",
            "--owner",
            &owner,
        ],
    );
    let token = serde_json::from_str::<serde_json::Value>(stdout(&add).trim()).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();

    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"whoami","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"audit_list","arguments":{"limit":3}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"principal_list","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"secret_get","arguments":{"path":"x"}}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"ping"}"#,
    ]
    .join("\n");
    let out = fta_env(
        tmp.path(),
        &ftad,
        &format!("{requests}\n"),
        &[("FTA_TOKEN", &token)],
        &["mcp"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let replies: std::collections::HashMap<u64, serde_json::Value> = stdout(&out)
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .map(|v| (v["id"].as_u64().unwrap(), v))
        .collect();
    assert_eq!(
        replies.len(),
        8,
        "one reply per request, none for the notification"
    );

    assert_eq!(replies[&1]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[&1]["result"]["serverInfo"]["name"], "fta");

    let tools: Vec<String> = replies[&2]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(tools.contains(&"audit_list".to_owned()) && tools.contains(&"secret_list".to_owned()));
    for human_only in [
        "secret_get",
        "secret_put",
        "principal_add",
        "vault_unseal",
        "vault_init",
        "auth_totp_enroll",
        "remote_issue",
    ] {
        assert!(
            !tools.iter().any(|t| t == human_only),
            "{human_only} must not be an MCP tool"
        );
    }

    let who = &replies[&3]["result"];
    assert_eq!(who["isError"], false);
    assert_eq!(who["structuredContent"]["name"], "agent");
    assert_eq!(who["structuredContent"]["kind"], "ai");

    let log = &replies[&4]["result"]["structuredContent"];
    assert_eq!(
        log["entries"].as_array().unwrap().len(),
        3,
        "bounded by limit"
    );
    assert!(log["next_before_seq"].is_u64(), "pagination cursor");

    assert_eq!(
        replies[&5]["result"]["isError"], true,
        "admin-only: denied as a tool error, not a crash"
    );
    assert!(
        replies[&5]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("permission denied")
    );
    assert_eq!(
        replies[&6]["result"]["isError"], true,
        "human-only tools don't exist"
    );
    assert_eq!(replies[&7]["error"]["code"], -32601);
    assert_eq!(replies[&8]["result"], serde_json::json!({}));

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

fn ref_trend_path() -> Option<PathBuf> {
    let fta = PathBuf::from(env!("CARGO_BIN_EXE_fta"));
    let p = fta.parent()?.join("ref-trend");
    p.is_file().then_some(p)
}

#[test]
fn backtest_inner_loop() {
    let (Some(ftad), Some(agent)) = (ftad_path(), ref_trend_path()) else {
        skip("ftad or ref-trend");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );
    let agent = agent.to_str().unwrap();
    let small = "synthetic:seed=7,bars=3000";

    let run = |extra: &[&str]| -> serde_json::Value {
        let mut args = vec!["--json", "test", agent, "--dataset", small];
        args.extend_from_slice(extra);
        let o = fta(tmp.path(), &ftad, &args);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_str(stdout(&o).trim()).unwrap()
    };
    let a = run(&[]);
    let b = run(&[]);
    let c = run(&["-p", "fast=10", "-p", "slow=30"]);
    assert_eq!(
        a["metrics"], b["metrics"],
        "same binary, data and params: identical results"
    );
    assert_eq!(a["agent_hash"], b["agent_hash"]);
    assert_eq!(a["metrics"]["bars"], 3000);
    assert!(
        a["metrics"]["fills"].as_u64().unwrap() > 0,
        "the strategy trades"
    );
    assert_ne!(a["metrics"], c["metrics"], "parameters change the result");
    assert_eq!(c["params"], serde_json::json!({ "fast": 10, "slow": 30 }));

    let ls = fta(tmp.path(), &ftad, &["--json", "runs", "ls"]);
    let runs: Vec<serde_json::Value> = serde_json::from_str(stdout(&ls).trim()).unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0]["run_id"], c["run_id"], "newest first");
    let id_a = a["run_id"].as_str().unwrap();
    let id_c = c["run_id"].as_str().unwrap();
    let show = fta(tmp.path(), &ftad, &["runs", "show", &id_a[..20]]);
    assert!(stdout(&show).contains("ref-trend"), "{}", stdout(&show));
    let diff = fta(tmp.path(), &ftad, &["runs", "diff", id_a, id_c]);
    assert!(
        stdout(&diff).contains("param fast") && stdout(&diff).contains("same binary"),
        "{}",
        stdout(&diff)
    );

    let bad = fta(
        tmp.path(),
        &ftad,
        &["test", "/bin/true", "--dataset", small],
    );
    assert!(
        !bad.status.success(),
        "a binary that isn't an agent fails cleanly"
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("exited before connecting"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // An AI developer can backtest over MCP.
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
            "dev-bot",
            "--kind",
            "ai",
            "--role",
            "developer",
            "--owner",
            &owner,
        ],
    );
    let token = serde_json::from_str::<serde_json::Value>(stdout(&add).trim()).unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"run_backtest","arguments":{{"agent_path":"{agent}","dataset":"{small}","params":{{"fast":12}}}}}}}}"#
    );
    let out = fta_env(
        tmp.path(),
        &ftad,
        &format!("{call}\n"),
        &[("FTA_TOKEN", &token)],
        &["mcp"],
    );
    let reply: serde_json::Value =
        serde_json::from_str(stdout(&out).lines().next().unwrap()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["principal"], "dev-bot");
    assert_eq!(reply["result"]["structuredContent"]["params"]["fast"], 12);

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

#[test]
fn agents_run_without_network() {
    let fta_bin = PathBuf::from(env!("CARGO_BIN_EXE_fta"));
    let probe = fta_bin.parent().unwrap().join("sandbox-probe");
    let Some(ftad) = ftad_path().filter(|_| probe.is_file()) else {
        skip("ftad or sandbox-probe");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    // A service on the host's loopback that the agent must NOT be able to reach.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    // Sanity: it is reachable from outside the sandbox.
    assert!(std::net::TcpStream::connect(listener.local_addr().unwrap()).is_ok());

    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );
    let out = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "test",
            probe.to_str().unwrap(),
            "--dataset",
            "synthetic:bars=5",
            "-p",
            &format!("port={port}"),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    let run_id = report["run_id"].as_str().unwrap();
    let log = std::fs::read_to_string(tmp.path().join("data/runs").join(run_id).join("agent.log"))
        .unwrap();
    if report["sandboxed"] == true {
        assert!(
            log.contains("probe local=blocked external=blocked"),
            "agent escaped the sandbox: {log}"
        );
    } else {
        eprintln!("note: sandbox unavailable on this host; run reported sandboxed=false");
    }
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

#[test]
fn agent_new_then_dev_once() {
    let Some(ftad) = ftad_path() else {
        skip("ftad");
        return;
    };
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );

    let project = tmp.path().join("my-bot");
    let new = fta(
        tmp.path(),
        &ftad,
        &[
            "agent",
            "new",
            "my-bot",
            "--dir",
            project.to_str().unwrap(),
            "--sdk-path",
            repo.to_str().unwrap(),
        ],
    );
    assert!(
        new.status.success(),
        "{}",
        String::from_utf8_lossy(&new.stderr)
    );
    // Same dependency versions as the workspace, and a cached build directory of its own (the
    // outer `cargo test` holds the workspace target's lock).
    std::fs::copy(repo.join("Cargo.lock"), project.join("Cargo.lock")).unwrap();
    let target = repo.join("target/e2e-agent");
    let dev = fta_env(
        tmp.path(),
        &ftad,
        "",
        &[("CARGO_TARGET_DIR", target.to_str().unwrap())],
        &[
            "--json",
            "agent",
            "dev",
            project.to_str().unwrap(),
            "--once",
            "--dataset",
            "synthetic:bars=800",
        ],
    );
    assert!(
        dev.status.success(),
        "{}\n{}",
        stdout(&dev),
        String::from_utf8_lossy(&dev.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_str(stdout(&dev).lines().last().unwrap()).unwrap();
    assert_eq!(report["agent"], "my-bot");
    assert_eq!(report["metrics"]["bars"], 800);
    assert!(
        report["metrics"]["fills"].as_u64().unwrap() > 0,
        "the scaffolded strategy trades"
    );

    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

/// Polls `fta agent status <name>` until `pred` holds (or panics after `secs`).
#[allow(clippy::disallowed_methods)] // A test deadline against a real server process.
fn wait_deployment(
    tmp: &Path,
    ftad: &Path,
    name: &str,
    secs: u64,
    what: &str,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let o = fta(tmp, ftad, &["--json", "agent", "status", name]);
        let v: serde_json::Value =
            serde_json::from_str(stdout(&o).trim()).unwrap_or(serde_json::Value::Null);
        if pred(&v) {
            return v;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}; last status: {v}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn supervised_deployment_restarts_and_survives_server_restart() {
    let (Some(ftad), Some(agent)) = (ftad_path(), ref_trend_path()) else {
        skip("ftad or ref-trend");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let start = |tmp: &Path| {
        let o = fta_env(
            tmp,
            &ftad,
            "",
            &[
                ("FTA_RESTART_BACKOFF_MS", "100"),
                ("FTA_DEAD_MAN_MS", "1500"),
            ],
            &["server", "start"],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    };
    start(tmp.path());

    let dep = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "agent",
            "deploy",
            "bot",
            agent.to_str().unwrap(),
            "-p",
            "fast=5",
            "-p",
            "slow=20",
            "--dataset",
            "synthetic:bars=500",
            "--interval-ms",
            "10",
        ],
    );
    assert!(
        dep.status.success(),
        "{}",
        String::from_utf8_lossy(&dep.stderr)
    );
    let v = wait_deployment(tmp.path(), &ftad, "bot", 20, "bars to flow", |v| {
        v["state"] == "running" && v["bars"].as_u64().unwrap_or(0) > 30
    });
    assert_eq!(v["mode"], "paper");
    assert_eq!(v["desired"], "running");

    // Client → server → agent commands.
    let ping = fta(
        tmp.path(),
        &ftad,
        &["--json", "agent", "call", "bot", "ping"],
    );
    assert_eq!(
        stdout(&ping).trim(),
        "\"pong\"",
        "{}",
        String::from_utf8_lossy(&ping.stderr)
    );
    let status = fta(
        tmp.path(),
        &ftad,
        &["--json", "agent", "call", "bot", "status"],
    );
    let s: serde_json::Value = serde_json::from_str(stdout(&status).trim()).unwrap();
    assert_eq!(s["mode"], "paper");
    assert_eq!(s["params"]["fast"], 5);
    let unknown = fta(tmp.path(), &ftad, &["agent", "call", "bot", "nope"]);
    assert!(!unknown.status.success());

    // Crash the agent: the supervisor restarts it, and the feed continues where it was.
    let pid = v["pid"].as_u64().unwrap();
    assert!(
        Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let after = wait_deployment(tmp.path(), &ftad, "bot", 20, "a restart", |v| {
        v["restarts"].as_u64().unwrap_or(0) >= 1
            && v["state"] == "running"
            && v["pid"].as_u64().unwrap_or(0) != pid
            && v["pid"] != 0
    });
    assert!(
        after["bars"].as_u64().unwrap() >= v["bars"].as_u64().unwrap(),
        "the feed does not start over"
    );
    assert!(!after["last_error"].as_str().unwrap().is_empty());

    // A hung agent (alive, but not acknowledging) trips the dead-man switch and is replaced.
    let hung = after["pid"].as_u64().unwrap();
    assert!(
        Command::new("kill")
            .args(["-STOP", &hung.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let v = wait_deployment(tmp.path(), &ftad, "bot", 20, "the dead-man switch", |v| {
        v["restarts"].as_u64().unwrap_or(0) >= 2
            && v["state"] == "running"
            && v["pid"].as_u64().unwrap_or(0) != hung
            && v["pid"] != 0
    });
    assert!(
        v["last_error"].as_str().unwrap().contains("dead-man"),
        "{v}"
    );

    // Desired state survives a server restart.
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
    start(tmp.path());
    wait_deployment(
        tmp.path(),
        &ftad,
        "bot",
        20,
        "restore after server restart",
        |v| v["state"] == "running" && v["bars"].as_u64().unwrap_or(0) > 0,
    );

    // Stopped stays stopped across restarts.
    assert!(
        fta(tmp.path(), &ftad, &["agent", "stop", "bot"])
            .status
            .success()
    );
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
    start(tmp.path());
    std::thread::sleep(std::time::Duration::from_millis(300));
    let v = wait_deployment(tmp.path(), &ftad, "bot", 5, "stopped", |v| {
        v["state"] == "stopped"
    });
    assert_eq!(v["desired"], "stopped");

    let ls = fta(tmp.path(), &ftad, &["--json", "agent", "ls"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(stdout(&ls).trim()).unwrap()["deployments"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        fta(tmp.path(), &ftad, &["agent", "rm", "bot"])
            .status
            .success()
    );
    assert!(
        !fta(tmp.path(), &ftad, &["agent", "status", "bot"])
            .status
            .success()
    );

    // Every action is audited.
    let audit = stdout(&fta(tmp.path(), &ftad, &["audit", "ls", "-n", "1000"]));
    for op in ["deploy.manage", "agent.call", "deploy.restart"] {
        assert!(audit.contains(op), "audit lacks {op}:\n{audit}");
    }
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

/// Writes a Massive-shaped flat-files mirror: `days` of stocks-day files for AAPL and MSFT.
fn massive_mirror(dir: &Path, days: usize) -> (String, String) {
    massive_mirror_with(dir, days, 1.0)
}

fn massive_mirror_with(dir: &Path, days: usize, scale: f64) -> (String, String) {
    use std::io::Write;
    let day0 = 1_704_153_600i64; // 2024-01-02 00:00 UTC
    let mut price = 100.0f64;
    let mut dates = Vec::new();
    for i in 0..days {
        let secs = day0 + i as i64 * 86_400;
        let date = {
            let o = Command::new("date")
                .args(["-u", "-d", &format!("@{secs}"), "+%Y-%m-%d"])
                .output()
                .unwrap();
            String::from_utf8(o.stdout).unwrap().trim().to_owned()
        };
        // A deterministic wave with drift, so a trend follower trades.
        price *= 1.0 + 0.02 * ((i as f64) / 9.0).sin() + 0.001;
        let price = price * scale;
        let p = dir.join(format!(
            "us_stocks_sip/day_aggs_v1/{}/{}",
            &date[..4],
            &date[5..7]
        ));
        std::fs::create_dir_all(&p).unwrap();
        let ts = secs * 1_000_000_000;
        let body = format!(
            "ticker,volume,open,close,high,low,window_start,transactions\nAAPL,1000,{o:.4},{c:.4},{h:.4},{l:.4},{ts},10\nMSFT,500,2,2.5,3,1,{ts},5\n",
            o = price * 0.995,
            c = price,
            h = price * 1.01,
            l = price * 0.99
        );
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(body.as_bytes()).unwrap();
        std::fs::write(p.join(format!("{date}.csv.gz")), e.finish().unwrap()).unwrap();
        dates.push(date);
    }
    (dates[0].clone(), dates[days - 1].clone())
}

#[test]
fn massive_backfill_then_backtest_on_lake_data() {
    let (Some(ftad), Some(agent)) = (ftad_path(), ref_trend_path()) else {
        skip("ftad or ref-trend");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bucket = tmp.path().join("bucket");
    let (first, last) = massive_mirror(&bucket, 200);
    let endpoint = format!("file://{}", bucket.display());
    let o = fta_env(
        tmp.path(),
        &ftad,
        "",
        &[("FTA_MASSIVE_ENDPOINT", &endpoint)],
        &["server", "start"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    let providers = fta(tmp.path(), &ftad, &["--json", "data", "providers"]);
    let p: serde_json::Value = serde_json::from_str(stdout(&providers).trim()).unwrap();
    assert_eq!(p["providers"][0]["name"], "massive");
    assert_eq!(
        p["providers"][0]["configured"], true,
        "a file:// mirror needs no credentials"
    );

    let sync = |extra: &[&str]| {
        let mut args = vec![
            "--json",
            "data",
            "sync",
            "massive",
            "stocks-day",
            "--from",
            &first,
            "--to",
            &last,
        ];
        args.extend_from_slice(extra);
        let o = fta(tmp.path(), &ftad, &args);
        assert!(
            o.status.success(),
            "{}\n{}",
            stdout(&o),
            String::from_utf8_lossy(&o.stderr)
        );
        serde_json::from_str::<serde_json::Value>(stdout(&o).trim().lines().last().unwrap())
            .unwrap()
    };
    let j = sync(&["--instruments", "AAPL.US"]);
    assert_eq!(j["state"], "done", "{j}");
    assert_eq!(
        (
            j["files_total"].as_u64(),
            j["files_done"].as_u64(),
            j["bars"].as_u64()
        ),
        (Some(200), Some(200), Some(200))
    );

    // Re-running skips every covered day.
    let j = sync(&["--instruments", "AAPL.US"]);
    assert_eq!(
        (j["files_done"].as_u64(), j["files_skipped"].as_u64()),
        (Some(0), Some(200))
    );

    let cov = fta(tmp.path(), &ftad, &["--json", "data", "coverage"]);
    let c: serde_json::Value = serde_json::from_str(stdout(&cov).trim()).unwrap();
    let e = &c["coverage"][0];
    assert_eq!(
        (
            e["interval"].as_str(),
            e["venue"].as_str(),
            e["days"].as_i64(),
            e["instruments"].as_i64()
        ),
        (Some("1d"), Some("US"), Some(200), Some(1))
    );
    assert_eq!(
        (e["first"].as_str(), e["last"].as_str()),
        (Some(first.as_str()), Some(last.as_str()))
    );

    let bars = fta(
        tmp.path(),
        &ftad,
        &["--json", "data", "bars", "AAPL.US", "1d", "-n", "5"],
    );
    let b: serde_json::Value = serde_json::from_str(stdout(&bars).trim()).unwrap();
    assert_eq!(b["total"], 200);
    assert_eq!(b["bars"].as_array().unwrap().len(), 5);

    // Indicators on lake bars (causal), the catalog, and read-only SQL with window functions.
    let ind = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "data",
            "bars",
            "AAPL.US",
            "1d",
            "-n",
            "3",
            "--ind",
            "sma:5",
            "--ind",
            "bbands:20:2:2",
            "--ind",
            "fractal",
        ],
    );
    assert!(
        ind.status.success(),
        "{}",
        String::from_utf8_lossy(&ind.stderr)
    );
    let iv: serde_json::Value = serde_json::from_str(stdout(&ind).trim()).unwrap();
    let latest = &iv["bars"][2]["indicators"];
    assert!(latest["sma(5)"].as_f64().is_some(), "{iv}");
    assert!(
        latest["bbands.upper(20,2,2,0)"].as_f64().unwrap()
            > latest["bbands.lower(20,2,2,0)"].as_f64().unwrap()
    );
    let cat = fta(tmp.path(), &ftad, &["--json", "data", "indicators"]);
    let cv: serde_json::Value = serde_json::from_str(stdout(&cat).trim()).unwrap();
    assert_eq!(cv["count"], 307);
    assert!(
        cv["indicators"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "fractal" && i["lookahead"] == true)
    );
    let q = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "data",
            "query",
            "SELECT ts_event, close, rsi(close, 14) OVER (PARTITION BY instrument_id ORDER BY ts_event) AS rsi FROM ohlcv WHERE instrument_id = 'AAPL.US' ORDER BY ts_event DESC",
            "-n",
            "5",
        ],
    );
    assert!(q.status.success(), "{}", String::from_utf8_lossy(&q.stderr));
    let qv: serde_json::Value = serde_json::from_str(stdout(&q).trim()).unwrap();
    assert_eq!(qv["rows"].as_array().unwrap().len(), 5);
    let rsi = qv["rows"][0]["rsi"].as_f64().unwrap();
    assert!((0.0..=100.0).contains(&rsi), "{qv}");
    assert_eq!(qv["truncated"], true);
    let ddl = fta(
        tmp.path(),
        &ftad,
        &[
            "data",
            "query",
            "CREATE EXTERNAL TABLE x STORED AS CSV LOCATION '/etc/passwd'",
        ],
    );
    assert!(!ddl.status.success(), "DDL must be refused");

    // Backtest the agent on the backfilled bars.
    let dataset = format!("lake:AAPL.US:1d:{first}..{last}");
    let t = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "test",
            agent.to_str().unwrap(),
            "--dataset",
            &dataset,
            "-p",
            "fast=5",
            "-p",
            "slow=20",
        ],
    );
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    let r: serde_json::Value = serde_json::from_str(stdout(&t).trim()).unwrap();
    assert_eq!(r["metrics"]["bars"], 200);
    assert_eq!(r["dataset"], dataset);
    assert!(r["metrics"]["fills"].as_u64().unwrap() > 0, "{r}");

    // Pin the selection: a reproducible dataset that survives re-syncs.
    let pin = |tmp: &Path| {
        let o = fta(tmp, &ftad, &["--json", "data", "pin", "aapl-1d", &dataset]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_str::<serde_json::Value>(stdout(&o).trim()).unwrap()
    };
    let p1 = pin(tmp.path());
    assert_eq!(
        (
            p1["dataset"].as_str(),
            p1["bars"].as_u64(),
            p1["source"].as_str()
        ),
        (Some("dataset:aapl-1d@1"), Some(200), Some("massive"))
    );
    assert_eq!(
        pin(tmp.path())["unchanged"],
        true,
        "same data: no new number"
    );
    let run = |ds: &str| {
        let o = fta(
            tmp.path(),
            &ftad,
            &[
                "--json",
                "test",
                agent.to_str().unwrap(),
                "--dataset",
                ds,
                "-p",
                "fast=5",
                "-p",
                "slow=20",
            ],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_str::<serde_json::Value>(stdout(&o).trim()).unwrap()
    };
    let before = run("dataset:aapl-1d@1");
    assert_eq!(before["dataset"], "dataset:aapl-1d@1");
    assert_eq!(before["dataset_hash"], p1["hash"]);
    assert_eq!(
        before["dataset_hash"], r["dataset_hash"],
        "the same bars as the lake: run"
    );
    // Massive republishes a corrected file: the lake changes, the pinned dataset doesn't.
    let (_, _) = massive_mirror_with(&bucket, 200, 1.5);
    let j = sync(&[]);
    assert!(j["files_done"].as_u64().unwrap() >= 1, "{j}");
    let after_lake = run(&dataset);
    assert_ne!(
        after_lake["dataset_hash"], before["dataset_hash"],
        "lake: now reads the corrected data"
    );
    let after_pin = run("dataset:aapl-1d@1");
    assert_eq!(
        after_pin["dataset_hash"], before["dataset_hash"],
        "the pin still reads the old version"
    );
    assert_eq!(
        after_pin["metrics"], before["metrics"],
        "and reproduces the run exactly"
    );
    let p2 = pin(tmp.path());
    assert_eq!(p2["dataset"], "dataset:aapl-1d@2");
    // Splits with a locked holdout (dataset @1 runs 2024-01-02..2024-07-19).
    let split = |ds: &str, train: &str, val: &str, test: &str| {
        fta(
            tmp.path(),
            &ftad,
            &[
                "--json",
                "data",
                "split",
                ds,
                "--train",
                train,
                "--val",
                val,
                "--test",
                test,
                "--embargo-days",
                "3",
            ],
        )
    };
    assert!(
        !split(
            "aapl-1d@1",
            "2024-01-02..2024-05-10",
            "2024-05-05..2024-06-10",
            "2024-06-15..2024-07-19"
        )
        .status
        .success(),
        "overlap refused"
    );
    let sp = split(
        "aapl-1d@1",
        "2024-01-02..2024-04-30",
        "2024-05-05..2024-06-10",
        "2024-06-15..2024-07-19",
    );
    assert!(
        sp.status.success(),
        "{}",
        String::from_utf8_lossy(&sp.stderr)
    );
    assert!(
        !split(
            "aapl-1d@1",
            "2024-01-02..2024-04-30",
            "2024-05-05..2024-06-10",
            "2024-06-15..2024-07-19"
        )
        .status
        .success(),
        "splits never change"
    );
    let train = run("dataset:aapl-1d@1#train");
    assert_eq!(
        (train["dataset"].as_str(), train["metrics"]["bars"].as_u64()),
        (Some("dataset:aapl-1d@1#train"), Some(120))
    );
    let locked = fta(
        tmp.path(),
        &ftad,
        &[
            "test",
            agent.to_str().unwrap(),
            "--dataset",
            "dataset:aapl-1d@1#test",
        ],
    );
    assert!(!locked.status.success());
    assert!(
        String::from_utf8_lossy(&locked.stderr).contains("locked holdout"),
        "{}",
        String::from_utf8_lossy(&locked.stderr)
    );
    let gate = || {
        let o = fta(
            tmp.path(),
            &ftad,
            &[
                "--json",
                "test",
                agent.to_str().unwrap(),
                "--gate",
                "--dataset",
                "dataset:aapl-1d@1#test",
                "-p",
                "fast=5",
                "-p",
                "slow=20",
            ],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_str::<serde_json::Value>(stdout(&o).trim()).unwrap()
    };
    let g1 = gate();
    assert_eq!(
        (
            g1["gate"].as_bool(),
            g1["holdout_reads"].as_u64(),
            g1["metrics"]["bars"].as_u64()
        ),
        (Some(true), Some(1), Some(35))
    );
    assert_eq!(gate()["holdout_reads"], 2, "every gate run is counted");
    let wrong = fta(
        tmp.path(),
        &ftad,
        &[
            "test",
            agent.to_str().unwrap(),
            "--gate",
            "--dataset",
            "dataset:aapl-1d@1#train",
        ],
    );
    assert!(
        !wrong.status.success(),
        "a gate run evaluates the test period only"
    );

    let ls = fta(tmp.path(), &ftad, &["--json", "data", "datasets"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(stdout(&ls).trim()).unwrap()["datasets"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // An empty range is a clear error.
    let none = fta(
        tmp.path(),
        &ftad,
        &[
            "test",
            agent.to_str().unwrap(),
            "--dataset",
            "lake:NOPE.US:1d:2024-01-01..2024-12-31",
        ],
    );
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stderr).contains("backfill first"));

    let audit = stdout(&fta(tmp.path(), &ftad, &["audit", "ls", "-n", "200"]));
    assert!(audit.contains("data.sync"), "{audit}");
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

#[test]
fn publish_then_backtest_and_deploy_by_reference() {
    let (Some(ftad), Some(agent)) = (ftad_path(), ref_trend_path()) else {
        skip("ftad or ref-trend");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );
    let manifest =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/ref-trend/agent.toml");
    let publish = |bin: &Path, m: &Path| {
        fta(
            tmp.path(),
            &ftad,
            &[
                "--json",
                "agent",
                "publish",
                bin.to_str().unwrap(),
                "--manifest",
                m.to_str().unwrap(),
            ],
        )
    };

    let p = publish(&agent, &manifest);
    assert!(p.status.success(), "{}", String::from_utf8_lossy(&p.stderr));
    let v: serde_json::Value = serde_json::from_str(stdout(&p).trim()).unwrap();
    assert_eq!(
        (v["ref"].as_str(), v["existing"].as_bool()),
        (Some("ref-trend@0.1.0"), Some(false))
    );

    // Same binary again: a no-op. A different binary under the same version: refused.
    let again: serde_json::Value =
        serde_json::from_str(stdout(&publish(&agent, &manifest)).trim()).unwrap();
    assert_eq!(again["existing"], true);
    let other = PathBuf::from(env!("CARGO_BIN_EXE_fta"));
    let clash = publish(&other, &manifest);
    assert!(!clash.status.success());
    assert!(
        String::from_utf8_lossy(&clash.stderr).contains("immutable"),
        "{}",
        String::from_utf8_lossy(&clash.stderr)
    );
    // Not an executable.
    let not_elf = tmp.path().join("x.sh");
    std::fs::write(&not_elf, "#!/bin/sh\n").unwrap();
    assert!(!publish(&not_elf, &manifest).status.success());

    let vs = fta(tmp.path(), &ftad, &["--json", "agent", "versions"]);
    let vs: serde_json::Value = serde_json::from_str(stdout(&vs).trim()).unwrap();
    assert_eq!(vs["versions"].as_array().unwrap().len(), 1);

    // Backtest by reference (works for remote callers too, unlike a path).
    let t = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "test",
            "ref-trend@0.1.0",
            "--dataset",
            "synthetic:bars=500",
            "-p",
            "fast=5",
            "-p",
            "slow=20",
        ],
    );
    assert!(t.status.success(), "{}", String::from_utf8_lossy(&t.stderr));
    let r: serde_json::Value = serde_json::from_str(stdout(&t).trim()).unwrap();
    assert_eq!(r["agent"], "ref-trend");
    assert_eq!(r["agent_hash"], v["hash"]);
    let latest = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "test",
            "ref-trend",
            "--dataset",
            "synthetic:bars=200",
        ],
    );
    assert!(
        latest.status.success(),
        "name alone means the latest version"
    );
    assert!(
        !fta(tmp.path(), &ftad, &["test", "ref-trend@9.9.9"])
            .status
            .success()
    );

    // Deploy by reference: pinned to the exact version.
    let d = fta(
        tmp.path(),
        &ftad,
        &[
            "--json",
            "agent",
            "deploy",
            "bot",
            "ref-trend",
            "--dataset",
            "synthetic:bars=300",
            "--interval-ms",
            "20",
        ],
    );
    assert!(d.status.success(), "{}", String::from_utf8_lossy(&d.stderr));
    let dv: serde_json::Value = serde_json::from_str(stdout(&d).trim()).unwrap();
    assert_eq!(dv["agent"], "ref-trend");
    assert_eq!(
        dv["agent_ref"], "ref-trend@0.1.0",
        "pinned to the exact version"
    );
    assert!(
        fta(tmp.path(), &ftad, &["agent", "rm", "bot"])
            .status
            .success()
    );

    // Signatures: the first publish created this principal's key (0600, in its config dir).
    use std::os::unix::fs::PermissionsExt;
    let keyfile = std::fs::read_dir(tmp.path().join("config/publisher"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        std::fs::metadata(&keyfile).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let keys: serde_json::Value = serde_json::from_str(
        stdout(&fta(tmp.path(), &ftad, &["--json", "publisher", "keys"])).trim(),
    )
    .unwrap();
    let key = &keys["keys"][0];
    assert_eq!(
        (
            keys["keys"].as_array().unwrap().len(),
            key["this_machine"].as_bool()
        ),
        (1, Some(true))
    );
    assert_eq!(key["fingerprint"], v["key_fingerprint"]);
    // Removing the key revokes every version it signed.
    let fp = key["fingerprint"].as_str().unwrap().to_owned();
    assert!(
        fta(tmp.path(), &ftad, &["publisher", "rm", &fp])
            .status
            .success()
    );
    let revoked = fta(
        tmp.path(),
        &ftad,
        &["test", "ref-trend@0.1.0", "--dataset", "synthetic:bars=200"],
    );
    assert!(!revoked.status.success());
    assert!(
        String::from_utf8_lossy(&revoked.stderr).contains("removed"),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    // Publishing again re-registers the key; the version runs again.
    assert!(publish(&agent, &manifest).status.success());
    assert!(
        fta(
            tmp.path(),
            &ftad,
            &["test", "ref-trend@0.1.0", "--dataset", "synthetic:bars=200"]
        )
        .status
        .success()
    );
    let audit = stdout(&fta(tmp.path(), &ftad, &["audit", "ls", "-n", "200"]));
    assert!(audit.contains("publisher.manage"), "{audit}");
    assert_eq!(
        audit.matches("agent.publish").count(),
        5,
        "every publish is audited:\n{audit}"
    );
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}

#[test]
fn agents_use_server_side_indicators() {
    let Some(ftad) = ftad_path() else {
        skip("ftad");
        return;
    };
    let agent = PathBuf::from(env!("CARGO_BIN_EXE_fta"))
        .parent()
        .unwrap()
        .join("rsi-revert");
    if !agent.is_file() {
        skip("rsi-revert");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        fta(tmp.path(), &ftad, &["server", "start"])
            .status
            .success()
    );
    let run = || {
        let o = fta(
            tmp.path(),
            &ftad,
            &["--json", "test", agent.to_str().unwrap()],
        );
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_str::<serde_json::Value>(stdout(&o).trim()).unwrap()
    };
    let a = run();
    assert_eq!(a["agent"], "rsi-revert");
    assert!(
        a["metrics"]["fills"].as_u64().unwrap() > 0,
        "RSI and the bands arrived and the strategy traded: {a}"
    );
    assert_eq!(run()["metrics"], a["metrics"], "deterministic");

    // Live: indicators stream to a deployment too.
    let d = fta(
        tmp.path(),
        &ftad,
        &[
            "agent",
            "deploy",
            "rev",
            agent.to_str().unwrap(),
            "--dataset",
            "synthetic:bars=400",
            "--interval-ms",
            "5",
        ],
    );
    assert!(d.status.success(), "{}", String::from_utf8_lossy(&d.stderr));
    let v = wait_deployment(tmp.path(), &ftad, "rev", 30, "bars to flow", |v| {
        v["bars"].as_u64().unwrap_or(0) > 100
    });
    assert_eq!(
        (v["state"].as_str(), v["restarts"].as_u64()),
        (Some("running"), Some(0)),
        "{v}"
    );
    assert!(
        fta(tmp.path(), &ftad, &["agent", "rm", "rev"])
            .status
            .success()
    );
    assert!(fta(tmp.path(), &ftad, &["server", "stop"]).status.success());
}
