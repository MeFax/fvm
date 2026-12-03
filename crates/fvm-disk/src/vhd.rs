//! Dynamic VHD: the disk format Hyper-V attaches that stays sparse.
//!
//! HCS takes only VHD and VHDX files, and refuses sparse files of either.
//! A dynamic VHD stores only the 2 MiB blocks that were written, so an empty
//! 64 GiB writable disk costs a few megabytes. The layout follows the
//! Virtual Hard Disk Image Format Specification:
//!
//! ```text
//! footer copy | dynamic header | block allocation table | blocks... | footer
//! ```
//!
//! Each block is a 512-byte sector bitmap followed by 2 MiB of data. Blocks
//! are appended in the order they are first written.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::Sink;

/// Sector size; disk sizes are multiples of it.
pub const SECTOR: u64 = 512;
/// Data bytes per block.
const BLOCK: u64 = 2 << 20;
/// Sector bitmap of one block, padded to a sector.
const BITMAP: u64 = SECTOR;
/// Largest disk the format allows.
pub const MAX_SIZE: u64 = 2040 << 30;
const HEADER_AT: u64 = 512;
const TABLE_AT: u64 = 1536;
const UNALLOCATED: u32 = u32::MAX;

/// Seconds between the Unix epoch and the VHD epoch (2000-01-01 UTC).
const VHD_EPOCH: Duration = Duration::from_secs(946_684_800);

/// A dynamic VHD being written.
#[derive(Debug)]
pub struct DynamicVhd {
    file: File,
    max_size: u64,
    table: Vec<u32>,
    /// Sector where the next block goes.
    next: u64,
    unique_id: [u8; 16],
}

impl DynamicVhd {
    /// Creates (or truncates) a disk at `path` that may grow to `max_size`
    /// bytes; [`Sink::finish`] sets its final size.
    pub fn create(path: &Path, max_size: u64) -> io::Result<Self> {
        if max_size == 0 || max_size > MAX_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a VHD holds between 1 byte and 2040 GiB",
            ));
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        let entries = max_size.div_ceil(BLOCK) as usize;
        let table_bytes = (entries as u64 * 4).next_multiple_of(SECTOR);
        Ok(Self {
            file,
            max_size,
            table: vec![UNALLOCATED; entries],
            next: (TABLE_AT + table_bytes) / SECTOR,
            unique_id: *uuid::Uuid::new_v4().as_bytes(),
        })
    }

    /// File offset of data byte 0 of block `index`, allocating the block.
    fn block(&mut self, index: usize) -> io::Result<u64> {
        if self.table[index] == UNALLOCATED {
            let sector = self.next;
            self.table[index] = u32::try_from(sector)
                .map_err(|_| io::Error::other("the VHD outgrew its block table"))?;
            self.next += (BITMAP + BLOCK) / SECTOR;
            // Every sector present: unwritten parts of a block read as zeros
            // because the file is extended with zeros.
            self.file.seek(SeekFrom::Start(sector * SECTOR))?;
            self.file.write_all(&[0xFF; BITMAP as usize])?;
            self.file.set_len(self.next * SECTOR)?;
        }
        Ok(u64::from(self.table[index]) * SECTOR + BITMAP)
    }
}

impl Sink for DynamicVhd {
    fn write_at(&mut self, offset: u64, mut data: &[u8]) -> io::Result<()> {
        let mut offset = offset;
        if offset + data.len() as u64 > self.max_size {
            return Err(io::Error::other("write past the end of the VHD"));
        }
        while !data.is_empty() {
            let index = (offset / BLOCK) as usize;
            let within = offset % BLOCK;
            let len = data.len().min((BLOCK - within) as usize);
            let at = self.block(index)? + within;
            self.file.seek(SeekFrom::Start(at))?;
            self.file.write_all(&data[..len])?;
            data = &data[len..];
            offset += len as u64;
        }
        Ok(())
    }

    fn finish(mut self, size: u64) -> io::Result<()> {
        let size = size.next_multiple_of(SECTOR);
        if size > self.max_size {
            return Err(io::Error::other("the disk is larger than its VHD"));
        }
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH + VHD_EPOCH)
            .map_or(0, |age| u32::try_from(age.as_secs()).unwrap_or(u32::MAX));
        let footer = footer(size, timestamp, self.unique_id);

