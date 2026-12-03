//! ext4 file systems written directly, without `mkfs.ext4`.
//!
//! The layout is the one compact images use (hcsshim's `tar2ext4` works the
//! same way): file contents are written as the archive streams by, starting
//! right after the superblock and group descriptors; directories, bitmaps
//! and inode tables follow once everything is known. `flex_bg` lets group
//! metadata live anywhere. Image disks use `sparse_super2` without backups,
//! which keeps every other group free of metadata, and no journal (they are
//! attached read-only). Writable disks get a journal and classic
//! `sparse_super` backups (groups 1 and powers of 3, 5 and 7), because the
//! kernel grows only such file systems online, which is how a VM's disk
//! grows.
//!
//! What a tar archive can describe is kept: owners, modes, times (seconds),
//! hard links, symlinks, device nodes, FIFOs and extended attributes such as
//! file capabilities. POSIX ACLs are skipped and counted, since ext4 stores
//! them in another format than tar carries.

mod layout;
mod xattr;

use std::collections::HashMap;
use std::io::{self, Read};
use std::time::{SystemTime, UNIX_EPOCH};

use tar::{Archive, EntryType};

use self::layout::{
    BLOCK, BLOCK_BYTES, BLOCKS_PER_GROUP, DESC_SIZE, EXTENTS_FLAG, Extent, GroupDesc,
    INODE_EXTENTS, INODE_SIZE, INODES_PER_BLOCK, JOURNAL_INO, LEAF_EXTENTS, LOST_FOUND_INO,
    MAX_INODES_PER_GROUP, ROOT_INO, Superblock, mode, put16, put32,
};
use self::xattr::Xattr;
use crate::Sink;

/// File system block size in bytes.
pub const BLOCK_SIZE: u64 = BLOCK_BYTES;

/// Blocks lost+found gets, as mke2fs gives it, so fsck never has to grow it.
const LOST_FOUND_BLOCKS: usize = 4;
/// Bytes of disk per inode on empty file systems, as mke2fs's default.
const BYTES_PER_INODE: u64 = 16 * 1024;
/// Largest file system: 2^32 blocks, without the `64bit` feature.
const MAX_BLOCKS: u64 = 1 << 32;
/// Read size while copying file contents.
const COPY_CHUNK: usize = 1 << 20;

/// How to build a file system.
#[derive(Debug, Clone)]
pub struct Options {
    /// Volume label, at most 16 bytes.
    pub label: String,
    /// Identity of the file system.
    pub uuid: [u8; 16],
    /// Creation time, seconds since the Unix epoch; also the time of
    /// directories the archive does not list.
    pub created: u32,
}

impl Options {
    /// A new file system named `label`, created now.
    pub fn new(label: &str) -> Self {
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| u32::try_from(age.as_secs()).unwrap_or(u32::MAX));
        Self {
            label: label.to_owned(),
            uuid: *uuid::Uuid::new_v4().as_bytes(),
            created,
        }
    }
}

/// What was built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Size of the file system in bytes.
    pub bytes: u64,
    /// Inodes in use.
    pub inodes: u32,
    /// Extended attributes that could not be kept (POSIX ACLs).
    pub skipped_xattrs: u64,
}

/// Size of an archive, to reserve room for group descriptors up front.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveSize {
    /// Length of the tar stream in bytes.
    pub bytes: u64,
    /// Entries in it.
    pub entries: u64,
}

/// Builds the smallest file system holding everything in `archive` and
/// returns its size. The caller finishes the sink with that size.
pub fn from_tar(
    archive: impl Read,
    size: ArchiveSize,
    sink: &mut impl Sink,
    options: &Options,
) -> io::Result<Report> {
    // An upper bound on blocks: contents, one partial block per entry,
    // directory entries, inodes, and slack for leaves and bitmaps.
    let bound = size.bytes / BLOCK_BYTES + size.entries * 3 + 1024;
    let mut fs = Builder::new(
        sink,
        options,
        gdt_blocks(bound.div_ceil(u64::from(BLOCKS_PER_GROUP)) + 1),
    );
    fs.add_archive(archive)?;
    fs.finish(None, false)
}

