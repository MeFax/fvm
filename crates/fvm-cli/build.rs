//! Embeds the agent initramfs into release builds.
//!
//! `FVM_EMBED_INITRAMFS=<path>` (set by `cargo xtask dist`) makes the binary
//! carry its own agent, so the CLI and the agent in the guest always match.
//! Without it the embedded blob is empty and development builds use the
//! initramfs from `cargo xtask initramfs`.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=FVM_EMBED_INITRAMFS");
    let out =
        PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("initramfs.cpio");
    match env::var_os("FVM_EMBED_INITRAMFS") {
        Some(source) => {
            let source = PathBuf::from(source);
            println!("cargo:rerun-if-changed={}", source.display());
            fs::copy(&source, &out).expect("FVM_EMBED_INITRAMFS must name a readable initramfs");
        }
        None => fs::write(&out, []).expect("cannot write the initramfs placeholder"),
    }
}
