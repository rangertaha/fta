//! `cargo xtask affected [--base <ref>] [--cargo-args]`: crates touched by a change, plus every
//! crate that depends on them (directly or transitively, any dependency kind).
//!
//! Changes to workspace-wide build inputs (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`,
//! `clippy.toml`, `.cargo/`) affect every crate. Changes under `docs/` affect none.

use crate::metadata::Workspace;
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

const GLOBAL_INPUTS: [&str; 5] = [
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    ".cargo/",
];

pub fn run(args: &[String]) -> Result<()> {
    let mut base = "main".to_owned();
    let mut cargo_args = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--base" => base = it.next().context("--base needs a git ref")?.clone(),
            "--cargo-args" => cargo_args = true,
            other => bail!("unknown argument {other:?}"),
        }
    }
    let ws = Workspace::load()?;
    let files = changed_files(&ws.root, &base)?;
    let affected = affected_crates(&ws, &files);
    if cargo_args {
        let parts: Vec<String> = affected.iter().map(|c| format!("-p {c}")).collect();
        println!("{}", parts.join(" "));
    } else {
        for c in &affected {
            println!("{c}");
        }
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<String>> {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

fn changed_files(root: &Path, base: &str) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    files.extend(git(
        root,
        &["diff", "--name-only", &format!("{base}...HEAD")],
    )?);
    files.extend(git(root, &["diff", "--name-only", "HEAD"])?);
    files.extend(git(root, &["ls-files", "--others", "--exclude-standard"])?);
    Ok(files)
}

/// Maps changed paths (relative to the workspace root) to affected crate names.
pub fn affected_crates(ws: &Workspace, files: &BTreeSet<String>) -> BTreeSet<String> {
    let mut direct = BTreeSet::new();
    for f in files {
        if GLOBAL_INPUTS
            .iter()
            .any(|g| f == g || (g.ends_with('/') && f.starts_with(g)))
        {
            return ws.crates.iter().map(|c| c.name.clone()).collect();
        }
        let path = ws.root.join(f);
        if let Some(c) = ws
            .crates
            .iter()
            .filter(|c| path.starts_with(&c.dir))
            .max_by_key(|c| c.dir.as_os_str().len())
        {
            direct.insert(c.name.clone());
        }
    }
    // Transitive reverse dependencies.
    let mut all = direct.clone();
    loop {
        let before = all.len();
        for c in &ws.crates {
            if c.deps.iter().any(|d| all.contains(&d.name)) {
                all.insert(c.name.clone());
            }
        }
        if all.len() == before {
            break;
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{Crate, Dep, DepKind};
    use std::path::PathBuf;

    fn ws() -> Workspace {
        let k = |name: &str, deps: &[&str]| Crate {
            name: name.into(),
            license: Some("MIT".into()),
            layer: Some("base".into()),
            dir: PathBuf::from("/r/crates").join(name),
            deps: deps
                .iter()
                .map(|d| Dep {
                    name: (*d).into(),
                    kind: DepKind::Normal,
                })
                .collect(),
        };
        Workspace {
            root: PathBuf::from("/r"),
            crates: vec![k("a", &[]), k("b", &["a"]), k("c", &["b"]), k("d", &[])],
        }
    }

    fn set(xs: &[&str]) -> BTreeSet<String> {
        xs.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn change_propagates_to_dependents() {
        assert_eq!(
            affected_crates(&ws(), &set(&["crates/a/src/lib.rs"])),
            set(&["a", "b", "c"])
        );
        assert_eq!(
            affected_crates(&ws(), &set(&["crates/d/src/lib.rs"])),
            set(&["d"])
        );
    }

    #[test]
    fn docs_affect_nothing_and_global_inputs_affect_everything() {
        assert!(affected_crates(&ws(), &set(&["docs/design/README.md"])).is_empty());
        assert_eq!(affected_crates(&ws(), &set(&["Cargo.lock"])).len(), 4);
        assert_eq!(
            affected_crates(&ws(), &set(&[".cargo/config.toml"])).len(),
            4
        );
    }
}
