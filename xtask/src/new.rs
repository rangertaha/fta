//! `cargo xtask new <name> --layer <layer> [--license mit|agpl] [--bin]`: create a crate skeleton
//! with the layer tag, license, README contract template and a first test, and register it in
//! the root `[workspace.dependencies]`.

use crate::metadata::{Layer, Workspace};
use anyhow::{Context, Result, bail};
use std::fs;

pub fn run(args: &[String]) -> Result<()> {
    let mut name = None;
    let mut layer = None;
    let mut license = None;
    let mut bin = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--layer" => layer = Some(it.next().context("--layer needs a value")?.clone()),
            "--license" => license = Some(it.next().context("--license needs a value")?.clone()),
            "--bin" => bin = true,
            s if s.starts_with('-') => bail!("unknown flag {s:?}"),
            s => name = Some(s.to_owned()),
        }
    }
    let name = name.context("missing crate name")?;
    if !name.starts_with("fta-")
        || name.len() <= 4
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("crate names look like `fta-<lowercase-words>`, got {name:?}");
    }
    let layer_s = layer.context("missing --layer (base, domain, interface, test, app, tool)")?;
    let layer = Layer::parse(&layer_s).with_context(|| format!("unknown layer {layer_s:?}"))?;
    let license = match license.as_deref() {
        Some("mit") => "MIT",
        Some("agpl") => "AGPL-3.0-or-later",
        None => match layer {
            Layer::Domain | Layer::App => "AGPL-3.0-or-later",
            _ => "MIT",
        },
        Some(other) => bail!("--license must be `mit` or `agpl`, got {other:?}"),
    };

    let ws = Workspace::load()?;
    if ws.get(&name).is_some() {
        bail!("crate {name} already exists");
    }
    let dir = ws.root.join("crates").join(&name);
    fs::create_dir_all(dir.join("src")).context("creating crate directory")?;
    fs::create_dir_all(dir.join("tests"))?;

    let bin_section = if bin {
        format!("\n[[bin]]\nname = \"{name}\"\npath = \"src/main.rs\"\n")
    } else {
        String::new()
    };
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\ndescription = \"TODO: one-line description\"\n\
             version.workspace = true\nedition.workspace = true\nrust-version.workspace = true\n\
             license = \"{license}\"\nrepository.workspace = true\n\n\
             [package.metadata.fta]\nlayer = \"{layer}\"\n{bin_section}\n\
             [dependencies]\n\n[lints]\nworkspace = true\n",
            layer = layer.name()
        ),
    )?;
    fs::write(
        dir.join("src/lib.rs"),
        format!(
            "//! {name} (layer `{layer}`, {license}).\n//!\n//! See README.md for this crate's contract.\n\n\
             #[cfg(test)]\nmod tests {{\n    #[test]\n    fn it_builds() {{}}\n}}\n",
            layer = layer.name()
        ),
    )?;
    if bin {
        fs::write(
            dir.join("src/main.rs"),
            format!("//! `{name}` entry point.\n\nfn main() {{}}\n"),
        )?;
    }
    fs::write(
        dir.join("README.md"),
        format!(
            "# {name}\n\n**Layer**: `{layer}` · **License**: {license}\n\n\
             ## Purpose\nOne responsibility, in one sentence.\n\n\
             ## Public API\nThe types and functions other crates use.\n\n\
             ## Invariants\nWhat must always hold (and which §0.6 invariants this crate protects).\n\n\
             ## Ports used\nWhich `fta_spi::ports` traits it needs (none for `domain` crates).\n\n\
             ## Tests\nUnit, property and contract tests, and how to run them: `cargo test -p {name}`.\n",
            layer = layer.name()
        ),
    )?;
    fs::write(dir.join("tests/.gitkeep"), "")?;

    // Register in [workspace.dependencies].
    let root_manifest = ws.root.join("Cargo.toml");
    let manifest = fs::read_to_string(&root_manifest)?;
    let marker = "# Workspace crates\n";
    if let Some(pos) = manifest.find(marker) {
        let insert_at = pos + marker.len();
        let line = format!("{name} = {{ path = \"crates/{name}\" }}\n");
        let mut updated = manifest.clone();
        updated.insert_str(insert_at, &line);
        fs::write(&root_manifest, updated)?;
    } else {
        eprintln!(
            "note: add `{name} = {{ path = \"crates/{name}\" }}` to [workspace.dependencies] by hand"
        );
    }

    println!("created crates/{name} (layer {}, {license})", layer.name());
    println!("next: describe it in README.md, add dependencies, then run `cargo xtask layers`");
    Ok(())
}
