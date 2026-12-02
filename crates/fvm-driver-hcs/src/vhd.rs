//! Fixed VHD: a raw disk image followed by a 512-byte footer.
//!
//! HCS attaches only VHD and VHDX files. fvm's image disks are raw ext4
//! images, and a fixed VHD is exactly that plus a footer, so turning one
//! into the other costs a 512-byte append instead of a copy. The layout
//! follows the Virtual Hard Disk Image Format Specification.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Size of the footer, and the sector size the disk must be a multiple of.
pub const FOOTER_SIZE: u64 = 512;

/// Seconds between the Unix epoch and the VHD epoch (2000-01-01 UTC).
const VHD_EPOCH: Duration = Duration::from_secs(946_684_800);

/// Builds the footer of a fixed VHD whose data part is `disk_size` bytes.
pub fn fixed_footer(disk_size: u64, timestamp: u32, unique_id: [u8; 16]) -> [u8; 512] {
    let mut footer = [0u8; 512];
    footer[0..8].copy_from_slice(b"conectix");
    footer[8..12].copy_from_slice(&2u32.to_be_bytes()); // features: reserved bit
    footer[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // format version
    footer[16..24].copy_from_slice(&u64::MAX.to_be_bytes()); // no dynamic header
    footer[24..28].copy_from_slice(&timestamp.to_be_bytes());
    footer[28..32].copy_from_slice(&creator());
    footer[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // creator version
    footer[36..40].copy_from_slice(b"Wi2k"); // creator host OS
    footer[40..48].copy_from_slice(&disk_size.to_be_bytes()); // original size
    footer[48..56].copy_from_slice(&disk_size.to_be_bytes()); // current size
    let (cylinders, heads, sectors) = geometry(disk_size);
    footer[56..58].copy_from_slice(&cylinders.to_be_bytes());
    footer[58] = heads;
    footer[59] = sectors;
    footer[60..64].copy_from_slice(&2u32.to_be_bytes()); // disk type: fixed
    footer[68..84].copy_from_slice(&unique_id);
    let checksum = checksum(&footer);
    footer[64..68].copy_from_slice(&checksum.to_be_bytes());
    footer
}

/// Appends a fixed-VHD footer to the raw image at `path`.
pub fn append_footer(path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new().append(true).open(path)?;
    let size = file.metadata()?.len();
    if size % FOOTER_SIZE != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a whole number of sectors", path.display()),
        ));
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH + VHD_EPOCH)
        .map_or(0, |age| u32::try_from(age.as_secs()).unwrap_or(u32::MAX));
    let footer = fixed_footer(size, timestamp, *uuid::Uuid::new_v4().as_bytes());
    file.write_all(&footer)?;
    file.sync_all()
}

/// `fvm ` style creator application tag, from the product name.
fn creator() -> [u8; 4] {
    let mut tag = *b"    ";
    for (slot, byte) in tag.iter_mut().zip(fvm_core::brand::NAME.bytes()) {
        *slot = byte;
    }
    tag
}

/// One's complement of the byte sum, with the checksum field still zero.
fn checksum(footer: &[u8; 512]) -> u32 {
    !footer.iter().map(|&byte| u32::from(byte)).sum::<u32>()
}

/// Cylinder, head and sector-per-track values, per the specification's
/// algorithm. Only legacy tools read them, but HCS validates the footer.
fn geometry(disk_size: u64) -> (u16, u8, u8) {
    const MAX: u64 = 65_535 * 16 * 255;
    let total = (disk_size / FOOTER_SIZE).min(MAX);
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
        let footer = fixed_footer(8 << 30, 1234, [7; 16]);
        assert_eq!(&footer[0..8], b"conectix");
        assert_eq!(
            u64::from_be_bytes(footer[48..56].try_into().expect("8")),
            8 << 30
        );
        assert_eq!(u32::from_be_bytes(footer[60..64].try_into().expect("4")), 2);
        assert_eq!(&footer[68..84], &[7; 16]);
        let mut zeroed = footer;
        zeroed[64..68].fill(0);
        assert_eq!(
            u32::from_be_bytes(footer[64..68].try_into().expect("4")),
            checksum(&zeroed)
        );
    }

    #[test]
    fn appends_one_footer_to_a_whole_number_of_sectors() {
        let path = std::env::temp_dir().join(format!("fvm-vhd-test-{}.vhd", std::process::id()));
        std::fs::write(&path, vec![0u8; 4096]).expect("write");
        append_footer(&path).expect("append");
        let bytes = std::fs::read(&path).expect("read");
        assert_eq!(bytes.len(), 4096 + 512);
        assert_eq!(&bytes[4096..4104], b"conectix");
        std::fs::write(&path, vec![0u8; 100]).expect("write");
        assert!(append_footer(&path).is_err());
        std::fs::remove_file(&path).expect("cleanup");
    }
}
