//! fvm's image library: the distributions fvm is tested with, and short
//! names for those Docker Hub files under another name.
//!
//! Library names never shadow a Docker Hub name: `ubuntu` still means
//! Docker Hub's `ubuntu`. Only names Docker Hub does not have (`kali`,
//! `arch`, and fvm's own `ubuntu-server`) are expanded.

use std::borrow::Cow;

/// One distribution in the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibraryImage {
    /// What to type, e.g. `fvm run kali`.
    pub name: &'static str,
    /// What it pulls.
    pub reference: &'static str,
    /// One line about it.
    pub about: &'static str,
}

/// The library, in the order `fvm images --library` shows it.
pub const LIBRARY: &[LibraryImage] = &[
    LibraryImage {
        name: "alpine",
        reference: "docker.io/library/alpine:latest",
        about: "Alpine Linux; small and quick to pull",
    },
    LibraryImage {
        name: "ubuntu:24.04",
        reference: "docker.io/library/ubuntu:24.04",
        about: "Ubuntu 24.04 LTS",
    },
    LibraryImage {
        name: "ubuntu:26.04",
        reference: "docker.io/library/ubuntu:26.04",
        about: "Ubuntu 26.04 LTS",
    },
    LibraryImage {
        name: "ubuntu-server",
        reference: "ghcr.io/mefax/ubuntu-server:latest",
        about: "Ubuntu 24.04 as a server: boots systemd, with SSH, sudo and the usual tools",
    },
    LibraryImage {
        name: "debian:13",
        reference: "docker.io/library/debian:13",
        about: "Debian 13 (trixie)",
    },
    LibraryImage {
        name: "fedora",
        reference: "docker.io/library/fedora:latest",
        about: "Fedora, current release",
    },
    LibraryImage {
        name: "arch",
        reference: "docker.io/library/archlinux:latest",
        about: "Arch Linux, rolling",
    },
    LibraryImage {
        name: "kali",
        reference: "docker.io/kalilinux/kali-rolling:latest",
        about: "Kali Linux, rolling; add tools with apt install kali-linux-headless",
    },
];

/// Short names Docker Hub lacks, and the repository each stands for.
const ALIASES: &[(&str, &str)] = &[
    ("arch", "archlinux"),
    ("kali", "kalilinux/kali-rolling"),
    ("ubuntu-server", "ghcr.io/mefax/ubuntu-server"),
];

/// Expands a library short name, keeping any tag or digest:
/// `kali` → `kalilinux/kali-rolling`, `arch:base` → `archlinux:base`.
/// A `docker://` prefix, as other tools spell Docker Hub images, is
/// dropped. Every other name comes back unchanged.
pub fn expand(name: &str) -> Cow<'_, str> {
    let name = name.strip_prefix("docker://").unwrap_or(name);
    let split = name.find([':', '@']).unwrap_or(name.len());
    let (repository, rest) = name.split_at(split);
    match ALIASES.iter().find(|(alias, _)| *alias == repository) {
        Some((_, target)) => Cow::Owned(format!("{target}{rest}")),
        None => Cow::Borrowed(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_only_names_docker_hub_lacks() {
        assert_eq!(expand("kali"), "kalilinux/kali-rolling");
        assert_eq!(expand("arch:base"), "archlinux:base");
        assert_eq!(expand("arch@sha256:abc"), "archlinux@sha256:abc");
        assert_eq!(
            expand("ubuntu-server:24.04"),
            "ghcr.io/mefax/ubuntu-server:24.04"
        );
        assert_eq!(
            expand("docker://kalilinux/kali-rolling"),
            "kalilinux/kali-rolling"
        );
        assert_eq!(expand("docker://ubuntu:24.04"), "ubuntu:24.04");
        for unchanged in [
            "ubuntu",
            "debian:13",
            "archlinux",
            "ghcr.io/x/kali",
            "kalix",
        ] {
            assert_eq!(expand(unchanged), unchanged);
        }
    }

    #[test]
    fn every_library_name_resolves_to_its_reference() {
        for image in LIBRARY {
            let reference = crate::ImageStore::normalize(image.name).expect("valid name");
            assert_eq!(reference, image.reference, "{}", image.name);
        }
    }
}
