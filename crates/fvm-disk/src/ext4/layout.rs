//! On-disk structures of ext4, encoded little-endian as the kernel reads
//! them. Field offsets follow `fs/ext4/ext4.h`.

/// File system block size. Fixed: 4 KiB is what every tool and kernel
/// expects, and it keeps the arithmetic simple.
pub(crate) const BLOCK: usize = 4096;
/// [`BLOCK`] as a byte count.
pub(crate) const BLOCK_BYTES: u64 = BLOCK as u64;
/// Blocks in a block group: one bitmap block's worth of bits.
pub(crate) const BLOCKS_PER_GROUP: u32 = (BLOCK * 8) as u32;
/// Most inodes a group can have: one bitmap block's worth of bits.
pub(crate) const MAX_INODES_PER_GROUP: u32 = (BLOCK * 8) as u32;
/// Inode record size.
pub(crate) const INODE_SIZE: usize = 256;
/// Inodes per inode-table block.
pub(crate) const INODES_PER_BLOCK: u32 = (BLOCK / INODE_SIZE) as u32;
/// Bytes of the large-inode fields after the classic 128-byte inode.
pub(crate) const EXTRA_ISIZE: u16 = 32;
/// Where in-inode extended attributes start.
pub(crate) const INLINE_XATTR_START: usize = 128 + EXTRA_ISIZE as usize;
/// Group descriptor size without the `64bit` feature.
pub(crate) const DESC_SIZE: usize = 32;
/// Longest run one extent can describe.
pub(crate) const MAX_EXTENT_BLOCKS: u32 = 32_768;
/// Extents that fit in the inode itself.
pub(crate) const INODE_EXTENTS: usize = 4;
/// Extents that fit in one leaf block.
pub(crate) const LEAF_EXTENTS: usize = (BLOCK - 12) / 12;

pub(crate) const ROOT_INO: u32 = 2;
pub(crate) const JOURNAL_INO: u32 = 8;
pub(crate) const LOST_FOUND_INO: u32 = 11;
/// First inode for ordinary files; the ones before it are reserved.
pub(crate) const FIRST_INO: u32 = 11;

/// File type bits of `i_mode`.
pub(crate) mod mode {
    pub(crate) const FIFO: u16 = 0o010_000;
    pub(crate) const CHAR: u16 = 0o020_000;
    pub(crate) const DIR: u16 = 0o040_000;
    pub(crate) const BLOCK: u16 = 0o060_000;
    pub(crate) const FILE: u16 = 0o100_000;
    pub(crate) const SYMLINK: u16 = 0o120_000;
    pub(crate) const SOCKET: u16 = 0o140_000;
    pub(crate) const TYPE_MASK: u16 = 0o170_000;
}

/// Directory entry file types (`EXT4_FT_*`).
pub(crate) fn dirent_type(mode: u16) -> u8 {
    match mode & mode::TYPE_MASK {
        mode::FILE => 1,
        mode::DIR => 2,
        mode::CHAR => 3,
        mode::BLOCK => 4,
        mode::FIFO => 5,
        mode::SOCKET => 6,
        mode::SYMLINK => 7,
        _ => 0,
    }
}

mod feature {
    pub(super) const COMPAT_HAS_JOURNAL: u32 = 0x4;
    pub(super) const COMPAT_EXT_ATTR: u32 = 0x8;
    pub(super) const COMPAT_SPARSE_SUPER2: u32 = 0x200;
    pub(super) const INCOMPAT_FILETYPE: u32 = 0x2;
    pub(super) const INCOMPAT_EXTENTS: u32 = 0x40;
    pub(super) const INCOMPAT_FLEX_BG: u32 = 0x200;
    pub(super) const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
    pub(super) const RO_COMPAT_LARGE_FILE: u32 = 0x2;
    pub(super) const RO_COMPAT_DIR_NLINK: u32 = 0x20;
    pub(super) const RO_COMPAT_EXTRA_ISIZE: u32 = 0x40;
}

/// `EXT4_EXTENTS_FL`.
pub(crate) const EXTENTS_FLAG: u32 = 0x8_0000;
const EXTENT_MAGIC: u16 = 0xF30A;

