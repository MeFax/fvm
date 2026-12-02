//! Extended attributes: in the inode when they fit, else in one block.

use super::layout::{BLOCK, INLINE_XATTR_START, INODE_SIZE, put16, put32};

const MAGIC: u32 = 0xEA02_0000;
/// Header of an attribute block.
const BLOCK_HEADER: usize = 32;
/// Fixed part of an entry, before the name.
const ENTRY_HEADER: usize = 16;

/// One attribute, its name split into the ext4 prefix index and the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Xattr {
    index: u8,
    name: Vec<u8>,
    value: Vec<u8>,
}

impl Xattr {
    /// Maps a full attribute name. `None` for names ext4 cannot hold as
    /// given: POSIX ACLs, stored on disk in a different format than tar
    /// carries them, and unknown namespaces.
    pub(crate) fn new(name: &[u8], value: &[u8]) -> Option<Self> {
        const PREFIXES: [(&[u8], u8); 4] = [
            (b"user.", 1),
            (b"trusted.", 4),
            (b"security.", 6),
            (b"system.", 7),
        ];
        if name.starts_with(b"system.posix_acl_") {
            return None;
        }
        let (index, rest) = PREFIXES
            .iter()
            .find_map(|&(prefix, index)| Some((index, name.strip_prefix(prefix)?)))?;
        (!rest.is_empty() && rest.len() <= 255).then(|| Self {
            index,
            name: rest.to_vec(),
            value: value.to_vec(),
        })
    }

    fn entry_len(&self) -> usize {
        (ENTRY_HEADER + self.name.len()).next_multiple_of(4)
    }

    fn value_len(&self) -> usize {
        self.value.len().next_multiple_of(4)
    }

    /// `ext4_xattr_hash_entry`.
    fn hash(&self) -> u32 {
        let mut hash: u32 = 0;
        for &byte in &self.name {
            hash = (hash << 5) ^ (hash >> 27) ^ u32::from(byte);
        }
        for word in self.value.chunks(4) {
            let mut padded = [0u8; 4];
            padded[..word.len()].copy_from_slice(word);
            hash = (hash << 16) ^ (hash >> 16) ^ u32::from_le_bytes(padded);
        }
        hash
    }
}

/// Sorts attributes the way ext4 searches them in a block.
pub(crate) fn sort(xattrs: &mut [Xattr]) {
    xattrs.sort_by(|a, b| (a.index, a.name.len(), &a.name).cmp(&(b.index, b.name.len(), &b.name)));
}

/// Writes the attributes into the inode's spare space, if they fit.
pub(crate) fn encode_inline(xattrs: &[Xattr], inode: &mut [u8; INODE_SIZE]) -> bool {
    let region = &mut inode[INLINE_XATTR_START..];
    // Entries start after the magic; value offsets count from there.
    let first = 4;
    match pack(xattrs, region, first, first) {
        Some(_) => {
            put32(region, 0, MAGIC);
            true
        }
        None => false,
    }
}

/// An attribute block holding all of `xattrs`, or `None` if they do not fit
/// in one block.
pub(crate) fn encode_block(xattrs: &[Xattr]) -> Option<Vec<u8>> {
    let mut block = vec![0u8; BLOCK];
    let hashes = pack(xattrs, &mut block, BLOCK_HEADER, 0)?;
    put32(&mut block, 0, MAGIC);
    put32(&mut block, 4, 1); // reference count
    put32(&mut block, 8, 1); // blocks
    let mut hash: u32 = 0;
    for entry in hashes {
        if entry == 0 {
            hash = 0;
            break;
        }
        hash = (hash << 16) ^ (hash >> 16) ^ entry;
    }
    put32(&mut block, 12, hash);
    Some(block)
}

/// Entries from `entries_at`, values packed down from the end of `region`,
/// value offsets relative to `base`. Returns the entry hashes.
fn pack(xattrs: &[Xattr], region: &mut [u8], entries_at: usize, base: usize) -> Option<Vec<u32>> {
    let entries_end = entries_at + xattrs.iter().map(Xattr::entry_len).sum::<usize>();
    let values: usize = xattrs.iter().map(Xattr::value_len).sum();
    // Four zero bytes end the entry list.
    if entries_end + 4 + values > region.len() {
        return None;
    }
    let mut at = entries_at;
    let mut value_at = region.len();
    let mut hashes = Vec::with_capacity(xattrs.len());
    for xattr in xattrs {
        value_at -= xattr.value_len();
        region[value_at..value_at + xattr.value.len()].copy_from_slice(&xattr.value);
        let hash = xattr.hash();
        region[at] = xattr.name.len() as u8;
        region[at + 1] = xattr.index;
        put16(region, at + 2, (value_at - base) as u16);
        put32(region, at + 4, 0); // value in this region, not an inode
        put32(region, at + 8, xattr.value.len() as u32);
        put32(region, at + 12, hash);
        region[at + ENTRY_HEADER..at + ENTRY_HEADER + xattr.name.len()]
            .copy_from_slice(&xattr.name);
        at += xattr.entry_len();
        hashes.push(hash);
    }
    Some(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capability() -> Xattr {
        Xattr::new(
            b"security.capability",
            &[1, 0, 0, 2, 0, 32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        )
        .expect("known namespace")
    }

    #[test]
    fn names_map_to_ext4_prefixes() {
        assert_eq!(capability().index, 6);
        assert_eq!(capability().name, b"capability");
        assert!(Xattr::new(b"system.posix_acl_access", b"x").is_none());
        assert!(Xattr::new(b"weird.name", b"x").is_none());
        assert!(Xattr::new(b"user.", b"x").is_none());
    }

    #[test]
    fn a_capability_fits_in_the_inode() {
        let mut inode = [0u8; INODE_SIZE];
        assert!(encode_inline(&[capability()], &mut inode));
        let region = &inode[INLINE_XATTR_START..];
        assert_eq!(
            u32::from_le_bytes(region[0..4].try_into().expect("4")),
            MAGIC
        );
        assert_eq!(region[4], 10); // name length
        assert_eq!(region[5], 6); // security.
        let offset = u16::from_le_bytes([region[6], region[7]]) as usize;
        assert_eq!(
            &region[4 + offset..4 + offset + 20],
            &capability().value[..]
        );
    }

    #[test]
    fn large_values_go_to_a_block() {
        let big = Xattr::new(b"user.big", &[7; 200]).expect("user");
        let mut inode = [0u8; INODE_SIZE];
        assert!(!encode_inline(std::slice::from_ref(&big), &mut inode));
        let block = encode_block(&[big]).expect("fits a block");
        assert_eq!(
            u32::from_le_bytes(block[0..4].try_into().expect("4")),
            MAGIC
        );
        assert!(encode_block(&[Xattr::new(b"user.huge", &[1; BLOCK]).expect("user")]).is_none());
    }
}
