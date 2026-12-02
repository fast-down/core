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
                        // An empty remainder means the sink took the whole
                        // chunk: a decorator may be holding it for its next
                        // flush, and the contract counts that as written.
                        // Pushing nothing would only report a zero-width range
                        // and call `push` with an empty buffer, which a sink is
                        // not required to accept.
                        //
                        // Beat: the stall watchdog counts an accepted chunk or a
                        // completed write as progress, not a successful push, so
                        // this chunk moved the pipeline even though nothing was
                        // written.
                        if data.is_empty() {
                            self.clock.beat();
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
    /// `stall_timeout` has passed since the first failure.
    ///
    /// A flush error is normally permanent (full disk, EIO), so a session that
    /// keeps failing ends instead of looping forever. `watch_stop` ends the
    /// stall watchdog first: every pulled chunk has been handled and only the
    /// flush is left, which the watchdog must not cut short. Retries are spaced
    /// by `retry_gap` but never closer than [`FLUSH_RETRY_FLOOR`], and never
    /// longer than what is left of the stall window, so the session gives up on
    /// time even when `retry_gap` is huge.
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
        loop {
            if self.token.is_cancelled() {
                return;
            }
            let _ = self.tx.send(Event::Flushing);
            let Err(err) = pusher.flush() else {
                return;
            };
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
