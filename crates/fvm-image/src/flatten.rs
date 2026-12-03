//! Flattening OCI layers into one tar archive, without unpacking anything.
//!
//! Pass 1 reads every layer's headers and decides which layer owns each path
//! in the final tree, applying whiteouts (`.wh.<name>` deletes a path,
//! `.wh..wh..opq` hides everything a directory had in lower layers).
//!
//! Pass 2 writes the owners' entries, in layer order. A directory is
//! written the first time it appears, with its final metadata, so its
//! children never come before it. Hard links are written last, once their
//! targets exist.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use tar::{Archive, Builder, EntryType, Header};

const WHITEOUT: &str = ".wh.";
const OPAQUE: &str = ".wh..wh..opq";
const XATTR_PREFIX: &str = "SCHILY.xattr.";

/// What the flattened archive holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flattened {
    /// Entries written.
    pub entries: u64,
}

/// Which layer provides a path, and a directory's final metadata.
#[derive(Debug)]
struct Owner {
    layer: usize,
    dir: Option<DirMeta>,
}

#[derive(Debug, Clone)]
struct DirMeta {
    header: Header,
    xattrs: Vec<(String, Vec<u8>)>,
}

/// Flattens `layers` (bottom first; gzip, zstd or plain tar) into `out`.
pub fn flatten(layers: &[PathBuf], out: impl Write) -> io::Result<Flattened> {
    let owners = owners(layers)?;
    write(layers, &owners, out)
}

fn owners(layers: &[PathBuf]) -> io::Result<BTreeMap<String, Owner>> {
    let mut owners = BTreeMap::new();
    for (layer, path) in layers.iter().enumerate() {
        let mut archive = Archive::new(open_layer(path)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let Some(path) = normalize(&entry.path()?) else {
                continue;
            };
            let (parent, name) = split(&path);
            if name == OPAQUE {
                remove_below(&mut owners, &format!("{parent}/"), layer, parent.is_empty());
                continue;
            }
            if let Some(hidden) = name.strip_prefix(WHITEOUT) {
                let hidden = join(parent, hidden);
                owners.remove(&hidden);
                remove_below(&mut owners, &format!("{hidden}/"), layer, false);
                continue;
            }
            let is_dir = entry.header().entry_type().is_dir();
            if !is_dir {
                // A file replacing a directory replaces its contents too.
                remove_below(&mut owners, &format!("{path}/"), layer, false);
            }
            let dir = if is_dir {
                Some(DirMeta {
                    header: entry.header().clone(),
                    xattrs: xattrs(&mut entry)?,
                })
            } else {
                None
            };
            owners.insert(path, Owner { layer, dir });
        }
    }
    Ok(owners)
}

fn write(
    layers: &[PathBuf],
    owners: &BTreeMap<String, Owner>,
    out: impl Write,
) -> io::Result<Flattened> {
    let mut builder = Builder::new(out);
    builder.follow_symlinks(false);
    builder.sparse(false);
    let mut emitted_dirs = HashSet::new();
    let mut hard_links = Vec::new();
    let mut entries = 0;

    for (layer, path) in layers.iter().enumerate() {
        let mut archive = Archive::new(open_layer(path)?);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let Some(path) = normalize(&entry.path()?) else {
                continue;
            };
            let Some(owner) = owners.get(&path) else {
                continue;
            };
            let entry_type = entry.header().entry_type();

            if entry_type.is_dir() {
                if let Some(meta) = &owner.dir
                    && emitted_dirs.insert(path.clone())
                {
                    append_xattrs(&mut builder, &meta.xattrs)?;
                    let mut header = meta.header.clone();
                    builder.append_data(&mut header, &path, io::empty())?;
                    entries += 1;
                }
                continue;
            }
            if owner.layer != layer {
                continue;
            }
            let mut header = entry.header().clone();
            if entry_type == EntryType::Link {
                let target = entry
                    .link_name()?
                    .and_then(|target| normalize(&target))
                    .ok_or_else(|| io::Error::other(format!("hard link {path} has no target")))?;
                hard_links.push((header, path, target));
                continue;
            }
            append_xattrs(&mut builder, &xattrs(&mut entry)?)?;
            if entry_type == EntryType::GNUSparse {
                // Reading expands the holes; write a plain file of that
                // size, or the header would describe other data.
                header.set_entry_type(EntryType::Regular);
                header.set_size(entry.size());
            }
            if entry_type == EntryType::Symlink {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| io::Error::other(format!("symlink {path} has no target")))?
                    .into_owned();
                builder.append_link(&mut header, &path, target)?;
            } else {
                builder.append_data(&mut header, &path, &mut entry)?;
            }
            entries += 1;
        }
    }
    for (mut header, path, target) in hard_links {
        if owners.contains_key(&target) {
            builder.append_link(&mut header, &path, &target)?;
            entries += 1;
        }
    }
    builder.into_inner()?.flush()?;
    Ok(Flattened { entries })
}

