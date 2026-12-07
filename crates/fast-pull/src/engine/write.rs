//! The write driver both engines feed.
//!
//! A session has exactly one writer: the sink is not `Sync`, so a single
//! blocking task owns it and serialises every `push`. The driver is the same
//! whether one worker produced the chunks or twenty, so the retry loop, the
//! `Pushing`/`PushError` events, the clock beats and the final flush live here
//! once instead of in each engine.
//!
//! It deliberately knows nothing about ranges: it receives `(worker, range,
//! bytes)` and either the push succeeds, the sink rejects the whole chunk, or
//! the sink took a prefix and hands the tail back. The tail is retried from its
//! own start, and an empty tail means the sink accepted the chunk (a decorator
//! may be holding it until its next flush), which the contract counts as
//! written.

use crate::session::clock::ProgressClock;
use crate::{Event, ProgressEntry, Pusher, WorkerId};
use bytes::Bytes;
use crossfire::{MTx, mpmc};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How often a blocked write driver wakes up to observe cancellation.
pub const PUSH_POLL: Duration = Duration::from_millis(500);

/// Lower bound on the interval between flush retries.
///
/// A zero `retry_gap` means "retry as soon as possible" for pulls and pushes; in
/// the flush loop it would spin at full speed for the whole stall window. A
/// millisecond keeps the retry responsive while bounding that.
const FLUSH_RETRY_FLOOR: Duration = Duration::from_millis(1);

/// One chunk on its way to the sink.
pub type WriteItem = (WorkerId, ProgressEntry, Bytes);

/// What a non-blocking receive found.
pub enum Received {
    /// A chunk to write.
    Item(WriteItem),
    /// Nothing yet; the driver wakes again after the engine's poll interval to
    /// observe cancellation.
    Timeout,
    /// Every engine-side sender is gone: the session pulled everything.
    Closed,
}

/// Everything a write driver needs besides the sink and its chunks.
pub struct Ctx<'a, E1, E2>
where
    E1: Send + Unpin + 'static,
    E2: Send + Unpin + 'static,
{
    /// The session's event channel.
    pub tx: &'a MTx<mpmc::List<Event<E1, E2>>>,
    /// Last-progress clock the stall watchdog reads.
    pub clock: &'a ProgressClock,
    /// Session cancellation.
    pub token: &'a CancellationToken,
    /// Stall watchdog stop signal, cancelled once the final flush begins.
    pub watch_stop: &'a CancellationToken,
    /// Delay before retrying a rejected chunk.
    pub retry_gap: Duration,
    /// Give-up window for the final flush.
    pub stall_timeout: Duration,
}

