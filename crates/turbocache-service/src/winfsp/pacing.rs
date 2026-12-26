//! Per-volume admission control for large direct writes on a busy source.
//! There is no data queue here. The caller still performs the original synchronous write.
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BULK: u32 = 64 * 1024;
const SLOW: Duration = Duration::from_millis(12);
const STALLED: Duration = Duration::from_millis(40);
const RECENT: Duration = Duration::from_millis(200);
const MAX_WAIT: Duration = Duration::from_millis(32);
const BURST: u64 = 512 * 1024;

#[derive(Default)]
pub(super) struct ReadPriority(Mutex<Pressure>);

#[derive(Default)]
struct Pressure {
    last_write: Option<(Instant, u32)>,
    small_batch: Option<(Instant, u32, u32)>,
    last_slow: Option<(Instant, u32)>,
    level: u8,
    next: Option<Instant>,
}

impl ReadPriority {
    pub(super) fn observe(&self, slot: u32, latency: Duration) {
        if latency >= SLOW {
            self.0.lock().unwrap().record(Instant::now(), slot, latency);
        }
    }

    pub(super) fn admit(&self, slot: u32, bytes: u32) {
        let wait = self.0.lock().unwrap().reserve(Instant::now(), slot, bytes);
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

impl Pressure {
    fn record(&mut self, now: Instant, slot: u32, latency: Duration) {
        if latency < SLOW || !self.last_write.is_some_and(|(at, writer)| {
            writer != slot && now.duration_since(at) < RECENT
        }) {
            return;
        }
        if !self.last_slow.is_some_and(|(at, _)| now.duration_since(at) < RECENT) {
            self.next = None;
            self.level = 0;
        }
        // Ignore isolated seeks. Escalate only after repeated slow source reads.
        self.level = (self.level + 1).min(if latency >= STALLED { 3 } else { 2 });
        self.last_slow = Some((now, slot));
    }

    fn reserve(&mut self, now: Instant, slot: u32, bytes: u32) -> Duration {
        // Charge a burst of small writes once per 64 KiB. Isolated writes
        // and writes to a different file do not inherit another file's debt.
        let mut bytes = bytes;
        if bytes < BULK {
            let mut start = now;
            if let Some((since, writer, pending)) = self.small_batch {
                if writer == slot && now.duration_since(since) < RECENT {
                    start = since;
                    bytes += pending;
                }
            }
            if bytes < BULK {
                self.small_batch = Some((start, slot, bytes));
                return Duration::ZERO;
            }
        }
        self.small_batch = None;
        self.last_write = Some((now, slot));
        let Some((at, reader)) = self.last_slow else {
            return Duration::ZERO;
        };
        let expires = at + RECENT;
        if now >= expires || self.level < 2 || slot == reader {
            return Duration::ZERO;
        }
        // Permit a burst, then spread writes over 16 or 32 ms per 512 KiB.
        // Bound both the backlog and individual waits even with many dispatchers.
        let period = if self.level == 3 { 32_000 } else { 16_000 };
        let cost = Duration::from_micros(period * u64::from(bytes) / BURST);
        let limit = expires.min(now + MAX_WAIT);
        let start = self.next.unwrap_or(now).max(now).min(limit);
        self.next = Some((start + cost).min(limit));
        start.duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_seek_same_file_and_idle_disk_do_not_throttle() {
        let t = Instant::now();
        let mut p = Pressure::default();
        for _ in 0..10 {
            p.record(t, 1, STALLED);
            assert_eq!(p.reserve(t, 1, BULK), Duration::ZERO);
            p.record(t, 2, Duration::ZERO);
        }
        p.record(t, 2, SLOW);
        assert_eq!(p.reserve(t, 1, BULK), Duration::ZERO);
        assert_eq!(p.reserve(t, 1, BULK), Duration::ZERO);
    }

    #[test]
    fn only_sustained_small_writes_yield_to_repeated_slow_reads() {
        let t = Instant::now();
        let mut p = Pressure::default();
        for _ in 0..16 {
            assert!(p.reserve(t, 1, 4096).is_zero());
        }
        p.record(t, 2, STALLED);
        p.record(t, 2, STALLED);
        for _ in 0..31 {
            assert!(p.reserve(t, 1, 4096).is_zero());
        }
        assert_eq!(p.reserve(t, 1, 4096), Duration::from_millis(2));
        for _ in 0..32 {
            assert!(p.reserve(t + RECENT, 1, 4096).is_zero());
        }
    }

    #[test]
    fn mixed_load_backs_off_then_recovers_without_write_starvation() {
        let t = Instant::now();
        let mut p = Pressure::default();
        let batch = BURST as u32;
        p.reserve(t, 1, batch);
        p.record(t, 2, SLOW);
        p.record(t, 2, SLOW);
        assert_eq!(p.reserve(t, 1, batch), Duration::ZERO);
        assert_eq!(p.reserve(t, 1, batch), Duration::from_millis(16));
        assert_eq!(p.reserve(t, 1, 4096), Duration::ZERO);
        assert_eq!(p.reserve(t, 2, batch), Duration::ZERO);
        let t2 = t + MAX_WAIT;
        p.reserve(t2, 1, batch);
        p.record(t2, 2, STALLED);
        let t3 = t2 + MAX_WAIT;
        assert_eq!(p.reserve(t3, 1, batch), Duration::ZERO);
        for _ in 0..100 {
            assert_eq!(p.reserve(t3, 1, batch), MAX_WAIT);
        }
        assert_eq!(p.reserve(t2 + RECENT, 1, batch), Duration::ZERO);
        assert_eq!(p.reserve(t2 + RECENT, 1, batch), Duration::ZERO);
    }
}
