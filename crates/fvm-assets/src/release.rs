//! fvm's own releases on GitHub, for `fvm update`.
//!
//! A release carries one binary per platform, named
//! `fvm-<version>-<arch>-<os>[.exe]`, and a `SHA256SUMS` file listing them.
//! Release metadata comes from the GitHub API, which needs no token for a
//! public repository; `GITHUB_TOKEN` or `GH_TOKEN`, when set, is sent to
//! api.github.com only, which also lets a private repository's releases
//! through.

use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{AssetError, describe};

/// The GitHub API.
const GITHUB_API: &str = "https://api.github.com";
/// The name of the checksum file in every release.
pub const CHECKSUMS: &str = "SHA256SUMS";

/// One published release.
#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    /// Its tag, e.g. `v0.2.0`.
    pub tag_name: String,
    /// Files attached to it.
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// A file attached to a release.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    /// File name.
    pub name: String,
    /// API URL; serves the bytes when asked for `application/octet-stream`.
    pub url: String,
    /// Public download URL.
    pub browser_download_url: String,
}

impl Release {
    /// The version, without the tag's `v`.
    pub fn version(&self) -> &str {
        self.tag_name.trim_start_matches('v')
    }

    /// The asset called `name`.
    pub fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

/// Where releases come from.
#[derive(Debug, Clone)]
pub struct Releases {
    /// API URL of the repository, e.g. `https://api.github.com/repos/o/r`.
    base: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl Releases {
    /// The releases of `repository` (`owner/name`). `override_base`, when
    /// given, replaces the repository's API URL, e.g. to test against a
    /// local server or a mirror; the token is never sent there.
    pub fn new(repository: &str, override_base: Option<String>) -> Result<Self, AssetError> {
        let base = override_base
            .unwrap_or_else(|| format!("{GITHUB_API}/repos/{repository}"))
            .trim_end_matches('/')
            .to_owned();
        let token = if base.starts_with(&format!("{GITHUB_API}/")) {
            ["GITHUB_TOKEN", "GH_TOKEN"]
                .iter()
                .find_map(|name| std::env::var(name).ok().filter(|token| !token.is_empty()))
        } else {
            None
        };
        let client = reqwest::Client::builder()
            .user_agent(concat!("fvm/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| AssetError::Download {
                url: base.clone(),
                message: describe(&err),
            })?;
        Ok(Self {
            base,
            token,
            client,
        })
    }

    /// The newest release.
    pub async fn latest(&self) -> Result<Release, AssetError> {
        self.release(&format!("{}/releases/latest", self.base))
            .await
    }

    /// The release of `version` (`1.2.3` or `v1.2.3`).
    pub async fn tagged(&self, version: &str) -> Result<Release, AssetError> {
        let tag = format!("v{}", version.trim_start_matches('v'));
        self.release(&format!("{}/releases/tags/{tag}", self.base))
            .await
    }

    async fn release(&self, url: &str) -> Result<Release, AssetError> {
        let bytes = self
            .get(url, "application/vnd.github+json")
            .await?
            .bytes()
            .await
            .map_err(|err| download_error(url, &err))?;
        serde_json::from_slice(&bytes).map_err(|err| AssetError::Download {
            url: url.to_owned(),
            message: format!("unexpected answer: {err}"),
        })
    }

    /// The text of a small asset, such as the checksum file.
    pub async fn text(&self, asset: &ReleaseAsset) -> Result<String, AssetError> {
        let url = self.asset_url(asset);
        self.get(url, "application/octet-stream")
            .await?
            .text()
            .await
            .map_err(|err| download_error(url, &err))
    }

    /// Downloads `asset` to `dest`, keeping it only if its SHA-256 is
    /// `sha256`.
    pub async fn download(
        &self,
        asset: &ReleaseAsset,
        sha256: &str,
        dest: &Path,
    ) -> Result<(), AssetError> {
        let url = self.asset_url(asset);
        let mut response = self.get(url, "application/octet-stream").await?;
        let mut file = tokio::fs::File::create(dest).await?;
        let mut hasher = Sha256::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| download_error(url, &err))?
        {
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        drop(file);
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(sha256) {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(AssetError::Checksum {
                url: url.to_owned(),
                expected: sha256.to_owned(),
                actual,
            });
        }
        Ok(())
    }

    /// Private repositories serve assets through the API only.
    fn asset_url<'a>(&self, asset: &'a ReleaseAsset) -> &'a str {
        if self.token.is_some() {
            &asset.url
        } else {
            &asset.browser_download_url
        }
    }