/// Builds an empty file system with a journal, `bytes` long (rounded down to
/// whole blocks).
pub fn blank(bytes: u64, sink: &mut impl Sink, options: &Options) -> io::Result<Report> {
    let blocks = bytes / BLOCK_BYTES;
    if blocks < 4 * u64::from(BLOCKS_PER_GROUP) / 32 {
        return Err(invalid("an ext4 disk needs at least 16 MiB"));
    }
    if blocks >= MAX_BLOCKS {
        return Err(invalid("an ext4 disk can be at most 16 TiB"));
    }
    let groups = blocks.div_ceil(u64::from(BLOCKS_PER_GROUP));
    let gdt = gdt_blocks(groups);
    let mut fs = Builder::new(sink, options, gdt);
    fs.backups = backup_regions(blocks, groups, gdt);
    for &(start, len) in &fs.backups {
        fs.used.push((start as u32, len as u32));
    }
    fs.finish(Some(blocks as u32), true)
}

/// Whether group `group` holds a backup superblock under `sparse_super`:
/// group 1 and the powers of 3, 5 and 7.
pub(crate) fn has_backup(group: u64) -> bool {
    if group <= 1 {
        return group == 1;
    }
    [3, 5, 7].iter().any(|&base| {
        let mut power = base;
        while power < group {
            power *= base;
        }
        power == group
    })
}

/// Blocks each backup takes, `(start, len)`: a superblock and the group
/// descriptors, at the start of its group, within the file system.
fn backup_regions(blocks: u64, groups: u64, gdt: u32) -> Vec<(u64, u64)> {
    (1..groups)
        .filter(|&group| has_backup(group))
        .map(|group| (group * u64::from(BLOCKS_PER_GROUP), 1 + u64::from(gdt)))
        .filter(|&(start, len)| start + len <= blocks)
        .collect()
}

/// Blocks the descriptors of `groups` groups take.
fn gdt_blocks(groups: u64) -> u32 {
    u32::try_from((groups * DESC_SIZE as u64).div_ceil(BLOCK_BYTES)).unwrap_or(u32::MAX)
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Where an inode's data lives.
#[derive(Debug, Clone)]
enum Data {
    /// Nothing: empty files, FIFOs, sockets.
    None,
    /// Runs of blocks, `(start, len)` in logical order.
    Runs(Vec<(u32, u32)>),
    /// A symlink target short enough for `i_block`.
    Inline(Vec<u8>),
    /// A device number.
    Device { major: u32, minor: u32 },
}

#[derive(Debug, Clone)]
struct Inode {
    mode: u16,
    uid: u32,
    gid: u32,
    size: u64,
    time: u32,
    links: u32,
    data: Data,
    xattrs: Vec<Xattr>,
    /// Blocks owned besides the data runs: extent leaves, attribute block.
    extra_blocks: Vec<u32>,
    /// Filled in at the end for files needing extent leaf blocks.
    leaves: Vec<u32>,
    xattr_block: u32,
}

impl Inode {
    fn new(mode: u16, time: u32) -> Self {
        Self {
            mode,
            uid: 0,
            gid: 0,
            size: 0,
            time,
            links: 1,
            data: Data::None,
            xattrs: Vec::new(),
            extra_blocks: Vec::new(),
            leaves: Vec::new(),
            xattr_block: 0,
        }
    }

    fn is_dir(&self) -> bool {
        self.mode & mode::TYPE_MASK == mode::DIR
    }

    fn data_blocks(&self) -> u64 {
        match &self.data {
            Data::Runs(runs) => runs.iter().map(|&(_, len)| u64::from(len)).sum(),
            _ => 0,
        }
    }

    fn encode(&self) -> io::Result<[u8; INODE_SIZE]> {
        let mut raw = [0u8; INODE_SIZE];
        put16(&mut raw, 0x00, self.mode);
        put16(&mut raw, 0x02, self.uid as u16);
        put32(&mut raw, 0x04, self.size as u32);
        for at in [0x08, 0x0C, 0x10] {
            put32(&mut raw, at, self.time); // atime, ctime, mtime
        }
        put16(&mut raw, 0x18, self.gid as u16);
        // Directories with more links than ext4 counts report 1 (dir_nlink).
        let links = if self.is_dir() && self.links >= 65_000 {
            1
        } else {
            u16::try_from(self.links).map_err(|_| invalid("too many hard links"))?
        };
        put16(&mut raw, 0x1A, links);
        let sectors = (self.data_blocks() + self.extra_blocks.len() as u64) * (BLOCK_BYTES / 512);
        put32(&mut raw, 0x1C, sectors as u32);
        put16(&mut raw, 0x74, (sectors >> 32) as u16);

        let mut flags = 0;
        match &self.data {
            Data::None => {
                if matches!(self.mode & mode::TYPE_MASK, mode::FILE | mode::DIR) {
                    flags |= EXTENTS_FLAG;
                    raw[0x28..0x64].copy_from_slice(&layout::inline_extents(&[]));
                }
            }
            Data::Runs(runs) => {
                flags |= EXTENTS_FLAG;
                let extents = layout::extents(runs);
                let i_block = if extents.len() <= INODE_EXTENTS {
                    layout::inline_extents(&extents)
                } else {
                    layout::indexed_extents(&extents, &self.leaves).0
                };
                raw[0x28..0x64].copy_from_slice(&i_block);
            }
            Data::Inline(target) => raw[0x28..0x28 + target.len()].copy_from_slice(target),
            Data::Device { major, minor } => {
                if *major < 256 && *minor < 256 && (*major | *minor) != 0 {
                    put32(&mut raw, 0x28, (major << 8) | minor);
                } else {
                    put32(
                        &mut raw,
                        0x2C,
                        (minor & 0xFF) | (major << 8) | ((minor & !0xFF) << 12),
                    );
                }
            }
        }
        put32(&mut raw, 0x20, flags);
        put32(&mut raw, 0x68, self.xattr_block);
        put32(&mut raw, 0x6C, (self.size >> 32) as u32);
        put16(&mut raw, 0x78, (self.uid >> 16) as u16);
        put16(&mut raw, 0x7A, (self.gid >> 16) as u16);
        put16(&mut raw, 0x80, layout::EXTRA_ISIZE);
        put32(&mut raw, 0x90, self.time); // creation time
        if self.xattr_block == 0 && !self.xattrs.is_empty() {
            let fits = xattr::encode_inline(&self.xattrs, &mut raw);
            debug_assert!(fits, "attributes were sized to fit the inode");
        }
        Ok(raw)
    }
}

#[derive(Debug)]
struct Entry {
    name: Vec<u8>,
    ino: u32,
}

/// A file system under construction.
struct Builder<'s, S: Sink> {
    sink: &'s mut S,
    created: u32,
    uuid: [u8; 16],
    label: [u8; 16],
    /// Blocks reserved after the superblock for group descriptors.
    gdt_reserved: u32,
    /// Backup superblocks and descriptors, `(start, len)` in order; nothing
    /// else may go there. Empty without `sparse_super`.
    backups: Vec<(u64, u64)>,
    /// Next free block.
    cursor: u64,
    /// Every allocated run of blocks, `(start, len)`.
    used: Vec<(u32, u32)>,
    /// Inode `n` is `inodes[n - 1]`.
    inodes: Vec<Inode>,
    /// Children of each directory, and its parent.
    dirs: HashMap<u32, (u32, Vec<Entry>)>,
    /// Archive path (no leading slash; root is "") to inode.
    paths: HashMap<Vec<u8>, u32>,
    skipped_xattrs: u64,
}

