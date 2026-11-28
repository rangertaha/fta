//! `cargo xtask layers`: architecture rules for the workspace dependency graph.
//!
//! Rules (each violation is reported; the command fails if there are any):
//! 1. Every crate declares a valid `[package.metadata.fta] layer` and a known license.
//! 2. Normal and build dependencies only point to the same or a lower layer, and never to `test`,
//!    `app` or `tool` crates (`test` crates are dev-dependencies only).
//! 3. **License boundary (ADR-0002)**: an MIT crate never depends on an AGPL crate.
//! 4. `base`, `domain` and `interface` crates don't depend on async runtimes, network, storage or
//!    query-engine crates: domain logic is sans-IO (`docs/design/07-modules.md` §8.3). I/O lives in
//!    `adapter` crates (layer order: base < domain < interface < adapter < sdk < test < app).
//! 5. `fta-agent` depends only on `fta-core`, `fta-proto`, `fta-ta` and `fta-rpc`.
//! 6. `fta-cli` never depends on `fta-server`.

use crate::metadata::{DepKind, Layer, Workspace};
use anyhow::Result;
use std::process::ExitCode;

const LICENSES: [&str; 2] = ["MIT", "AGPL-3.0-or-later"];

/// External crates that must not appear in sans-IO layers (base, domain, interface).
const FORBIDDEN_IN_PURE: [&str; 17] = [
    "tokio",
    "async-std",
    "smol",
    "hyper",
    "reqwest",
    "tonic",
    "axum",
    "quinn",
    "openraft",
    "datafusion",
    "deltalake",
    "arrow",
    "parquet",
    "surrealdb",
    "wasmtime",
    "rusqlite",
    "sqlx",
];

const AGENT_ALLOWED: [&str; 4] = ["fta-core", "fta-proto", "fta-ta", "fta-rpc"];

pub fn run() -> Result<ExitCode> {
    let ws = Workspace::load()?;
    let violations = check(&ws);
    if violations.is_empty() {
        println!("layers: ok ({} crates)", ws.crates.len());
        for c in &ws.crates {
            println!(
                "  {:<12} {:<10} {:<18} {}",
                c.name,
                c.layer.as_deref().unwrap_or("?"),
                c.license.as_deref().unwrap_or("?"),
                ws_deps(&ws, &c.name).join(", ")
            );
        }
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("layers: {} violation(s)", violations.len());
        for v in &violations {
            eprintln!("  - {v}");
        }
        Ok(ExitCode::FAILURE)
    }
}

