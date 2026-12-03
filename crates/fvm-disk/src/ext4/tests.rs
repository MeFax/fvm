use std::io::Cursor;

use tar::{Builder as TarBuilder, EntryType, Header};

use super::*;
use crate::MemoryDisk;

fn u16_at(disk: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([disk[at], disk[at + 1]])
}

fn u32_at(disk: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(disk[at..at + 4].try_into().expect("4 bytes"))
}

fn header(kind: EntryType, mode: u32, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_size(size);
    header.set_uid(1000);
    header.set_gid(1000);
    header.set_mtime(1_700_000_000);
    header
}

fn sample_archive() -> Vec<u8> {
    let mut tar = TarBuilder::new(Vec::new());
    for (kind, mode, path, data) in [
        (EntryType::Directory, 0o755, "./", &b""[..]),
        (EntryType::Directory, 0o755, "etc/", b""),
        (EntryType::Regular, 0o644, "etc/hostname", b"fvm\n"),
        (EntryType::Regular, 0o644, "empty", b""),
        (EntryType::Fifo, 0o600, "run/pipe", b""),
    ] {
        let mut h = header(kind, mode, data.len() as u64);
        tar.append_data(&mut h, path, data).expect("append");
    }
    let big = vec![0xAB; 3 * BLOCK + 17];
    let mut h = header(EntryType::Regular, 0o755, big.len() as u64);
    tar.append_data(&mut h, "usr/bin/big", big.as_slice())
        .expect("big file");
    let mut link = header(EntryType::Symlink, 0o777, 0);
    tar.append_link(&mut link, "bin", "usr/bin")
        .expect("symlink");
    let mut long = header(EntryType::Symlink, 0o777, 0);
    tar.append_link(&mut long, "deep", "a".repeat(100))
        .expect("long symlink");
    let mut hard = header(EntryType::Link, 0o755, 0);
    tar.append_link(&mut hard, "usr/bin/big2", "usr/bin/big")
        .expect("hard link");
    let mut device = header(EntryType::Char, 0o666, 0);
    device.set_device_major(1).expect("major");
    device.set_device_minor(3).expect("minor");
    tar.append_data(&mut device, "dev/null", &b""[..])
        .expect("device");
    tar.into_inner().expect("finish")
}

#[test]
fn builds_a_consistent_superblock_from_an_archive() {
    let archive = sample_archive();
    let size = ArchiveSize {
        bytes: archive.len() as u64,
        entries: 12,
    };
    let mut disk = MemoryDisk::default();
    let report = from_tar(
        Cursor::new(&archive),
        size,
        &mut &mut disk,
        &Options::new("test"),
    )
    .expect("build");
    (&mut disk).finish(report.bytes).expect("finish");
    let bytes = &disk.bytes;

    assert_eq!(u16_at(bytes, 1024 + 0x38), 0xEF53);
    assert_eq!(
        u64::from(u32_at(bytes, 1024 + 0x04)) * BLOCK_BYTES,
        report.bytes
    );
    assert_eq!(&bytes[1024 + 0x78..1024 + 0x7C], b"test");
    // 11 reserved and lost+found; etc, run, usr, usr/bin, dev; hostname,
    // empty, pipe, big (big2 shares it), bin, deep, null.
    assert_eq!(report.inodes, 11 + 5 + 7);
    let inodes_count = u32_at(bytes, 1024);
    let free_inodes = u32_at(bytes, 1024 + 0x10);
    assert_eq!(inodes_count - free_inodes, report.inodes);
}

#[test]
fn blank_disks_have_a_journal_and_free_space() {
    let mut disk = MemoryDisk::default();
    let report = blank(64 << 20, &mut &mut disk, &Options::new("rw")).expect("build");
    assert_eq!(report.bytes, 64 << 20);
    let sb = &disk.bytes[1024..2048];
    assert_eq!(u32_at(sb, 0x5C) & 0x4, 0x4, "has_journal");
    assert_eq!(u32_at(sb, 0xE0), JOURNAL_INO);
    let free = u32_at(sb, 0x0C);
    assert!(free > 14_000, "most of the disk is free, got {free}");
}

#[test]
fn rejects_archives_escaping_or_duplicating_paths() {
    assert_eq!(clean(b"./a/../b"), None);
    assert_eq!(clean(b"./usr//bin/").as_deref(), Some(&b"usr/bin"[..]));
    assert_eq!(split(b"usr/bin/env"), (&b"usr/bin"[..], &b"env"[..]));

    let mut tar = TarBuilder::new(Vec::new());
    for _ in 0..2 {
        let mut h = header(EntryType::Regular, 0o644, 1);
        tar.append_data(&mut h, "twice", &b"x"[..]).expect("append");
    }
    let archive = tar.into_inner().expect("finish");
    let size = ArchiveSize {
        bytes: archive.len() as u64,
        entries: 2,
    };
    let mut disk = MemoryDisk::default();
    let err = from_tar(
        Cursor::new(&archive),
        size,
        &mut &mut disk,
        &Options::new("x"),
    )
    .expect_err("duplicate");
    assert!(err.to_string().contains("twice"));
}

#[test]
fn inode_counts_fit_whole_table_blocks() {
    assert_eq!(inodes_per_group(1, 1), Some(16));
    assert_eq!(inodes_per_group(100, 3), Some(48));
    assert_eq!(inodes_per_group(40_000, 1), None);
}

#[test]
fn backups_sit_in_group_one_and_powers_of_three_five_and_seven() {
    let groups: Vec<u64> = (0..100).filter(|&g| super::has_backup(g)).collect();
    assert_eq!(groups, [1, 3, 5, 7, 9, 25, 27, 49, 81]);
}