impl<'s, S: Sink> Builder<'s, S> {
    fn new(sink: &'s mut S, options: &Options, gdt_reserved: u32) -> Self {
        let mut label = [0u8; 16];
        for (slot, byte) in label.iter_mut().zip(options.label.bytes()) {
            *slot = byte;
        }
        let mut fs = Self {
            sink,
            created: options.created,
            uuid: options.uuid,
            label,
            gdt_reserved,
            backups: Vec::new(),
            cursor: 1 + u64::from(gdt_reserved),
            used: Vec::new(),
            inodes: Vec::new(),
            dirs: HashMap::new(),
            paths: HashMap::new(),
            skipped_xattrs: 0,
        };
        // Reserved inodes 1..=10 stay zeroed; 2 is the root, 11 lost+found.
        for _ in 0..LOST_FOUND_INO {
            fs.inodes.push(Inode::new(0, 0));
        }
        let mut root = Inode::new(mode::DIR | 0o755, options.created);
        root.links = 2;
        fs.inodes[ROOT_INO as usize - 1] = root;
        fs.dirs.insert(ROOT_INO, (ROOT_INO, Vec::new()));
        fs.paths.insert(Vec::new(), ROOT_INO);
        let mut lost_found = Inode::new(mode::DIR | 0o700, options.created);
        lost_found.links = 2;
        fs.inodes[LOST_FOUND_INO as usize - 1] = lost_found;
        fs.dirs.insert(LOST_FOUND_INO, (ROOT_INO, Vec::new()));
        fs.link(ROOT_INO, b"lost+found".to_vec(), LOST_FOUND_INO);
        fs.paths.insert(b"lost+found".to_vec(), LOST_FOUND_INO);
        fs
    }

