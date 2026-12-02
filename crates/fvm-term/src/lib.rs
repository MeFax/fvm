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
    #[cfg(windows)]
    console: windows::Saved,
    #[cfg(not(windows))]
    _private: (),
}

impl RawMode {
    /// Switches the terminal to raw mode.
    pub fn enable() -> io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self {
            #[cfg(windows)]
            console: windows::Saved::switch()?,
            #[cfg(not(windows))]
            _private: (),
        })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.console.restore();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// The Windows console speaks the guest's language only when asked to:
/// keys as VT escape sequences, output with VT sequences interpreted, and
/// UTF-8 both ways instead of the legacy code page.
#[cfg(windows)]
mod windows {
    use std::io;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_PROCESSED_OUTPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleCP,
        GetConsoleMode, GetConsoleOutputCP, GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleCP, SetConsoleMode, SetConsoleOutputCP,
    };

    const UTF8: u32 = 65001;

    /// Console settings to put back.
    #[derive(Debug)]
    pub(super) struct Saved {
        input: (HANDLE, CONSOLE_MODE),
        output: (HANDLE, CONSOLE_MODE),
        code_pages: (u32, u32),
    }

    // SAFETY: console handles may be used from any thread.
    unsafe impl Send for Saved {}

    impl Saved {
        pub(super) fn switch() -> io::Result<Self> {
            let input = mode(STD_INPUT_HANDLE)?;
            let output = mode(STD_OUTPUT_HANDLE)?;
            // SAFETY: plain queries and setters on this process's console.
            let saved = unsafe {
                let saved = Self {
                    input,
                    output,
                    code_pages: (GetConsoleCP(), GetConsoleOutputCP()),
                };
                SetConsoleMode(input.0, input.1 | ENABLE_VIRTUAL_TERMINAL_INPUT);
                SetConsoleMode(
                    output.0,
                    output.1
                        | ENABLE_PROCESSED_OUTPUT
                        | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                        | DISABLE_NEWLINE_AUTO_RETURN,
                );
                SetConsoleCP(UTF8);
                SetConsoleOutputCP(UTF8);
                saved
            };
            Ok(saved)
        }

        pub(super) fn restore(&self) {
            // SAFETY: puts back what `switch` read.
            unsafe {
                SetConsoleMode(self.input.0, self.input.1);
                SetConsoleMode(self.output.0, self.output.1);
                SetConsoleCP(self.code_pages.0);
                SetConsoleOutputCP(self.code_pages.1);
            }
        }
    }

    fn mode(which: u32) -> io::Result<(HANDLE, CONSOLE_MODE)> {
        // SAFETY: plain queries; `mode` is written by the call.
        unsafe {
            let handle = GetStdHandle(which);
            let mut mode = 0;
            if GetConsoleMode(handle, &mut mode) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((handle, mode))
        }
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
