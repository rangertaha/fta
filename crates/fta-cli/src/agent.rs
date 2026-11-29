//! `fta agent new | dev`: create an agent project, and the inner loop (edit → build → backtest →
//! diff against the previous run). See `docs/design/README.md` (north star: time to first backtest
//! under 5 minutes; inner loop under 10 s).

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::run_service_client::RunServiceClient;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

/// Agent development commands.
#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Create a new agent project (a Rust crate with a working example strategy).
    New {
        /// Agent name (lowercase letters, digits and '-').
        name: String,
        /// Where to create it (default: ./<name>).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Use the fta-agent SDK from this local fta checkout instead of git.
        #[arg(long)]
        sdk_path: Option<PathBuf>,
    },
    /// The inner loop: build, backtest, and on every source change rebuild, re-run and show the
    /// difference from the previous run. Ctrl-C to stop.
    Dev {
        /// The agent project directory (default: current directory).
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Dataset for the backtests.
        #[arg(long, default_value = "dev")]
        dataset: String,
        /// A parameter, `name=value` (repeatable).
        #[arg(long = "param", short = 'p')]
        params: Vec<String>,
        /// Build and backtest once, then exit (for scripts, CI and AI agents).
        #[arg(long)]
        once: bool,
    },
    /// Run an agent continuously under the server's supervisor (paper mode, until real accounts).
    Deploy {
        /// Deployment name.
        name: String,
        /// The agent: a binary, or a published `name@version` / `name` (latest).
        agent: PathBuf,
        /// A parameter, `name=value` (repeatable).
        #[arg(long = "param", short = 'p')]
        params: Vec<String>,
        /// The feed: a dataset replayed as a live feed (until real feeds, M3).
        #[arg(long, default_value = "dev")]
        dataset: String,
        /// Milliseconds between bars of the replayed feed.
        #[arg(long, default_value_t = 1000)]
        interval_ms: u32,
    },
    /// Publish an agent to the server's registry: a project directory (built in release mode,
    /// with its agent.toml) or a binary with --manifest. Versions are immutable.
    Publish {
        /// Project directory or binary (default: current directory).
        #[arg(default_value = ".")]
        path: PathBuf,
        /// The agent.toml (default: <dir>/agent.toml, or ./agent.toml for a binary).
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Published agent versions, newest first.
    Versions {
        /// Only this agent.
        name: Option<String>,
    },
    /// List deployments.
    Ls,
    /// Show one deployment.
    Status {
        /// Deployment name.
        name: String,
    },
    /// Stop a deployment (it stays stopped across server restarts).
    Stop {
        /// Deployment name.
        name: String,
    },
    /// Start a stopped or failed deployment.
    Start {
        /// Deployment name.
        name: String,
    },
    /// Stop and remove a deployment.
    Rm {
        /// Deployment name.
        name: String,
    },
    /// Show the last lines of a deployment's agent log.
    Logs {
        /// Deployment name.
        name: String,
        /// Number of lines.
        #[arg(long, short = 'n', default_value_t = 50)]
        lines: u32,
    },
    /// Send a command to a running agent: `fta agent call bot status`.
    Call {
        /// Deployment name.
        name: String,
        /// Command (built-in: status, ping).
        command: String,
        /// Arguments, as JSON.
        args: Option<String>,
    },
}

/// The Rust toolchain agent projects use (the SDK's `rust-version`).
const SDK_RUST: &str = env!("CARGO_PKG_RUST_VERSION");