    fn inode(&mut self, ino: u32) -> &mut Inode {
        &mut self.inodes[ino as usize - 1]
    }

    fn alloc(&mut self, blocks: u64) -> io::Result<u32> {
        let mut start = self.cursor;
        // Past any backup the run would overlap.
        while let Some(&(at, len)) = self
            .backups
            .iter()
            .find(|&&(at, len)| start < at + len && at < start + blocks)
        {
            start = at + len;
        }
        let end = start + blocks;
        if end >= MAX_BLOCKS {
            return Err(invalid("the file system would exceed 16 TiB"));
        }
        self.cursor = end;
        if blocks > 0 {
            self.used.push((start as u32, blocks as u32));
        }
        Ok(start as u32)
    }

    fn write_block(&mut self, block: u32, data: &[u8]) -> io::Result<()> {
        self.sink.write_at(u64::from(block) * BLOCK_BYTES, data)
    }

    fn add_inode(&mut self, inode: Inode) -> io::Result<u32> {
        if self.inodes.len() >= u32::MAX as usize - 1 {
            return Err(invalid("too many files"));
        }
        self.inodes.push(inode);
        Ok(self.inodes.len() as u32)
    }

    fn link(&mut self, parent: u32, name: Vec<u8>, ino: u32) {
        if self.inodes[ino as usize - 1].is_dir() {
            self.inode(parent).links += 1;
        }
        if let Some((_, children)) = self.dirs.get_mut(&parent) {
            children.push(Entry { name, ino });
        }
    }

    /// The directory at `path`, created with defaults if the archive did not
    /// list it (yet).
    fn directory(&mut self, path: &[u8]) -> io::Result<u32> {
        if let Some(&ino) = self.paths.get(path) {
            return if self.inodes[ino as usize - 1].is_dir() {
                Ok(ino)
            } else {
                Err(invalid(format!(
                    "{} is used as a directory but is not one",
                    String::from_utf8_lossy(path)
                )))
            };
        }
        let (parent_path, name) = split(path);
        let parent = self.directory(parent_path)?;
        let mut dir = Inode::new(mode::DIR | 0o755, self.created);
        dir.links = 2;
        let ino = self.add_inode(dir)?;
        self.dirs.insert(ino, (parent, Vec::new()));
        self.link(parent, name.to_vec(), ino);
        self.paths.insert(path.to_vec(), ino);
        Ok(ino)
    }