fn ws_deps(ws: &Workspace, name: &str) -> Vec<String> {
    ws.get(name)
        .map(|c| {
            c.deps
                .iter()
                .filter(|d| d.kind != DepKind::Dev && ws.get(&d.name).is_some())
                .map(|d| d.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Returns a human-readable list of rule violations.
pub fn check(ws: &Workspace) -> Vec<String> {
    let mut v = Vec::new();
    for c in &ws.crates {
        let Some(layer) = c.layer.as_deref().and_then(Layer::parse) else {
            v.push(format!(
                "{}: missing or invalid [package.metadata.fta] layer (got {:?})",
                c.name, c.layer
            ));
            continue;
        };
        match c.license.as_deref() {
            Some(l) if LICENSES.contains(&l) => {}
            other => v.push(format!(
                "{}: license must be one of {LICENSES:?}, got {other:?}",
                c.name
            )),
        }
        let is_mit = c.license.as_deref() == Some("MIT");

        for d in c.deps.iter().filter(|d| d.kind != DepKind::Dev) {
            if let Some(dep) = ws.get(&d.name) {
                // Rule 2: layer order.
                if let Some(dl) = dep.layer.as_deref().and_then(Layer::parse) {
                    if matches!(dl, Layer::Test | Layer::App | Layer::Tool) {
                        v.push(format!(
                            "{} -> {}: may not depend on a `{}` crate",
                            c.name,
                            dep.name,
                            dl.name()
                        ));
                    } else if dl > layer && layer != Layer::Tool {
                        v.push(format!(
                            "{} ({}) -> {} ({}): dependencies must point to the same or a lower layer",
                            c.name,
                            layer.name(),
                            dep.name,
                            dl.name()
                        ));
                    }
                }
                // Rule 3: license boundary.
                if is_mit && dep.license.as_deref() != Some("MIT") {
                    v.push(format!(
                        "{} (MIT) -> {} ({}): MIT crates must not depend on AGPL crates (ADR-0002)",
                        c.name,
                        dep.name,
                        dep.license.as_deref().unwrap_or("?")
                    ));
                }
            } else if matches!(layer, Layer::Base | Layer::Domain | Layer::Interface)
                && FORBIDDEN_IN_PURE.contains(&d.name.as_str())
            {
                // Rule 4: no runtimes or I/O stacks in pure layers.
                v.push(format!(
                    "{} ({}) -> {}: sans-IO layers may not depend on runtime/I-O crates",
                    c.name,
                    layer.name(),
                    d.name
                ));
            }
        }

        // Rule 5: agent SDK stays small.
        if c.name == "fta-agent" {
            for d in c.deps.iter().filter(|d| d.kind != DepKind::Dev) {
                if ws.get(&d.name).is_some() && !AGENT_ALLOWED.contains(&d.name.as_str()) {
                    v.push(format!(
                        "fta-agent -> {}: the SDK may depend only on {AGENT_ALLOWED:?}",
                        d.name
                    ));
                }
            }
        }
        // Rule 6: thin client.
        if c.name == "fta-cli" && c.deps.iter().any(|d| d.name == "fta-server") {
            v.push(
                "fta-cli -> fta-server: the CLI is a thin client and must not link the server"
                    .into(),
            );
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{Crate, Dep};
    use std::path::PathBuf;

    fn krate(name: &str, layer: &str, license: &str, deps: &[(&str, DepKind)]) -> Crate {
        Crate {
            name: name.into(),
            license: Some(license.into()),
            layer: Some(layer.into()),
            dir: PathBuf::from(name),
            deps: deps
                .iter()
                .map(|(n, k)| Dep {
                    name: (*n).into(),
                    kind: *k,
                })
                .collect(),
        }
    }

    fn ws(crates: Vec<Crate>) -> Workspace {
        Workspace {
            root: PathBuf::from("."),
            crates,
        }
    }

    const AGPL: &str = "AGPL-3.0-or-later";

    #[test]
    fn clean_graph_passes() {
        let w = ws(vec![
            krate("fta-core", "base", "MIT", &[("sha2", DepKind::Normal)]),
            krate(
                "fta-engine",
                "domain",
                AGPL,
                &[("fta-core", DepKind::Normal), ("fta-testkit", DepKind::Dev)],
            ),
            krate(
                "fta-testkit",
                "test",
                "MIT",
                &[("fta-core", DepKind::Normal)],
            ),
            krate(
                "fta-rpc",
                "adapter",
                "MIT",
                &[("fta-core", DepKind::Normal), ("tokio", DepKind::Normal)],
            ),
            krate(
                "fta-server",
                "app",
                AGPL,
                &[
                    ("fta-engine", DepKind::Normal),
                    ("fta-rpc", DepKind::Normal),
                    ("tokio", DepKind::Normal),
                ],
            ),
        ]);
        assert!(check(&w).is_empty(), "{:?}", check(&w));
    }

    #[test]
    fn catches_each_rule() {
        let w = ws(vec![
            krate(
                "fta-core",
                "base",
                "MIT",
                &[("fta-engine", DepKind::Normal), ("tokio", DepKind::Normal)],
            ),
            krate(
                "fta-engine",
                "domain",
                AGPL,
                &[("fta-testkit", DepKind::Normal)],
            ),
            krate("fta-testkit", "test", "MIT", &[]),
            krate("fta-agent", "app", "MIT", &[("fta-spi", DepKind::Normal)]),
            krate(
                "fta-spi",
                "interface",
                "MIT",
                &[("fta-rpc", DepKind::Normal)],
            ),
            krate("fta-rpc", "adapter", "MIT", &[]),
            krate("fta-cli", "app", AGPL, &[("fta-server", DepKind::Normal)]),
            krate("fta-server", "app", AGPL, &[]),
            krate("fta-bad", "nonsense", "GPL-2.0", &[]),
        ]);
        let v = check(&w).join("\n");
        assert!(v.contains("fta-core (base) -> fta-engine (domain)"), "{v}");
        assert!(v.contains("MIT crates must not depend on AGPL"), "{v}");
        assert!(v.contains("fta-core (base) -> tokio"), "{v}");
        assert!(
            v.contains("fta-engine -> fta-testkit: may not depend on a `test` crate"),
            "{v}"
        );
        assert!(v.contains("fta-agent -> fta-spi"), "{v}");
        assert!(v.contains("fta-cli -> fta-server"), "{v}");
        assert!(v.contains("fta-bad: missing or invalid"), "{v}");
        assert!(
            v.contains("fta-spi (interface) -> fta-rpc (adapter)"),
            "{v}"
        );
    }
}
