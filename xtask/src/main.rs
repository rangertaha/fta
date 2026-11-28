//! `cargo xtask <command>`: repository tasks for fta.
//!
//! - `layers`: enforce the architecture rules (layer order, license boundary, forbidden
//!   dependencies). Run in CI (`docs/design/07-modules.md` §8.3, ADR-0002, ADR-0004).
//! - `new <name> --layer <layer> [--license mit|agpl] [--bin]`: create a crate skeleton.
//! - `affected [--base <ref>] [--cargo-args]`: list the crates changed since `<ref>` plus every
//!   crate that depends on them.
//! - `new-plugin`: plugin generator (arrives in M2 with the plugin host).

mod affected;
mod layers;
mod metadata;
mod new;

use anyhow::{Result, bail};
use std::process::ExitCode;

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  layers                                   check layer, license and dependency rules
  new <name> --layer <layer> [--license mit|agpl] [--bin]
                                           create a crate (layers: base, domain, interface, adapter, sdk, test, app, tool)
  affected [--base <ref>] [--cargo-args]   crates changed since <ref> (default: main) and their dependents
  new-plugin                               plugin generator (available from M2)";

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = args.split_first() else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    match cmd.as_str() {
        "layers" => layers::run(),
        "new" => new::run(rest).map(|()| ExitCode::SUCCESS),
        "affected" => affected::run(rest).map(|()| ExitCode::SUCCESS),
        "new-plugin" => {
            eprintln!(
                "`new-plugin` arrives in M2, together with the plugin host and the fta-spi contracts."
            );
            Ok(ExitCode::from(2))
        }
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}
