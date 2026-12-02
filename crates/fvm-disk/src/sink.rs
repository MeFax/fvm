//! Where a disk's bytes go.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

/// A disk being written. Bytes never written read back as zeros, so writers
/// skip runs of zeros and leave the image sparse.
pub trait Sink {
    /// Writes `data` at byte `offset` of the disk.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()>;

    /// Completes the image with a disk size of `size` bytes.
    fn finish(self, size: u64) -> io::Result<()>
    where
        Self: Sized;
}

/// A raw image: the disk's bytes, nothing else. Unwritten ranges stay holes
/// on file systems that support them.
#[derive(Debug)]
pub struct RawFile {
    file: File,
}

impl RawFile {
    /// Creates (or truncates) the image at `path`.
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Self { file })
    }
}

impl Sink for RawFile {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(data)
    }

    fn finish(self, size: u64) -> io::Result<()> {
        self.file.set_len(size)?;
        self.file.sync_all()
    }
}

/// An in-memory disk, for tests.
#[derive(Debug, Default)]
pub struct MemoryDisk {
    /// The disk's bytes.
    pub bytes: Vec<u8>,
}

impl Sink for &mut MemoryDisk {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        let end = start + data.len();
        if self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
        self.bytes[start..end].copy_from_slice(data);
        Ok(())
    }

    fn finish(self, size: u64) -> io::Result<()> {
        self.bytes
            .resize(usize::try_from(size).map_err(io::Error::other)?, 0);
        Ok(())
    }
}