    fn add_archive(&mut self, archive: impl Read) -> io::Result<()> {
        let mut archive = Archive::new(archive);
        let mut buffer = vec![0u8; COPY_CHUNK];
        for entry in archive.entries()? {
            let mut entry = entry?;
            let Some(path) = clean(&entry.path_bytes()) else {
                continue;
            };
            let header = entry.header();
            let kind = header.entry_type();
            let mut uid = header.uid().unwrap_or(0) as u32;
            let mut gid = header.gid().unwrap_or(0) as u32;
            let mut time = header.mtime().unwrap_or(0).min(u64::from(u32::MAX)) as u32;
            let permissions = (header.mode().unwrap_or(0o644) & 0o7777) as u16;
            let device = (
                header.device_major().ok().flatten().unwrap_or(0),
                header.device_minor().ok().flatten().unwrap_or(0),
            );
            let link_target = entry.link_name_bytes().map(|target| target.into_owned());

            let mut xattrs = Vec::new();
            if let Some(extensions) = entry.pax_extensions()? {
                for extension in extensions {
                    let extension = extension?;
                    let key = extension.key_bytes();
                    let value = extension.value_bytes();
                    if let Some(name) = key.strip_prefix(b"SCHILY.xattr.") {
                        match Xattr::new(name, value) {
                            Some(xattr) => xattrs.push(xattr),
                            None => self.skipped_xattrs += 1,
                        }
                    } else if let Some(number) = parse_number(value) {
                        match key {
                            b"uid" => uid = number as u32,
                            b"gid" => gid = number as u32,
                            b"mtime" => time = number.min(u64::from(u32::MAX)) as u32,
                            _ => {}
                        }
                    }
                }
            }

            if kind == EntryType::Link {
                let target = link_target.as_deref().and_then(clean);
                self.add_hard_link(&path, target.as_deref())?;
                continue;
            }

            let file_mode = match kind {
                EntryType::Directory => mode::DIR,
                EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => mode::FILE,
                EntryType::Symlink => mode::SYMLINK,
                EntryType::Char => mode::CHAR,
                EntryType::Block => mode::BLOCK,
                EntryType::Fifo => mode::FIFO,
                // Metadata entries (PAX, GNU long names) are folded into the
                // entries they describe by the tar crate.
                _ => continue,
            };

            if path.is_empty() || kind == EntryType::Directory {
                let ino = self.directory(&path)?;
                let dir = self.inode(ino);
                dir.mode = mode::DIR | permissions;
                (dir.uid, dir.gid, dir.time) = (uid, gid, time);
                if !xattrs.is_empty() {
                    dir.xattrs = xattrs;
                }
                continue;
            }

            let (parent_path, name) = split(&path);
            if name.len() > 255 {
                return Err(invalid(format!(
                    "file name longer than 255 bytes: {}",
                    String::from_utf8_lossy(name)
                )));
            }
            if self.paths.contains_key(&path) {
                return Err(invalid(format!(
                    "the archive lists {} twice",
                    String::from_utf8_lossy(&path)
                )));
            }
            let parent = self.directory(parent_path)?;
            let mut inode = Inode::new(file_mode | permissions, time);
            (inode.uid, inode.gid) = (uid, gid);
            inode.xattrs = xattrs;
            match file_mode {
                mode::FILE => {
                    let size = entry.size();
                    inode.size = size;
                    inode.data = self.copy(&mut entry, size, &mut buffer)?;
                }
                mode::SYMLINK => {
                    let target = link_target.unwrap_or_default();
                    inode.size = target.len() as u64;
                    inode.data = if target.len() < 60 {
                        Data::Inline(target)
                    } else {
                        self.copy(&mut target.as_slice(), target.len() as u64, &mut buffer)?
                    };
                }
                mode::CHAR | mode::BLOCK => {
                    inode.data = Data::Device {
                        major: device.0,
                        minor: device.1,
                    };
                }
                _ => {}
            }
            let ino = self.add_inode(inode)?;
            self.link(parent, name.to_vec(), ino);
            self.paths.insert(path, ino);
        }
        Ok(())
    }

    fn add_hard_link(&mut self, path: &[u8], target: Option<&[u8]>) -> io::Result<()> {
        let Some(&ino) = target.and_then(|target| self.paths.get(target)) else {
            return Err(invalid(format!(
                "hard link {} points at nothing in the archive",
                String::from_utf8_lossy(path)
            )));
        };
        if self.inodes[ino as usize - 1].is_dir() || self.paths.contains_key(path) {
            return Err(invalid(format!(
                "invalid hard link {}",
                String::from_utf8_lossy(path)
            )));
        }
        let (parent_path, name) = split(path);
        let parent = self.directory(parent_path)?;
        self.inode(ino).links += 1;
        self.link(parent, name.to_vec(), ino);
        self.paths.insert(path.to_vec(), ino);
        Ok(())
    }

    /// Copies `size` bytes from `reader` into fresh contiguous blocks.
    /// All-zero chunks are skipped: the sink reads them back as zeros.
    fn copy(&mut self, reader: &mut impl Read, size: u64, buffer: &mut [u8]) -> io::Result<Data> {
        if size == 0 {
            return Ok(Data::None);
        }
        let blocks = size.div_ceil(BLOCK_BYTES);
        let start = self.alloc(blocks)?;
        let mut offset = u64::from(start) * BLOCK_BYTES;
        let mut remaining = size;
        while remaining > 0 {
            let chunk = &mut buffer[..remaining.min(COPY_CHUNK as u64) as usize];
            reader.read_exact(chunk)?;
            if chunk.iter().any(|&byte| byte != 0) {
                self.sink.write_at(offset, chunk)?;
            }
            offset += chunk.len() as u64;
            remaining -= chunk.len() as u64;
        }
        let mut runs = Vec::new();
        let mut left = blocks;
        let mut at = start;
        // Runs are stored as u32 lengths; split absurdly large files.
        while left > 0 {
            let len = left.min(u64::from(u32::MAX / 2)) as u32;
            runs.push((at, len));
            at += len;
            left -= u64::from(len);
        }
        Ok(Data::Runs(runs))
    }

