//! Pulling from OCI registries.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oci_client::client::ClientConfig;
use oci_client::manifest::ImageIndexEntry;
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::store::{ImageInfo, ImageStore, IndexEntry};
use crate::{ImageError, ext4, flatten};

/// Progress of a pull, for display.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullEvent {
    /// The manifest is known.
    Resolved {
        /// Full reference.
        reference: String,
        /// Manifest digest.
        digest: String,
        /// Number of layers.
        layers: usize,
        /// Compressed size of all layers.
        bytes: u64,
    },
    /// The disk for this digest exists already.
    AlreadyBuilt,
    /// A layer is available locally.
    Layer {
        /// 1-based position.
        index: usize,
        /// Number of layers.
        total: usize,
        /// Compressed size.
        bytes: u64,
        /// It came from the cache.
        cached: bool,
    },
    /// Merging layers.
    Flattening,
    /// Building the disk.
    Formatting,
}

pub(crate) async fn pull(
    store: &ImageStore,
    name: &str,
    progress: &(dyn Fn(PullEvent) + Send + Sync),
) -> Result<ImageInfo, ImageError> {
    let reference: Reference = crate::library::expand(name)
        .parse()
        .map_err(|_| ImageError::InvalidReference(name.to_owned()))?;
    let client = Client::new(ClientConfig {
        platform_resolver: Some(Box::new(linux_resolver)),
        ..crate::build::client_config(reference.resolve_registry())
    });
    let (manifest, digest, config) =
        retry(|| client.pull_manifest_and_config(&reference, &RegistryAuth::Anonymous))
            .await
            .map_err(|err| ImageError::Registry(describe(&err)))?;
    let digest_hex = sha256_hex(&digest)?;
    // Kept for `fvm build` (a base image's layers and settings) and `fvm
    // push`.
    store.keep_manifest(&digest_hex, &manifest, config.as_bytes())?;
    progress(PullEvent::Resolved {
        reference: reference.whole(),
        digest: digest.clone(),
        layers: manifest.layers.len(),
        bytes: manifest
            .layers
            .iter()
            .map(|layer| u64::try_from(layer.size).unwrap_or(0))
            .sum(),
    });

    let disks = store.disks_dir();
    tokio::fs::create_dir_all(&disks).await?;
    let disk_name = format!("{digest_hex}.{}", ext4::DISK_EXTENSION);
    let disk = disks.join(&disk_name);
    if disk.is_file() {
        progress(PullEvent::AlreadyBuilt);
    } else {
        if manifest.layers.is_empty() {
            return Err(ImageError::Unsupported(format!("{name} has no layers")));
        }
        let blobs = store.blobs_dir();
        tokio::fs::create_dir_all(&blobs).await?;
        let total = manifest.layers.len();
        let mut layers = Vec::with_capacity(total);
        for (index, layer) in manifest.layers.iter().enumerate() {
            let blob = blobs.join(sha256_hex(&layer.digest)?);
            let cached = blob.is_file() && hash_file(blob.clone()).await? == layer.digest;
            if !cached {
                download(&client, &reference, layer, &blob).await?;
            }
            progress(PullEvent::Layer {
                index: index + 1,
                total,
                bytes: u64::try_from(layer.size).unwrap_or(0),
                cached,
            });
            layers.push(blob);
        }
        build_disk(layers, &disk, progress).await?;
    }

    let size_bytes = tokio::fs::metadata(&disk).await?.len();
    store.record(
        &reference.whole(),
        IndexEntry {
            digest: digest.clone(),
            disk: disk_name,
            size_bytes,
            pulled_unix: now_unix(),
        },
    )?;
    Ok(ImageInfo {
        name: name.to_owned(),
        reference: Some(reference.whole()),
        digest: Some(digest),
        disk,
        size_bytes,
    })
}