impl<E1, E2> Ctx<'_, E1, E2>
where
    E1: Send + Unpin + 'static,
    E2: Send + Unpin + 'static,
{
    /// Write every chunk `recv` yields, then flush the sink.
    ///
    /// Returns early on cancellation, leaving the sink unflushed so a cancelled
    /// download cannot be finalised. A session is done when the event channel
    /// disconnects, which the caller observes by draining it.
    pub fn run<W, F>(&self, mut pusher: W, mut recv: F)
    where
        W: Pusher<Error = E2>,
        F: FnMut() -> Received,
    {
        loop {
            if self.token.is_cancelled() {
                return;
            }
            let (id, mut spin, mut data) = match recv() {
                Received::Item(item) => item,
                Received::Timeout => continue,
                Received::Closed => break,
            };
            loop {
                if self.token.is_cancelled() {
                    return;
                }
                let _ = self.tx.send(Event::Pushing(id, spin.clone()));
                let len_before_push = data.len();
                match pusher.push(&spin, data) {
                    Ok(()) => {
                        // A completed write is direct evidence that the session
                        // is moving, and unlike the listener it is available
                        // from every sink: `set_listener` may be the default
                        // no-op.
                        self.clock.beat();
                        break;
                    }
                    Err((err, bytes)) => {
                        let _ = self.tx.send(Event::PushError(id, spin.clone(), err));
                        let written = len_before_push.saturating_sub(bytes.len());
                        data = bytes;
                        spin.start += written as u64;
                        // `written > 0` covers both a persisted prefix and a sink
                        // that accepted the whole chunk (an empty remainder makes
                        // `written` the full length): either way bytes moved, so
                        // the stall watchdog must see it. A sink that rejected
                        // the chunk without persisting anything has `written == 0`
                        // and must not beat.
                        if written > 0 {
                            self.clock.beat();
                        }
                        if data.is_empty() {
                            break;
                        }
                    }
                }
                std::thread::park_timeout(self.retry_gap);
            }
        }
        // Every pulled chunk has been handled; only the flush is left.
        self.flush(&mut pusher);
    }

    /// Flush the sink, retrying until it succeeds, the session is cancelled, or
    /// `stall_timeout` has passed since the last progress.
    ///
    /// A flush error is normally permanent (full disk, EIO), so a session that
    /// keeps failing ends instead of looping forever. `watch_stop` ends the
    /// stall watchdog first: every pulled chunk has been handled and only the
    /// flush is left, which the watchdog must not cut short. Retries are spaced
    /// by `retry_gap` but never closer than [`FLUSH_RETRY_FLOOR`], and never
    /// longer than what is left of the stall window, so the session gives up on
    /// time even when `retry_gap` is huge.
    ///
    /// The window restarts on every beat of the progress clock: a sink that
    /// keeps failing *after* persisting a prefix is still moving, exactly like a
    /// slow sink on the push path, and cutting it off `stall_timeout` after its
    /// first failure would abort a download the disk is draining. Only a flush
    /// that moves nothing ends.
    ///
    /// Events describe attempts rather than state changes: every attempt
    /// reports `Flushing` before it starts and `FlushError` if it fails.
    fn flush<W>(&self, pusher: &mut W)
    where
        W: Pusher<Error = E2>,
    {
        self.watch_stop.cancel();
        let retry_gap = self.retry_gap.max(FLUSH_RETRY_FLOOR);
        let mut first_failure: Option<Instant> = None;
        // Last observed beat. A leaf sink beats the clock from its listener on
        // every partial write, so an unchanged stamp means this attempt moved
        // nothing.
        let mut seen_beat = self.clock.stamp();
        loop {
            if self.token.is_cancelled() {
                return;
            }
            let _ = self.tx.send(Event::Flushing);
            let Err(err) = pusher.flush() else {
                return;
            };
            let beat = self.clock.stamp();
            if beat != seen_beat {
                seen_beat = beat;
                first_failure = None;
            }
            let since = *first_failure.get_or_insert_with(Instant::now);
            let _ = self.tx.send(Event::FlushError(err));
            let mut wait = retry_gap;
            if !self.stall_timeout.is_zero() {
                let elapsed = since.elapsed();
                if elapsed >= self.stall_timeout {
                    self.token.cancel();
                    return;
                }
                wait = wait
                    .min(self.stall_timeout.saturating_sub(elapsed))
                    .max(FLUSH_RETRY_FLOOR);
            }
            std::thread::park_timeout(wait);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ProgressListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Persists one byte, hands the tail back, and cancels the session so the
    /// driver returns immediately after that single partial write.
    struct PartialThenCancel {
        token: CancellationToken,
        pushes: Arc<AtomicUsize>,
    }

    impl Pusher for PartialThenCancel {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            // One byte reached the sink before it failed: the prefix is real
            // progress even though the chunk as a whole was rejected.
            let rem = bytes.slice(1..);
            self.token.cancel();
            Err((std::io::Error::other("partial"), rem))
        }
    }

    #[test]
    fn a_partial_write_beats_the_stall_clock_within_the_timeout() {
        // Regression: only a fully accepted chunk used to beat the clock, so a
        // sink that kept persisting a prefix and then failing was judged
        // stalled even though the `.part` file was still growing.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();

        let stall_timeout = Duration::from_millis(100);
        // Let the session look idle for longer than the whole stall window, as
        // a slow sink does between two chunks.
        std::thread::sleep(stall_timeout + Duration::from_millis(100));

        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            retry_gap: Duration::ZERO,
            stall_timeout,
        };
        let mut first = true;
        ctx.run(
            PartialThenCancel {
                token: token.clone(),
                pushes: pushes.clone(),
            },
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        assert_eq!(pushes.load(Ordering::SeqCst), 1);
        // The watchdog judges a session stalled once `clock.idle() >= timeout`;
        // the partial write must have moved the clock well inside that window.
        assert!(
            clock.idle() < stall_timeout,
            "a partial write must beat the stall clock: idle {:?} >= {:?}",
            clock.idle(),
            stall_timeout,
        );
    }

    /// Persists one chunk per `flush` attempt, beats the clock for it, and
    /// reports an error until the last one.
    struct SlowFlush {
        clock: Arc<ProgressClock>,
        remaining: Arc<AtomicUsize>,
    }

    impl Pusher for SlowFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            if self.remaining.load(Ordering::SeqCst) == 0 {
                return Ok(());
            }
            // Slow enough that the whole flush outlives `stall_timeout`.
            std::thread::sleep(Duration::from_millis(10));
            self.remaining.fetch_sub(1, Ordering::SeqCst);
            self.clock.beat();
            Err(std::io::Error::other("partial flush"))
        }
    }

    /// Fails every `flush` without persisting anything.
    struct DeadFlush;

    impl Pusher for DeadFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Err(std::io::Error::other("dead flush"))
        }
    }

    #[test]
    fn a_flush_that_keeps_writing_restarts_the_stall_window() {
        // Each attempt persists a little and beats the clock, so the give-up
        // window must restart: the whole flush takes well over `stall_timeout`.
        // A window measured from the first failure would cancel the session at
        // ~`stall_timeout` with most of the buffer still unwritten.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let stall_timeout = Duration::from_millis(50);
        // Eight attempts of ~10 ms are ~90 ms: past the window, and the ninth
        // attempt sees `remaining == 0` and succeeds.
        let remaining = Arc::new(AtomicUsize::new(8));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            retry_gap: Duration::ZERO,
            stall_timeout,
        };
        let started = Instant::now();
        ctx.run(
            SlowFlush {
                clock: clock.clone(),
                remaining: remaining.clone(),
            },
            || Received::Closed,
        );

        assert_eq!(
            remaining.load(Ordering::SeqCst),
            0,
            "the flush must run to completion"
        );
        assert!(
            !token.is_cancelled(),
            "a flush that is still persisting bytes must not abort the session"
        );
        assert!(
            started.elapsed() > stall_timeout,
            "the test must outlive the stall window, took {:?}",
            started.elapsed(),
        );
        assert!(
            stop.is_cancelled(),
            "the flush still stops the stall watchdog"
        );
    }

    #[test]
    fn a_flush_that_never_moves_still_gives_up_within_the_window() {
        // The restart must not turn a dead sink into an endless retry: without
        // a beat the window keeps running from the first failure.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let stall_timeout = Duration::from_millis(50);
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            retry_gap: Duration::ZERO,
            stall_timeout,
        };
        let started = Instant::now();
        ctx.run(DeadFlush, || Received::Closed);

        assert!(
            token.is_cancelled(),
            "a flush that moves nothing must abort the session"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the flush gave up after {:?}",
            started.elapsed(),
        );
    }
}
