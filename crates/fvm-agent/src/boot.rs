//! Boot settings the host passed on the kernel command line.

use fvm_core::cmdline::{self, key};

/// Settings read from `/proc/cmdline`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BootParams {
    /// Root block device; `None` keeps running from the initramfs.
    pub(crate) root: Option<String>,
    /// File system type of the root device.
    pub(crate) root_fs: String,
    /// Hostname to set.
    pub(crate) hostname: Option<String>,
}

impl BootParams {
    pub(crate) fn from_cmdline(cmdline: &str) -> Self {
        let mut params = Self {
            root: None,
            root_fs: "ext4".to_owned(),
            hostname: None,
        };
        for (name, value) in cmdline::parse(cmdline) {
            match name {
                key::ROOT => params.root = Some(value.to_owned()),
                key::ROOT_FS => value.clone_into(&mut params.root_fs),
                key::HOSTNAME => params.hostname = Some(value.to_owned()),
                _ => {}
            }
        }
        params
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_known_settings_and_defaults_the_rest() {
        let params = BootParams::from_cmdline("console=ttyS0 fvm.root=/dev/vda fvm.hostname=lab");
        assert_eq!(params.root.as_deref(), Some("/dev/vda"));
        assert_eq!(params.root_fs, "ext4");
        assert_eq!(params.hostname.as_deref(), Some("lab"));
    }

    #[test]
    fn empty_cmdline_stays_in_initramfs() {
        assert_eq!(BootParams::from_cmdline("quiet").root, None);
    }
}
