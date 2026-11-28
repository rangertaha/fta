//! `fta`: the command-line client and MCP server (`fta mcp`). A thin client of `ftad`.

use clap::Parser;

/// The fta command-line client.
#[derive(Parser, Debug)]
#[command(name = "fta", version, about = "The fta command-line client", long_about = None)]
struct Args {}

fn main() {
    let _args = Args::parse();
    eprintln!(
        "fta {}: no commands yet (the client arrives in M1)",
        env!("CARGO_PKG_VERSION")
    );
}
