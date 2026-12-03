//! Making images (`fvm build`) and publishing them (`fvm push`).
//!
//! A built image is its base image plus one layer: the changes a build VM
//! made, exported by its agent as an OCI layer. Its manifest and config
//! follow the base's format (OCI or Docker), so the result pushes to any
//! registry the base came from and runs anywhere the base runs.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use oci_client::client::ClientConfig;
use oci_client::manifest::{
    IMAGE_CONFIG_MEDIA_TYPE, IMAGE_DOCKER_CONFIG_MEDIA_TYPE, IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE,
    IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE, OciDescriptor,
    OciImageManifest,
};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use sha2::{Digest, Sha256};

use crate::store::{ImageInfo, ImageStore, IndexEntry};
use crate::{ImageError, PullEvent, ext4};

/// The image a build starts from.
#[derive(Debug, Clone)]
pub struct BaseImage {
    /// Its full reference.
    pub reference: String,
    manifest: OciImageManifest,
    config: serde_json::Value,
}

impl BaseImage {
    /// `Env` of the base, as `KEY=VALUE` strings.
    pub fn env(&self) -> Vec<String> {
        self.config["config"]["Env"]
            .as_array()
            .map(|env| {
                env.iter()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `WorkingDir` of the base, when it sets one.
    pub fn workdir(&self) -> Option<String> {
        self.config["config"]["WorkingDir"]
            .as_str()
            .filter(|dir| !dir.is_empty())
            .map(str::to_owned)
    }

    /// `User` of the base, when it sets one.
    pub fn user(&self) -> Option<String> {
        self.config["config"]["User"]
            .as_str()
            .filter(|user| !user.is_empty())
            .map(str::to_owned)
    }
}

/// What an image's config asks of the processes run in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageDefaults {
    /// `Env`, as `(KEY, VALUE)`.
    pub env: Vec<(String, String)>,
    /// `WorkingDir`, when set.
    pub workdir: Option<String>,
}

/// What a build sets in the image's config.
#[derive(Debug, Clone, Default)]
pub struct ConfigChanges {
    /// The whole environment, `KEY=VALUE`.
    pub env: Vec<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub cmd: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub labels: BTreeMap<String, String>,
    /// `80/tcp`, `53/udp`, ...
    pub exposed_ports: Vec<String>,
    /// What the history says made the layer, e.g. the Dockerfile's steps.
    pub created_by: String,
}

impl ImageStore {
    /// The environment and working directory the image `name` declares;
    /// empty for images without a stored config.
    pub fn defaults(&self, name: &str) -> ImageDefaults {
        let Some((_, _, _, config)) = self.image_parts(name) else {
            return ImageDefaults::default();
        };
        let Ok(config) = serde_json::from_slice::<serde_json::Value>(&config) else {
            return ImageDefaults::default();
        };
        let base = BaseImage {
            reference: String::new(),
            manifest: OciImageManifest::default(),
            config,
        };
        ImageDefaults {
            env: base
                .env()
                .into_iter()
                .filter_map(|pair| {
                    pair.split_once('=')
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                })
                .collect(),
            workdir: base.workdir(),
        }
    }

    /// The image `name` as a base: pulled if it is not local, or not with
    /// its manifest (pulled by an older fvm).
    pub async fn base(
        &self,
        name: &str,
        progress: &(dyn Fn(PullEvent) + Send + Sync),
    ) -> Result<BaseImage, ImageError> {
        if self.image_parts(name).is_none() {
            self.pull(name, progress).await?;
        }
        let (reference, _, manifest, config) = self.image_parts(name).ok_or_else(|| {
            ImageError::Unsupported(format!(
                "{name} cannot be a base image: it has no registry manifest"
            ))
        })?;
        Ok(BaseImage {
            reference,
            manifest,
            config: serde_json::from_slice(&config)?,
        })
    }

    /// Records the image `name`: `base` plus the layer in the tar archive
    /// at `layer`, with `changes` to its config. Builds its disk.
    pub async fn commit(
        &self,
        name: &str,
        base: &BaseImage,
        layer: &Path,
        changes: &ConfigChanges,
        progress: &(dyn Fn(PullEvent) + Send + Sync),
    ) -> Result<ImageInfo, ImageError> {
        let reference =
            Self::normalize(name).ok_or_else(|| ImageError::InvalidReference(name.to_owned()))?;
        let blobs = self.blobs_dir();
        fs::create_dir_all(&blobs)?;
        fs::create_dir_all(self.manifests_dir())?;

        // The layer, compressed: its digest names the blob, the uncompressed
        // digest goes in the config.
        let (layer_digest, diff_id, layer_size) = {
            let (layer, blobs) = (layer.to_path_buf(), blobs.clone());
            tokio::task::spawn_blocking(move || compress_layer(&layer, &blobs))
                .await
                .map_err(|err| ImageError::Tool(err.to_string()))??
        };
        let docker = base.manifest.media_type.as_deref() == Some(IMAGE_MANIFEST_MEDIA_TYPE);

        let mut config = base.config.clone();
        apply_changes(&mut config, changes, &diff_id);
        let config_bytes = serde_json::to_vec(&config)?;
        let config_digest = store_blob(&blobs, &config_bytes)?;

        let mut manifest = base.manifest.clone();
        manifest.config = OciDescriptor {
            media_type: if docker {
                IMAGE_DOCKER_CONFIG_MEDIA_TYPE
            } else {
                IMAGE_CONFIG_MEDIA_TYPE
            }
            .to_owned(),
            digest: config_digest,
            size: i64::try_from(config_bytes.len()).unwrap_or(i64::MAX),
            ..Default::default()
        };
        manifest.layers.push(OciDescriptor {
            media_type: if docker {
                IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE
            } else {
                IMAGE_LAYER_GZIP_MEDIA_TYPE
            }
            .to_owned(),
            digest: layer_digest,
            size: i64::try_from(layer_size).unwrap_or(i64::MAX),
            ..Default::default()
        });
        manifest.media_type = Some(
            if docker {
                IMAGE_MANIFEST_MEDIA_TYPE
            } else {
                OCI_IMAGE_MEDIA_TYPE
            }
            .to_owned(),
        );
        manifest.annotations = None;
        let manifest_bytes = serde_json::to_vec(&manifest)?;
        let manifest_hex = hex::encode(Sha256::digest(&manifest_bytes));
        fs::write(
            self.manifests_dir().join(format!("{manifest_hex}.json")),
            &manifest_bytes,
        )?;

        let disk_name = format!("{manifest_hex}.{}", ext4::DISK_EXTENSION);
        let disk = self.disks_dir().join(&disk_name);
        fs::create_dir_all(self.disks_dir())?;
        let layers = manifest
            .layers
            .iter()
            .map(|layer| {
                layer
                    .digest
                    .strip_prefix("sha256:")
                    .map(|hex| blobs.join(hex))
                    .ok_or_else(|| {
                        ImageError::Unsupported("a layer without a sha256 digest".into())
                    })
            })
            .collect::<Result<Vec<PathBuf>, _>>()?;
        crate::pull::build_disk(layers, &disk, progress).await?;

        let size_bytes = fs::metadata(&disk)?.len();
        let digest = format!("sha256:{manifest_hex}");
        self.record(
            &reference,
            IndexEntry {
                digest: digest.clone(),
                disk: disk_name,
                size_bytes,
                pulled_unix: unix_now(),
            },
        )?;
        Ok(ImageInfo {
            name: name.to_owned(),
            reference: Some(reference),
            digest: Some(digest),
            disk,
            size_bytes,
        })
    }

    /// Uploads the image `name` to `target` (a full reference): the blobs
    /// the registry lacks, then the manifest. Returns the manifest digest.
    pub async fn push(
        &self,
        name: &str,
        target: &str,
        auth: &RegistryAuth,
    ) -> Result<String, ImageError> {
        let (_, _, manifest, _) = self
            .image_parts(name)
            .ok_or_else(|| ImageError::NotFound(name.to_owned()))?;
        let target: Reference = target
            .parse()
            .map_err(|_| ImageError::InvalidReference(target.to_owned()))?;
        let client = Client::new(client_config(target.resolve_registry()));
        client
            .store_auth_if_needed(target.resolve_registry(), auth)
            .await;
        let blobs = self.blobs_dir();
        for descriptor in manifest.layers.iter().chain(Some(&manifest.config)) {
            let present = client
                .blob_exists(&target, &descriptor.digest)
                .await
                .unwrap_or(false);
            if present {
                continue;
            }
            let hex = descriptor
                .digest
                .strip_prefix("sha256:")
                .ok_or_else(|| ImageError::Unsupported("a blob without a sha256 digest".into()))?;
            let data = tokio::fs::read(blobs.join(hex)).await.map_err(|err| {
                ImageError::Unsupported(format!(
                    "blob {} is not on this machine ({err}); pull the image again",
                    descriptor.digest
                ))
            })?;
            client
                .push_blob(&target, data, &descriptor.digest)
                .await
                .map_err(|err| ImageError::Registry(err.to_string()))?;
        }
        let body = serde_json::to_vec(&manifest)?;
        let content_type = manifest
            .media_type
            .clone()
            .unwrap_or_else(|| OCI_IMAGE_MEDIA_TYPE.to_owned());
        client
            .push_manifest_raw(
                &target,
                body.clone(),
                content_type
                    .parse()
                    .map_err(|_| ImageError::Unsupported("invalid media type".into()))?,
            )
            .await
            .map_err(|err| ImageError::Registry(err.to_string()))?;
        Ok(format!("sha256:{}", hex::encode(Sha256::digest(&body))))
    }
}

/// HTTPS, except for registries on this machine, which usually speak plain
/// HTTP (a test registry, a VM publishing port 5000).
pub(crate) fn client_config(registry: &str) -> ClientConfig {
    let host = registry.rsplit_once(':').map_or(registry, |(host, _)| host);
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    ClientConfig {
        protocol: if local {
            oci_client::client::ClientProtocol::HttpsExcept(vec![registry.to_owned()])
        } else {
            oci_client::client::ClientProtocol::Https
        },
        ..ClientConfig::default()
    }
}

/// Compresses the tar archive at `layer` into `blobs`; returns the blob's
/// digest, the archive's digest (the layer's diff id) and the blob's size.
fn compress_layer(layer: &Path, blobs: &Path) -> Result<(String, String, u64), ImageError> {
    let staged = blobs.join(format!(".layer-{}", std::process::id()));
    let result = (|| {
        let mut input = BufReader::new(File::open(layer)?);
        let output = HashingWriter::new(BufWriter::new(File::create(&staged)?));
        let mut encoder = flate2::write::GzEncoder::new(output, flate2::Compression::default());
        let mut plain = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let read = input.read(&mut buf)?;
            if read == 0 {
                break;
            }
            plain.update(&buf[..read]);
            encoder.write_all(&buf[..read])?;
        }
        let output = encoder.finish()?;
        let (hash, size, mut file) = output.finish();
        file.flush()?;
        let hex = hex::encode(hash);
        fs::rename(&staged, blobs.join(&hex))?;
        Ok::<_, io::Error>((
            format!("sha256:{hex}"),
            format!("sha256:{}", hex::encode(plain.finalize())),
            size,
        ))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    Ok(result?)
}

/// Stores `bytes` as a blob; returns its digest.
fn store_blob(blobs: &Path, bytes: &[u8]) -> Result<String, ImageError> {
    let hex = hex::encode(Sha256::digest(bytes));
    fs::write(blobs.join(&hex), bytes)?;
    Ok(format!("sha256:{hex}"))
}

/// Applies a build's settings and new layer to an image config.
fn apply_changes(config: &mut serde_json::Value, changes: &ConfigChanges, diff_id: &str) {
    use serde_json::{Value, json};
    if !config["config"].is_object() {
        config["config"] = json!({});
    }
    let settings = &mut config["config"];
    settings["Env"] = json!(changes.env);
    if let Some(dir) = &changes.workdir {
        settings["WorkingDir"] = json!(dir);
    }
    if let Some(user) = &changes.user {
        settings["User"] = json!(user);
    }
    if let Some(cmd) = &changes.cmd {
        settings["Cmd"] = json!(cmd);
    }
    if let Some(entrypoint) = &changes.entrypoint {
        settings["Entrypoint"] = json!(entrypoint);
    }
    if !changes.labels.is_empty() {
        let labels = settings["Labels"].as_object().cloned().unwrap_or_default();
        let mut labels: serde_json::Map<String, Value> = labels;
        for (key, value) in &changes.labels {
            labels.insert(key.clone(), json!(value));
        }
        settings["Labels"] = Value::Object(labels);
    }
    if !changes.exposed_ports.is_empty() {
        let mut ports = settings["ExposedPorts"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for port in &changes.exposed_ports {
            ports.insert(port.clone(), json!({}));
        }
        settings["ExposedPorts"] = Value::Object(ports);
    }
    if !config["rootfs"]["diff_ids"].is_array() {
        config["rootfs"] = json!({ "type": "layers", "diff_ids": [] });
    }
    if let Some(ids) = config["rootfs"]["diff_ids"].as_array_mut() {
        ids.push(json!(diff_id));
    }
    let created = rfc3339(unix_now());
    if !config["history"].is_array() {
        config["history"] = json!([]);
    }
    if let Some(history) = config["history"].as_array_mut() {
        history.push(json!({ "created": created, "created_by": changes.created_by }));
    }
    config["created"] = json!(created);
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// `2026-12-03T10:00:00Z` for a Unix time.
fn rfc3339(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let seconds = unix.rem_euclid(86_400);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

/// A writer that hashes and counts what passes through.
struct HashingWriter<W: Write> {
    inner: W,
    hash: Sha256,
    size: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            size: 0,
        }
    }

    fn finish(self) -> (impl AsRef<[u8]>, u64, W) {
        (self.hash.finalize(), self.size, self.inner)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hash.update(&buf[..written]);
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rfc3339_dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_796_291_549), "2026-12-03T09:52:29Z");
    }

    #[test]
    fn changes_land_in_the_config() {
        let mut config = serde_json::json!({
            "config": { "Env": ["PATH=/usr/bin"], "Labels": { "a": "1" } },
            "rootfs": { "type": "layers", "diff_ids": ["sha256:base"] },
            "history": [{ "created_by": "base" }]
        });
        let changes = ConfigChanges {
            env: vec!["PATH=/usr/bin".into(), "MODE=lab".into()],
            workdir: Some("/work".into()),
            labels: BTreeMap::from([("b".into(), "2".into())]),
            exposed_ports: vec!["80/tcp".into()],
            created_by: "fvm build".into(),
            ..ConfigChanges::default()
        };
        apply_changes(&mut config, &changes, "sha256:new");
        assert_eq!(config["config"]["Env"][1], "MODE=lab");
        assert_eq!(config["config"]["WorkingDir"], "/work");
        assert_eq!(config["config"]["Labels"]["a"], "1");
        assert_eq!(config["config"]["Labels"]["b"], "2");
        assert!(config["config"]["ExposedPorts"]["80/tcp"].is_object());
        assert_eq!(config["rootfs"]["diff_ids"][1], "sha256:new");
        assert_eq!(config["history"][1]["created_by"], "fvm build");
    }

    #[test]
    fn compressed_layers_have_both_digests() {
        let dir = std::env::temp_dir().join(format!("fvm-build-layer-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let tar = dir.join("layer.tar");
        fs::write(&tar, vec![7u8; 10_000]).expect("tar");
        let (blob, diff_id, size) = compress_layer(&tar, &dir).expect("compress");
        let stored = fs::read(dir.join(&blob["sha256:".len()..])).expect("blob");
        assert_eq!(stored.len() as u64, size);
        assert_eq!(
            blob,
            format!("sha256:{}", hex::encode(Sha256::digest(&stored)))
        );
        assert_eq!(
            diff_id,
            format!("sha256:{}", hex::encode(Sha256::digest(vec![7u8; 10_000])))
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
