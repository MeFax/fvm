//! File-level RPCs: what changed (`Diff`), and copying in and out (`CopyIn`,
//! `CopyOut`) as tar streams.

use std::ffi::CString;
use std::fs::{self, Metadata};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use fvm_proto::agent::v1::{Chunk, DiffEntry, diff_entry::Kind};
use fvm_transport::blocking::{ChannelReader, ChannelWriter};
use tokio::sync::mpsc;
use tonic::Status;

/// Overlay layers, as mounted by `init`.
const LOWER: &str = "/run/fvm/lower";
const UPPER: &str = "/run/fvm/rw/upper";

/// Bytes per streamed chunk.
const CHUNK: usize = 64 * 1024;
/// Chunks queued between the blocking tar code and the gRPC stream.
const QUEUE: usize = 8;

/// Files the agent itself writes at boot, with the size and mtime they had
/// right after. `Diff` reports them only if something changed them later.
static OWN_FILES: Mutex<Vec<(PathBuf, u64, i64)>> = Mutex::new(Vec::new());

/// Records the agent's own writes: by `init` at boot, and again after a
/// restore from a template renames the host.
pub(crate) fn remember_own_files(paths: &[&str]) {
    let state = paths
        .iter()
        .filter_map(|path| {
            let meta = fs::symlink_metadata(path).ok()?;
            Some((
                PathBuf::from(path),
                meta.len(),
                meta.mtime_nsec() + meta.mtime() * 1_000_000_000,
            ))
        })
        .collect();
    *OWN_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
}

fn is_untouched_own_file(path: &Path, meta: &Metadata) -> bool {
    OWN_FILES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|(own_path, len, mtime)| {
            own_path == path
                && *len == meta.len()
                && *mtime == meta.mtime_nsec() + meta.mtime() * 1_000_000_000
        })
}

/// Lists the changes in the upper layer, sorted by path.
pub(crate) fn diff() -> Result<Vec<DiffEntry>, Status> {
    let upper = Path::new(UPPER);
    if !upper.is_dir() {
        return Err(Status::failed_precondition(
            "the root file system is not an overlay",
        ));
    }
    let mut entries = Vec::new();
    walk(upper, Path::new("/"), &mut entries).map_err(|err| Status::internal(err.to_string()))?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn walk(dir: &Path, guest_dir: &Path, out: &mut Vec<DiffEntry>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        let guest_path = guest_dir.join(entry.file_name());
        let in_image = Path::new(LOWER).join(guest_path.strip_prefix("/").unwrap_or(&guest_path));
        let in_image = fs::symlink_metadata(in_image).is_ok();
        let path = guest_path.to_string_lossy().into_owned();

        // Overlayfs marks deletions with a 0:0 character device.
        if meta.file_type().is_char_device() && meta.rdev() == 0 {
            out.push(DiffEntry {
                kind: Kind::Deleted.into(),
                path,
                is_dir: false,
                size: 0,
            });
            continue;
        }
        if meta.is_dir() {
            // A directory from the image that only holds changes is not a
            // change itself, unless it was replaced wholesale (opaque).
            if !in_image || is_opaque(&entry.path()) {
                let kind = if in_image {
                    Kind::Modified
                } else {
                    Kind::Added
                };
                out.push(DiffEntry {
                    kind: kind.into(),
                    path,
                    is_dir: true,
                    size: 0,
                });
            }
            walk(&entry.path(), &guest_path, out)?;
            continue;
        }
        if is_untouched_own_file(&guest_path, &meta) {
            continue;
        }
        let kind = if in_image {
            Kind::Modified
        } else {
            Kind::Added
        };
        out.push(DiffEntry {
            kind: kind.into(),
            path,
            is_dir: false,
            size: meta.len(),
        });
    }
    Ok(())
}

