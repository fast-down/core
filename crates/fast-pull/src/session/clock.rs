//! The session's shared progress clock, read by the session supervisor's
//! stall check.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Shared "last progress" clock, fed whenever a chunk is accepted or a write
/// completes.
///
/// The hot path is one relaxed `fetch_max`: a monotonic millisecond stamp is
/// enough for a stall timer that only needs second-scale resolution, and the
/// maximum keeps an out-of-order beat from moving the clock backwards.
///
/// A second counter records listener-reported writes. It exists because the
/// write driver must tell "this push moved bytes" from "the pull side accepted
/// another chunk": the pull side calls [`beat`](Self::beat) on the same clock,
/// so a plain timestamp would let a pull-side beat mask a zero-progress push
/// and defeat the sink's
/// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes)
/// give-up bound. The separate counter distinguishes listener reports and is
/// exact even when two land within the same millisecond.
#[derive(Debug)]
pub struct ProgressClock {
    start: Instant,
    /// Milliseconds since `start` of the latest beat; grows monotonically.
    pub last_ms: AtomicU64,
    /// Monotonic count of listener reports (bytes that reached the destination).
    push_stamp: AtomicU64,
}

impl ProgressClock {
    /// Create a clock whose idle time starts now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            last_ms: AtomicU64::new(0),
            push_stamp: AtomicU64::new(0),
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

    /// Record a write reported by a sink's progress listener.
    ///
    /// Beats the clock and increments the separate push counter. The counter is
    /// what the write driver compares around one `push`/`flush` attempt to
    /// detect progress a cache decorator made while evicting a different chunk;
    /// pull-side [`beat`](Self::beat)s deliberately do not touch it.
    pub fn push_beat(&self) {
        self.push_stamp.fetch_add(1, Ordering::Relaxed);
        self.beat();
    }

    /// How long had passed since the last [`beat`](Self::beat) at `now`.
    ///
    /// The supervisor passes the instant its stall timer fired, so the check
    /// uses the same monotonic reading that woke it.
    pub fn idle_at(&self, now: Instant) -> Duration {
        let now = millis(now.saturating_duration_since(self.start));
        Duration::from_millis(now.saturating_sub(self.stamp()))
    }

    /// The monotonic progress stamp, for a reader that needs to know whether a
    /// beat happened since it last looked.
    ///
    /// The value only grows, so comparing two stamps answers "did anything move"
    /// without exposing the atomic or its ordering to another module.
    pub fn stamp(&self) -> u64 {
        self.last_ms.load(Ordering::Relaxed)
    }

    /// The monotonic listener-report stamp, for the write driver's zero-progress
    /// accounting.
    ///
    /// Unlike [`stamp`](Self::stamp), pull-side beats do not move this value.
    pub fn push_stamp(&self) -> u64 {
        self.push_stamp.load(Ordering::Relaxed)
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn progress_clock_beat_never_moves_the_stamp_backwards() {
        // A beat from a thread that sampled the clock earlier must not overwrite
        // a newer stamp: with a plain `store`, `idle_at` would jump forward and
        // the stall timer could cancel a session that is still moving.
        let clock = ProgressClock::new();
        clock.last_ms.store(1_000_000, Ordering::Relaxed);
        clock.beat();
        assert_eq!(
            clock.last_ms.load(Ordering::Relaxed),
            1_000_000,
            "a beat must not move the stamp backwards"
        );
        assert_eq!(clock.idle_at(Instant::now()), Duration::ZERO);
    }

    #[test]
    fn progress_clock_push_beat_is_separate_from_pull_beats() {
        // The write driver's zero-progress accounting must not be reset by the
        // pull side: only a listener report (a byte that reached the sink)
        // moves `push_stamp`, while any beat moves `last_ms`.
        let clock = ProgressClock::new();
        let push_before = clock.push_stamp();
        clock.beat();
        assert_eq!(
            clock.push_stamp(),
            push_before,
            "a pull-side beat must not count as a sink write"
        );
        clock.push_beat();
        assert_eq!(clock.push_stamp(), push_before + 1);
        assert_eq!(clock.idle_at(Instant::now()), Duration::ZERO);
    }

    #[test]
    fn progress_clock_concurrent_beats_are_monotonic() {
        let clock = Arc::new(ProgressClock::new());
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let clock = clock.clone();
            workers.push(std::thread::spawn(move || {
                for _ in 0..2_000 {
                    clock.beat();
                }
            }));
        }
        // The shared stamp must never be observed going backwards while beats
        // race each other.
        let reader = clock;
        let reader_stop = stop.clone();
        let sampler = std::thread::spawn(move || {
            let mut last = 0;
            while !reader_stop.load(Ordering::Relaxed) {
                let now = reader.last_ms.load(Ordering::Relaxed);
                assert!(now >= last, "beat moved the stamp from {last} to {now}");
                last = now;
            }
        });
        for worker in workers {
            worker.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        sampler.join().unwrap();
    }
}
