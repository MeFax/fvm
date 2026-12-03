//! Live copies of a VM's frames, for `fvm net capture` where the host
//! relays the frames itself (Windows).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Frames queued per capture before the slowest one starts losing them.
const QUEUE: usize = 4096;

/// One frame, as seen on the wire, and when.
#[derive(Debug, Clone)]
pub struct Frame {
    /// The Ethernet frame.
    pub data: Vec<u8>,
    /// When it passed, in nanoseconds since the Unix epoch.
    pub unix_nanos: u64,
}

/// Where frames are copied while someone captures. Cheap to clone; the
/// relay checks a counter, not a lock, when nobody does.
#[derive(Debug, Clone, Default)]
pub struct Taps {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    count: AtomicUsize,
    senders: Mutex<Vec<SyncSender<Frame>>>,
}

impl Taps {
    /// A new capture: every frame from now on, until the receiver is
    /// dropped. A capture that falls behind loses frames rather than
    /// slowing the VM down.
    pub fn subscribe(&self) -> Receiver<Frame> {
        let (sender, receiver) = sync_channel(QUEUE);
        let mut senders = self
            .inner
            .senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        senders.push(sender);
        self.inner.count.store(senders.len(), Ordering::SeqCst);
        receiver
    }

    /// Copies `frame` to every capture. Only the Windows relay calls it;
    /// the tests run everywhere.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn send(&self, frame: &[u8]) {
        if self.inner.count.load(Ordering::Relaxed) == 0 {
            return;
        }
        let unix_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            });
        let mut senders = self
            .inner
            .senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        senders.retain(|sender| {
            let copy = Frame {
                data: frame.to_vec(),
                unix_nanos,
            };
            !matches!(sender.try_send(copy), Err(TrySendError::Disconnected(_)))
        });
        self.inner.count.store(senders.len(), Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_frames_while_subscribed() {
        let taps = Taps::default();
        taps.send(b"before");
        let receiver = taps.subscribe();
        taps.send(b"during");
        assert_eq!(receiver.try_recv().expect("frame").data, b"during");
        assert!(receiver.try_recv().is_err());
        drop(receiver);
        taps.send(b"after");
        assert_eq!(taps.inner.count.load(Ordering::SeqCst), 0);
    }
}
