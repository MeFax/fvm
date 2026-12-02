use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let protos = [
        root.join("fvm/agent/v1/agent.proto"),
        root.join("fvm/daemon/v1/daemon.proto"),
    ];

    println!("cargo:rerun-if-changed={}", root.display());
    tonic_prost_build::configure().compile_protos(&protos, &[root])?;
    Ok(())
}
