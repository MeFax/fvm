//! Assets compiled into release builds.

use fvm_core::paths::Paths;

use crate::error::CliError;

const INITRAMFS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/initramfs.cpio"));

/// The agent initramfs, when this build carries one.
pub(crate) fn initramfs() -> Option<&'static [u8]> {
    (!INITRAMFS.is_empty()).then_some(INITRAMFS)
}

/// Writes the embedded initramfs to the runtime directory if it differs.
/// Returns whether anything changed; does nothing for development builds.
pub(crate) fn install_initramfs(paths: &Paths) -> Result<bool, CliError> {
    match initramfs() {
        Some(bytes) => Ok(fvm_assets::install_initramfs(
            &paths.runtime_assets(),
            bytes,
        )?),
        None => Ok(false),
    }
}