fn valid_name(name: &str) -> bool {
    let mut b = name.bytes();
    matches!(b.next(), Some(b'a'..=b'z'))
        && name.len() <= 40
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// The scaffolded strategy: a moving-average crossover with typed parameters.
fn main_rs(name: &str) -> String {
    format!(
        r#"//! `{name}`: an fta agent. Start here, then change the strategy.
//!
//! Inner loop:   fta agent dev            (rebuilds and re-runs the backtest on every save)
//! One backtest: cargo build && fta test target/debug/{name} -p fast=10 -p slow=40

use fta_agent::core::{{Bar, Qty, SCALE}};
use fta_agent::ta::{{Ema, Indicator}};
use fta_agent::{{Ctx, Strategy}};

/// Long when the fast EMA is above the slow EMA, flat otherwise.
struct Crossover {{
    fast: Ema,
    slow: Ema,
    qty: Qty,
}}

impl Crossover {{
    fn new(ctx: &Ctx) -> Self {{
        Self {{
            fast: Ema::new(ctx.param_usize("fast", 20)),
            slow: Ema::new(ctx.param_usize("slow", 50)),
            qty: Qty::from_raw((ctx.param_f64("qty", 1.0) * SCALE as f64) as i64),
        }}
    }}
}}

impl Strategy for Crossover {{
    fn on_bar(&mut self, ctx: &mut Ctx, bar: &Bar) {{
        let close = bar.close.raw() as f64 / SCALE as f64;
        let (Some(fast), Some(slow)) = (self.fast.update(close), self.slow.update(close)) else {{
            return; // still warming up
        }};
        let long = ctx.position(&bar.instrument_id).is_positive();
        if fast > slow && !long {{
            ctx.target(&bar.instrument_id, self.qty, "fast above slow");
        }} else if fast < slow && long {{
            ctx.target(&bar.instrument_id, Qty::ZERO, "fast below slow");
        }}
    }}
}}

fn main() -> anyhow::Result<()> {{
    fta_agent::run("{name}", Crossover::new)
}}
"#
    )
}

fn agent_toml(name: &str) -> String {
    format!(
        r#"# Agent manifest (docs/design/02-agents.md §3.1). Used when the agent is published.
name = "{name}"
version = "0.1.0"
kind = "native"
modes = ["backtest", "paper", "live"]

[params]
fast = {{ type = "int", min = 2, max = 500, default = 20 }}
slow = {{ type = "int", min = 3, max = 2000, default = 50 }}
qty = {{ type = "float", min = 0.0, default = 1.0 }}
"#
    )
}

fn new(name: &str, dir: Option<PathBuf>, sdk_path: Option<PathBuf>) -> Result<ExitCode> {
    if !valid_name(name) {
        bail!(
            "agent names use lowercase letters, digits and '-', starting with a letter (got {name:?})"
        );
    }
    let dir = dir.unwrap_or_else(|| PathBuf::from(name));
    if dir.exists()
        && fs::read_dir(&dir)
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
    {
        bail!("{} already exists and is not empty", dir.display());
    }
    let sdk = match sdk_path {
        Some(p) => {
            let p = fs::canonicalize(&p).with_context(|| format!("--sdk-path {}", p.display()))?;
            let agent = p.join("crates/fta-agent");
            if !agent.join("Cargo.toml").is_file() {
                bail!(
                    "{} is not an fta checkout (no crates/fta-agent)",
                    p.display()
                );
            }
            format!("fta-agent = {{ path = {:?} }}", agent.display().to_string())
        }
        None => "fta-agent = { git = \"https://github.com/rangertaha/fta\" }".to_owned(),
    };
    fs::create_dir_all(dir.join("src"))?;
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\nanyhow = \"1\"\n{sdk}\n\n# Agents are separate workspaces.\n[workspace]\n"
        ),
    )?;
    fs::write(dir.join("src/main.rs"), main_rs(name))?;
    fs::write(dir.join("agent.toml"), agent_toml(name))?;
    fs::write(dir.join(".gitignore"), "/target\n")?;
    // The SDK's minimum Rust version (the workspace's `rust-version`).
    fs::write(
        dir.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel = \"{SDK_RUST}\"\nprofile = \"minimal\"\n"),
    )?;
    println!("created agent {name} in {}", dir.display());
    println!();
    println!("next:");
    println!("  cd {}", dir.display());
    println!("  fta agent dev        # build + backtest, and again on every save");
    Ok(ExitCode::SUCCESS)
}

