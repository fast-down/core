//! The session's shared progress clock, read by the stall watchdog.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Shared "last progress" clock, fed whenever a chunk is accepted or a write
/// completes.
///
/// The hot path is one relaxed `fetch_max`: a monotonic millisecond stamp is
/// enough for a watchdog that only needs second-scale resolution, and the
/// maximum keeps an out-of-order beat from moving the clock backwards.
#[derive(Debug)]
pub struct ProgressClock {
    start: Instant,
    /// Milliseconds since `start` of the latest beat; grows monotonically.
    pub last_ms: AtomicU64,
}

impl ProgressClock {
    /// Create a clock whose idle time starts now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    /// Record that progress was made.
    ///
    /// Concurrent callers may compute their stamps out of order, so the value
    /// only moves forward: a plain store would let a thread that read the clock
    /// earlier overwrite a newer stamp and make the session look idle long
    /// enough to be judged stalled.
    pub fn beat(&self) {
        self.last_ms
            .fetch_max(millis(self.start.elapsed()), Ordering::Relaxed);
    }

    /// How long has passed since the last [`beat`](Self::beat).
    pub fn idle(&self) -> Duration {
        let now = millis(self.start.elapsed());
        Duration::from_millis(now.saturating_sub(self.last_ms.load(Ordering::Relaxed)))
    }
}

fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

impl Default for ProgressClock {
    fn default() -> Self {
        Self::new()
    }
}