    /// Lays out what is left and writes all metadata. `fixed` is the size
    /// of an empty disk in blocks; `None` sizes the file system to fit.
    fn finish(mut self, fixed: Option<u32>, journal: bool) -> io::Result<Report> {
        self.write_directories()?;
        let journal_blocks = if journal {
            let total = u64::from(fixed.unwrap_or(0)).max(self.cursor);
            Some(self.write_journal(layout::journal_blocks(total))?)
        } else {
            None
        };
        // After the journal, which may need extent leaves of its own.
        self.write_extent_leaves()?;
        self.write_xattr_blocks()?;

        let needed = self.inodes.len() as u64;
        let (groups, inodes_per_group) = match fixed {
            Some(blocks) => {
                let groups = u64::from(blocks).div_ceil(u64::from(BLOCKS_PER_GROUP));
                let wanted = u64::from(blocks) * BLOCK_BYTES / BYTES_PER_INODE;
                let per_group = inodes_per_group(wanted.max(needed), groups)
                    .ok_or_else(|| invalid("the disk is too small for its inodes"))?;
                (groups, per_group)
            }
            None => self.fit(needed)?,
        };
        let itable_blocks = u64::from(inodes_per_group / INODES_PER_BLOCK);
        let block_bitmaps = self.alloc(groups)?;
        let inode_bitmaps = self.alloc(groups)?;
        let inode_tables = self.alloc(groups * itable_blocks)?;

        let blocks = match fixed {
            Some(blocks) if u64::from(blocks) < self.cursor => {
                return Err(invalid("the disk is too small for its metadata"));
            }
            Some(blocks) => u64::from(blocks),
            None => self
                .cursor
                .max((groups - 1) * u64::from(BLOCKS_PER_GROUP) + 64),
        };
        debug_assert_eq!(blocks.div_ceil(u64::from(BLOCKS_PER_GROUP)), groups);
        let gdt = gdt_blocks(groups);
        if gdt > self.gdt_reserved {
            return Err(invalid("group descriptors outgrew their reserved space"));
        }
        self.used.push((0, 1 + gdt));

        self.write_inode_tables(inode_tables, inodes_per_group, itable_blocks)?;
        let descs = self.write_bitmaps(
            blocks,
            groups,
            inodes_per_group,
            (block_bitmaps, inode_bitmaps, inode_tables, itable_blocks),
        )?;

        let mut table = vec![0u8; gdt as usize * BLOCK];
        for (group, desc) in descs.iter().enumerate() {
            desc.encode(&mut table[group * DESC_SIZE..]);
        }
        self.write_block(1, &table)?;

        let free_blocks: u64 = descs.iter().map(|desc| u64::from(desc.free_blocks)).sum();
        let free_inodes: u64 = descs.iter().map(|desc| u64::from(desc.free_inodes)).sum();
        let journal = match journal_blocks {
            Some(_) => {
                let raw = self.inodes[JOURNAL_INO as usize - 1].encode()?;
                Some(<[u8; 60]>::try_from(&raw[0x28..0x64]).map_err(io::Error::other)?)
            }
            None => None,
        };
        let superblock = Superblock {
            blocks: blocks as u32,
            free_blocks: free_blocks as u32,
            inodes_per_group,
            groups: groups as u32,
            free_inodes: free_inodes as u32,
            journal,
            journal_size: journal_blocks.map_or(0, |blocks| u64::from(blocks) * BLOCK_BYTES),
            uuid: self.uuid,
            label: self.label,
            hash_seed: *uuid::Uuid::new_v4().as_bytes(),
            created: self.created,
            sparse_super: !self.backups.is_empty(),
        };
        self.sink.write_at(1024, &superblock.encode(0))?;
        for (start, _) in self.backups.clone() {
            let group = u16::try_from(start / u64::from(BLOCKS_PER_GROUP))
                .map_err(|_| invalid("too many groups for backups"))?;
            self.sink
                .write_at(start * BLOCK_BYTES, &superblock.encode(group))?;
            self.write_block(start as u32 + 1, &table)?;
        }
        Ok(Report {
            bytes: blocks * BLOCK_BYTES,
            inodes: self.inodes.len() as u32,
            skipped_xattrs: self.skipped_xattrs,
        })
    }

    /// Groups and inodes per group for a file system sized to fit: enough
    /// groups for the blocks and inodes in use, and metadata of its own.
    fn fit(&self, needed: u64) -> io::Result<(u64, u32)> {
        let mut groups = 1;
        loop {
            let Some(per_group) = inodes_per_group(needed, groups) else {
                groups = needed.div_ceil(u64::from(MAX_INODES_PER_GROUP));
                continue;
            };
            let metadata = groups * (2 + u64::from(per_group / INODES_PER_BLOCK));
            let wanted = (self.cursor + metadata).div_ceil(u64::from(BLOCKS_PER_GROUP));
            if wanted <= groups {
                return Ok((groups, per_group));
            }
            groups = wanted;
            if groups * u64::from(BLOCKS_PER_GROUP) >= MAX_BLOCKS {
                return Err(invalid("the file system would exceed 16 TiB"));
            }
        }
    }