/// Builds the project and returns the path of its binary.
fn build(dir: &Path) -> Result<PathBuf> {
    let manifest = dir.join("Cargo.toml");
    let text = fs::read_to_string(&manifest)
        .with_context(|| format!("{} is not an agent project (no Cargo.toml)", dir.display()))?;
    let name = text
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("name = ")
                .map(|v| v.trim_matches('"').to_owned())
        })
        .context("no package name in Cargo.toml")?;
    let status =
        std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(["build", "--quiet", "--manifest-path"])
            .arg(&manifest)
            .status()
            .context("running cargo build")?;
    if !status.success() {
        bail!("build failed");
    }
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("target"));
    let bin = target.join("debug").join(&name);
    fs::canonicalize(&bin).with_context(|| format!("built binary not found at {}", bin.display()))
}

/// The newest modification time under `src/`, `Cargo.toml` and `agent.toml`.
fn newest_change(dir: &Path) -> SystemTime {
    fn walk(p: &Path, newest: &mut SystemTime) {
        if let Ok(meta) = fs::metadata(p) {
            if let Ok(m) = meta.modified() {
                *newest = (*newest).max(m);
            }
            if meta.is_dir()
                && let Ok(entries) = fs::read_dir(p)
            {
                for e in entries.flatten() {
                    walk(&e.path(), newest);
                }
            }
        }
    }
    let mut newest = SystemTime::UNIX_EPOCH;
    for p in [
        dir.join("src"),
        dir.join("Cargo.toml"),
        dir.join("agent.toml"),
    ] {
        walk(&p, &mut newest);
    }
    newest
}

fn delta(prev: &pb::RunMetrics, cur: &pb::RunMetrics) -> String {
    format!(
        "Δ return {:+.2}% · Δ max dd {:+.2}pp · Δ sharpe {:+.2} · Δ fills {:+}",
        (cur.total_return - prev.total_return) * 100.0,
        (cur.max_drawdown - prev.max_drawdown) * 100.0,
        cur.sharpe - prev.sharpe,
        cur.fills as i64 - prev.fills as i64
    )
}

