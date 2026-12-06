//! The local image store: index, disks and development images.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use fvm_core::paths::Paths;
use oci_client::Reference;
use serde::{Deserialize, Serialize};

use crate::ext4::DISK_EXTENSION;
use crate::{ImageError, PullEvent};

const INDEX: &str = "index.json";
const INDEX_LOCK: &str = ".index.lock";
const DISKS: &str = "disks";
const BLOBS: &str = "blobs/sha256";
const MANIFESTS: &str = "manifests";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    images: BTreeMap<String, IndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IndexEntry {
    pub(crate) digest: String,
    pub(crate) disk: String,
    pub(crate) size_bytes: u64,
    pub(crate) pulled_unix: i64,
}

/// A local image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    /// Name to use with `fvm run`.
    pub name: String,
    /// Full registry reference; `None` for development images.
    pub reference: Option<String>,
    /// Manifest digest; `None` for development images.
    pub digest: Option<String>,
    /// The disk VMs boot from.
    pub disk: PathBuf,
    /// Size of the disk file.
    pub size_bytes: u64,
}

/// The image directory.
#[derive(Debug, Clone)]
pub struct ImageStore {
    dir: PathBuf,
}

impl ImageStore {
    /// The store under fvm's data directory.
    pub fn new(paths: &Paths) -> Self {
        Self {
            dir: paths.images(),
        }
    }

    /// The full reference for a name, e.g. `alpine` →
    /// `docker.io/library/alpine:latest`, `kali` →
    /// `docker.io/kalilinux/kali-rolling:latest`.
    pub fn normalize(name: &str) -> Option<String> {
        crate::library::expand(name)
            .parse::<Reference>()
            .ok()
            .map(|reference| reference.whole())
    }

    /// The disk for a name: a pulled image first, then a development image.
    pub fn resolve(&self, name: &str) -> Option<PathBuf> {
        if let Some(reference) = Self::normalize(name)
            && let Some(entry) = self.read_index().images.get(&reference)
        {
            let disk = self.disks_dir().join(&entry.disk);
            if disk.is_file() {
                return Some(disk);
            }
        }
        let dev = self.dev_disk(name)?;
        dev.is_file().then_some(dev)
    }

    /// A label of a pulled or built image, as its Dockerfile's `LABEL` set it.
    pub fn label(&self, name: &str, key: &str) -> Option<String> {
        let (_, _, _, config) = self.image_parts(name)?;
        let config: serde_json::Value = serde_json::from_slice(&config).ok()?;
        config["config"]["Labels"][key].as_str().map(str::to_owned)
    }

