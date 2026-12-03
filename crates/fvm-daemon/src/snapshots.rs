//! Snapshots of a VM's writable disk, kept next to it as
//! `snapshots/<name>/` with the disk copy and a small record.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use fvm_proto::daemon::v1 as api;
use serde::{Deserialize, Serialize};

use crate::boot::RW_DISK;

const DIR: &str = "snapshots";
const RECORD: &str = "snapshot.json";

/// What a snapshot records besides its disk.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Meta {
    pub(crate) created_unix: i64,
    /// The VM's disk size when the snapshot was taken.
    pub(crate) disk_bytes: u64,
}

/// The directory of snapshot `name` of the VM in `vm_dir`.
pub(crate) fn dir(vm_dir: &Path, name: &str) -> PathBuf {
    vm_dir.join(DIR).join(name)
}

/// The disk copy inside a snapshot directory.
pub(crate) fn disk(dir: &Path) -> PathBuf {
    dir.join(RW_DISK)
}

pub(crate) fn write_meta(dir: &Path, meta: &Meta) -> io::Result<()> {
    fs::write(
        dir.join(RECORD),
        serde_json::to_vec_pretty(meta).map_err(io::Error::other)?,
    )
}

pub(crate) fn read_meta(dir: &Path) -> io::Result<Meta> {
    serde_json::from_slice(&fs::read(dir.join(RECORD))?).map_err(io::Error::other)
}

/// The API view of one snapshot.
pub(crate) fn describe(name: &str, dir: &Path, meta: &Meta) -> api::Snapshot {
    api::Snapshot {
        name: name.to_owned(),
        created_unix: meta.created_unix,
        disk_bytes: meta.disk_bytes,
        stored_bytes: stored_bytes(&disk(dir)),
    }
}

/// Every snapshot of the VM in `vm_dir`, oldest first.
pub(crate) fn list(vm_dir: &Path) -> Vec<api::Snapshot> {
    let Ok(entries) = fs::read_dir(vm_dir.join(DIR)) else {
        return Vec::new();
    };
    let mut snapshots: Vec<api::Snapshot> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let meta = read_meta(&entry.path()).ok()?;
            Some(describe(&name, &entry.path(), &meta))
        })
        .collect();
    snapshots.sort_by(|a, b| {
        a.created_unix
            .cmp(&b.created_unix)
            .then(a.name.cmp(&b.name))
    });
    snapshots
}

/// Space a file takes, not its apparent size: disks are sparse on Linux.
fn stored_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::metadata(path) else {
        return 0;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_what_was_written() {
        let vm = std::env::temp_dir().join(format!("fvm-snapshots-{}", std::process::id()));
        for (name, created) in [("later", 20), ("clean", 10)] {
            let dir = dir(&vm, name);
            fs::create_dir_all(&dir).expect("dir");
            fs::write(disk(&dir), b"disk").expect("disk");
            write_meta(
                &dir,
                &Meta {
                    created_unix: created,
                    disk_bytes: 8 << 30,
                },
            )
            .expect("meta");
        }
        let names: Vec<String> = list(&vm).into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["clean", "later"]);
        fs::remove_dir_all(&vm).expect("cleanup");
    }
}
