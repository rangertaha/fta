//! Generates gRPC client and server stubs. Message types are not regenerated: they come from
//! `fta-proto` (`extern_path`), so every crate shares one set of types.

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
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .extern_path(".fta.api.v1", "::fta_proto::api::v1")
        .extern_path(".fta.host.v1", "::fta_proto::host::v1")
        .compile_fds(fds)?;
    Ok(())
}
