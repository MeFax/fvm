//! Unpacking the tar streams `fvm cp` sends, the way `cp` and `docker cp`
//! place what they copy.
//!
//! Each stream holds one top-level entry named after the copied path. Where
//! it lands depends on the destination:
//!
//! - an existing directory, or a path ending in a separator: inside it, under
//!   its own name (the directory is created if needed);
//! - anything else: at the destination itself, replacing a file there.
//!
//! Entries that would land outside the destination (absolute paths, `..`,
//! links pointing out) are skipped: the other side is not trusted.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Unpacks `archive` at `destination`; returns how many entries it wrote.
pub fn unpack(archive: impl Read, destination: &Path) -> io::Result<u64> {
    if names_a_directory(destination) {
        fs::create_dir_all(destination)?;
        return unpack_in(archive, destination);
    }
    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;
    // Unpack next to the destination, then move the one entry into place:
    // the tar crate's checks against escaping apply as usual, and the move
    // stays on one file system.
    let staging = staging_dir(parent)?;
    let result = unpack_in(archive, &staging).and_then(|count| {
        let mut entries = fs::read_dir(&staging)?;
        match (entries.next().transpose()?, entries.next()) {
            (None, _) => Ok(0),
            (Some(entry), None) => {
                fs::rename(entry.path(), destination)?;
                Ok(count)
            }
            (Some(_), Some(_)) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the archive has more than one top-level entry",
            )),
        }
    });
    let _ = fs::remove_dir_all(&staging);
    result
}

/// Whether `path` means "into this directory".
fn names_a_directory(path: &Path) -> bool {
    path.is_dir()
        || path
            .as_os_str()
            .to_string_lossy()
            .chars()
            .last()
            .is_some_and(std::path::is_separator)
}

fn unpack_in(archive: impl Read, directory: &Path) -> io::Result<u64> {
    let mut archive = tar::Archive::new(archive);
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    let mut count = 0;
    for entry in archive.entries()? {
        if entry?.unpack_in(directory)? {
            count += 1;
        }
    }
    Ok(count)
}

/// A new, empty, hidden directory in `parent`.
fn staging_dir(parent: &Path) -> io::Result<PathBuf> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let name = format!(
            ".fvm-cp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = parent.join(name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An archive like the ones `fvm cp` sends: one file, or one directory
    /// holding a file.
    fn archive(name: &str, directory: bool) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        if directory {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            builder
                .append_data(&mut header, name, io::empty())
                .expect("append");
            let mut file = tar::Header::new_gnu();
            file.set_size(5);
            file.set_mode(0o644);
            builder
                .append_data(&mut file, format!("{name}/inner"), &b"inner"[..])
                .expect("append");
        } else {
            header.set_size(5);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, name, &b"hello"[..])
                .expect("append");
        }
        builder.into_inner().expect("finish")
    }

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fvm-archive-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn no_staging_left(dir: &Path) {
        let leftovers: Vec<_> = fs::read_dir(dir)
            .expect("list")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".fvm-cp-"))
            .collect();
        assert!(leftovers.is_empty(), "staging left behind: {leftovers:?}");
    }

    #[test]
    fn a_file_copied_to_a_new_name_takes_that_name() {
        let dir = scratch("rename");
        let target = dir.join("renamed.txt");
        assert_eq!(
            unpack(&archive("hosts", false)[..], &target).expect("unpack"),
            1
        );
        assert_eq!(fs::read(&target).expect("read"), b"hello");
        no_staging_left(&dir);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_replaces_an_existing_file() {
        let dir = scratch("replace");
        let target = dir.join("existing.txt");
        fs::write(&target, b"old").expect("write");
        unpack(&archive("hosts", false)[..], &target).expect("unpack");
        assert_eq!(fs::read(&target).expect("read"), b"hello");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_existing_directory_receives_the_entry_under_its_own_name() {
        let dir = scratch("into");
        unpack(&archive("hosts", false)[..], &dir).expect("unpack");
        assert_eq!(fs::read(dir.join("hosts")).expect("read"), b"hello");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_trailing_separator_creates_the_directory() {
        let dir = scratch("slash");
        let target = PathBuf::from(format!("{}/new/", dir.display()));
        unpack(&archive("hosts", false)[..], &target).expect("unpack");
        assert_eq!(
            fs::read(dir.join("new").join("hosts")).expect("read"),
            b"hello"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_directory_copied_to_a_new_name_takes_that_name() {
        let dir = scratch("dir-rename");
        let target = dir.join("copy");
        assert_eq!(
            unpack(&archive("etc", true)[..], &target).expect("unpack"),
            2
        );
        assert_eq!(fs::read(target.join("inner")).expect("read"), b"inner");
        no_staging_left(&dir);
        let _ = fs::remove_dir_all(dir);
    }
}
