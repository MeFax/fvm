//! VM records on disk: one `vm.json` per VM directory.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::record::VmRecord;

const RECORD: &str = "vm.json";

/// Reads and writes VM records under the VMs directory.
#[derive(Debug, Clone)]
pub(crate) struct Store {
    dir: PathBuf,
}

impl Store {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Every readable record. Unreadable ones are logged and skipped, so one
    /// corrupt file does not take every VM down with it.
    pub(crate) fn load_all(&self) -> Vec<VmRecord> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path().join(RECORD);
                let text = fs::read_to_string(&path).ok()?;
                match serde_json::from_str(&text) {
                    Ok(record) => Some(record),
                    Err(err) => {
                        tracing::warn!(path = %path.display(), %err, "skipping unreadable VM record");
                        None
                    }
                }
            })
            .collect()
    }

    /// Writes a record atomically: a crash leaves the old or the new file,
    /// never half of one.
    pub(crate) fn save(&self, record: &VmRecord) -> io::Result<()> {
        let dir = self.dir.join(&record.id);
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("{RECORD}.tmp"));
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(record).map_err(io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(tmp, dir.join(RECORD))
    }

    /// Deletes a VM's directory: record, logs and disk.
    pub(crate) fn remove(&self, id: &str) -> io::Result<()> {
        match fs::remove_dir_all(self.dir.join(id)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }

    pub(crate) fn vm_dir(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }
}

/// Removes a directory tree, ignoring a missing one.
pub(crate) fn remove_dir(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %path.display(), %err, "cannot remove directory");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::record::{Network, Restart, Spec, State};

    #[test]
    fn saves_loads_and_removes() {
        let dir = std::env::temp_dir().join(format!("fvm-store-test-{}", std::process::id()));
        let store = Store::new(dir.clone());
        let record = VmRecord {
            id: "abc123".into(),
            name: "lab".into(),
            spec: Spec {
                image: "alpine".into(),
                cpus: 1,
                memory_bytes: 1 << 29,
                network: Network::None,
                ports: Vec::new(),
                capture: None,
                ephemeral: false,
                disk_bytes: 0,
                labels: BTreeMap::new(),
                ttl_seconds: 0,
                idle_stop_seconds: 0,
                restart: Restart::No,
                tunnels: Vec::new(),
                shares: Vec::new(),
                bridge: None,
                systemd: false,
                nested: false,
            },
            state: State::Stopped,
            created_unix: 1,
            started_unix: 0,
            boot_ms: 0,
            error: String::new(),
            stopped_on_purpose: false,
            reidentify: false,
        };
        store.save(&record).expect("save");
        let loaded = store.load_all();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "lab");
        store.remove("abc123").expect("remove");
        assert!(store.load_all().is_empty());
        remove_dir(&dir);
    }
}
