//! Compiles the protobuf schemas in `proto/` with protox (pure Rust, no `protoc` needed).

use std::path::PathBuf;

const PROTOS: &[&str] = &[
    "fta/api/v1/server.proto",
    "fta/api/v1/identity.proto",
    "fta/api/v1/vault.proto",
    "fta/api/v1/remote.proto",
    "fta/api/v1/run.proto",
    "fta/api/v1/deployment.proto",
    "fta/api/v1/data.proto",
    "fta/api/v1/registry.proto",
    "fta/host/v1/host.proto",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    println!("cargo:rerun-if-changed={}", root.display());
    let fds = protox::compile(PROTOS.iter().map(|p| root.join(p)), [&root])?;
    prost_build::Config::new().compile_fds(fds)?;
    Ok(())
}