pub(crate) fn put16(buf: &mut [u8], at: usize, value: u16) {
    buf[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn put32(buf: &mut [u8], at: usize, value: u32) {
    buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Everything the superblock records.
#[derive(Debug, Clone)]
pub(crate) struct Superblock {
    pub(crate) blocks: u32,
    pub(crate) free_blocks: u32,
    pub(crate) inodes_per_group: u32,
    pub(crate) groups: u32,
    pub(crate) free_inodes: u32,
    pub(crate) journal: Option<[u8; 60]>,
    pub(crate) journal_size: u64,
    pub(crate) uuid: [u8; 16],
    pub(crate) label: [u8; 16],
    pub(crate) hash_seed: [u8; 16],
    pub(crate) created: u32,
    /// Backups in groups 1 and powers of 3, 5 and 7 (`sparse_super`)
    /// rather than none at all (`sparse_super2`).
    pub(crate) sparse_super: bool,
}

impl Superblock {
    /// The 1024-byte superblock as group `group` holds it: the primary at
    /// byte 1024 of the disk for group 0, a backup at the start of the
    /// group otherwise.
    pub(crate) fn encode(&self, group: u16) -> [u8; 1024] {
        let mut sb = [0u8; 1024];
        put32(&mut sb, 0x00, self.inodes_per_group * self.groups);
        put32(&mut sb, 0x04, self.blocks);
        put32(&mut sb, 0x0C, self.free_blocks);
        put32(&mut sb, 0x10, self.free_inodes);
        put32(&mut sb, 0x14, 0); // first data block: 0 with 4 KiB blocks
        put32(&mut sb, 0x18, 2); // log2(block size) - 10
        put32(&mut sb, 0x1C, 2); // cluster size = block size
        put32(&mut sb, 0x20, BLOCKS_PER_GROUP);
        put32(&mut sb, 0x24, BLOCKS_PER_GROUP);
        put32(&mut sb, 0x28, self.inodes_per_group);
        put32(&mut sb, 0x30, self.created); // last write
        put16(&mut sb, 0x36, u16::MAX); // no mount-count checks
        put16(&mut sb, 0x38, 0xEF53);
        put16(&mut sb, 0x3A, 1); // cleanly unmounted
        put16(&mut sb, 0x3C, 1); // on errors: continue
        put32(&mut sb, 0x40, self.created); // last check
        put32(&mut sb, 0x4C, 1); // dynamic revision
        put32(&mut sb, 0x54, FIRST_INO);
        put16(&mut sb, 0x58, INODE_SIZE as u16);
        put16(&mut sb, 0x5A, group);
        let mut compat = feature::COMPAT_EXT_ATTR;
        if !self.sparse_super {
            compat |= feature::COMPAT_SPARSE_SUPER2;
        }
        if self.journal.is_some() {
            compat |= feature::COMPAT_HAS_JOURNAL;
        }
        put32(&mut sb, 0x5C, compat);
        put32(
            &mut sb,
            0x60,
            feature::INCOMPAT_FILETYPE | feature::INCOMPAT_EXTENTS | feature::INCOMPAT_FLEX_BG,
        );
        let sparse = if self.sparse_super {
            feature::RO_COMPAT_SPARSE_SUPER
        } else {
            0
        };
        put32(
            &mut sb,
            0x64,
            sparse
                | feature::RO_COMPAT_LARGE_FILE
                | feature::RO_COMPAT_DIR_NLINK
                | feature::RO_COMPAT_EXTRA_ISIZE,
        );
        sb[0x68..0x78].copy_from_slice(&self.uuid);
        sb[0x78..0x88].copy_from_slice(&self.label);
        sb[0xEC..0xFC].copy_from_slice(&self.hash_seed);
        sb[0xFC] = 1; // default directory hash: half MD4
        put32(&mut sb, 0x108, self.created); // mkfs time
        if let Some(blocks) = &self.journal {
            put32(&mut sb, 0xE0, JOURNAL_INO);
            sb[0xFD] = 1; // s_jnl_blocks holds a copy of the journal's i_block
            sb[0x10C..0x10C + 60].copy_from_slice(blocks);
            put32(&mut sb, 0x10C + 60, (self.journal_size >> 32) as u32);
            put32(&mut sb, 0x10C + 64, self.journal_size as u32);
        }
        put16(&mut sb, 0x15C, EXTRA_ISIZE); // min extra isize
        put16(&mut sb, 0x15E, EXTRA_ISIZE); // wanted extra isize
        put32(&mut sb, 0x160, 1); // signed directory hash, as x86 mke2fs sets
        sb[0x174] = 4; // 16 groups per flex group
        // s_backup_bgs (0x24C) stay zero: with sparse_super2 that means no
        // backup superblocks, so nothing but group 0 holds metadata.
        sb
    }
}

/// One block group's descriptor.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GroupDesc {
    pub(crate) block_bitmap: u32,
    pub(crate) inode_bitmap: u32,
    pub(crate) inode_table: u32,
    pub(crate) free_blocks: u16,
    pub(crate) free_inodes: u16,
    pub(crate) used_dirs: u16,
}

impl GroupDesc {
    pub(crate) fn encode(&self, out: &mut [u8]) {
        put32(out, 0x00, self.block_bitmap);
        put32(out, 0x04, self.inode_bitmap);
        put32(out, 0x08, self.inode_table);
        put16(out, 0x0C, self.free_blocks);
        put16(out, 0x0E, self.free_inodes);
        put16(out, 0x10, self.used_dirs);
    }
}

/// A contiguous run of blocks holding part of a file, at a logical offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Extent {
    pub(crate) logical: u32,
    pub(crate) start: u32,
    pub(crate) len: u32,
}

/// Splits the runs of a file (in logical order) into extents of at most
/// [`MAX_EXTENT_BLOCKS`].
pub(crate) fn extents(runs: &[(u32, u32)]) -> Vec<Extent> {
    let mut out = Vec::new();
    let mut logical = 0;
    for &(mut start, mut len) in runs {
        while len > 0 {
            let piece = len.min(MAX_EXTENT_BLOCKS);
            out.push(Extent {
                logical,
                start,
                len: piece,
            });
            logical += piece;
            start += piece;
            len -= piece;
        }
    }
    out
}

fn extent_header(out: &mut [u8], entries: usize, max: usize, depth: u16) {
    put16(out, 0, EXTENT_MAGIC);
    put16(out, 2, entries as u16);
    put16(out, 4, max as u16);
    put16(out, 6, depth);
}

fn extent_entry(out: &mut [u8], extent: &Extent) {
    put32(out, 0, extent.logical);
    put16(out, 4, extent.len as u16);
    put16(out, 6, 0); // start, high 16 bits
    put32(out, 8, extent.start);
}

/// The inode's `i_block` for extents that fit in it.
pub(crate) fn inline_extents(extents: &[Extent]) -> [u8; 60] {
    debug_assert!(extents.len() <= INODE_EXTENTS);
    let mut block = [0u8; 60];
    extent_header(&mut block, extents.len(), INODE_EXTENTS, 0);
    for (slot, extent) in extents.iter().enumerate() {
        extent_entry(&mut block[12 + slot * 12..], extent);
    }
    block
}

/// The inode's `i_block` pointing at leaf blocks, and the leaves' contents.
pub(crate) fn indexed_extents(extents: &[Extent], leaves: &[u32]) -> ([u8; 60], Vec<[u8; BLOCK]>) {
    debug_assert!(leaves.len() <= INODE_EXTENTS);
    let mut root = [0u8; 60];
    extent_header(&mut root, leaves.len(), INODE_EXTENTS, 1);
    let mut blocks = Vec::with_capacity(leaves.len());
    for (slot, (chunk, &leaf)) in extents.chunks(LEAF_EXTENTS).zip(leaves).enumerate() {
        let index = &mut root[12 + slot * 12..];
        put32(index, 0, chunk[0].logical);
        put32(index, 4, leaf);
        let mut block = [0u8; BLOCK];
        extent_header(&mut block, chunk.len(), LEAF_EXTENTS, 0);
        for (i, extent) in chunk.iter().enumerate() {
            extent_entry(&mut block[12 + i * 12..], extent);
        }
        blocks.push(block);
    }
    (root, blocks)
}

/// Directory entries, packed into blocks. Every entry fits in one block and
/// the last entry of a block stretches to its end.
pub(crate) fn directory_blocks(entries: &[(&[u8], u32, u8)], min_blocks: usize) -> Vec<u8> {
    let mut data = Vec::new();
    let mut block = vec![0u8; BLOCK];
    let mut used = 0;
    let mut last: Option<usize> = None;
    for &(name, ino, kind) in entries {
        let len = (8 + name.len()).next_multiple_of(4);
        if used + len > BLOCK {
            stretch(&mut block, last, used);
            data.extend_from_slice(&block);
            block.fill(0);
            used = 0;
        }
        put32(&mut block, used, ino);
        put16(&mut block, used + 4, len as u16);
        block[used + 6] = name.len() as u8;
        block[used + 7] = kind;
        block[used + 8..used + 8 + name.len()].copy_from_slice(name);
        last = Some(used);
        used += len;
    }
    stretch(&mut block, last, used);
    data.extend_from_slice(&block);
    while data.len() < min_blocks * BLOCK {
        // An empty block: one unused entry spanning all of it.
        let mut empty = [0u8; BLOCK];
        put16(&mut empty, 4, BLOCK as u16);
        data.extend_from_slice(&empty);
    }
    data
}

fn stretch(block: &mut [u8], last: Option<usize>, used: usize) {
    if let Some(at) = last {
        let len = u16::from_le_bytes([block[at + 4], block[at + 5]]) as usize;
        put16(block, at + 4, (len + BLOCK - used) as u16);
    }
}

/// A jbd2 journal superblock (big-endian) for an empty, clean journal.
pub(crate) fn journal_superblock(blocks: u32, uuid: &[u8; 16]) -> [u8; 1024] {
    let mut jsb = [0u8; 1024];
    let mut put = |at: usize, value: u32| jsb[at..at + 4].copy_from_slice(&value.to_be_bytes());
    put(0x00, 0xC03B_3998); // magic
    put(0x04, 4); // superblock, version 2
    put(0x0C, BLOCK as u32);
    put(0x10, blocks);
    put(0x14, 1); // first log block
    put(0x18, 1); // first expected commit
    put(0x40, 1); // one file system uses it
    jsb[0x30..0x40].copy_from_slice(uuid);
    jsb
}

/// The journal size mke2fs picks for a file system of `blocks`.
pub(crate) fn journal_blocks(blocks: u64) -> u32 {
    match blocks {
        0..32_768 => 1_024,
        32_768..262_144 => 4_096,
        262_144..524_288 => 8_192,
        524_288..4_194_304 => 16_384,
        4_194_304..8_388_608 => 32_768,
        8_388_608..16_777_216 => 65_536,
        _ => 262_144,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extents_split_at_the_maximum_length() {
        let split = extents(&[(100, MAX_EXTENT_BLOCKS + 5)]);
        assert_eq!(
            split,
            vec![
                Extent {
                    logical: 0,
                    start: 100,
                    len: MAX_EXTENT_BLOCKS
                },
                Extent {
                    logical: MAX_EXTENT_BLOCKS,
                    start: 100 + MAX_EXTENT_BLOCKS,
                    len: 5
                },
            ]
        );
    }

    #[test]
    fn directory_entries_fill_their_block() {
        let data = directory_blocks(&[(b".", 2, 2), (b"..", 2, 2), (b"etc", 12, 2)], 1);
        assert_eq!(data.len(), BLOCK);
        // "." is 12 bytes, ".." 12, and "etc" takes the rest of the block.
        assert_eq!(u16::from_le_bytes([data[4], data[5]]), 12);
        assert_eq!(u16::from_le_bytes([data[16], data[17]]), 12);
        assert_eq!(
            u16::from_le_bytes([data[28], data[29]]) as usize,
            BLOCK - 24
        );
        assert_eq!(&data[32..35], b"etc");
    }

    #[test]
    fn directories_spill_into_new_blocks_and_pad() {
        let name = [b'x'; 255];
        let entries: Vec<_> = (0..20).map(|i| (&name[..], 12 + i, 1u8)).collect();
        let data = directory_blocks(&entries, 4);
        // 264 bytes per entry, 15 per block: two blocks, padded to four.
        assert_eq!(data.len(), 4 * BLOCK);
        assert_eq!(
            u16::from_le_bytes([data[3 * BLOCK + 4], data[3 * BLOCK + 5]]) as usize,
            BLOCK
        );
    }
}
