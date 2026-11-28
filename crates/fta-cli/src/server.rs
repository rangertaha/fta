//! `fta server start | status | stop`.

use crate::{EXIT_NOT_RUNNING, Target};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use fta_rpc::api::v1::server_service_client::ServerServiceClient;
use fta_rpc::api::v1::{ShutdownRequest, StatusRequest, StatusResponse};
use std::fs::{self, DirBuilder, OpenOptions};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

/// Server management commands.
#[derive(Subcommand, Debug)]
pub enum ServerCmd {
    /// Start ftad in the background (no-op if it is already running).
    Start,
    /// Show whether ftad is running, and its details. Exits with code 3 if it is not running.
    Status,
    /// Stop ftad gracefully.
    Stop,
}

pub async fn run(cmd: ServerCmd, t: &Target) -> Result<ExitCode> {
    match cmd {
        ServerCmd::Start => start(t).await,
        ServerCmd::Status => status(t).await,
        ServerCmd::Stop => stop(t).await,
    }
}

async fn client(t: &Target) -> Result<Option<ServerServiceClient<crate::rpc::Ch>>> {
    Ok(crate::rpc::try_connect(t)
        .await?
        .map(|(ch, b)| ServerServiceClient::with_interceptor(ch, b)))
}

/// `Ok(None)` if no server is listening; an error if the server refused the call.
async fn fetch_status(t: &Target) -> Result<Option<StatusResponse>> {
    let Some(mut c) = client(t).await? else {
        return Ok(None);
    };
    let s = c
        .status(StatusRequest {})
        .await
        .map_err(crate::rpc::status_err)?;
    Ok(Some(s.into_inner()))
}

fn status_json(s: &StatusResponse) -> serde_json::Value {
    serde_json::json!({
        "running": true,
        "version": s.version,
        "instance": s.instance,
        "pid": s.pid,
        "started_at_ns": s.started_at_ns,
        "uptime_ns": s.now_ns - s.started_at_ns,
        "data_dir": s.data_dir,
        "socket": s.socket_path,
        "api": s.api,
    })
}

fn not_running_json(t: &Target) -> serde_json::Value {
    serde_json::json!({ "running": false, "instance": t.instance, "socket": t.socket.display().to_string() })
}

async fn status(t: &Target) -> Result<ExitCode> {
    match fetch_status(t).await? {
        Some(s) => {
            if t.json {
                println!("{}", status_json(&s));
            } else {
                println!(
                    "ftad {} · instance {} · pid {} · running",
                    s.version, s.instance, s.pid
                );
                println!(
                    "  uptime  {}",
                    crate::format::duration(s.now_ns - s.started_at_ns)
                );
                println!("  data    {}", s.data_dir);
                println!("  socket  {}", s.socket_path);
                println!("  api     {}", s.api);
            }
            Ok(ExitCode::SUCCESS)
        }
        None => {
            if t.json {
                println!("{}", not_running_json(t));
            } else {
                println!(
                    "ftad (instance {}) is not running: no server on {}",
                    t.instance,
                    t.socket.display()
                );
                println!("start it with: fta server start");
            }
            Ok(ExitCode::from(EXIT_NOT_RUNNING))
        }
    }
}

/// Finds the `ftad` binary: `$FTA_FTAD_BIN`, then next to this `fta` binary, then `$PATH`.
fn ftad_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("FTA_FTAD_BIN").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(sibling) = exe.parent().map(|d| d.join("ftad"))
        && sibling.is_file()
    {
        return sibling;
    }
    PathBuf::from("ftad")
}

fn tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

async fn start(t: &Target) -> Result<ExitCode> {
    if let Some(r) = &t.remote {
        bail!(
            "`fta server start` runs ftad on this machine; start the server on remote {r} with its service manager (e.g. systemd)"
        );
    }
    if let Some(s) = fetch_status(t).await? {
        if t.json {
            println!("{}", status_json(&s));
        } else {
            println!(
                "ftad is already running (instance {}, pid {})",
                s.instance, s.pid
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    let log_dir = t.data_dir.join("logs");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&log_dir)
        .with_context(|| format!("creating {}", log_dir.display()))?;
    let log_path = log_dir.join("ftad.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;

    let bin = ftad_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("--instance").arg(&t.instance);
    // Pass resolved locations through only if the user set them, so ftad applies the same
    // defaults and environment as fta.
    if t.explicit.0 {
        cmd.arg("--data-dir").arg(&t.data_dir);
    }
    if t.explicit.1 {
        cmd.arg("--socket").arg(&t.socket);
    }
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Own process group: Ctrl-C in this terminal must not stop the daemon.
        .process_group(0);
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "starting {} (set FTA_FTAD_BIN or add ftad to PATH)",
            bin.display()
        )
    })?;

    // Wait up to 10 s for the server to answer.
    for _ in 0..100 {
        if let Ok(Some(s)) = fetch_status(t).await {
            if t.json {
                println!("{}", status_json(&s));
            } else {
                println!(
                    "ftad started (instance {}, pid {}, socket {})",
                    s.instance, s.pid, s.socket_path
                );
                println!("logs: {}", log_path.display());
            }
            return Ok(ExitCode::SUCCESS);
        }
        if let Some(exit) = child.try_wait()? {
            bail!(
                "ftad exited during startup ({exit}). Last log lines from {}:\n{}",
                log_path.display(),
                tail(&log_path, 15)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "ftad did not answer within 10 s on {}; see {}",
        t.socket.display(),
        log_path.display()
    )
}

async fn stop(t: &Target) -> Result<ExitCode> {
    let Some(mut c) = client(t).await? else {
        if t.json {
            println!("{}", not_running_json(t));
        } else {
            println!("ftad (instance {}) is not running", t.instance);
        }
        return Ok(ExitCode::SUCCESS);
    };
    c.shutdown(ShutdownRequest {
        reason: "fta server stop".into(),
    })
    .await
    .map_err(crate::rpc::status_err)?;
    if let Some(r) = &t.remote {
        if t.json {
            println!(
                "{}",
                serde_json::json!({ "shutdown_requested": true, "remote": r })
            );
        } else {
            println!("asked remote {r} to shut down");
        }
        return Ok(ExitCode::SUCCESS);
    }
    // Wait up to 10 s for the socket to disappear (the server removes it on exit).
    for _ in 0..100 {
        if !t.socket.exists() {
            if t.json {
                println!(
                    "{}",
                    serde_json::json!({ "running": false, "stopped": true, "instance": t.instance })
                );
            } else {
                println!("ftad stopped (instance {})", t.instance);
            }
            return Ok(ExitCode::SUCCESS);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("ftad accepted the shutdown but is still running after 10 s")
}