/// Opens a layer, detecting gzip and zstd by their magic bytes.
fn open_layer(path: &Path) -> io::Result<Box<dyn Read>> {
    let mut file = BufReader::new(File::open(path)?);
    let mut magic = [0u8; 4];
    let read = file.read(&mut magic)?;
    let file = io::Cursor::new(magic[..read].to_vec()).chain(file);
    Ok(match magic {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::GzDecoder::new(file)),
        [0x28, 0xb5, 0x2f, 0xfd] => Box::new(zstd::Decoder::new(file)?),
        _ => Box::new(file),
    })
}

/// `./usr/bin/` → `usr/bin`; the root itself → `None`.
fn normalize(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let trimmed = text
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    (!trimmed.is_empty() && trimmed != ".").then(|| trimmed.to_owned())
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// Removes owners under `prefix` that come from layers below `layer`.
/// `everything` treats the whole tree as the prefix (an opaque root).
fn remove_below(
    owners: &mut BTreeMap<String, Owner>,
    prefix: &str,
    layer: usize,
    everything: bool,
) {
    let doomed: Vec<String> = if everything {
        owners
            .iter()
            .filter(|(_, owner)| owner.layer < layer)
            .map(|(path, _)| path.clone())
            .collect()
    } else {
        owners
            .range(prefix.to_owned()..)
            .take_while(|(path, _)| path.starts_with(prefix))
            .filter(|(_, owner)| owner.layer < layer)
            .map(|(path, _)| path.clone())
            .collect()
    };
    for path in doomed {
        owners.remove(&path);
    }
}

/// Extended attributes recorded as PAX `SCHILY.xattr.*` records, e.g. file
/// capabilities that let `ping` work without setuid.
fn xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<Vec<(String, Vec<u8>)>> {
    let Some(extensions) = entry.pax_extensions()? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for extension in extensions {
        let extension = extension?;
        if let Ok(key) = extension.key()
            && key.starts_with(XATTR_PREFIX)
        {
            found.push((key.to_owned(), extension.value_bytes().to_vec()));
        }
    }
    Ok(found)
}

fn append_xattrs<W: Write>(
    builder: &mut Builder<W>,
    xattrs: &[(String, Vec<u8>)],
) -> io::Result<()> {
    if xattrs.is_empty() {
        return Ok(());
    }
    builder.append_pax_extensions(
        xattrs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_slice())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a plain tar layer from (path, content) pairs; a path ending in
    /// `/` is a directory, `None` content too.
    fn layer(dir: &Path, name: &str, entries: &[(&str, Option<&str>)]) -> PathBuf {
        let path = dir.join(name);
        let mut builder = Builder::new(File::create(&path).expect("create layer"));
        for (entry_path, content) in entries {
            let mut header = Header::new_gnu();
            header.set_mode(0o755);
            match content {
                Some(content) => {
                    header.set_entry_type(EntryType::Regular);
                    header.set_size(content.len() as u64);
                    builder
                        .append_data(&mut header, entry_path, content.as_bytes())
                        .expect("file");
                }
                None => {
                    header.set_entry_type(EntryType::Directory);
                    header.set_size(0);
                    builder
                        .append_data(&mut header, entry_path, io::empty())
                        .expect("dir");
                }
            }
        }
        builder
            .into_inner()
            .expect("finish")
            .flush()
            .expect("flush");
        path
    }

    fn listing(archive: &[u8]) -> Vec<(String, String)> {
        let mut archive = Archive::new(archive);
        archive
            .entries()
            .expect("entries")
            .map(|entry| {
                let mut entry = entry.expect("entry");
                let path = entry.path().expect("path").to_string_lossy().into_owned();
                let mut content = String::new();
                entry.read_to_string(&mut content).expect("read");
                (path, content)
            })
            .collect()
    }

    #[test]
    fn applies_overrides_and_whiteouts() {
        let dir = std::env::temp_dir().join(format!("fvm-flatten-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let base = layer(
            &dir,
            "base.tar",
            &[
                ("etc/", None),
                ("etc/motd", Some("old motd")),
                ("etc/keep", Some("keep")),
                ("var/", None),
                ("var/cache/", None),
                ("var/cache/a", Some("cached")),
                ("opt/", None),
                ("opt/gone", Some("x")),
            ],
        );
        let top = layer(
            &dir,
            "top.tar",
            &[
                ("etc/", None),
                ("etc/motd", Some("new motd")),
                ("etc/.wh.keep", Some("")),
                ("var/cache/", None),
                ("var/cache/.wh..wh..opq", Some("")),
                ("var/cache/b", Some("fresh")),
                (".wh.opt", Some("")),
            ],
        );

        let mut out = Vec::new();
        let flattened = flatten(&[base, top], &mut out).expect("flatten");
        let files = listing(&out);
        let paths: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();

        assert_eq!(flattened.entries as usize, files.len());
        assert!(files.contains(&("etc/motd".to_owned(), "new motd".to_owned())));
        assert!(!paths.contains(&"etc/keep"), "whiteout removes the file");
        assert!(
            !paths.contains(&"var/cache/a"),
            "opaque directory hides lower entries"
        );
        assert!(paths.contains(&"var/cache/b"));
        assert!(
            !paths.iter().any(|path| path.starts_with("opt")),
            "whited-out directory is gone"
        );
        assert!(
            !paths.iter().any(|path| path.contains(".wh.")),
            "markers are not copied"
        );
        let etc = paths.iter().position(|path| *path == "etc").expect("etc");
        let motd = paths
            .iter()
            .position(|path| *path == "etc/motd")
            .expect("motd");
        assert!(etc < motd, "directories come before their children");

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// Layers written with GNU sparse entries (as tar does for files with
    /// holes) flatten into plain files, and nothing after them is lost.
    #[cfg(unix)]
    #[test]
    fn sparse_entries_become_plain_files() {
        use std::os::unix::fs::FileExt;
        let dir = std::env::temp_dir().join(format!("fvm-flatten-sparse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let holes = dir.join("holes");
        let file = File::create(&holes).expect("file");
        file.set_len(1 << 20).expect("sparse");
        file.write_all_at(b"end", (1 << 20) - 3).expect("write");
        let after = dir.join("after");
        std::fs::write(&after, b"after").expect("after");

        let layer = dir.join("layer.tar");
        let mut builder = Builder::new(File::create(&layer).expect("layer"));
        builder.sparse(true);
        builder
            .append_path_with_name(&holes, "holes")
            .expect("holes");
        builder
            .append_path_with_name(&after, "after")
            .expect("after");
        builder
            .into_inner()
            .expect("finish")
            .flush()
            .expect("flush");

        let mut out = Vec::new();
        flatten(&[layer], &mut out).expect("flatten");
        let mut archive = Archive::new(&out[..]);
        let mut seen = Vec::new();
        for entry in archive.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let mut data = Vec::new();
            entry.read_to_end(&mut data).expect("read");
            seen.push((
                entry.path().expect("path").display().to_string(),
                entry.header().entry_type(),
                data.len(),
            ));
        }
        assert!(
            seen.contains(&("holes".into(), EntryType::Regular, 1 << 20)),
            "{seen:?}"
        );
        assert!(
            seen.contains(&("after".into(), EntryType::Regular, 5)),
            "{seen:?}"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(
            normalize(Path::new("./usr/bin/")),
            Some("usr/bin".to_owned())
        );
        assert_eq!(normalize(Path::new("/etc")), Some("etc".to_owned()));
        assert_eq!(normalize(Path::new("./")), None);
    }
}
