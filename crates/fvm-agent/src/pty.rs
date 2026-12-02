//! Pseudo-terminals for interactive execs.

use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};

use rustix::fs::{Mode, OFlags};
use rustix::pty::OpenptFlags;
use rustix::termios::Winsize;
use tokio::io::unix::AsyncFd;

/// Terminal size used when the host sends none.
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_COLS: u16 = 80;

/// The agent's end of a pseudo-terminal, readable and writable without
/// blocking the runtime.
#[derive(Debug)]
pub(crate) struct PtyMaster {
    fd: AsyncFd<OwnedFd>,
}

/// Opens a pseudo-terminal of the given size. Returns the master end and the
/// slave end, which becomes the process's stdin, stdout and stderr.
pub(crate) fn open(size: Winsize) -> io::Result<(PtyMaster, OwnedFd)> {
    let master =
        rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    rustix::pty::grantpt(&master)?;
    rustix::pty::unlockpt(&master)?;
    let name = rustix::pty::ptsname(&master, Vec::new())?;
    let slave = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    rustix::termios::tcsetwinsize(&master, size)?;
    let flags = rustix::fs::fcntl_getfl(&master)?;
    rustix::fs::fcntl_setfl(&master, flags | OFlags::NONBLOCK)?;
    // SAFETY: `master` is an open descriptor that the `AsyncFd` owns from now
    // on; an `OwnedFd` always reports the same descriptor and keeps it open
    // until dropped.
    let fd = unsafe { AsyncFd::register(master)? };
    Ok((PtyMaster { fd }, slave))
}

impl PtyMaster {
    /// Reads terminal output. Returns 0 once every process holding the
    /// terminal has closed it.
    pub(crate) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.fd.readable().await?;
            match ready.try_io(|fd| rustix::io::read(fd.get_ref(), &mut *buf).map_err(Into::into)) {
                Ok(Ok(read)) => return Ok(read),
                // Linux reports a closed slave side as EIO, not as EOF.
                Ok(Err(err)) if err.raw_os_error() == Some(libc::EIO) => return Ok(0),
                Ok(Err(err)) => return Err(err),
                Err(_would_block) => {}
            }
        }
    }

    /// Writes input to the terminal.
    pub(crate) async fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let mut ready = self.fd.writable().await?;
            match ready.try_io(|fd| rustix::io::write(fd.get_ref(), data).map_err(Into::into)) {
                Ok(Ok(written)) => data = &data[written..],
                Ok(Err(err)) => return Err(err),
                Err(_would_block) => {}
            }
        }
        Ok(())
    }

    /// Changes the terminal size; the kernel sends SIGWINCH to the
    /// foreground process group.
    pub(crate) fn resize(&self, size: Winsize) -> io::Result<()> {
        Ok(rustix::termios::tcsetwinsize(self.fd.get_ref(), size)?)
    }
}

/// Builds a terminal size from the host's values, falling back to 80x24 for
/// a zero dimension.
pub(crate) fn winsize(rows: u32, cols: u32) -> Winsize {
    let clamp = |value: u32, default: u16| match value {
        0 => default,
        value => u16::try_from(value).unwrap_or(u16::MAX),
    };
    Winsize {
        ws_row: clamp(rows, DEFAULT_ROWS),
        ws_col: clamp(cols, DEFAULT_COLS),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Runs in the child between fork and exec: makes the terminal on fd 0 the
/// controlling terminal of a new session.
pub(crate) fn become_session_leader() -> io::Result<()> {
    rustix::process::setsid()?;
    // SAFETY: fd 0 is the slave end installed as stdin by the spawn and stays
    // open until exec.
    let stdin = unsafe { BorrowedFd::borrow_raw(0) };
    rustix::process::ioctl_tiocsctty(stdin)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winsize_defaults_and_clamps() {
        let size = winsize(0, 0);
        assert_eq!((size.ws_row, size.ws_col), (24, 80));
        let size = winsize(50, 1_000_000);
        assert_eq!((size.ws_row, size.ws_col), (50, u16::MAX));
    }
}
