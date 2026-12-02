use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let protos = [
        root.join("fvm/agent/v1/agent.proto"),
        root.join("fvm/daemon/v1/daemon.proto"),
        root.join("fvm/broker/v1/broker.proto"),
    ];

    println!("cargo:rerun-if-changed={}", root.display());
    println!("cargo:rerun-if-env-changed=PROTOC");
    // A protoc on PATH or in PROTOC wins; otherwise the bundled one, so a
    // fresh Windows checkout builds without installing anything.
    if std::env::var_os("PROTOC").is_none() && which("protoc").is_none() {
        // SAFETY: the build script is single-threaded.
        unsafe { std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?) };
    }
    // protoc opens paths in the ANSI code page on Windows, so a temp
    // directory under a profile with non-ASCII letters is unreadable to it.
    // Keep prost-build's scratch files in OUT_DIR instead.
    if cfg!(windows) {
        let out = std::env::var_os("OUT_DIR").ok_or("OUT_DIR unset")?;
        // SAFETY: the build script is single-threaded.
        unsafe {
            std::env::set_var("TMP", &out);
            std::env::set_var("TEMP", &out);
        }
    }
    tonic_prost_build::configure().compile_protos(&protos, &[root])?;
    Ok(())
}

fn which(program: &str) -> Option<PathBuf> {
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
}