fn is_opaque(path: &Path) -> bool {
    let (Ok(path), Ok(name)) = (
        CString::new(path.as_os_str().as_bytes()),
        CString::new("trusted.overlay.opaque"),
    ) else {
        return false;
    };
    let mut value = [0u8; 1];
    // SAFETY: valid NUL-terminated strings and a buffer of the stated size.
    let len = unsafe {
        libc::lgetxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    len == 1 && value[0] == b'y'
}

/// Streams the upper layer as an OCI layer: changed files as they are,
/// deletions as `.wh.NAME`, replaced directories with `.wh..wh..opq`. The
/// agent's own untouched boot-time files stay out, so a build does not bake
/// in its VM's hostname or resolver.
pub(crate) fn export_changes() -> Result<mpsc::Receiver<Result<Chunk, Status>>, Status> {
    let upper = Path::new(UPPER);
    if !upper.is_dir() {
        return Err(Status::failed_precondition(
            "the root file system is not an overlay",
        ));
    }
    let (tx, rx) = mpsc::channel(QUEUE);
    tokio::task::spawn_blocking(move || {
        let writer = ChannelWriter::new(tx.clone(), CHUNK, |data| Ok(Chunk { data }));
        let mut builder = tar::Builder::new(writer);
        builder.follow_symlinks(false);
        // Plain entries only: GNU sparse ones are not something every
        // registry client reads, and tar's guess at holes, from allocated
        // blocks, takes data not written back yet for holes.
        builder.sparse(false);
        let result = export_dir(&mut builder, Path::new(UPPER), Path::new(""))
            .and_then(|()| builder.into_inner())
            .and_then(|mut writer| writer.flush());
        if let Err(err) = result {
            let _ = tx.blocking_send(Err(Status::internal(format!("export failed: {err}"))));
        }
    });
    Ok(rx)
}

fn export_dir<W: Write>(builder: &mut tar::Builder<W>, dir: &Path, rel: &Path) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let rel_path = rel.join(&name);
        let meta = fs::symlink_metadata(&path)?;
        let file_type = meta.file_type();
        if file_type.is_char_device() && meta.rdev() == 0 {
            let mut whiteout = Vec::from(b".wh.".as_slice());
            whiteout.extend_from_slice(name.as_bytes());
            let target = rel.join(std::ffi::OsStr::from_bytes(&whiteout));
            append_empty(builder, &target)?;
            continue;
        }
        if file_type.is_socket() {
            continue;
        }
        if !file_type.is_dir() && is_untouched_own_file(&Path::new("/").join(&rel_path), &meta) {
            continue;
        }
        builder.append_path_with_name(&path, &rel_path)?;
        if file_type.is_dir() {
            if is_opaque(&path) {
                append_empty(builder, &rel_path.join(".wh..wh..opq"))?;
            }
            export_dir(builder, &path, &rel_path)?;
        }
    }
    Ok(())
}

/// An empty regular file: how OCI layers spell whiteouts.
fn append_empty<W: Write>(builder: &mut tar::Builder<W>, path: &Path) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(0);
    header.set_mode(0o644);
    builder.append_data(&mut header, path, io::empty())
}

/// Streams a tar archive of `path`. The archive holds one top-level entry
/// named after the path's last component.
pub(crate) fn copy_out(path: &str) -> Result<mpsc::Receiver<Result<Chunk, Status>>, Status> {
    let requested = absolute_guest_path(path)?;
    let name = requested
        .file_name()
        .map_or_else(|| PathBuf::from("root"), PathBuf::from);
    // The path the user named is followed if it is a symlink (they want its
    // content); symlinks inside a copied directory stay links.
    let path = fs::canonicalize(&requested)
        .map_err(|err| Status::not_found(format!("{}: {err}", requested.display())))?;
    let meta = fs::metadata(&path)
        .map_err(|err| Status::not_found(format!("{}: {err}", requested.display())))?;

    let (tx, rx) = mpsc::channel(QUEUE);
    tokio::task::spawn_blocking(move || {
        let writer = ChannelWriter::new(tx.clone(), CHUNK, |data| Ok(Chunk { data }));
        let mut builder = tar::Builder::new(writer);
        builder.follow_symlinks(false);
        // tar guesses holes from allocated blocks, which file systems report
        // as 0 for data not written back yet: it would send zeros.
        builder.sparse(false);
        let result = if meta.is_dir() {
            builder.append_dir_all(&name, &path)
        } else {
            builder.append_path_with_name(&path, &name)
        }
        .and_then(|()| builder.into_inner())
        .and_then(|mut writer| writer.flush());
        if let Err(err) = result {
            let _ = tx.blocking_send(Err(Status::internal(format!("archiving failed: {err}"))));
        }
    });
    Ok(rx)
}

/// Unpacks a tar stream at `destination`, as `cp` would place it (see
/// [`fvm_transport::archive`]).
pub(crate) async fn copy_in(
    destination: &str,
    chunks: mpsc::Receiver<Vec<u8>>,
) -> Result<u64, Status> {
    let destination = absolute_guest_path(destination)?;
    let task = tokio::task::spawn_blocking(move || {
        fvm_transport::archive::unpack(ChannelReader::new(chunks), &destination)
            .map_err(|err| format!("{}: {err}", destination.display()))
    });
    task.await
        .map_err(|err| Status::internal(err.to_string()))?
        .map_err(|err| Status::invalid_argument(format!("unpacking failed: {err}")))
}

fn absolute_guest_path(path: &str) -> Result<PathBuf, Status> {
    let path = Path::new(path);
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(Status::invalid_argument(
            "guest paths must be absolute, without `..`",
        ));
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_paths_must_be_absolute_and_plain() {
        assert!(absolute_guest_path("/etc/hosts").is_ok());
        assert!(absolute_guest_path("etc/hosts").is_err());
        assert!(absolute_guest_path("/etc/../root").is_err());
    }
}