async fn dev(
    t: &Target,
    dir: PathBuf,
    dataset: String,
    params: Vec<String>,
    once: bool,
) -> Result<ExitCode> {
    let dir = fs::canonicalize(&dir).with_context(|| format!("{} not found", dir.display()))?;
    let params_json = crate::runs::parse_params(&params)?.to_string();
    let (ch, b) = rpc::connect(t).await?;
    let mut client = RunServiceClient::with_interceptor(ch, b);
    let mut prev: Option<pb::RunMetrics> = None;
    loop {
        let stamp = newest_change(&dir);
        match build(&dir) {
            Err(e) => eprintln!("✗ {e:#}"),
            Ok(bin) => {
                let r = client
                    .backtest(pb::BacktestRequest {
                        agent_path: bin.display().to_string(),
                        dataset: dataset.clone(),
                        params_json: params_json.clone(),
                        initial_cash: 0,
                        fee_bps: 10,
                        slippage_bps: 5,
                        use_default_costs: false,
                        agent_ref: String::new(),
                        gate: false,
                    })
                    .await;
                match r {
                    Err(s) => eprintln!("✗ {}", status_err(s)),
                    Ok(r) => {
                        let r = r.into_inner();
                        if t.json {
                            println!("{}", crate::runs::report_json(&r));
                        } else {
                            let m = r.metrics.unwrap_or_default();
                            println!(
                                "✓ {} · return {:+.2}% · max dd {:.2}% · sharpe {:.2} · {} fills · {} ms",
                                r.run_id,
                                m.total_return * 100.0,
                                m.max_drawdown * 100.0,
                                m.sharpe,
                                m.fills,
                                r.duration_ns / 1_000_000
                            );
                            if let Some(p) = &prev {
                                println!("  {}", delta(p, &m));
                            }
                        }
                        prev = r.metrics;
                    }
                }
            }
        }
        if once {
            return Ok(if prev.is_some() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        if !t.json {
            println!("watching {} for changes (Ctrl-C to stop)…", dir.display());
        }
        while newest_change(&dir) <= stamp {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
}

/// Builds an agent project in release mode and returns its binary.
pub fn cargo_release(dir: &Path, name: &str) -> Result<PathBuf> {
    let status =
        std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(["build", "--release", "--quiet", "--manifest-path"])
            .arg(dir.join("Cargo.toml"))
            .status()
            .context("running cargo build --release")?;
    if !status.success() {
        bail!("release build failed");
    }
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("target"));
    let bin = target.join("release").join(name);
    fs::canonicalize(&bin).with_context(|| format!("built binary not found at {}", bin.display()))
}

/// The JSON shape of a published version.
pub fn version_json(v: &pb::AgentVersion) -> serde_json::Value {
    serde_json::json!({
        "name": v.name, "version": v.version, "ref": format!("{}@{}", v.name, v.version), "hash": v.hash,
        "size": v.size, "publisher": v.publisher, "published_at_ns": v.published_at_ns, "existing": v.existing, "key_fingerprint": v.key_fingerprint,
    })
}

/// Signs and uploads a binary and manifest (creating and registering this principal's publisher
/// key on first use).
pub async fn upload(
    client: &mut fta_rpc::api::v1::registry_service_client::RegistryServiceClient<rpc::Ch>,
    principals: &mut fta_rpc::api::v1::principal_service_client::PrincipalServiceClient<rpc::Ch>,
    binary: &Path,
    manifest_toml: String,
    quiet: bool,
) -> Result<pb::AgentVersion> {
    let bytes = fs::read(binary).with_context(|| format!("reading {}", binary.display()))?;
    let m: toml::Value = toml::from_str(&manifest_toml).context("parsing agent.toml")?;
    let field = |k: &str| {
        m.get(k)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("agent.toml has no {k}"))
    };
    let (name, version) = (field("name")?, field("version")?);
    let hash = fta_core::ContentHash::of(&bytes);
    let (key, fingerprint) = crate::publisher::signing_key(client, principals, quiet).await?;
    let signature = crate::publisher::sign(&key, &name, &version, &hash, &manifest_toml);
    let header = pb::PublishHeader {
        manifest_toml,
        size: bytes.len() as u64,
        sha256: hash.to_string(),
        signature,
        key_fingerprint: fingerprint,
    };
    let mut msgs = vec![pb::PublishRequest {
        msg: Some(pb::publish_request::Msg::Header(header)),
    }];
    msgs.extend(bytes.chunks(1 << 20).map(|c| pb::PublishRequest {
        msg: Some(pb::publish_request::Msg::Chunk(c.to_vec())),
    }));
    Ok(client
        .publish(tokio_stream::iter(msgs))
        .await
        .map_err(status_err)?
        .into_inner())
}

async fn publish(t: &Target, path: PathBuf, manifest: Option<PathBuf>) -> Result<ExitCode> {
    let (binary, manifest_path) = if path.is_dir() {
        let m = manifest.unwrap_or_else(|| path.join("agent.toml"));
        let text = fs::read_to_string(&m).with_context(|| {
            format!(
                "{} not found (agent projects have an agent.toml)",
                m.display()
            )
        })?;
        let v: toml::Value =
            toml::from_str(&text).with_context(|| format!("parsing {}", m.display()))?;
        let name = v
            .get("name")
            .and_then(toml::Value::as_str)
            .context("agent.toml has no name")?
            .to_owned();
        if !t.json {
            eprintln!("building {name} (release)…");
        }
        (cargo_release(&path, &name)?, m)
    } else {
        (
            path.clone(),
            manifest.unwrap_or_else(|| PathBuf::from("agent.toml")),
        )
    };
    let manifest_toml = fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "manifest {} not found (pass --manifest)",
            manifest_path.display()
        )
    })?;
    let (ch, b) = rpc::connect(t).await?;
    let mut client =
        fta_rpc::api::v1::registry_service_client::RegistryServiceClient::with_interceptor(
            ch.clone(),
            b.clone(),
        );
    let mut principals =
        fta_rpc::api::v1::principal_service_client::PrincipalServiceClient::with_interceptor(ch, b);
    let v = upload(&mut client, &mut principals, &binary, manifest_toml, t.json).await?;
    if t.json {
        println!("{}", version_json(&v));
    } else if v.existing {
        println!(
            "{}@{} is already published with this exact binary ({})",
            v.name,
            v.version,
            &v.hash[..12]
        );
    } else {
        println!(
            "published {}@{} ({}, {:.1} MiB)",
            v.name,
            v.version,
            &v.hash[..12],
            v.size as f64 / 1_048_576.0
        );
        println!(
            "  fta test {}@{}  ·  fta agent deploy <name> {}@{}",
            v.name, v.version, v.name, v.version
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn versions(t: &Target, name: Option<String>) -> Result<ExitCode> {
    use fta_rpc::api::v1::registry_service_client::RegistryServiceClient;
    let (ch, b) = rpc::connect(t).await?;
    let vs = RegistryServiceClient::with_interceptor(ch, b)
        .versions(pb::VersionsRequest {
            name: name.unwrap_or_default(),
        })
        .await
        .map_err(status_err)?
        .into_inner()
        .versions;
    if t.json {
        println!(
            "{}",
            serde_json::json!({ "versions": vs.iter().map(version_json).collect::<Vec<_>>() })
        );
    } else if vs.is_empty() {
        println!("nothing published yet (fta agent publish)");
    } else {
        println!("{:<28} {:<14} {:>9}  PUBLISHER", "AGENT", "SHA-256", "SIZE");
        for v in &vs {
            println!(
                "{:<28} {:<14} {:>8.1}M  {}",
                format!("{}@{}", v.name, v.version),
                &v.hash[..12],
                v.size as f64 / 1_048_576.0,
                v.publisher
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `fta agent …`.
pub async fn run(cmd: AgentCmd, t: &Target) -> Result<ExitCode> {
    match cmd {
        AgentCmd::New {
            name,
            dir,
            sdk_path,
        } => new(&name, dir, sdk_path),
        AgentCmd::Dev {
            dir,
            dataset,
            params,
            once,
        } => dev(t, dir, dataset, params, once).await,
        AgentCmd::Deploy {
            name,
            agent,
            params,
            dataset,
            interval_ms,
        } => crate::deploy::deploy(t, name, agent, params, dataset, interval_ms).await,
        AgentCmd::Publish { path, manifest } => publish(t, path, manifest).await,
        AgentCmd::Versions { name } => versions(t, name).await,
        AgentCmd::Ls => crate::deploy::ls(t).await,
        AgentCmd::Status { name } => crate::deploy::lifecycle(t, "status", name).await,
        AgentCmd::Stop { name } => crate::deploy::lifecycle(t, "stop", name).await,
        AgentCmd::Start { name } => crate::deploy::lifecycle(t, "start", name).await,
        AgentCmd::Rm { name } => crate::deploy::rm(t, name).await,
        AgentCmd::Logs { name, lines } => crate::deploy::logs(t, name, lines).await,
        AgentCmd::Call {
            name,
            command,
            args,
        } => crate::deploy::call(t, name, command, args).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("my-bot2"));
        for bad in ["", "My", "2bot", "a_b", "a b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn scaffold_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bot");
        new("bot", Some(dir.clone()), None).unwrap();
        let cargo = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        assert!(cargo.contains("name = \"bot\"") && cargo.contains("fta-agent = { git"));
        assert!(
            fs::read_to_string(dir.join("src/main.rs"))
                .unwrap()
                .contains("fta_agent::run(\"bot\"")
        );
        assert!(
            fs::read_to_string(dir.join("agent.toml"))
                .unwrap()
                .contains("[params]")
        );
        assert!(
            new("bot", Some(dir), None).is_err(),
            "refuses a non-empty directory"
        );
    }
}
