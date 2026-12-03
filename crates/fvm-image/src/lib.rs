//! fvm's image store.
//!
//! Images come from any OCI registry (Docker Hub, ghcr.io, ...). Layers are
//! cached by digest, flattened into one tar archive and turned into a
//! read-only ext4 disk the VM boots from; the agent in the initramfs provides
//! init, so plain container images boot as VMs.
//!
//! Layout under the images directory:
//!
//! ```text
//! index.json             reference -> manifest digest and disk
//! blobs/sha256/<hex>     compressed layers, verified
//! disks/<hex>.ext4       one disk per manifest digest
//! <name>.ext4            development images built by `cargo xtask image`
//! ```

mod build;
pub mod ext4;
pub mod flatten;
pub mod library;
mod pull;
mod search;
mod store;

use thiserror::Error;

pub use crate::build::{BaseImage, ConfigChanges, ImageDefaults};
pub use crate::pull::PullEvent;
pub use crate::search::{SearchResult, search};
pub use crate::store::{ImageInfo, ImageStore};
pub use oci_client::secrets::RegistryAuth;

/// Whether `name` parses as an image reference.
pub fn is_valid_reference(name: &str) -> bool {
    name.parse::<oci_client::Reference>().is_ok()
}

/// Image store failure.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ImageError {
    /// The name is not an image reference.
    #[error("invalid image reference `{0}`")]
    InvalidReference(String),
    /// The registry refused or failed.
    #[error("registry error: {0}")]
    Registry(String),
    /// Downloaded content does not match its digest.
    #[error("digest mismatch for {what}: expected {expected}, got {actual}")]
    Digest {
        /// What was downloaded.
        what: String,
        /// Digest the manifest promised.
        expected: String,
        /// Digest of the received bytes.
        actual: String,
    },
    /// The image has no layer usable here.
    #[error("unsupported image: {0}")]
    Unsupported(String),
    /// A host tool failed or is missing.
    #[error("{0}")]
    Tool(String),
    /// No local image has this name.
    #[error("there is no local image named `{0}`")]
    NotFound(String),
    /// Any other I/O failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The index could not be read or written.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