        let mut table = vec![0u8; self.table.len() * 4];
        for (slot, entry) in table.as_chunks_mut::<4>().0.iter_mut().zip(&self.table) {
            slot.copy_from_slice(&entry.to_be_bytes());
        }
        // Unused table entries past the last block are padding, also 0xFF.
        let padded = table.len().next_multiple_of(SECTOR as usize);
        table.resize(padded, 0xFF);

        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&footer)?;
        self.file
            .write_all(&dynamic_header(self.table.len() as u32))?;
        self.file.write_all(&table)?;
        self.file.seek(SeekFrom::Start(self.next * SECTOR))?;
        self.file.write_all(&footer)?;
        self.file.set_len(self.next * SECTOR + SECTOR)?;
        self.file.sync_all()
    }
}

/// Grows the dynamic VHD at `path` to `size` bytes, as far as its block
/// table reaches; the file system inside is grown by the guest. Shrinking is
/// refused.
pub fn grow(path: &Path, size: u64) -> io::Result<()> {
    use std::io::Read;
    let size = size.next_multiple_of(SECTOR);
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut head = [0u8; 1536];
    file.read_exact(&mut head)?;
    if &head[0..8] != b"conectix" || &head[512..520] != b"cxsparse" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a dynamic VHD",
        ));
    }
    let field = |at: usize| u64::from_be_bytes(head[at..at + 8].try_into().unwrap_or([0; 8]));
    let current = field(48);
    let entries = u32::from_be_bytes(head[540..544].try_into().unwrap_or([0; 4]));
    let capacity = u64::from(entries) * BLOCK;
    if size < current {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "disks only grow",
        ));
    }
    if size > capacity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("this disk can grow to {} GiB at most", capacity >> 30),
        ));
    }
    let mut footer = [0u8; 512];
    footer.copy_from_slice(&head[0..512]);
    footer[48..56].copy_from_slice(&size.to_be_bytes());
    let (cylinders, heads, sectors) = geometry(size);
    footer[56..58].copy_from_slice(&cylinders.to_be_bytes());
    footer[58] = heads;
    footer[59] = sectors;
    footer[64..68].fill(0);
    let sum = checksum(&footer);
    footer[64..68].copy_from_slice(&sum.to_be_bytes());
    let end = file.metadata()?.len();
    file.seek(SeekFrom::Start(end - SECTOR))?;
    file.write_all(&footer)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&footer)?;
    file.sync_all()
}