    async fn get(&self, url: &str, accept: &str) -> Result<reqwest::Response, AssetError> {
        let mut request = self.client.get(url).header("Accept", accept);
        if let Some(token) = &self.token
            && url.starts_with(GITHUB_API)
        {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|err| download_error(url, &err))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(AssetError::Download {
                url: url.to_owned(),
                message: "not found: no such release, or the repository is private \
                          (set GITHUB_TOKEN to reach it)"
                    .to_owned(),
            });
        }
        response
            .error_for_status()
            .map_err(|err| download_error(url, &err))
    }
}

/// The digest `checksums` (in `sha256sum` format) lists for `name`.
pub fn checksum_for(checksums: &str, name: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let (digest, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && digest.len() == 64).then(|| digest.to_ascii_lowercase())
    })
}

/// Whether version `candidate` is newer than `current`; both
/// `MAJOR.MINOR.PATCH`, optionally with a `-pre` suffix, which sorts before
/// the release it precedes.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn parse(version: &str) -> Option<([u64; 3], Option<&str>)> {
        let version = version.trim_start_matches('v');
        let (core, pre) = match version.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (version, None),
        };
        let mut parts = core.split('.').map(str::parse::<u64>);
        let numbers = [
            parts.next()?.ok()?,
            parts.next()?.ok()?,
            parts.next()?.ok()?,
        ];
        parts.next().is_none().then_some((numbers, pre))
    }
    match (parse(candidate), parse(current)) {
        (Some((a, a_pre)), Some((b, b_pre))) => match a.cmp(&b) {
            std::cmp::Ordering::Equal => match (a_pre, b_pre) {
                (None, Some(_)) => true,
                (Some(a), Some(b)) => a > b,
                _ => false,
            },
            order => order.is_gt(),
        },
        _ => false,
    }
}

/// The name of this platform's binary in a release of `version`.
pub fn binary_name(name: &str, version: &str) -> String {
    let os = if cfg!(windows) { "windows" } else { "linux" };
    let extension = if cfg!(windows) { ".exe" } else { "" };
    format!(
        "{name}-{version}-{}-{os}{extension}",
        std::env::consts::ARCH
    )
}

fn download_error(url: &str, err: &reqwest::Error) -> AssetError {
    AssetError::Download {
        url: url.to_owned(),
        message: describe(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_checksums_by_name() {
        let sums = "\
aaaa000000000000000000000000000000000000000000000000000000000001  fvm-1.0.0-x86_64-linux
BBBB000000000000000000000000000000000000000000000000000000000002 *fvm-1.0.0-x86_64-windows.exe
";
        assert_eq!(
            checksum_for(sums, "fvm-1.0.0-x86_64-linux").as_deref(),
            Some("aaaa000000000000000000000000000000000000000000000000000000000001")
        );
        assert_eq!(
            checksum_for(sums, "fvm-1.0.0-x86_64-windows.exe").as_deref(),
            Some("bbbb000000000000000000000000000000000000000000000000000000000002")
        );
        assert_eq!(checksum_for(sums, "fvm-1.0.0"), None);
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.0.2", "0.0.1"));
        assert!(is_newer("v0.1.0", "0.0.9"));
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(is_newer("1.0.0-rc.2", "1.0.0-rc.1"));
        assert!(!is_newer("0.0.1", "0.0.1"));
        assert!(!is_newer("0.0.1", "0.1.0"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer("nonsense", "0.0.1"));
        assert!(!is_newer("1.0", "0.9.0"));
    }

    #[test]
    fn names_this_platforms_binary() {
        let name = binary_name("fvm", "1.2.3");
        assert!(name.starts_with("fvm-1.2.3-"), "{name}");
        assert_eq!(name.ends_with(".exe"), cfg!(windows));
    }

    #[test]
    fn sends_the_token_to_github_only() {
        let elsewhere = Releases::new("o/r", Some("http://127.0.0.1:1/".into())).expect("client");
        assert_eq!(elsewhere.base, "http://127.0.0.1:1");
        assert!(elsewhere.token.is_none());
    }
}
