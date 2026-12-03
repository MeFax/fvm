//! A 9P2000.L file server for folders shared with a VM.
//!
//! On Windows, fvm shares folders by serving them from the user's own daemon
//! over a Hyper-V socket; the guest mounts them with Linux's `9p` file
//! system (`trans=fd`). Serving as the user, rather than through Hyper-V's
//! own Plan 9 server, gives the guest exactly the access the user has, with
//! no change to any file's permissions.
//!
//! The server keeps the guest inside each shared folder:
//!
//! - names are single path components; `..` never climbs above the root;
//! - names Windows would read as something else are refused: alternate data
//!   streams (`a:b`), device names (`NUL`, `COM1.txt`), trailing dots and
//!   spaces;
//! - symbolic links and junctions are reported as links and never followed,
//!   so a link cannot lead out of the folder;
//! - a read-only share refuses every change with `EROFS`.
//!
//! Requests are served one at a time per connection, so a reply always
//! follows its request; the Linux client is content with that.

mod server;
mod wire;

use std::io::{Read, Write};
use std::path::PathBuf;

pub use server::Session;

/// One shared folder, as the guest attaches to it by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Export {
    /// What the guest passes as `aname`.
    pub name: String,
    /// The folder on this machine.
    pub root: PathBuf,
    /// Refuse every change.
    pub read_only: bool,
}

/// Serves one connection until the guest hangs up or breaks the protocol.
pub fn serve<S: Read + Write>(mut stream: S, exports: &[Export]) -> std::io::Result<()> {
    let mut session = Session::new(exports.to_vec());
    while let Some((kind, tag, body)) = wire::read_message(&mut stream, session.max_message())? {
        let reply = session.handle(kind, tag, &body);
        wire::write_message(&mut stream, &reply)?;
    }
    Ok(())
}