/// Downloads a layer and checks its digest before keeping it.
async fn download(
    client: &Client,
    reference: &Reference,
    layer: &oci_client::manifest::OciDescriptor,
    blob: &Path,
) -> Result<(), ImageError> {
    let partial = blob.with_extension("partial");
    retry(|| async {
        let mut file = tokio::fs::File::create(&partial)
            .await
            .map_err(oci_client::errors::OciDistributionError::from)?;
        client.pull_blob(reference, layer, &mut file).await?;
        file.flush()
            .await
            .map_err(oci_client::errors::OciDistributionError::from)
    })
    .await
    .map_err(|err| ImageError::Registry(describe(&err)))?;
    let actual = hash_file(partial.clone()).await?;
    if actual != layer.digest {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(ImageError::Digest {
            what: format!("layer of {}", reference.whole()),
            expected: layer.digest.clone(),
            actual,
        });
    }
    tokio::fs::rename(&partial, blob).await?;
    Ok(())
}

/// Flattens the layers and formats the disk, off the async runtime.
pub(crate) async fn build_disk(
    layers: Vec<PathBuf>,
    disk: &Path,
    progress: &(dyn Fn(PullEvent) + Send + Sync),
) -> Result<(), ImageError> {
    let tar = disk.with_extension("tar.partial");
    let partial = disk.with_extension("ext4.partial");

    progress(PullEvent::Flattening);
    let tar_path = tar.clone();
    let flattened = tokio::task::spawn_blocking(move || {
        flatten::flatten(&layers, BufWriter::new(File::create(&tar_path)?))
    })
    .await
    .map_err(|err| ImageError::Tool(err.to_string()))?;
    let flattened = match flattened {
        Ok(flattened) => flattened,
        Err(err) => {
            let _ = std::fs::remove_file(&tar);
            return Err(err.into());
        }
    };

    progress(PullEvent::Formatting);
    let (tar_path, partial_path) = (tar.clone(), partial.clone());
    let formatted = tokio::task::spawn_blocking(move || {
        ext4::from_tar(&tar_path, &partial_path, flattened.entries)
    })
    .await
    .map_err(|err| ImageError::Tool(err.to_string()))?;
    let _ = std::fs::remove_file(&tar);
    formatted?;
    tokio::fs::rename(&partial, disk).await?;
    Ok(())
}

/// Picks the Linux image for this machine's architecture from a
/// multi-platform index, whatever the host OS is.
fn linux_resolver(manifests: &[ImageIndexEntry]) -> Option<String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    manifests
        .iter()
        .find(|entry| {
            entry.platform.as_ref().is_some_and(|platform| {
                platform.os.to_string() == "linux" && platform.architecture.to_string() == arch
            })
        })
        .map(|entry| entry.digest.clone())
}

/// Retries a registry request: flaky DNS and dropped connections are common
/// on laptops and in WSL, and a pull should not fail on the first hiccup.
async fn retry<T, E, F, Fut>(mut attempt: F) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    const ATTEMPTS: u32 = 3;
    let mut delay = std::time::Duration::from_millis(500);
    let mut tried = 1;
    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(err) if tried < ATTEMPTS => {
                tracing::debug!(attempt = tried, %err, "registry request failed, retrying");
                tokio::time::sleep(delay).await;
                delay *= 2;
                tried += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// An error with its whole chain of causes; HTTP client errors hide the
/// useful part (DNS, TLS, refused) in their sources.
fn describe(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn sha256_hex(digest: &str) -> Result<String, ImageError> {
    digest
        .strip_prefix("sha256:")
        .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .ok_or_else(|| ImageError::Unsupported(format!("digest `{digest}` is not sha256")))
}

/// `sha256:<hex>` of a file.
async fn hash_file(path: PathBuf) -> Result<String, ImageError> {
    tokio::task::spawn_blocking(move || {
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let read = std::io::Read::read(&mut file, &mut buf)?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
        }
        Ok::<_, std::io::Error>(format!("sha256:{}", hex::encode(hasher.finalize())))
    })
    .await
    .map_err(|err| ImageError::Tool(err.to_string()))?
    .map_err(ImageError::from)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_sha256_digests() {
        let hex = "a".repeat(64);
        assert_eq!(sha256_hex(&format!("sha256:{hex}")).ok(), Some(hex));
        assert!(sha256_hex("sha512:abc").is_err());
        assert!(sha256_hex("sha256:../../etc").is_err());
    }
}
