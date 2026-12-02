//! Bridges between blocking `Read`/`Write` code (tar) and async channels
//! that feed or drain gRPC streams. Use from `spawn_blocking` threads only.

use std::io::{self, Read, Write};

use tokio::sync::mpsc;

/// Collects written bytes into chunks and sends each, wrapped, on a channel.
/// Blocks when the channel is full, which slows the writer to the speed of
/// the network: memory stays bounded.
#[derive(Debug)]
pub struct ChannelWriter<T, F> {
    tx: mpsc::Sender<T>,
    wrap: F,
    buf: Vec<u8>,
    chunk: usize,
}

impl<T, F: Fn(Vec<u8>) -> T> ChannelWriter<T, F> {
    /// Sends chunks of `chunk` bytes, each turned into a message by `wrap`.
    pub fn new(tx: mpsc::Sender<T>, chunk: usize, wrap: F) -> Self {
        Self {
            tx,
            wrap,
            buf: Vec::with_capacity(chunk),
            chunk,
        }
    }
}

impl<T, F: Fn(Vec<u8>) -> T> Write for ChannelWriter<T, F> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= self.chunk {
            self.flush()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let data = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk));
        self.tx
            .blocking_send((self.wrap)(data))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the receiving side stopped"))
    }
}

/// Reads bytes from a channel of chunks; a closed channel is end of file.
#[derive(Debug)]
pub struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    offset: usize,
}

impl ChannelReader {
    /// Reads the chunks arriving on `rx`.
    pub fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            pending: Vec::new(),
            offset: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.offset == self.pending.len() {
            match self.rx.blocking_recv() {
                Some(chunk) => {
                    self.pending = chunk;
                    self.offset = 0;
                }
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.pending.len() - self.offset);
        out[..n].copy_from_slice(&self.pending[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_survive_the_round_trip() {
        let (tx, rx) = mpsc::channel(4);
        let writer = std::thread::spawn(move || {
            let mut writer = ChannelWriter::new(tx, 3, |chunk| chunk);
            writer.write_all(b"hello, channel").expect("write");
            writer.flush().expect("flush");
        });
        let mut reader = ChannelReader::new(rx);
        let mut text = String::new();
        reader.read_to_string(&mut text).expect("read");
        writer.join().expect("writer thread");
        assert_eq!(text, "hello, channel");
    }
}
