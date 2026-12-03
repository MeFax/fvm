//! Copying disk files without filling their holes.
//!
//! A VM's writable disk is mostly holes on Linux (a sparse raw file) and
//! compact on Windows (a dynamic VHD stores only written blocks). A plain
//! copy of the raw file would write every hole out as zeros, so on Linux the
//! copy is a reflink where the file system offers one (btrfs, XFS), else
//! only the data ranges, found with `SEEK_DATA` and `SEEK_HOLE`.

use std::fs;
use std::io;
use std::path::Path;

/// Copies the disk at `from` to `to` (replaced if present), keeping holes.
pub fn copy_disk(from: &Path, to: &Path) -> io::Result<()> {
    let staged = to.with_extension("copying");
    let result = copy_into(from, &staged).and_then(|()| fs::rename(&staged, to));
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

#[cfg(target_os = "linux")]
fn copy_into(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    /// `FICLONE`: share every block with the source.
    const FICLONE: libc::Ioctl = 0x4004_9409;

    let source = fs::File::open(from)?;
    let target = fs::File::create(to)?;
    let len = source.metadata()?.len();
    // SAFETY: plain ioctl on two open files.
    if unsafe { libc::ioctl(target.as_raw_fd(), FICLONE, source.as_raw_fd()) } == 0 {
        return target.sync_all();
    }
    target.set_len(len)?;
    let mut buf = vec![0u8; 1 << 20];
    let mut offset: i64 = 0;
    let end = i64::try_from(len).map_err(io::Error::other)?;
    while offset < end {
        // SAFETY: lseek on an open file; no memory involved.
        let data = unsafe { libc::lseek(source.as_raw_fd(), offset, libc::SEEK_DATA) };
        if data < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENXIO) {
                break; // Nothing but a hole to the end.
            }
            return Err(err);
        }
        // SAFETY: as above.
        let hole = unsafe { libc::lseek(source.as_raw_fd(), data, libc::SEEK_HOLE) };
        let hole = if hole < 0 { end } else { hole };
        let mut at = data;
        while at < hole {
            let want = usize::try_from((hole - at).min(buf.len() as i64)).unwrap_or(buf.len());
            let read = source.read_at(&mut buf[..want], at as u64)?;
            if read == 0 {
                break;
            }
            target.write_all_at(&buf[..read], at as u64)?;
            at += read as i64;
        }
        offset = hole;
    }
    target.sync_all()
}

#[cfg(not(target_os = "linux"))]
fn copy_into(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to)?;
    // Flushing needs write access on Windows.
    fs::OpenOptions::new().write(true).open(to)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_data_and_keeps_size() {
        let dir = std::env::temp_dir().join(format!("fvm-copy-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let from = dir.join("disk.img");
        let file = fs::File::create(&from).expect("create");
        file.set_len(64 << 20).expect("sparse");
        #[cfg(unix)]
        std::os::unix::fs::FileExt::write_all_at(&file, b"start", 0).expect("write");
        #[cfg(unix)]
        std::os::unix::fs::FileExt::write_all_at(&file, b"middle", 40 << 20).expect("write");
        #[cfg(windows)]
        std::os::windows::fs::FileExt::seek_write(&file, b"start", 0).expect("write");
        drop(file);

        let to = dir.join("copy.img");
        copy_disk(&from, &to).expect("copy");
        let copied = fs::read(&to).expect("read");
        assert_eq!(copied.len(), 64 << 20);
        assert_eq!(&copied[..5], b"start");
        #[cfg(unix)]
        assert_eq!(&copied[40 << 20..(40 << 20) + 6], b"middle");
        assert!(!dir.join("copy.copying").exists());
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
