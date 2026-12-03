//! Folders of this machine shared into a VM: `-v HOST:GUEST[:ro]`.
//!
//! Linux hosts share through virtio-fs (a virtiofsd per folder), Windows
//! hosts through Hyper-V's Plan 9 server. Either way the host enforces
//! read-only shares: the guest cannot remount them writable.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use thiserror::Error;

/// Most folders one VM may share.
pub const MAX_SHARES: usize = 16;
/// The vsock port of Hyper-V's Plan 9 file server, as hcsshim uses it.
pub const PLAN9_PORT: u32 = 564;

/// One shared folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    /// Folder on this machine. Absolute once the CLI resolved it.
    pub host: PathBuf,
    /// Where the guest sees it: absolute, not `/`.
    pub guest: String,
    /// The guest may read but not change it.
    pub read_only: bool,
}

/// Text that is not a share.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid share `{0}`: use HOST:GUEST or HOST:GUEST:ro, with an absolute GUEST path")]
pub struct InvalidShare(String);

impl Share {
    /// The device tag of the `index`th share, what the guest mounts.
    pub fn tag(index: usize) -> String {
        format!("fvm{index}")
    }

    /// Whether `guest` is a path a share may be mounted on.
    pub fn valid_guest_path(guest: &str) -> bool {
        guest.starts_with('/')
            && guest != "/"
            && !guest.split('/').any(|part| part == ".." || part == ".")
            && !guest.contains(['\0', ':'])
    }
}

impl FromStr for Share {
    type Err = InvalidShare;

    /// `HOST:GUEST[:ro|:rw]`. The guest path starts at the last `:/`, so
    /// Windows paths such as `C:\data:/mnt/data` work.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidShare(text.to_owned());
        let (rest, read_only) = match text.rsplit_once(':') {
            Some((rest, "ro")) => (rest, true),
            Some((rest, "rw")) => (rest, false),
            _ => (text, false),
        };
        let split = rest.rfind(":/").ok_or_else(invalid)?;
        let (host, guest) = (&rest[..split], &rest[split + 1..]);
        if host.is_empty() || !Self::valid_guest_path(guest) {
            return Err(invalid());
        }
        Ok(Self {
            host: PathBuf::from(host),
            guest: guest.trim_end_matches('/').to_owned(),
            read_only,
        })
    }
}

impl fmt::Display for Share {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host.display(), self.guest)?;
        if self.read_only {
            f.write_str(":ro")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unix_and_windows_hosts() {
        let share: Share = "/home/me/src:/src".parse().expect("valid");
        assert_eq!(share.host, PathBuf::from("/home/me/src"));
        assert_eq!(share.guest, "/src");
        assert!(!share.read_only);

        let share: Share = r"C:\Users\me\samples:/mnt/samples:ro"
            .parse()
            .expect("valid");
        assert_eq!(share.host, PathBuf::from(r"C:\Users\me\samples"));
        assert_eq!(share.guest, "/mnt/samples");
        assert!(share.read_only);

        let share: Share = "./data:/data/:rw".parse().expect("valid");
        assert_eq!(share.guest, "/data");
    }

    #[test]
    fn rejects_bad_guest_paths() {
        for bad in [
            "/src",
            "/src:relative",
            "/src:/",
            "/src:/a/../etc",
            ":/data",
            "/src:/data:rx",
        ] {
            assert!(bad.parse::<Share>().is_err(), "{bad}");
        }
    }

    #[test]
    fn displays_as_parsed() {
        let share: Share = "/a:/b:ro".parse().expect("valid");
        assert_eq!(share.to_string(), "/a:/b:ro");
        assert_eq!(Share::tag(2), "fvm2");
    }
}