    fn write_directories(&mut self) -> io::Result<()> {
        let mut dirs: Vec<u32> = self.dirs.keys().copied().collect();
        dirs.sort_unstable();
        for ino in dirs {
            let (parent, children) = &self.dirs[&ino];
            let mut entries: Vec<(&[u8], u32, u8)> = Vec::with_capacity(children.len() + 2);
            entries.push((b".", ino, 2));
            entries.push((b"..", *parent, 2));
            for child in children {
                let kind = layout::dirent_type(self.inodes[child.ino as usize - 1].mode);
                entries.push((&child.name, child.ino, kind));
            }
            let min = if ino == LOST_FOUND_INO {
                LOST_FOUND_BLOCKS
            } else {
                1
            };
            let data = layout::directory_blocks(&entries, min);
            let blocks = data.len() as u64 / BLOCK_BYTES;
            let start = self.alloc(blocks)?;
            self.write_block(start, &data)?;
            let dir = self.inode(ino);
            dir.size = data.len() as u64;
            dir.data = Data::Runs(vec![(start, blocks as u32)]);
        }
        Ok(())
    }

    fn write_extent_leaves(&mut self) -> io::Result<()> {
        for index in 0..self.inodes.len() {
            let Data::Runs(runs) = &self.inodes[index].data else {
                continue;
            };
            let extents: Vec<Extent> = layout::extents(runs);
            if extents.len() <= INODE_EXTENTS {
                continue;
            }
            let leaves = extents.len().div_ceil(LEAF_EXTENTS);
            if leaves > INODE_EXTENTS {
                return Err(invalid("a file is too large for a two-level extent tree"));
            }
            let first = self.alloc(leaves as u64)?;
            let numbers: Vec<u32> = (first..first + leaves as u32).collect();
            let (_, blocks) = layout::indexed_extents(&extents, &numbers);
            for (&number, block) in numbers.iter().zip(&blocks) {
                self.write_block(number, block)?;
            }
            let inode = &mut self.inodes[index];
            inode.extra_blocks.extend(&numbers);
            inode.leaves = numbers;
        }
        Ok(())
    }

    fn write_xattr_blocks(&mut self) -> io::Result<()> {
        for index in 0..self.inodes.len() {
            if self.inodes[index].xattrs.is_empty() {
                continue;
            }
            xattr::sort(&mut self.inodes[index].xattrs);
            let mut probe = [0u8; INODE_SIZE];
            if xattr::encode_inline(&self.inodes[index].xattrs, &mut probe) {
                continue;
            }
            let block = xattr::encode_block(&self.inodes[index].xattrs)
                .ok_or_else(|| invalid("a file's extended attributes do not fit in one block"))?;
            let number = self.alloc(1)?;
            self.write_block(number, &block)?;
            let inode = &mut self.inodes[index];
            inode.xattr_block = number;
            inode.extra_blocks.push(number);
        }
        Ok(())
    }

    fn write_journal(&mut self, blocks: u32) -> io::Result<u32> {
        // In the gaps between backups when there are any.
        let mut runs = Vec::new();
        let mut left = u64::from(blocks);
        while left > 0 {
            let next_backup = self
                .backups
                .iter()
                .map(|&(at, len)| (at, at + len))
                .find(|&(_, end)| end > self.cursor);
            let room = match next_backup {
                Some((at, end)) if at <= self.cursor => {
                    self.cursor = end;
                    continue;
                }
                Some((at, _)) => at - self.cursor,
                None => left,
            };
            let take = left
                .min(room)
                .min(u64::from(layout::MAX_EXTENT_BLOCKS) * 64);
            runs.push((self.alloc(take)?, take as u32));
            left -= take;
        }
        let start = runs[0].0;
        self.write_block(start, &layout::journal_superblock(blocks, &self.uuid))?;
        let mut journal = Inode::new(mode::FILE | 0o600, self.created);
        journal.size = u64::from(blocks) * BLOCK_BYTES;
        journal.data = Data::Runs(runs);
        *self.inode(JOURNAL_INO) = journal;
        Ok(blocks)
    }

