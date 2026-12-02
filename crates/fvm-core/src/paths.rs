//! Where fvm keeps its files.
//!
//! - The data directory holds runtime assets (kernel, initramfs, VMM binary)
//!   and images. `FVM_HOME` overrides it.
//! - The runtime directory holds per-VM sockets and logs. It lives on tmpfs
//!   (`$XDG_RUNTIME_DIR`) when the system provides one.

use std::env;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::brand;
use crate::vm::VmId;

/// File names inside [`Paths::runtime_assets`].
pub mod asset {
    /// Guest kernel.
    pub const KERNEL: &str = "vmlinux";
    /// Initramfs carrying the agent.
    pub const INITRAMFS: &str = "initramfs.cpio";
}

/// The home directory could not be determined.
#[derive(Debug, Error)]
#[error("cannot determine where to keep fvm data; set {var}")]
pub struct NoDataDir {
    var: String,
}

/// Resolved fvm directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    data: PathBuf,
    run: PathBuf,
}

impl Paths {
    /// Resolves the directories from the environment and platform conventions.
    pub fn discover() -> Result<Self, NoDataDir> {
        let home_var = brand::env_var("HOME");
        if let Some(home) = env::var_os(&home_var) {
            return Ok(Self::with_home(PathBuf::from(home)));
        }
        let dirs = directories::ProjectDirs::from("", "", brand::NAME)
            .ok_or(NoDataDir { var: home_var })?;
        let data = dirs.data_dir().to_path_buf();
        let run = dirs
            .runtime_dir()
            .map_or_else(|| data.join("run"), Path::to_path_buf);
        Ok(Self { data, run })
    }

    /// Keeps everything under one directory, as `FVM_HOME` does.
    pub fn with_home(home: PathBuf) -> Self {
        Self {
            run: home.join("run"),
            data: home,
        }
    }

    /// The data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data
    }

    /// Directory with the kernel, initramfs and VMM binary.
    pub fn runtime_assets(&self) -> PathBuf {
        self.data.join("runtime")
    }

    /// Directory with local images.
    pub fn images(&self) -> PathBuf {
        self.data.join("images")
    }

    /// Root disk of a local image.
    ///
    /// Development layout: one ext4 file per image. The OCI image store
    /// replaces it in phase 1.
    pub fn image_disk(&self, image: &str) -> PathBuf {
        self.images().join(format!("{image}.ext4"))
    }

    /// Private runtime directory of a VM: sockets. Gone when the VM stops.
    pub fn vm_runtime_dir(&self, id: &VmId) -> PathBuf {
        self.run.join("vms").join(id.as_str())
    }

    /// Persistent directory of a VM: its record, logs and writable disk.
    pub fn vm_data_dir(&self, id: &VmId) -> PathBuf {
        self.vms_dir().join(id.as_str())
    }

    /// Directory holding every VM's persistent directory.
    pub fn vms_dir(&self) -> PathBuf {
        self.data.join("vms")
    }

    /// Unix socket of the daemon.
    pub fn daemon_socket(&self) -> PathBuf {
        self.run.join(format!("{}.sock", crate::brand::DAEMON_NAME))
    }

    /// Lock file that keeps a second daemon from starting.
    pub fn daemon_lock(&self) -> PathBuf {
        self.run.join(format!("{}.lock", crate::brand::DAEMON_NAME))
    }

    /// Log file of a daemon started in the background.
    pub fn daemon_log(&self) -> PathBuf {
        self.data.join(format!("{}.log", crate::brand::DAEMON_NAME))
    }

    /// The runtime directory (sockets, locks).
    pub fn run_dir(&self) -> &Path {
        &self.run
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_layout_keeps_everything_together() {
        let paths = Paths::with_home(PathBuf::from("/x"));
        assert_eq!(paths.runtime_assets(), PathBuf::from("/x/runtime"));
        assert_eq!(
            paths.image_disk("alpine"),
            PathBuf::from("/x/images/alpine.ext4")
        );
        assert!(
            paths
                .vm_runtime_dir(&VmId::generate())
                .starts_with("/x/run/vms")
        );
    }
}