/// The footer of a dynamic disk of `size` bytes.
fn footer(size: u64, timestamp: u32, unique_id: [u8; 16]) -> [u8; 512] {
    let mut footer = [0u8; 512];
    footer[0..8].copy_from_slice(b"conectix");
    footer[8..12].copy_from_slice(&2u32.to_be_bytes()); // features: reserved bit
    footer[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // format version
    footer[16..24].copy_from_slice(&HEADER_AT.to_be_bytes());
    footer[24..28].copy_from_slice(&timestamp.to_be_bytes());
    footer[28..32].copy_from_slice(b"fvm ");
    footer[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // creator version
    footer[36..40].copy_from_slice(b"Wi2k"); // creator host OS
    footer[40..48].copy_from_slice(&size.to_be_bytes()); // original size
    footer[48..56].copy_from_slice(&size.to_be_bytes()); // current size
    let (cylinders, heads, sectors) = geometry(size);
    footer[56..58].copy_from_slice(&cylinders.to_be_bytes());
    footer[58] = heads;
    footer[59] = sectors;
    footer[60..64].copy_from_slice(&3u32.to_be_bytes()); // disk type: dynamic
    footer[68..84].copy_from_slice(&unique_id);
    let sum = checksum(&footer);
    footer[64..68].copy_from_slice(&sum.to_be_bytes());
    footer
}

fn dynamic_header(entries: u32) -> [u8; 1024] {
    let mut header = [0u8; 1024];
    header[0..8].copy_from_slice(b"cxsparse");
    header[8..16].copy_from_slice(&u64::MAX.to_be_bytes()); // data offset: unused
    header[16..24].copy_from_slice(&TABLE_AT.to_be_bytes());
    header[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    header[28..32].copy_from_slice(&entries.to_be_bytes());
    header[32..36].copy_from_slice(&(BLOCK as u32).to_be_bytes());
    let sum = checksum(&header);
    header[36..40].copy_from_slice(&sum.to_be_bytes());
    header
}

/// One's complement of the byte sum, with the checksum field still zero.
fn checksum(bytes: &[u8]) -> u32 {
    !bytes.iter().map(|&byte| u32::from(byte)).sum::<u32>()
}

/// Cylinder, head and sector-per-track values, per the specification's
/// algorithm. Only legacy tools read them, but Hyper-V validates the footer.
fn geometry(disk_size: u64) -> (u16, u8, u8) {
    const MAX: u64 = 65_535 * 16 * 255;
    let total = (disk_size / SECTOR).min(MAX);
    let (sectors, heads, cylinder_heads) = if total >= 65_535 * 16 * 63 {
        (255, 16, total / 255)
    } else {
        let mut sectors = 17;
        let mut cylinder_heads = total / sectors;
        let mut heads = cylinder_heads.div_ceil(1024).max(4);
        if cylinder_heads >= heads * 1024 || heads > 16 {
            sectors = 31;
            heads = 16;
            cylinder_heads = total / sectors;
        }
        if cylinder_heads >= heads * 1024 {
            sectors = 63;
            heads = 16;
            cylinder_heads = total / sectors;
        }
        (sectors, heads, cylinder_heads)
    };
    let cylinders = cylinder_heads / heads;
    (
        u16::try_from(cylinders).unwrap_or(u16::MAX),
        u8::try_from(heads).unwrap_or(u8::MAX),
        u8::try_from(sectors).unwrap_or(u8::MAX),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_follows_the_specification() {
        // Worked by hand through the specification's algorithm.
        assert_eq!(geometry(8 << 30), (16644, 16, 63));
        assert_eq!(geometry(64 << 20), (963, 8, 17));
        assert_eq!(geometry(2 << 40), (65535, 16, 255));
    }

    #[test]
    fn footer_layout_and_checksum() {
        let footer = footer(8 << 30, 1234, [7; 16]);
        assert_eq!(&footer[0..8], b"conectix");
        assert_eq!(
            u64::from_be_bytes(footer[48..56].try_into().expect("8")),
            8 << 30
        );
        assert_eq!(u32::from_be_bytes(footer[60..64].try_into().expect("4")), 3);
        let mut zeroed = footer;
        zeroed[64..68].fill(0);
        assert_eq!(
            u32::from_be_bytes(footer[64..68].try_into().expect("4")),
            checksum(&zeroed)
        );
    }

    #[test]
    fn grows_within_its_table() {
        let path = std::env::temp_dir().join(format!("fvm-vhd-grow-{}.vhd", std::process::id()));
        let mut disk = DynamicVhd::create(&path, 4 << 30).expect("create");
        disk.write_at(0, b"data").expect("write");
        disk.finish(1 << 30).expect("finish");

        grow(&path, 3 << 30).expect("grow");
        let bytes = std::fs::read(&path).expect("read");
        let size_of = |footer: &[u8]| u64::from_be_bytes(footer[48..56].try_into().expect("8"));
        assert_eq!(size_of(&bytes[0..512]), 3 << 30);
        assert_eq!(size_of(&bytes[bytes.len() - 512..]), 3 << 30);
        let mut zeroed = [0u8; 512];
        zeroed.copy_from_slice(&bytes[0..512]);
        zeroed[64..68].fill(0);
        assert_eq!(
            u32::from_be_bytes(bytes[64..68].try_into().expect("4")),
            checksum(&zeroed)
        );
        assert!(grow(&path, 5 << 30).is_err(), "past the table");
        assert!(grow(&path, 2 << 30).is_err(), "shrinking");
        std::fs::remove_file(&path).expect("cleanup");
    }

    #[test]
    fn stores_only_written_blocks() {
        let path = std::env::temp_dir().join(format!("fvm-vhd-{}.vhd", std::process::id()));
        let mut disk = DynamicVhd::create(&path, 1 << 30).expect("create");
        disk.write_at(5 * BLOCK + 10, b"hello").expect("write");
        disk.write_at(BLOCK - 2, b"span")
            .expect("write across blocks");
        disk.finish(1 << 30).expect("finish");

        let bytes = std::fs::read(&path).expect("read");
        let table_bytes = (512usize * 4).next_multiple_of(512);
        let header_len = 1536 + table_bytes;
        // Three blocks were touched: 0, 1 and 5.
        assert_eq!(bytes.len(), header_len + 3 * (512 + BLOCK as usize) + 512);
        assert_eq!(&bytes[0..8], b"conectix");
        assert_eq!(&bytes[bytes.len() - 512..bytes.len() - 504], b"conectix");
        let entry = |index: usize| {
            let at = 1536 + index * 4;
            u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4"))
        };
        assert_eq!(entry(2), UNALLOCATED);
        let block5 = entry(5) as usize * 512 + 512;
        assert_eq!(&bytes[block5 + 10..block5 + 15], b"hello");
        let block0 = entry(0) as usize * 512 + 512;
        assert_eq!(
            &bytes[block0 + BLOCK as usize - 2..block0 + BLOCK as usize],
            b"sp"
        );
        std::fs::remove_file(&path).expect("cleanup");
    }
}
