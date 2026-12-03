//! 9P2000.L messages on the wire: little-endian integers, strings as a
//! 16-bit length and bytes, every message framed as `size[4] type[1]
//! tag[2] body`.

use std::io::{self, Read, Write};

/// Message types this server reads or writes.
pub(crate) mod kind {
    pub(crate) const RLERROR: u8 = 7;
    pub(crate) const TSTATFS: u8 = 8;
    pub(crate) const TLOPEN: u8 = 12;
    pub(crate) const TLCREATE: u8 = 14;
    pub(crate) const TSYMLINK: u8 = 16;
    pub(crate) const TMKNOD: u8 = 18;
    pub(crate) const TRENAME: u8 = 20;
    pub(crate) const TREADLINK: u8 = 22;
    pub(crate) const TGETATTR: u8 = 24;
    pub(crate) const TSETATTR: u8 = 26;
    pub(crate) const TXATTRWALK: u8 = 30;
    pub(crate) const TXATTRCREATE: u8 = 32;
    pub(crate) const TREADDIR: u8 = 40;
    pub(crate) const TFSYNC: u8 = 50;
    pub(crate) const TLOCK: u8 = 52;
    pub(crate) const TGETLOCK: u8 = 54;
    pub(crate) const TLINK: u8 = 70;
    pub(crate) const TMKDIR: u8 = 72;
    pub(crate) const TRENAMEAT: u8 = 74;
    pub(crate) const TUNLINKAT: u8 = 76;
    pub(crate) const TVERSION: u8 = 100;
    pub(crate) const TAUTH: u8 = 102;
    pub(crate) const TATTACH: u8 = 104;
    pub(crate) const TFLUSH: u8 = 108;
    pub(crate) const TWALK: u8 = 110;
    pub(crate) const TREAD: u8 = 116;
    pub(crate) const TWRITE: u8 = 118;
    pub(crate) const TCLUNK: u8 = 120;
    pub(crate) const TREMOVE: u8 = 122;
}

/// Bytes of `size[4] type[1] tag[2]`.
pub(crate) const HEADER: usize = 7;

/// A file's identity: type, version and a unique path number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Qid {
    pub(crate) kind: u8,
    pub(crate) version: u32,
    pub(crate) path: u64,
}

impl Qid {
    pub(crate) const DIR: u8 = 0x80;
    pub(crate) const SYMLINK: u8 = 0x02;
    pub(crate) const FILE: u8 = 0x00;
}

/// Reads fields from a message body.
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        if self.bytes.len() < len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "message too short",
            ));
        }
        let (head, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> io::Result<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub(crate) fn u32(&mut self) -> io::Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub(crate) fn u64(&mut self) -> io::Result<u64> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    pub(crate) fn string(&mut self) -> io::Result<String> {
        let len = usize::from(self.u16()?);
        String::from_utf8(self.take(len)?.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "name is not UTF-8"))
    }

    pub(crate) fn bytes(&mut self, len: usize) -> io::Result<&'a [u8]> {
        self.take(len)
    }
}

/// Builds a reply: the header is filled in by [`Writer::finish`].
#[derive(Debug)]
pub(crate) struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub(crate) fn new(kind: u8, tag: u16) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0, 0, 0, 0, kind]);
        buf.extend_from_slice(&tag.to_le_bytes());
        Self { buf }
    }

    pub(crate) fn u8(&mut self, value: u8) -> &mut Self {
        self.buf.push(value);
        self
    }

    pub(crate) fn u16(&mut self, value: u16) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub(crate) fn u32(&mut self, value: u32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub(crate) fn u64(&mut self, value: u64) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub(crate) fn string(&mut self, value: &str) -> &mut Self {
        let len = u16::try_from(value.len()).unwrap_or(u16::MAX);
        self.u16(len);
        self.buf
            .extend_from_slice(&value.as_bytes()[..usize::from(len)]);
        self
    }

    pub(crate) fn qid(&mut self, qid: Qid) -> &mut Self {
        self.u8(qid.kind).u32(qid.version).u64(qid.path)
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(value);
        self
    }

    /// The framed message.
    pub(crate) fn finish(mut self) -> Vec<u8> {
        let size = u32::try_from(self.buf.len()).unwrap_or(u32::MAX);
        self.buf[..4].copy_from_slice(&size.to_le_bytes());
        self.buf
    }
}

/// Reads one framed message: `(type, tag, body)`. `None` at end of stream.
pub(crate) fn read_message(
    stream: &mut impl Read,
    max: usize,
) -> io::Result<Option<(u8, u16, Vec<u8>)>> {
    let mut size = [0u8; 4];
    match stream.read_exact(&mut size) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err),
    }
    let size = u32::from_le_bytes(size) as usize;
    if !(HEADER..=max).contains(&size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("message of {size} bytes"),
        ));
    }
    let mut rest = vec![0u8; size - 4];
    stream.read_exact(&mut rest)?;
    let kind = rest[0];
    let tag = u16::from_le_bytes([rest[1], rest[2]]);
    Ok(Some((kind, tag, rest.split_off(3))))
}

/// Writes a framed message.
pub(crate) fn write_message(stream: &mut impl Write, message: &[u8]) -> io::Result<()> {
    stream.write_all(message)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut writer = Writer::new(101, 0xFFFF);
        writer.u32(8192).string("9P2000.L");
        let message = writer.finish();
        assert_eq!(&message[..4], &(message.len() as u32).to_le_bytes());

        let (kind, tag, body) = read_message(&mut &message[..], 1 << 20)
            .expect("io")
            .expect("message");
        assert_eq!((kind, tag), (101, 0xFFFF));
        let mut reader = Reader::new(&body);
        assert_eq!(reader.u32().expect("msize"), 8192);
        assert_eq!(reader.string().expect("version"), "9P2000.L");
        assert!(reader.u8().is_err());
    }

    #[test]
    fn rejects_oversized_and_truncated_frames() {
        let huge = (1u32 << 30).to_le_bytes();
        assert!(read_message(&mut &huge[..], 1 << 20).is_err());
        assert!(read_message(&mut &[][..], 1 << 20).expect("eof").is_none());
        let short = [20u8, 0, 0, 0, 100];
        assert!(read_message(&mut &short[..], 1 << 20).is_err());
    }
}
