//! Host terminal handling: raw mode, size and resize events.
//!
//! The session forwards raw bytes in both directions and never interprets
//! them, so colours, mouse reporting and OSC sequences pass through untouched.
//! This crate only does what the bytes cannot carry: put the local terminal in
//! raw mode and report its size.

use std::io::{self, IsTerminal};

/// Terminal dimensions in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    /// Rows.
    pub rows: u16,
    /// Columns.
    pub cols: u16,
}

/// Whether both stdin and stdout are terminals, i.e. an interactive session
/// makes sense.
pub fn is_interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Whether stdin is a terminal.
pub fn stdin_is_terminal() -> bool {
    io::stdin().is_terminal()
}

/// Current size of the terminal.
pub fn size() -> io::Result<TermSize> {
    let (cols, rows) = crossterm::terminal::size()?;
    Ok(TermSize { rows, cols })
}

/// Keeps the terminal in raw mode while alive and restores it when dropped,
/// including on early returns and panics that unwind.
#[derive(Debug)]
pub struct RawMode {
    _private: (),
}

impl RawMode {
    /// Switches the terminal to raw mode.
    pub fn enable() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self { _private: () })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Stream of terminal size changes.
#[derive(Debug)]
pub struct Resizes {
    last: Option<TermSize>,
    source: ResizeSource,
}

#[derive(Debug)]
enum ResizeSource {
    #[cfg(unix)]
    Signal(tokio::signal::unix::Signal),
    #[cfg_attr(unix, allow(dead_code))]
    Poll(tokio::time::Interval),
}

impl Resizes {
    /// Starts watching. On Unix it listens for `SIGWINCH`; elsewhere it polls.
    pub fn watch() -> io::Result<Self> {
        let last = size().ok();
        #[cfg(unix)]
        let source = ResizeSource::Signal(tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::window_change(),
        )?);
        #[cfg(not(unix))]
        let source =
            ResizeSource::Poll(tokio::time::interval(std::time::Duration::from_millis(250)));
        Ok(Self { last, source })
    }

    /// Waits for the next size change. Returns `None` when watching ends.
    pub async fn next(&mut self) -> Option<TermSize> {
        loop {
            match &mut self.source {
                #[cfg(unix)]
                ResizeSource::Signal(signal) => signal.recv().await?,
                ResizeSource::Poll(interval) => {
                    interval.tick().await;
                }
            }
            let Ok(current) = size() else { continue };
            if self.last != Some(current) {
                self.last = Some(current);
                return Some(current);
            }
        }
    }
}