    fn write_inode_tables(
        &mut self,
        first: u32,
        per_group: u32,
        itable_blocks: u64,
    ) -> io::Result<()> {
        let per_group = per_group as usize;
        for (group, inodes) in self.inodes.chunks(per_group).enumerate() {
            let mut table =
                vec![0u8; inodes.len().next_multiple_of(INODES_PER_BLOCK as usize) * INODE_SIZE];
            for (slot, inode) in inodes.iter().enumerate() {
                if inode.mode != 0 {
                    table[slot * INODE_SIZE..(slot + 1) * INODE_SIZE]
                        .copy_from_slice(&inode.encode()?);
                }
            }
            let block = u64::from(first) + group as u64 * itable_blocks;
            self.sink.write_at(block * BLOCK_BYTES, &table)?;
        }
        Ok(())
    }

    /// Writes block and inode bitmaps and returns the group descriptors.
    fn write_bitmaps(
        &mut self,
        blocks: u64,
        groups: u64,
        per_group: u32,
        (block_bitmaps, inode_bitmaps, inode_tables, itable_blocks): (u32, u32, u32, u64),
    ) -> io::Result<Vec<GroupDesc>> {
        self.used.sort_unstable();
        let mut descs = Vec::with_capacity(groups as usize);
        let mut run = 0;
        let in_use = self.inodes.len() as u64;
        let group_size = u64::from(BLOCKS_PER_GROUP);
        for group in 0..groups {
            let first = group * group_size;
            let last = (first + group_size).min(blocks);
            let mut bitmap = vec![0u8; BLOCK];
            let mut used = 0u64;
            while run < self.used.len() {
                let (start, len) = self.used[run];
                let (start, end) = (u64::from(start), u64::from(start) + u64::from(len));
                if start >= last {
                    break;
                }
                for block in start.max(first)..end.min(last) {
                    let bit = (block - first) as usize;
                    bitmap[bit / 8] |= 1 << (bit % 8);
                    used += 1;
                }
                if end > last {
                    break;
                }
                run += 1;
            }
            for bit in (last - first) as usize..BLOCK * 8 {
                bitmap[bit / 8] |= 1 << (bit % 8);
            }
            self.write_block(block_bitmaps + group as u32, &bitmap)?;

            let mut inode_bitmap = vec![0u8; BLOCK];
            let first_ino = group * u64::from(per_group);
            let taken = in_use.saturating_sub(first_ino).min(u64::from(per_group));
            for bit in 0..taken as usize {
                inode_bitmap[bit / 8] |= 1 << (bit % 8);
            }
            for bit in per_group as usize..BLOCK * 8 {
                inode_bitmap[bit / 8] |= 1 << (bit % 8);
            }
            self.write_block(inode_bitmaps + group as u32, &inode_bitmap)?;

            let first_index = (first_ino as usize).min(self.inodes.len());
            let dirs = self.inodes[first_index..first_index + taken as usize]
                .iter()
                .filter(|inode| inode.is_dir())
                .count();
            descs.push(GroupDesc {
                block_bitmap: block_bitmaps + group as u32,
                inode_bitmap: inode_bitmaps + group as u32,
                inode_table: inode_tables + (group * itable_blocks) as u32,
                free_blocks: (last - first - used) as u16,
                free_inodes: (u64::from(per_group) - taken) as u16,
                used_dirs: dirs as u16,
            });
        }
        Ok(descs)
    }
}

/// Inodes per group for `needed` inodes over `groups` groups: a whole
/// number of inode-table blocks, or `None` past the per-group maximum.
fn inodes_per_group(needed: u64, groups: u64) -> Option<u32> {
    let per_group = needed
        .div_ceil(groups)
        .next_multiple_of(u64::from(INODES_PER_BLOCK))
        .max(u64::from(INODES_PER_BLOCK));
    u32::try_from(per_group)
        .ok()
        .filter(|&per_group| per_group <= MAX_INODES_PER_GROUP)
}

/// `./usr/bin/` → `usr/bin`; `None` for paths escaping the root.
fn clean(path: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(path.len());
    for part in path.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => return None,
            part => {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(part);
            }
        }
    }
    Some(out)
}

/// `usr/bin/env` → (`usr/bin`, `env`).
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => (&[], path),
    }
}

fn parse_number(value: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(value).ok()?;
    // PAX times may carry a fraction; seconds are enough.
    text.split('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests;
