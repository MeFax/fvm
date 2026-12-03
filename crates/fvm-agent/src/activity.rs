//! How busy the guest is: exec sessions and load, for the host's idle stop.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

/// Sessions running now.
static SESSIONS: AtomicU32 = AtomicU32::new(0);
/// Milliseconds after [`epoch`] when the last session ended.
static LAST_END_MS: AtomicU64 = AtomicU64::new(0);

/// When the agent started; idle time before any session counts from here.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Marks the agent's start, so idle time counts from boot.
pub(crate) fn init() {
    epoch();
}

/// One running exec session; counted from creation until dropped.
#[derive(Debug)]
pub(crate) struct Session(());

impl Session {
    pub(crate) fn begin() -> Self {
        SESSIONS.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let now = u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX);
        LAST_END_MS.store(now, Ordering::SeqCst);
        SESSIONS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Sessions running, milliseconds idle (0 while sessions run) and the
/// one-minute load average.
pub(crate) fn snapshot() -> (u32, u64, f64) {
    let sessions = SESSIONS.load(Ordering::SeqCst);
    let now = u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX);
    let idle_ms = if sessions == 0 {
        now.saturating_sub(LAST_END_MS.load(Ordering::SeqCst))
    } else {
        0
    };
    (
        sessions,
        idle_ms,
        load1(&std::fs::read_to_string("/proc/loadavg").unwrap_or_default()),
    )
}

fn load1(loadavg: &str) -> f64 {
    loadavg
        .split_whitespace()
        .next()
        .and_then(|load| load.parse().ok())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_count_while_alive() {
        init();
        let before = snapshot().0;
        let session = Session::begin();
        let (during, idle, _) = snapshot();
        assert_eq!(during, before + 1);
        assert_eq!(idle, 0);
        drop(session);
        assert_eq!(snapshot().0, before);
    }

    #[test]
    fn reads_the_one_minute_load() {
        assert!((load1("0.42 0.30 0.20 1/123 4567\n") - 0.42).abs() < f64::EPSILON);
        assert!(load1("").abs() < f64::EPSILON);
    }
}
