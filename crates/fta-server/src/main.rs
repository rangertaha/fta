//! `ftad` entry point.

use clap::Parser;

/// The fta server daemon.
#[derive(Parser, Debug)]
#[command(name = "ftad", version, about = "The fta server daemon", long_about = None)]
struct Args {}

fn main() {
    let _args = Args::parse();
    eprintln!(
        "ftad {}: nothing to run yet (the server arrives in M1)",
        fta_server::VERSION
    );
}