    /// Every local image, pulled ones first.
    pub fn list(&self) -> Vec<ImageInfo> {
        let mut images: Vec<ImageInfo> = self
            .read_index()
            .images
            .into_iter()
            .map(|(reference, entry)| ImageInfo {
                name: short_name(&reference),
                disk: self.disks_dir().join(&entry.disk),
                reference: Some(reference),
                digest: Some(entry.digest),
                size_bytes: entry.size_bytes,
            })
            .collect();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            let mut dev: Vec<ImageInfo> = entries
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let path = entry.path();
                    (path.extension()? == DISK_EXTENSION).then_some(())?;
                    Some(ImageInfo {
                        name: path.file_stem()?.to_string_lossy().into_owned(),
                        size_bytes: entry.metadata().ok()?.len(),
                        disk: path,
                        reference: None,
                        digest: None,
                    })
                })
                .collect();
            dev.sort_by(|a, b| a.name.cmp(&b.name));
            images.extend(dev);
        }
        images
    }

    /// Pulls an image from its registry and makes it bootable.
    pub async fn pull(
        &self,
        name: &str,
        progress: &(dyn Fn(PullEvent) + Send + Sync),
    ) -> Result<ImageInfo, ImageError> {
        crate::pull::pull(self, name, progress).await
    }

    /// Removes an image. Its disk is deleted when no other name uses it;
    /// cached layers stay for faster re-pulls.
    pub fn remove(&self, name: &str) -> Result<(), ImageError> {
        if let Some(reference) = Self::normalize(name) {
            let removed = self.update_index(|index| {
                let entry = index.images.remove(&reference)?;
                let shared = index.images.values().any(|other| other.disk == entry.disk);
                Some((entry, shared))
            })?;
            if let Some((entry, shared)) = removed {
                if !shared {
                    remove_file(&self.disks_dir().join(entry.disk))?;
                }
                return Ok(());
            }
        }
        match self.dev_disk(name).filter(|disk| disk.is_file()) {
            Some(disk) => remove_file(&disk),
            None => Err(ImageError::NotFound(name.to_owned())),
        }
    }

    pub(crate) fn disks_dir(&self) -> PathBuf {
        self.dir.join(DISKS)
    }

    pub(crate) fn blobs_dir(&self) -> PathBuf {
        self.dir.join(BLOBS)
    }

    pub(crate) fn manifests_dir(&self) -> PathBuf {
        self.dir.join(MANIFESTS)
    }

    /// Stores an image's manifest by its digest, and its config as a blob,
    /// checked against the manifest.
    pub(crate) fn keep_manifest(
        &self,
        digest_hex: &str,
        manifest: &oci_client::manifest::OciImageManifest,
        config: &[u8],
    ) -> Result<(), ImageError> {
        use sha2::{Digest, Sha256};
        let actual = format!("sha256:{}", hex::encode(Sha256::digest(config)));
        if actual != manifest.config.digest {
            return Err(ImageError::Digest {
                what: "image config".to_owned(),
                expected: manifest.config.digest.clone(),
                actual,
            });
        }
        fs::create_dir_all(self.manifests_dir())?;
        fs::create_dir_all(self.blobs_dir())?;
        fs::write(
            self.manifests_dir().join(format!("{digest_hex}.json")),
            serde_json::to_vec(manifest)?,
        )?;
        fs::write(self.blobs_dir().join(&actual["sha256:".len()..]), config)?;
        Ok(())
    }

    /// The index entry, manifest and config of a pulled or built image.
    pub(crate) fn image_parts(
        &self,
        name: &str,
    ) -> Option<(
        String,
        IndexEntry,
        oci_client::manifest::OciImageManifest,
        Vec<u8>,
    )> {
        let reference = Self::normalize(name)?;
        let entry = self.read_index().images.get(&reference)?.clone();
        let hex = entry.digest.strip_prefix("sha256:")?.to_owned();
        let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(
            &fs::read(self.manifests_dir().join(format!("{hex}.json"))).ok()?,
        )
        .ok()?;
        let config = fs::read(
            self.blobs_dir()
                .join(manifest.config.digest.strip_prefix("sha256:")?),
        )
        .ok()?;
        Some((reference, entry, manifest, config))
    }

    /// Records a pulled image under its reference.
    pub(crate) fn record(&self, reference: &str, entry: IndexEntry) -> Result<(), ImageError> {
        self.update_index(|index| {
            index.images.insert(reference.to_owned(), entry);
        })
    }

    /// A development image's disk, for names that are plain file names.
    fn dev_disk(&self, name: &str) -> Option<PathBuf> {
        let plain = !name.is_empty()
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        plain.then(|| self.dir.join(format!("{name}.{DISK_EXTENSION}")))
    }

    fn read_index(&self) -> Index {
        fs::read_to_string(self.dir.join(INDEX))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Read-modify-write of the index under an exclusive lock, written
    /// atomically, so concurrent pulls never lose each other's entries.
    fn update_index<T>(&self, change: impl FnOnce(&mut Index) -> T) -> Result<T, ImageError> {
        fs::create_dir_all(&self.dir)?;
        // Released when `lock` is dropped.
        let lock = File::create(self.dir.join(INDEX_LOCK))?;
        lock.lock()?;
        let mut index = self.read_index();
        let result = change(&mut index);
        let tmp = self.dir.join(format!("{INDEX}.tmp"));
        let mut file = File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(&index)?)?;
        file.sync_all()?;
        fs::rename(tmp, self.dir.join(INDEX))?;
        Ok(result)
    }
}

/// `docker.io/library/alpine:latest` → `alpine:latest`;
/// `docker.io/kalilinux/kali-rolling:latest` → `kalilinux/kali-rolling:latest`.
fn short_name(reference: &str) -> String {
    reference
        .strip_prefix("docker.io/library/")
        .or_else(|| reference.strip_prefix("docker.io/"))
        .unwrap_or(reference)
        .to_owned()
}

fn remove_file(path: &Path) -> Result<(), ImageError> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_docker_hub_names() {
        assert_eq!(
            ImageStore::normalize("alpine").as_deref(),
            Some("docker.io/library/alpine:latest")
        );
        assert_eq!(
            ImageStore::normalize("ghcr.io/me/tools:1").as_deref(),
            Some("ghcr.io/me/tools:1")
        );
        assert_eq!(short_name("docker.io/library/debian:13"), "debian:13");
        assert_eq!(short_name("ghcr.io/me/tools:1"), "ghcr.io/me/tools:1");
    }

    #[test]
    fn resolves_and_removes_development_images() {
        let home = std::env::temp_dir().join(format!("fvm-image-store-{}", std::process::id()));
        let store = ImageStore::new(&Paths::with_home(home.clone()));
        fs::create_dir_all(home.join("images")).expect("dir");
        fs::write(
            home.join(format!("images/devbox.{DISK_EXTENSION}")),
            b"disk",
        )
        .expect("disk");

        assert_eq!(
            store.resolve("devbox"),
            Some(home.join(format!("images/devbox.{DISK_EXTENSION}")))
        );
        assert_eq!(store.resolve("../devbox"), None);
        assert_eq!(store.list().len(), 1);
        store.remove("devbox").expect("remove");
        assert!(store.resolve("devbox").is_none());
        assert!(matches!(
            store.remove("devbox"),
            Err(ImageError::NotFound(_))
        ));

        fs::remove_dir_all(home).expect("cleanup");
    }
}
