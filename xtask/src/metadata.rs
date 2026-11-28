//! Workspace metadata from `cargo metadata`.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

/// The architectural layer a crate declares in `[package.metadata.fta] layer`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Layer {
    /// L0 types and wire formats.
    Base,
    /// L1 pure domain logic.
    Domain,
    /// L2 ports and extension contracts.
    Interface,
    /// L3 adapters: I/O implementations (RPC, storage, network). May use runtimes.
    Adapter,
    /// SDKs that user code links (the agent SDK). May be depended on, unlike apps.
    Sdk,
    /// Test kit (dev-dependency only).
    Test,
    /// Applications: servers, CLIs, SDKs that users link.
    App,
    /// Repository tooling.
    Tool,
}

impl Layer {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "base" => Self::Base,
            "domain" => Self::Domain,
            "interface" => Self::Interface,
            "adapter" => Self::Adapter,
            "sdk" => Self::Sdk,
            "test" => Self::Test,
            "app" => Self::App,
            "tool" => Self::Tool,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Domain => "domain",
            Self::Interface => "interface",
            Self::Adapter => "adapter",
            Self::Sdk => "sdk",
            Self::Test => "test",
            Self::App => "app",
            Self::Tool => "tool",
        }
    }
}

/// A dependency kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DepKind {
    Normal,
    Dev,
    Build,
}

/// One declared dependency.
#[derive(Clone, Debug)]
pub struct Dep {
    pub name: String,
    pub kind: DepKind,
}

/// One workspace crate.
#[derive(Clone, Debug)]
pub struct Crate {
    pub name: String,
    pub license: Option<String>,
    pub layer: Option<String>,
    pub dir: PathBuf,
    pub deps: Vec<Dep>,
}

/// All workspace crates plus the workspace root.
pub struct Workspace {
    pub root: PathBuf,
    pub crates: Vec<Crate>,
}

impl Workspace {
    pub fn load() -> Result<Self> {
        let out = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(["metadata", "--format-version", "1", "--no-deps"])
            .output()
            .context("running cargo metadata")?;
        if !out.status.success() {
            bail!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let v: Value = serde_json::from_slice(&out.stdout).context("parsing cargo metadata")?;
        let root = PathBuf::from(v["workspace_root"].as_str().context("workspace_root")?);
        let mut crates = Vec::new();
        for p in v["packages"].as_array().context("packages")? {
            let manifest = PathBuf::from(p["manifest_path"].as_str().context("manifest_path")?);
            let deps = p["dependencies"]
                .as_array()
                .context("dependencies")?
                .iter()
                .filter_map(|d| {
                    let name = d["name"].as_str()?.to_owned();
                    let kind = match d["kind"].as_str() {
                        Some("dev") => DepKind::Dev,
                        Some("build") => DepKind::Build,
                        _ => DepKind::Normal,
                    };
                    Some(Dep { name, kind })
                })
                .collect();
            crates.push(Crate {
                name: p["name"].as_str().context("name")?.to_owned(),
                license: p["license"].as_str().map(str::to_owned),
                layer: p["metadata"]["fta"]["layer"].as_str().map(str::to_owned),
                dir: manifest.parent().context("manifest dir")?.to_path_buf(),
                deps,
            });
        }
        crates.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Self { root, crates })
    }

    pub fn get(&self, name: &str) -> Option<&Crate> {
        self.crates.iter().find(|c| c.name == name)
    }
}
