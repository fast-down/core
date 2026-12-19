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
//!
//! A sink that keeps rejecting chunks without accepting a byte is bounded by
//! [`Ctx::max_unproductive_pushes`], and so is a final flush that keeps failing
//! without moving anything, so a permanently failing sink cannot make the
//! driver retry forever when `retry_gap` and `stall_timeout` are zero — unless
//! `max_unproductive_pushes` is zero too, which leaves only a caller's abort.

use crate::session::clock::ProgressClock;
use crate::session::panic::CatchUnwindDrop;
use crate::session::watch::FlushGuard;
use crate::{Event, ProgressEntry, PushError, Pusher, WorkerId};
use bytes::Bytes;
use crossfire::{MTx, mpmc};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// How often a blocked write driver wakes up to observe cancellation.
pub const PUSH_POLL: Duration = Duration::from_millis(500);

/// Wait until `deadline`, waking at least every `PUSH_POLL` to notice a
/// cancelled token when no supervisor is left to `unpark` the driver.
///
/// `None` represents a deadline too far in the future to compute (for example
/// `Duration::MAX`): the wait then continues in `PUSH_POLL` slices until the
/// token is cancelled instead of panicking on the overflow.
///
/// An `unpark` or a spurious wake does not end the wait early: if the token is
/// not cancelled yet, the remaining time is recomputed from `deadline` and the
/// thread parks again until the deadline has actually passed.
fn park_until(deadline: Option<Instant>, token: &CancellationToken) {
    loop {
        if token.is_cancelled() {
            return;
        }
        let Some(deadline) = deadline else {
            std::thread::park_timeout(PUSH_POLL);
            continue;
        };
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return;
        };
        if remaining.is_zero() {
            return;
        }
        std::thread::park_timeout(remaining.min(PUSH_POLL));
    }
}

/// Lower bound on the interval between flush retries.
///
/// A zero `retry_gap` means "retry as soon as possible" for pulls and pushes; in
/// the flush loop it would spin at full speed for the whole stall window.
/// Flooring the wait at a millisecond caps the retry rate at about 1000
/// attempts/s (and about 2000 events/s, `Flushing` plus `FlushError`), but it
/// does **not** bound the total: with both `stall_timeout` and
/// `max_unproductive_pushes` disabled the loop keeps retrying — and the event
/// channel keeps growing — until the caller aborts.
const FLUSH_RETRY_FLOOR: Duration = Duration::from_millis(1);

/// Counts consecutive pushes or flush attempts that moved no byte against the
/// configured bound.
///
/// The rule is "tolerate `max`, give up on the next one": a nonzero `max`
/// allows `max` zero-progress attempts and reports the `(max + 1)`-th. `0`
/// disables the bound. The counter is compared *before* incrementing so
/// `max == u32::MAX` still gives up on the next attempt instead of saturating
/// at `u32::MAX` and never exceeding it.
struct ZeroProgress {
    count: u32,
    max: u32,
}

impl ZeroProgress {
    const fn new(max: u32) -> Self {
        Self { count: 0, max }
    }

    /// Record one zero-progress attempt; returns `true` when the session must
    /// give up.
    const fn note(&mut self) -> bool {
        if self.max != 0 && self.count >= self.max {
            return true;
        }
        // When `max != 0` the branch above keeps `count` at or below `max`, so
        // this cannot overflow; with the bound disabled saturation is harmless.
        self.count = self.count.saturating_add(1);
        false
    }

    const fn reset(&mut self) {
        self.count = 0;
    }
}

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
pub struct Ctx<'a, RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: PushError,
{
    /// The session's event channel.
    pub tx: &'a MTx<mpmc::List<Event<RE, WE>>>,
    /// Last-progress clock the stall watchdog reads.
    pub clock: &'a ProgressClock,
    /// Session cancellation.
    pub token: &'a CancellationToken,
    /// Stall watchdog stop signal, cancelled once the final flush begins.
    pub watch_stop: &'a CancellationToken,
    /// The flush/stall decision shared with the stall watchdog.
    pub guard: &'a FlushGuard,
    /// Delay before retrying a rejected chunk.
    pub retry_gap: Duration,
    /// Give-up window for the final flush.
    pub stall_timeout: Duration,
    /// Consecutive pushes **and final-flush attempts** that move no byte before
    /// the driver cancels the session.
    ///
    /// `0` means "no bound" and leaves `stall_timeout` as the only limit. A
    /// nonzero value is the same "tolerate N, end on the next one" rule as
    /// [`max_unproductive_attempts`](crate::single::DownloadOptions::max_unproductive_attempts),
    /// applied to pushes (attempts, not distinct chunks) instead of pull
    /// attempts: a sink that rejects `max + 1` pushes in a row without
    /// persisting anything ends the session with no flush, so buffered bytes are
    /// discarded and the download is reported as aborted. A push that persists
    /// a prefix — or a write the sink reports through its progress listener —
    /// counts as progress and resets the count, exactly like it beats the
    /// progress clock. The same counter bounds a final flush that keeps failing
    /// without a listener report; that path cancels without reporting
    /// [`Event::Stalled`], like the push bound. Both the push and flush
    /// give-up paths claim the session's end through the [`FlushGuard`]
    /// (`ABORTED`) before cancelling, so a watchdog or flush that races either
    /// cannot report the engine's own decision as a stall. Both engines fill it
    /// from their
    /// own `max_unproductive_pushes`:
    /// [`multi`](crate::multi::DownloadOptions::max_unproductive_pushes) and
    /// [`single`](crate::single::DownloadOptions::max_unproductive_pushes).
    pub max_unproductive_pushes: u32,
}

impl<RE, WE> Ctx<'_, RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: PushError,
{
    /// Write every chunk `recv` yields, then flush the sink.
    ///
    /// Returns `true` only when the final flush succeeded. Every early return —
    /// cancellation, a permanent sink error, or a zero-progress bound — returns
    /// `false`; the caller uses this to mark the session complete before it
    /// drops the last event sender. A session is done when the event channel
    /// disconnects, which the caller observes by draining it.
    ///
    /// A sink that rejects more than
    /// [`max_unproductive_pushes`](Self::max_unproductive_pushes) pushes in a
    /// row without accepting a byte also ends the driver here: the session is
    /// cancelled and the sink is left unflushed, so a dead sink ends as an
    /// incomplete download instead of an endless retry (which, with a zero
    /// `retry_gap`, would flood the event channel).
    pub fn run<W, F>(&self, pusher: W, mut recv: F) -> bool
    where
        W: Pusher<Error = WE>,
        F: FnMut() -> Received,
    {
        // A user `Pusher` destructor that panics while a push or flush call is
        // already unwinding would abort the process before the driver's panic
        // guard can cancel the session. The wrapper swallows that second panic
        // and cancels `token` before the unwind continues.
        let mut pusher = CatchUnwindDrop::with_token(pusher, self.token.clone());
        // Consecutive pushes that moved no byte (attempts, not distinct
        // chunks): only a push that persists something, succeeds, or reports a
        // write through the listener resets it.
        let mut unproductive = ZeroProgress::new(self.max_unproductive_pushes);
        loop {
            if self.token.is_cancelled() {
                return false;
            }
            let (id, mut spin, mut data) = match recv() {
                Received::Item(item) => item,
                Received::Timeout => continue,
                Received::Closed => break,
            };
            loop {
                if self.token.is_cancelled() {
                    return false;
                }
                let _ = self.tx.send(Event::Pushing(id, spin.clone()));
                let len_before_push = data.len();
                // Keep the chunk itself: a sink that returns a remainder
                // longer than the chunk, or one that is not its suffix, has
                // violated the contract. That remainder must not become the
                // next payload — it would be pushed with the unchanged range
                // and could overwrite the bytes that follow. `Bytes` is
                // reference-counted, so this is a refcount bump, not a copy.
                let original = data.clone();
                // A listener report is progress even when this push returns an
                // error: a cache decorator can persist a prefix of *another*
                // cached chunk while evicting, and only the listener sees it.
                let push_stamp = self.clock.push_stamp();
                match pusher.push(&spin, data) {
                    Ok(()) => {
                        // A completed write is direct evidence that the session
                        // is moving, and unlike the listener it is available
                        // from every sink: `set_listener` may be the default
                        // no-op.
                        self.clock.beat();
                        unproductive.reset();
                        break;
                    }
                    Err((err, bytes)) => {
                        // A permanent error cannot be fixed by repeating the
                        // same push, so report it, end the session and discard
                        // the buffered bytes instead of retrying or spending the
                        // zero-progress budget. This is what a dead handle or a
                        // caller contract violation (a range the sink can never
                        // accept) needs.
                        let irrecoverable = err.is_irrecoverable();
                        let _ = self.tx.send(Event::PushError(id, spin.clone(), err));
                        if irrecoverable {
                            // Claim the session's end before cancelling, exactly
                            // like a caller's abort: a watchdog that has already
                            // passed its `abort.cancelled()` poll could otherwise
                            // win `FlushGuard::stall` and report `Stalled` for a
                            // session the sink's permanent error ended.
                            self.guard.abort();
                            self.token.cancel();
                            return false;
                        }
                        // A remainder longer than the chunk, or one that is not
                        // its suffix, cannot describe what the sink wrote.
                        // Treat it as zero progress and retry the original chunk
                        // at the unchanged offset instead of forwarding a
                        // payload that breaks the length contract.
                        let valid = bytes.len() <= len_before_push && original.ends_with(&bytes);
                        let written = if valid {
                            len_before_push - bytes.len()
                        } else {
                            0
                        };
                        data = if valid { bytes } else { original };
                        spin.start += written as u64;
                        // `written > 0` covers both a persisted prefix and a sink
                        // that accepted the whole chunk (an empty remainder makes
                        // `written` the full length): either way bytes moved, so
                        // the stall watchdog must see it and the give-up counter
                        // resets. A listener report covers a decorator that wrote
                        // bytes belonging to another cached chunk. A sink that
                        // rejected the chunk without either has `written == 0`
                        // and must not beat.
                        let reported = self.clock.push_stamp() != push_stamp;
                        if written > 0 || reported {
                            self.clock.beat();
                            unproductive.reset();
                        } else if unproductive.note() {
                            // Same end as a caller's `abort` as far as the
                            // session is concerned: no flush, buffered bytes
                            // discarded, `is_aborted()` true. The pull side
                            // observes the token and stops; without the cancel it
                            // would keep feeding a driver that has nowhere to
                            // deliver (and with a zero retry gap the events above
                            // would grow the channel at memory speed).
                            //
                            // The guard is claimed first so a watchdog that
                            // already passed its token poll cannot report this
                            // bound's ending as `Event::Stalled`.
                            self.guard.abort();
                            self.token.cancel();
                            return false;
                        }
                        if data.is_empty() {
                            break;
                        }
                    }
                }
                // The pull task/supervisor may be gone (runtime shutdown), so no
                // one may unpark us when the token is cancelled. `park_until`
                // wakes at least every `PUSH_POLL` to re-check the token, but
                // does not shorten the wait: the next attempt still starts only
                // once the whole `retry_gap` deadline has passed.
                park_until(Instant::now().checked_add(self.retry_gap), self.token);
            }
        }
        // Every pulled chunk has been handled; only the flush is left.
        self.flush(&mut *pusher)
    }

    /// Flush the sink, retrying until it succeeds, the session is cancelled, the
    /// zero-progress bound is exceeded, or `stall_timeout` has passed since the
    /// last progress. Returns `true` only when [`flush`](Pusher::flush) returned
    /// `Ok`.
    ///
    /// A flush error is not necessarily permanent: `StorageFull` and `EIO` may
    /// clear, and the platform errors that cannot be classified reliably
    /// (`EBADF`, `EIO`) are left transient on purpose. The zero-progress bound
    /// is what ends a flush that keeps failing when `stall_timeout` is
    /// disabled: after `max_unproductive_pushes + 1` attempts in a row without a
    /// progress-listener report the session is cancelled. With both bounds
    /// disabled (`stall_timeout == 0` and `max_unproductive_pushes == 0`) it
    /// retries forever until the caller aborts.
    ///
    /// Entering the flush is a **claim** on the session's end, taken through
    /// [`FlushGuard`] before anything else: the pull side delivered every chunk
    /// and only the sink is left, which the stall watchdog must not cut short.
    /// The watchdog makes its own claim from the same state, so exactly one of
    /// the two wins even when its idle check and this entry race. A watchdog
    /// that already cancelled the session wins: this flush then returns without
    /// touching the sink, because a cancelled download must not be finalised
    /// and the buffered bytes are discarded anyway. After a successful claim
    /// [`watch_stop`](Self::watch_stop) ends the watchdog as a second signal.
    ///
    /// Retries are spaced by `retry_gap` but never closer than
    /// [`FLUSH_RETRY_FLOOR`], and never longer than what is left of the stall
    /// window — except that each wait also has the floor as its minimum, so the
    /// last one can overshoot the deadline by less than that floor. The session
    /// still gives up on time when `retry_gap` is huge.
    ///
    /// The window is checked both after a failed attempt and at the top of the
    /// loop before another attempt starts: a call to [`flush`](Pusher::flush)
    /// that is already running is never interrupted by it (there is no
    /// cancellation point inside the sink), so an attempt that blocks past the
    /// deadline is waited out and only its result is judged — a returned `Ok`
    /// completes the flush normally, and a returned `Err` is checked against the
    /// elapsed window. If the wait for the next retry reaches the deadline, the
    /// loop reports [`Event::Stalled`] and cancels without starting another
    /// attempt, even if that attempt would have succeeded or blocked. The
    /// zero-progress bound is evaluated on a failed attempt's result before that
    /// post-attempt window check, so a failure that itself crosses the window
    /// and also exhausts the zero-progress budget ends through the bound (no
    /// `Stalled`); an already-expired window before an attempt starts wins over
    /// the bound the next attempt could have incremented.
    ///
    /// The window starts at the first failure after the last beat, not at the
    /// last progress itself: a call that blocks before failing starts a fresh
    /// window when it returns. Every beat resets it, so a sink that keeps
    /// failing *after* persisting a prefix is still moving, exactly like a slow
    /// sink on the push path, and cutting it off `stall_timeout` after its
    /// first failure would abort a download the disk is draining. Only a flush
    /// that moves nothing ends. When the window expires it reports
    /// [`Event::Stalled`] before cancelling — the same signal the watchdog
    /// sends, so a consumer can tell an engine timeout from a caller's
    /// `abort()`. When the zero-progress bound ends the flush instead, the
    /// session is cancelled without `Stalled`, like the push bound; both
    /// give-up paths (permanent error and zero-progress bound) claim the
    /// [`FlushGuard`] as `ABORTED` before cancelling, exactly like the push
    /// give-up.
    ///
    /// Events describe attempts rather than state changes: every attempt
    /// reports `Flushing` before it starts and `FlushError` if it fails.
    fn flush<W>(&self, pusher: &mut W) -> bool
    where
        W: Pusher<Error = WE>,
    {
        // Serialise with the watchdog's stall decision. Claiming first is what
        // makes "the flush has begun" and "the session is stalled" mutually
        // exclusive; a failed claim means the watchdog already cancelled the
        // session (or the caller aborted), so the sink must not be flushed and
        // the buffered bytes are discarded.
        if !self.guard.begin_flush() {
            return false;
        }
        self.watch_stop.cancel();
        let retry_gap = self.retry_gap.max(FLUSH_RETRY_FLOOR);
        let mut first_failure: Option<Instant> = None;
        // Consecutive flush attempts that moved nothing. A listener report (a
        // leaf sink persisting bytes during the flush) resets it, exactly like a
        // push that wrote a prefix.
        let mut unproductive = ZeroProgress::new(self.max_unproductive_pushes);
        // Last observed beat. A leaf sink beats the clock from its listener on
        // every partial write, so an unchanged stamp means this attempt moved
        // nothing. The separate push stamp is exact (the millisecond clock can
        // stay on the same value for two writes in one millisecond) and it also
        // tells a listener report from any other beat.
        let mut seen_beat = self.clock.stamp();
        let mut seen_push = self.clock.push_stamp();
        loop {
            if self.token.is_cancelled() {
                return false;
            }
            // The window is checked before an attempt starts: a wait that
            // reached the deadline must not launch another `flush()` (it could
            // succeed without `Stalled`, or block for another whole call). Check
            // the token once more because a caller's abort can land between the
            // loop-top check and here.
            if !self.stall_timeout.is_zero()
                && first_failure.is_some_and(|since| since.elapsed() >= self.stall_timeout)
            {
                if self.token.is_cancelled() {
                    self.guard.abort();
                    return false;
                }
                if !self.guard.stall_after_flush() {
                    return false;
                }
                let _ = self.tx.send(Event::Stalled(self.stall_timeout));
                self.token.cancel();
                return false;
            }
            let _ = self.tx.send(Event::Flushing);
            let Err(err) = pusher.flush() else {
                return true;
            };
            let irrecoverable = err.is_irrecoverable();
            let beat = self.clock.stamp();
            let push = self.clock.push_stamp();
            let moved = beat != seen_beat || push != seen_push;
            if moved {
                seen_beat = beat;
                seen_push = push;
                first_failure = None;
                unproductive.reset();
            }
            let _ = self.tx.send(Event::FlushError(err));
            if irrecoverable {
                // The sink says the same flush can never succeed. Retrying
                // would only repeat the error, so cancel and leave the session
                // incomplete rather than claim a successful flush. Claim the
                // end through the guard first so a watchdog or flush-stall
                // race cannot report this give-up as `Stalled`.
                self.guard.abort();
                self.token.cancel();
                return false;
            }
            if !moved && unproductive.note() {
                // The same "tolerate N, end on the next one" rule as the push
                // side. This is what ends a flush that never moves when
                // `stall_timeout` is disabled; with the default of three the
                // fourth consecutive failure ends the session.
                self.guard.abort();
                self.token.cancel();
                return false;
            }
            let since = *first_failure.get_or_insert_with(Instant::now);
            let mut wait = retry_gap;
            if !self.stall_timeout.is_zero() {
                let elapsed = since.elapsed();
                if elapsed >= self.stall_timeout {
                    // A caller may abort while this attempt is inside
                    // `pusher.flush()`, where no cancellation point exists. The
                    // window has run out too, but the end was the caller's
                    // decision: reporting `Stalled` here would claim the engine
                    // gave up on its own, exactly the distinction the event is
                    // for. `DownloadResult::abort` also claims the guard before
                    // cancelling the token, which closes the narrower race; this
                    // check covers a token cancelled directly by the sink (the
                    // shape tests use) and any engine-side cancel.
                    if self.token.is_cancelled() {
                        self.guard.abort();
                        return false;
                    }
                    if !self.guard.stall_after_flush() {
                        return false;
                    }
                    // Same report the watchdog makes, and for the same reason:
                    // the session was cancelled by its own stall window, not by
                    // the caller. The watchdog is already stopped by now, so
                    // without this the only signal would be a stream of
                    // `FlushError`s followed by `is_aborted()`.
                    let _ = self.tx.send(Event::Stalled(self.stall_timeout));
                    self.token.cancel();
                    return false;
                }
                wait = wait
                    .min(self.stall_timeout.saturating_sub(elapsed))
                    .max(FLUSH_RETRY_FLOOR);
            }
            // The supervisor may be gone (runtime shutdown), so the token
            // cancellation may not be followed by an `unpark`. `park_until`
            // wakes at least every `PUSH_POLL` to re-check the token, but does
            // not shorten the wait: the next attempt still starts only once the
            // whole `wait` (which already accounts for the remaining stall
            // window) has elapsed.
            park_until(Instant::now().checked_add(wait), self.token);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::ProgressListener;
    use std::sync::Arc;
    use std::sync::Mutex;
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
        let guard = FlushGuard::new();
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout,
            max_unproductive_pushes: 0,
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
        let guard = FlushGuard::new();
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout,
            max_unproductive_pushes: 0,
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

    /// Fails every `flush` until `remaining` reaches zero, optionally reporting
    /// a listener write (a persisted byte) before returning the error.
    struct FlushReports {
        clock: Arc<ProgressClock>,
        remaining: Arc<AtomicUsize>,
        report: bool,
    }

    impl Pusher for FlushReports {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            if self.remaining.load(Ordering::SeqCst) == 0 {
                return Ok(());
            }
            self.remaining.fetch_sub(1, Ordering::SeqCst);
            if self.report {
                self.clock.push_beat();
            }
            Err(std::io::Error::other("partial flush"))
        }
    }

    #[test]
    fn a_listener_report_during_a_flush_resets_the_zero_progress_bound() {
        // The millisecond stamp cannot see two writes inside one millisecond, so
        // the separate push stamp is what proves a flush is moving. Pin the
        // millisecond stamp far ahead so `beat()` can never change it: only
        // `push_stamp` can report progress here.
        let clock = Arc::new(ProgressClock::new());
        clock.last_ms.store(1_000_000, Ordering::Relaxed);
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let remaining = Arc::new(AtomicUsize::new(5));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            // Without the listener report this ends on the second attempt.
            max_unproductive_pushes: 1,
        };
        ctx.run(
            FlushReports {
                clock: clock.clone(),
                remaining: remaining.clone(),
                report: true,
            },
            || Received::Closed,
        );

        assert_eq!(
            remaining.load(Ordering::SeqCst),
            0,
            "every failing attempt must run: each one reported a write"
        );
        assert!(!token.is_cancelled(), "the flush must not be abandoned");
    }

    #[test]
    fn a_flush_without_a_listener_report_still_hits_the_zero_progress_bound() {
        // Control for the test above: the same sink without the report counts as
        // zero progress and is ended on the second attempt. It keeps the two
        // signals distinct: only `push_stamp`, not elapsed time, saves a flush
        // that cannot move the pinned millisecond clock.
        let clock = Arc::new(ProgressClock::new());
        clock.last_ms.store(1_000_000, Ordering::Relaxed);
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let remaining = Arc::new(AtomicUsize::new(5));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1,
        };
        ctx.run(
            FlushReports {
                clock: clock.clone(),
                remaining: remaining.clone(),
                report: false,
            },
            || Received::Closed,
        );

        // Two attempts, both counted: 5 - 2 = 3.
        assert_eq!(
            remaining.load(Ordering::SeqCst),
            3,
            "`1` tolerates one zero-progress flush and gives up on the second"
        );
        assert!(token.is_cancelled());
        assert_eq!(
            guard.state(),
            FlushGuard::ABORTED,
            "a zero-progress flush give-up claims the session's end before cancelling"
        );
    }

    #[test]
    fn a_flush_that_never_moves_still_gives_up_within_the_window() {
        // The restart must not turn a dead sink into an endless retry: without
        // a beat the window keeps running from the first failure.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let stall_timeout = Duration::from_millis(50);
        let guard = FlushGuard::new();
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout,
            max_unproductive_pushes: 0,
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

        // The give-up must be observable as a stall, not just as a cancelled
        // token: a caller that distinguishes an engine timeout from its own
        // `abort()` reads `Stalled`. The watchdog has already been stopped by
        // the time the flush runs, so this event can only come from here.
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(
            events.iter().any(|e| matches!(e, Event::FlushError(_))),
            "the failed flush attempts must still be reported"
        );
        assert!(
            matches!(events.last(), Some(Event::Stalled(t)) if *t == stall_timeout),
            "the flush give-up must end with Stalled({stall_timeout:?}), got: {events:?}",
        );
    }

    /// Fails the first flush at once, then, inside the second attempt (where no
    /// cancellation point runs), cancels the session exactly like a caller's
    /// `abort` landing on a blocking `flush`.
    struct CancelDuringSecondFlush {
        token: CancellationToken,
        attempts: Arc<AtomicUsize>,
    }

    impl Pusher for CancelDuringSecondFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                return Err(std::io::Error::other("first failure"));
            }
            // The stall window runs out during this call, and so does the
            // caller's patience: the abort is only visible after it returns.
            std::thread::sleep(Duration::from_millis(60));
            self.token.cancel();
            Err(std::io::Error::other("aborted by the caller"))
        }
    }

    #[test]
    fn a_caller_abort_inside_a_flushing_sink_is_not_reported_as_stalled() {
        // The flush window expires while `pusher.flush()` is blocked on the
        // caller's side: the caller aborts, and only then does the call return.
        // Reporting `Stalled` would attribute the end to the engine's window and
        // erase the distinction `abort()` exists to provide.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let stall_timeout = Duration::from_millis(50);
        let guard = FlushGuard::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout,
            max_unproductive_pushes: 0,
        };
        ctx.run(
            CancelDuringSecondFlush {
                token: token.clone(),
                attempts: attempts.clone(),
            },
            || Received::Closed,
        );

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "the abort must land on the attempt that was already running"
        );
        assert!(
            token.is_cancelled(),
            "the caller's abort still ended the session"
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(
            events.iter().any(|e| matches!(e, Event::FlushError(_))),
            "the failed attempts must still be reported"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Stalled(_))),
            "a caller abort must not be reported as an engine stall, got: {events:?}"
        );
    }

    /// Counts flush attempts and never fails.
    struct CountingFlush {
        flushes: Arc<AtomicUsize>,
    }

    impl Pusher for CountingFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn a_flush_after_the_watchdog_won_does_not_touch_the_sink() {
        // The watchdog claimed the session (and cancelled it) before the driver
        // reached its flush. The buffered bytes are being discarded, so the sink
        // must not be flushed: a partial or failing flush would only add work to
        // an aborted session and could persist a truncated file.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        assert!(guard.stall(), "the watchdog decides first");
        token.cancel();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::from_millis(50),
            max_unproductive_pushes: 0,
        };
        ctx.run(
            CountingFlush {
                flushes: flushes.clone(),
            },
            || Received::Closed,
        );

        assert_eq!(
            flushes.load(Ordering::SeqCst),
            0,
            "a stalled session must not flush the sink"
        );
        assert_eq!(guard.state(), FlushGuard::STALLED);
    }

    /// Blocks inside `flush` until the test releases it.
    struct BlockingFlush {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        flushes: Arc<AtomicUsize>,
    }

    impl Pusher for BlockingFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            // Tell the test the flush has begun, then hold the sink open so the
            // watchdog has a whole stall window to (wrongly) fire in.
            let _ = self.entered.send(());
            let _ = self.release.recv();
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_flush_that_begins_at_the_stall_deadline_is_not_cut_short() {
        // The pull side ended after a full idle window (a stream whose last
        // `try_next` returns `Ok(None)` near the deadline), and the driver enters
        // the flush right at it. The watchdog and the flush entry race for the
        // same decision; the flush claims first here, so the session must not be
        // aborted and the buffered bytes must reach the sink.
        use crate::session::watch::spawn_stall_watch;

        let stall_timeout = Duration::from_millis(50);
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let guard = Arc::new(FlushGuard::new());
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let flushes = Arc::new(AtomicUsize::new(0));

        // Move the clock past the whole stall window before the flush starts:
        // any tick after this point would judge the session stalled.
        std::thread::sleep(stall_timeout + Duration::from_millis(50));

        let driver = {
            let clock = clock.clone();
            let token = token.clone();
            let stop = stop.clone();
            let guard = guard.clone();
            let tx = tx.clone();
            let flushes = flushes.clone();
            std::thread::spawn(move || {
                let ctx = Ctx {
                    tx: &tx,
                    clock: &clock,
                    token: &token,
                    watch_stop: &stop,
                    guard: &guard,
                    retry_gap: Duration::ZERO,
                    stall_timeout,
                    max_unproductive_pushes: 0,
                };
                ctx.run(
                    BlockingFlush {
                        entered: entered_tx,
                        release: release_rx,
                        flushes,
                    },
                    || Received::Closed,
                );
            })
        };

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the driver must reach its final flush");
        assert_eq!(
            guard.state(),
            FlushGuard::FLUSHING,
            "the flush entry must have claimed the session"
        );

        // Only now start the real watchdog, with an idle clock.
        spawn_stall_watch(
            &tx,
            token.clone(),
            stop.clone(),
            clock.clone(),
            stall_timeout,
            guard.clone(),
        );
        tokio::time::sleep(stall_timeout * 3).await;

        assert!(
            !token.is_cancelled(),
            "the watchdog must not cancel a session whose flush already began"
        );
        // Wait a couple of ticks for a `Stalled` that must not come. Other
        // events (`Flushing` for this attempt) are expected and ignored.
        let stalled = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                match rx.recv().await {
                    Ok(Event::Stalled(_)) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        })
        .await;
        assert!(
            !matches!(stalled, Ok(true)),
            "no `Stalled` may be reported once the flush has begun"
        );

        // Release the sink and let the driver finish.
        let _ = release_tx.send(());
        driver.join().expect("the write driver must not panic");
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "the buffered flush must run to completion exactly once"
        );
        assert!(!token.is_cancelled(), "the download completed normally");
        assert_eq!(guard.state(), FlushGuard::FLUSHING);
        assert!(stop.is_cancelled(), "the flush still stops the watchdog");
    }

    /// Rejects every push without accepting a byte, and counts the attempts.
    struct DeadPush {
        pushes: Arc<AtomicUsize>,
    }

    impl Pusher for DeadPush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Err((std::io::Error::other("dead push"), bytes))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("a driver that gave up on its sink must not flush it");
        }
    }

    /// Fails every flush without moving anything, and counts the attempts.
    struct DeadFlushCounting {
        flushes: Arc<AtomicUsize>,
    }

    impl Pusher for DeadFlushCounting {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::other("dead flush"))
        }
    }

    #[test]
    fn a_failing_flush_is_bounded_when_the_watchdog_is_disabled() {
        // Regression: with `stall_timeout == 0` a non-permanent flush error had
        // no terminating condition and retried every millisecond forever. The
        // zero-progress bound must end it: three tolerated failures, the fourth
        // ends the session, and the ending is a cancellation without `Stalled`
        // (the engine's bound, not its stall window, decided it).
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 3,
        };
        let started = Instant::now();
        ctx.run(
            DeadFlushCounting {
                flushes: flushes.clone(),
            },
            || Received::Closed,
        );

        assert_eq!(
            flushes.load(Ordering::SeqCst),
            4,
            "three failures are tolerated and the fourth ends the session"
        );
        assert!(token.is_cancelled());
        assert_eq!(
            guard.state(),
            FlushGuard::ABORTED,
            "a flush give-up claims the session's end before cancelling"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the bound must end the flush promptly, took {:?}",
            started.elapsed()
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::FlushError(_)))
                .count(),
            4,
            "every failed attempt is still reported: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Stalled(_))),
            "the zero-progress bound ends the flush without `Stalled`: {events:?}"
        );
    }

    #[test]
    fn consecutive_zero_progress_pushes_end_the_driver() {
        // Regression: every push error used to be retried forever, so with a
        // zero `retry_gap` a sink that rejects everything spun at full speed and
        // the unbounded event channel grew at memory speed; with a zero
        // `stall_timeout` the session never ended at all. The bound has to stop
        // the driver without a flush, and the session must report the abort.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 3,
        };
        let mut first = true;
        let started = Instant::now();
        ctx.run(
            DeadPush {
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

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            4,
            "`3` tolerates three zero-progress attempts and gives up on the fourth"
        );
        assert!(token.is_cancelled(), "giving up must cancel the session");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the bound must end the driver promptly, took {:?}",
            started.elapsed(),
        );
        assert_eq!(
            guard.state(),
            FlushGuard::ABORTED,
            "the give-up claims the session's end before cancelling, so a racing \
             watchdog cannot report it as a stall"
        );

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PushError(..)))
                .count(),
            4,
            "every rejected attempt must still be reported: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Flushing)),
            "the sink must not be flushed after giving up: {events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_give_up_is_not_reported_as_a_stall() {
        use crate::session::watch::spawn_stall_watch;
        // The push bound ends the session itself, which is not the stall
        // window's verdict. It claims the guard before cancelling, so a watchdog
        // that already passed its `abort.cancelled()` poll — modelled here by a
        // fresh abort token and an idle clock — loses the claim and stays silent.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = Arc::new(FlushGuard::new());
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(DeadPush { pushes }, || {
            if std::mem::take(&mut first) {
                Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
            } else {
                Received::Closed
            }
        });
        assert_eq!(guard.state(), FlushGuard::ABORTED);
        assert!(token.is_cancelled());

        // Start the watchdog after the fact with its own live abort token: it is
        // past the poll the race would have won, so only the guard can keep it
        // from reporting the ending as a stall.
        spawn_stall_watch(
            &tx,
            CancellationToken::new(),
            stop,
            clock,
            Duration::from_millis(10),
            guard.clone(),
        );
        let stalled = tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                match rx.recv().await {
                    Ok(Event::Stalled(_)) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
            }
        })
        .await;
        assert!(
            !matches!(stalled, Ok(true)),
            "a push give-up must not be reported as an engine stall"
        );
    }

    /// Rejects every push, counting attempts, and cancels the session on the
    /// `quit_after`-th one (the only way to end a driver with the bound off).
    struct DeadPushUntilQuit {
        pushes: Arc<AtomicUsize>,
        quit_after: usize,
        token: CancellationToken,
    }

    impl Pusher for DeadPushUntilQuit {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            if self.pushes.fetch_add(1, Ordering::SeqCst) + 1 >= self.quit_after {
                self.token.cancel();
            }
            Err((std::io::Error::other("dead push"), bytes))
        }
    }

    #[test]
    fn a_zero_bound_keeps_retrying_zero_progress_pushes() {
        // `0` has to keep the documented "no bound" semantics, or a session that
        // relies on `stall_timeout` (or on its own abort) would end early.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 0,
        };
        let mut first = true;
        ctx.run(
            DeadPushUntilQuit {
                pushes: pushes.clone(),
                quit_after: 6,
                token: token.clone(),
            },
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            6,
            "`0` must not impose the default bound"
        );
        assert!(token.is_cancelled(), "the sink cancelled the session");
    }

    /// Records every push and returns a remainder longer than the chunk, which
    /// violates the `Pusher::push` contract.
    type OverlongPushLog = Arc<Mutex<Vec<(u64, u64, Vec<u8>)>>>;

    struct OverlongPush {
        pushes: OverlongPushLog,
    }

    impl Pusher for OverlongPush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            self.pushes
                .lock()
                .unwrap()
                .push((range.start, range.end, bytes.to_vec()));
            let mut longer = Vec::with_capacity(bytes.len() + 2);
            longer.extend_from_slice(&bytes);
            longer.extend_from_slice(b"!!");
            Err((std::io::Error::other("overlong"), Bytes::from(longer)))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("giving up on a contract-violating sink must not flush it");
        }
    }

    #[test]
    fn an_overlong_remainder_is_retried_as_the_original_chunk() {
        // The engine used to replace its payload with the longer remainder while
        // keeping the old range, violating its own length contract and growing
        // the buffer on every retry. It must keep the original chunk and offset,
        // count the attempt as zero progress, and let the bound end the session.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(Mutex::new(Vec::new()));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(
            OverlongPush {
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

        let pushes = pushes.lock().unwrap();
        assert_eq!(
            pushes.len(),
            2,
            "one tolerated attempt and the one that ends"
        );
        for (start, end, bytes) in pushes.iter() {
            assert_eq!((*start, *end), (0, 10), "the range must stay unchanged");
            assert_eq!(
                &bytes[..],
                b"0123456789",
                "the engine must retry the original chunk, not the longer remainder"
            );
        }
        drop(pushes);
        assert!(token.is_cancelled(), "the bound must end the session");
    }

    /// Records every push and returns the chunk's **prefix** — a remainder of a
    /// legal length that is not a suffix of the chunk.
    struct PrefixRemainder {
        pushes: OverlongPushLog,
    }

    impl Pusher for PrefixRemainder {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            self.pushes
                .lock()
                .unwrap()
                .push((range.start, range.end, bytes.to_vec()));
            let rem = bytes.slice(..bytes.len() / 2);
            Err((std::io::Error::other("prefix"), rem))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("giving up on a contract-violating sink must not flush it");
        }
    }

    #[test]
    fn a_non_suffix_remainder_is_retried_as_the_original_chunk() {
        // A remainder of a legal length but the wrong bytes (the chunk's prefix)
        // cannot describe what the sink wrote. A length-only check would count
        // half the chunk as written and shift the retry past bytes that are not
        // on disk; the suffix check must keep the offset and the payload.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(Mutex::new(Vec::new()));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(
            PrefixRemainder {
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

        let pushes = pushes.lock().unwrap();
        assert_eq!(
            pushes.len(),
            2,
            "one tolerated attempt and the one that ends"
        );
        for (start, end, bytes) in pushes.iter() {
            assert_eq!(
                (*start, *end),
                (0, 10),
                "a non-suffix remainder must not shift the offset"
            );
            assert_eq!(
                &bytes[..],
                b"0123456789",
                "the engine must retry the original chunk, not its prefix"
            );
        }
        drop(pushes);
        assert!(token.is_cancelled(), "the bound must end the session");
    }

    /// Reports a listener-style write and then rejects the chunk without
    /// accepting it, cancelling the session after `quit_after` attempts.
    struct ProgressThenReject {
        clock: Arc<ProgressClock>,
        pushes: Arc<AtomicUsize>,
        quit_after: usize,
        token: CancellationToken,
    }

    impl Pusher for ProgressThenReject {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            let attempt = self.pushes.fetch_add(1, Ordering::SeqCst) + 1;
            // A cache decorator persisting a prefix of another cached chunk
            // reports it through the listener, even though the chunk handed to
            // `push` comes back untouched.
            self.clock.push_beat();
            if attempt >= self.quit_after {
                self.token.cancel();
            }
            Err((std::io::Error::other("rejected"), bytes))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("a rejected push must not be followed by a flush here");
        }
    }

    #[test]
    fn a_listener_report_resets_the_zero_progress_bound() {
        // Without the push stamp, a cache decorator's eviction progress was
        // invisible to the driver: every caller chunk came back whole, so
        // `written == 0` and the bound killed a sink that was still writing.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            // Without the listener report this would end on the second attempt.
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(
            ProgressThenReject {
                clock: clock.clone(),
                pushes: pushes.clone(),
                quit_after: 4,
                token: token.clone(),
            },
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            4,
            "each listener report must reset the zero-progress count"
        );
        assert!(
            token.is_cancelled(),
            "the sink cancelled the session itself"
        );
    }

    /// Rejects every push with a permanent error and an empty remainder.
    struct PermanentEmptyRemainder {
        pushes: Arc<AtomicUsize>,
    }

    impl Pusher for PermanentEmptyRemainder {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Err((
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "a range this sink can never accept",
                ),
                Bytes::new(),
            ))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("a permanent error must skip the final flush");
        }
    }

    #[test]
    fn an_irrecoverable_error_with_an_empty_remainder_still_cancels() {
        // An empty remainder normally means "the whole chunk was accepted", but
        // a permanent error is checked first: the session is cancelled and the
        // accepted chunk is discarded with the rest of the buffer.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 0,
        };
        let mut first = true;
        ctx.run(
            PermanentEmptyRemainder {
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

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            1,
            "a permanent error is not retried"
        );
        assert!(token.is_cancelled());
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PushError(..)))
                .count(),
            1
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Flushing)),
            "the final flush must be skipped: {events:?}"
        );
    }

    /// Blocks for a whole multiple of the stall window inside `flush`, then
    /// succeeds without beating the clock.
    struct SlowSucceedingFlush {
        delay: Duration,
        flushes: Arc<AtomicUsize>,
    }

    impl Pusher for SlowSucceedingFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            Ok(())
        }
    }

    #[test]
    fn a_single_flush_may_outlive_the_window_and_still_succeed() {
        // The window is only observed between attempts. An attempt that blocks
        // longer than the whole window must be waited out, and its `Ok` must end
        // the session as a success: there is no cancellation point inside the
        // sink, so cutting it off would require abandoning a call that already
        // succeeded (or is still writing).
        let stall_timeout = Duration::from_millis(40);
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout,
            max_unproductive_pushes: 3,
        };
        let started = Instant::now();
        ctx.run(
            SlowSucceedingFlush {
                // Three windows: well past the deadline by the time it returns.
                delay: stall_timeout * 3,
                flushes: flushes.clone(),
            },
            || Received::Closed,
        );
        let elapsed = started.elapsed();

        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "the blocking flush must not be retried"
        );
        assert!(
            elapsed >= stall_timeout * 3,
            "the test must outlive the window, took {elapsed:?}"
        );
        assert!(
            !token.is_cancelled(),
            "a flush that returned `Ok` must complete the session even after the window"
        );
        assert_eq!(guard.state(), FlushGuard::FLUSHING);
        assert!(
            stop.is_cancelled(),
            "the flush still stops the stall watchdog"
        );
    }

    /// Rejects every push with a permanent `InvalidInput`, counting attempts.
    struct PermanentPush {
        pushes: Arc<AtomicUsize>,
    }

    impl Pusher for PermanentPush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Err((
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "range the sink can never accept",
                ),
                bytes,
            ))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("a permanent push error must end the driver without a flush");
        }
    }

    /// Rejects every push with a possibly-transient `Other` error, so the
    /// zero-progress bound still applies.
    struct TransientPush {
        pushes: Arc<AtomicUsize>,
    }

    impl Pusher for TransientPush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Err((std::io::Error::other("possibly transient"), bytes))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("giving up on the sink must not flush it");
        }
    }

    #[test]
    fn a_permanent_push_error_ends_the_driver_without_retrying() {
        // The sink says the same push can never succeed. Retrying would only
        // repeat the error (and with a zero retry gap flood the channel), so the
        // driver must report it once, cancel, and leave the sink unflushed.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        // A long gap: a retry would show up as a multi-second test, while the
        // permanent path returns at once.
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::from_secs(5),
            stall_timeout: Duration::ZERO,
            // High enough that only the permanent flag can end this promptly.
            max_unproductive_pushes: 1_000,
        };
        let started = Instant::now();
        let mut first = true;
        ctx.run(
            PermanentPush {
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

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            1,
            "no second push may follow"
        );
        assert!(
            token.is_cancelled(),
            "the permanent error cancels the session"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the driver must not wait out `retry_gap`, took {:?}",
            started.elapsed(),
        );
        assert_eq!(
            guard.state(),
            FlushGuard::ABORTED,
            "the give-up claims the session's end before cancelling, so a racing \
             watchdog cannot report it as a stall"
        );

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PushError(..)))
                .count(),
            1,
            "the permanent error must be reported exactly once: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                Event::Flushing | Event::FlushError(_) | Event::Finished(_) | Event::Stalled(_)
            )),
            "a permanent push error must not flush, finish or report a stall: {events:?}"
        );
    }

    #[test]
    fn a_transient_push_error_is_still_retried() {
        // Control for the test above: without the classification the identical
        // error is retried and the zero-progress bound ends the driver.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(
            TransientPush {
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

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            2,
            "`1` tolerates one zero-progress push and gives up on the second"
        );
        assert!(token.is_cancelled());
    }

    #[test]
    fn a_rejected_chunk_from_mem_pusher_ends_at_once_even_with_no_bound() {
        // Regression for the original hot loop: a real `MemPusher` rejects a
        // payload whose length disagrees with the range, and with the bound and
        // the stall window off the driver must still end on that permanent error
        // rather than spin forever.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        // Run in a thread so a regression (the old infinite retry) cannot hang
        // the whole test binary; the timeout only guards that regression.
        std::thread::spawn(move || {
            let clock = Arc::new(ProgressClock::new());
            let token = CancellationToken::new();
            let stop = CancellationToken::new();
            let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
            let guard = FlushGuard::new();
            let ctx = Ctx {
                tx: &tx,
                clock: &clock,
                token: &token,
                watch_stop: &stop,
                guard: &guard,
                retry_gap: Duration::ZERO,
                stall_timeout: Duration::ZERO,
                // Explicitly unbounded: only the permanent signal can end this.
                max_unproductive_pushes: 0,
            };
            let mut first = true;
            ctx.run(crate::MemPusher::new(), || {
                if std::mem::take(&mut first) {
                    // Range covers 10 bytes, payload has 3: `MemPusher`
                    // answers `InvalidInput`, which it marks permanent.
                    Received::Item((0, 0..10, Bytes::from_static(b"abc")))
                } else {
                    Received::Closed
                }
            });
            let mut push_errors = 0usize;
            while let Ok(event) = rx.try_recv() {
                if matches!(event, Event::PushError(..)) {
                    push_errors += 1;
                }
            }
            let _ = done_tx.send((token.is_cancelled(), push_errors));
        });
        let (cancelled, push_errors) = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the permanent MemPusher error must not spin forever");
        assert!(cancelled, "a permanent push error cancels the session");
        assert_eq!(push_errors, 1, "the rejected chunk must be reported once");
    }

    #[test]
    fn a_permanent_error_survives_box_pusher_erasure() {
        // The real API path boxes its pusher, so erasure must not lose the
        // permanent-failure signal: `Box<dyn AnyError>` forwards
        // `PushError::is_irrecoverable` to the stored value. If that forwarding
        // regressed to the default `false`, the driver would retry until the
        // zero-progress bound (and the test would see more than one push).
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), Box<dyn crate::AnyError>>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 3,
        };
        let mut first = true;
        ctx.run(
            crate::BoxPusher::new(PermanentPush {
                pushes: pushes.clone(),
            }),
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            1,
            "the boxed permanent error must not be retried"
        );
        assert!(token.is_cancelled());
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PushError(..)))
                .count(),
            1,
            "the boxed error path must report exactly one `PushError`: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Flushing)),
            "the boxed permanent error must skip the flush: {events:?}"
        );
    }

    /// A custom error type that classifies itself, exercising the `PushError`
    /// implementation rather than the `io::Error` one.
    #[derive(Debug)]
    struct ClassifiedPushError {
        irrecoverable: bool,
    }

    impl std::fmt::Display for ClassifiedPushError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("classified push error")
        }
    }

    impl std::error::Error for ClassifiedPushError {}

    impl PushError for ClassifiedPushError {
        fn is_irrecoverable(&self) -> bool {
            self.irrecoverable
        }
    }

    /// Rejects every push with [`ClassifiedPushError`].
    struct ClassifiedSink {
        pushes: Arc<AtomicUsize>,
        irrecoverable: bool,
    }

    impl Pusher for ClassifiedSink {
        type Error = ClassifiedPushError;

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Err((
                ClassifiedPushError {
                    irrecoverable: self.irrecoverable,
                },
                bytes,
            ))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("a rejected chunk must not lead to a flush here");
        }
    }

    #[test]
    fn a_custom_irrecoverable_error_survives_box_pusher_erasure() {
        // A type that overrides `PushError` to `true` must end the driver on the
        // first failure even through `BoxPusher`, despite a large bound.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), Box<dyn crate::AnyError>>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            // A retry would take this long, so the immediate return is visible.
            retry_gap: Duration::from_secs(5),
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1_000,
        };
        let started = Instant::now();
        let mut first = true;
        ctx.run(
            crate::BoxPusher::new(ClassifiedSink {
                pushes: pushes.clone(),
                irrecoverable: true,
            }),
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            1,
            "the custom irrecoverable error must not be retried"
        );
        assert!(token.is_cancelled());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the driver must not wait out `retry_gap`, took {:?}",
            started.elapsed(),
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::PushError(..)))
                .count(),
            1,
            "the boxed custom error must be reported once: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Flushing)),
            "the boxed custom error must skip the flush: {events:?}"
        );
    }

    #[test]
    fn a_custom_default_error_survives_box_pusher_erasure_as_retryable() {
        // Control: the same custom type with the default `false` keeps the old
        // retry behaviour, so the test above is not passing just because every
        // boxed error ends the driver.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), Box<dyn crate::AnyError>>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(
            crate::BoxPusher::new(ClassifiedSink {
                pushes: pushes.clone(),
                irrecoverable: false,
            }),
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        assert_eq!(
            pushes.load(Ordering::SeqCst),
            2,
            "a default `false` error must be retried until the bound ends the session"
        );
        assert!(token.is_cancelled());
    }

    /// Fails every flush permanently until the sink itself cancels the token on
    /// the `cancel_after`-th attempt (which also tests the retry path).
    struct FlushErrorSink {
        flushes: Arc<AtomicUsize>,
        token: CancellationToken,
        cancel_after: usize,
    }

    impl Pusher for FlushErrorSink {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            let attempt = self.flushes.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt >= self.cancel_after {
                self.token.cancel();
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "dead sink handle",
            ))
        }
    }

    #[test]
    fn a_permanent_flush_error_ends_the_driver_on_the_first_attempt() {
        // With `stall_timeout` off the flush loop would otherwise retry a dead
        // handle forever (and hold the write thread, so the caller's drain never
        // ends). The permanent flag must end it after the first failure.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 3,
        };
        ctx.run(
            FlushErrorSink {
                flushes: flushes.clone(),
                token: token.clone(),
                // A retry would show up as a second flush; the permanent path
                // returns before that.
                cancel_after: usize::MAX,
            },
            || Received::Closed,
        );

        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "the flush must not retry"
        );
        assert!(token.is_cancelled(), "the permanent flush error cancels");
        assert_eq!(
            guard.state(),
            FlushGuard::ABORTED,
            "a permanent flush error claims the session's end before cancelling"
        );

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::FlushError(_)))
                .count(),
            1,
            "the flush error must be reported exactly once: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Stalled(_))),
            "a permanent flush error is not an engine stall: {events:?}"
        );
    }

    /// Fails every flush with a possibly-transient error and cancels after the
    /// second attempt so the retry path terminates.
    struct TransientFlush {
        flushes: Arc<AtomicUsize>,
        token: CancellationToken,
    }

    impl Pusher for TransientFlush {
        type Error = std::io::Error;

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            let attempt = self.flushes.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt >= 2 {
                self.token.cancel();
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "possibly transient",
            ))
        }
    }

    #[test]
    fn a_transient_flush_error_is_still_retried() {
        // Control: same `InvalidInput`, but the sink does not classify it, so the
        // loop keeps retrying (here the sink aborts on the second attempt so the
        // test terminates).
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 3,
        };
        ctx.run(
            TransientFlush {
                flushes: flushes.clone(),
                token: token.clone(),
            },
            || Received::Closed,
        );

        assert_eq!(
            flushes.load(Ordering::SeqCst),
            2,
            "an unclassified flush error must be retried"
        );
        assert!(token.is_cancelled());
    }

    #[test]
    fn zero_progress_u32_max_bound_gives_up_on_the_next_attempt() {
        // Both the push loop and the flush loop use this counter. `u32::MAX`
        // must mean "tolerate `u32::MAX` zero-progress attempts, give up on the
        // next one", not saturate at `u32::MAX` and never exceed it (which
        // would silently disable the bound like `0`).
        let mut bound = ZeroProgress::new(u32::MAX);
        bound.count = u32::MAX - 1;
        assert!(
            !bound.note(),
            "the u32::MAX-th zero-progress attempt is tolerated"
        );
        assert_eq!(bound.count, u32::MAX);
        assert!(
            bound.note(),
            "the attempt after u32::MAX zero-progress attempts must end the session"
        );
        assert_eq!(
            bound.count,
            u32::MAX,
            "giving up does not increment past the ceiling"
        );

        // Controls: the ordinary "tolerate N, end on N+1" rule, reset, and the
        // disabled (`0`) bound are unchanged.
        let mut bound = ZeroProgress::new(1);
        assert!(!bound.note());
        assert!(bound.note());
        bound.reset();
        assert!(!bound.note(), "reset starts a fresh run");

        let mut disabled = ZeroProgress::new(0);
        disabled.count = u32::MAX;
        assert!(
            !disabled.note(),
            "zero disables the bound even at the counter's ceiling"
        );
    }

    /// Records the instant of every push attempt and rejects the chunk without
    /// accepting a byte.
    struct TimedDeadPush {
        attempts: Arc<Mutex<Vec<Instant>>>,
    }

    impl Pusher for TimedDeadPush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.attempts.lock().unwrap().push(Instant::now());
            Err((std::io::Error::other("dead push"), bytes))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("giving up on the sink must not flush it");
        }
    }

    #[test]
    fn a_push_retry_gap_longer_than_push_poll_is_waited_out_in_full() {
        // Regression: capping each wait at `PUSH_POLL` inside the retry loop
        // shortened any longer `retry_gap` to one poll slice, because the loop
        // retried as soon as the capped park returned. The second attempt must
        // not start before the whole gap has elapsed.
        let retry_gap = Duration::from_millis(700);
        assert!(retry_gap > PUSH_POLL);
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap,
            stall_timeout: Duration::ZERO,
            // Tolerate the first zero-progress push, end on the second.
            max_unproductive_pushes: 1,
        };
        let mut first = true;
        ctx.run(
            TimedDeadPush {
                attempts: attempts.clone(),
            },
            || {
                if std::mem::take(&mut first) {
                    Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                } else {
                    Received::Closed
                }
            },
        );

        let attempts = attempts.lock().unwrap();
        assert_eq!(
            attempts.len(),
            2,
            "one tolerated attempt and the one that ends"
        );
        let gap = attempts[1].saturating_duration_since(attempts[0]);
        drop(attempts);
        assert!(
            gap >= retry_gap,
            "the retry gap must not be shortened to `PUSH_POLL`: {gap:?} < {retry_gap:?}",
        );
        assert!(token.is_cancelled());
    }

    /// Records the instant of every flush attempt and fails transiently.
    struct TimedDeadFlush {
        attempts: Arc<Mutex<Vec<Instant>>>,
    }

    impl Pusher for TimedDeadFlush {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.attempts.lock().unwrap().push(Instant::now());
            Err(std::io::Error::other("dead flush"))
        }
    }

    #[test]
    fn a_flush_retry_gap_longer_than_push_poll_is_waited_out_in_full() {
        // The same regression on the flush loop: the wait between two attempts
        // is the whole `retry_gap`, not one `PUSH_POLL` slice.
        let retry_gap = Duration::from_millis(700);
        assert!(retry_gap > PUSH_POLL);
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap,
            // Zero disables the stall window so the wait is exactly `retry_gap`.
            stall_timeout: Duration::ZERO,
            // Tolerate the first zero-progress flush, end on the second.
            max_unproductive_pushes: 1,
        };
        ctx.run(
            TimedDeadFlush {
                attempts: attempts.clone(),
            },
            || Received::Closed,
        );

        let attempts = attempts.lock().unwrap();
        assert_eq!(
            attempts.len(),
            2,
            "one tolerated attempt and the one that ends"
        );
        let gap = attempts[1].saturating_duration_since(attempts[0]);
        drop(attempts);
        assert!(
            gap >= retry_gap,
            "the flush retry gap must not be shortened to `PUSH_POLL`: {gap:?} < {retry_gap:?}",
        );
        assert!(token.is_cancelled());
    }

    #[test]
    fn an_unpark_without_cancellation_does_not_end_park_until() {
        // An `unpark` (or a spurious wake) must only make `park_until` re-check
        // the token: without a cancellation it recomputes the remaining time
        // from the deadline and keeps waiting.
        let token = CancellationToken::new();
        let gap = Duration::from_millis(200);
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            park_until(started.checked_add(gap), &token);
            (started.elapsed(), token.is_cancelled())
        });
        std::thread::sleep(Duration::from_millis(20));
        waiter.thread().unpark();
        let (elapsed, cancelled) = waiter.join().unwrap();
        assert!(
            elapsed >= gap,
            "an unpark without cancellation shortened the wait: {elapsed:?} < {gap:?}"
        );
        assert!(!cancelled);
    }

    #[test]
    fn a_duration_max_push_retry_gap_does_not_overflow_and_wakes_on_abort() {
        // `Instant::now() + Duration::MAX` overflows and panics. An
        // unrepresentable deadline means "wait indefinitely", polled in
        // `PUSH_POLL` slices until the token is cancelled.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let pushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::MAX,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 0,
        };
        let mut first = true;
        let started = Instant::now();
        std::thread::scope(|scope| {
            let canceller = token.clone();
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                canceller.cancel();
            });
            ctx.run(
                DeadPush {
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
        });
        let elapsed = started.elapsed();
        assert_eq!(pushes.load(Ordering::SeqCst), 1);
        assert!(token.is_cancelled());
        assert!(
            elapsed >= Duration::from_millis(40),
            "the infinite wait returned before the abort: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the abort must wake the indefinite wait promptly: {elapsed:?}"
        );
    }

    #[test]
    fn a_duration_max_flush_retry_gap_does_not_overflow_and_wakes_on_abort() {
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::MAX,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 0,
        };
        let started = Instant::now();
        std::thread::scope(|scope| {
            let canceller = token.clone();
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                canceller.cancel();
            });
            ctx.run(
                DeadFlushCounting {
                    flushes: flushes.clone(),
                },
                || Received::Closed,
            );
        });
        let elapsed = started.elapsed();
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
        assert!(token.is_cancelled());
        assert!(
            elapsed >= Duration::from_millis(40),
            "the infinite wait returned before the abort: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "the abort must wake the indefinite wait promptly: {elapsed:?}"
        );
    }

    /// Fails the first flush once, then sleeps and would succeed on the second.
    struct FailOnceThenBlock {
        flushes: Arc<AtomicUsize>,
    }

    impl Pusher for FailOnceThenBlock {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            let attempt = self.flushes.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt == 1 {
                return Err(std::io::Error::other("first failure"));
            }
            // A second attempt started after the window expired would delay the
            // session by a whole blocking flush and then succeed un-stalled.
            std::thread::sleep(Duration::from_millis(100));
            Ok(())
        }
    }

    #[test]
    fn a_flush_deadline_does_not_start_another_attempt() {
        // `retry_gap` is longer than the stall window, so the retry wait is
        // truncated to the remaining window. When that wait reaches the
        // deadline the loop must report the stall instead of calling `flush()`
        // one more time, even though the second attempt would succeed.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let stall_timeout = Duration::from_millis(50);
        let guard = FlushGuard::new();
        let flushes = Arc::new(AtomicUsize::new(0));
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::from_secs(10),
            stall_timeout,
            max_unproductive_pushes: 0,
        };
        let started = Instant::now();
        ctx.run(
            FailOnceThenBlock {
                flushes: flushes.clone(),
            },
            || Received::Closed,
        );
        let elapsed = started.elapsed();
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            1,
            "the expired window must not start a second flush attempt"
        );
        assert!(token.is_cancelled());
        assert_eq!(guard.state(), FlushGuard::STALLED);
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Flushing))
                .count(),
            1,
            "only the first attempt may announce `Flushing`: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(Event::Stalled(t)) if *t == stall_timeout),
            "the expired wait must end with `Stalled`: {events:?}"
        );
    }

    /// Panics in `push` or `flush` (selected by `panic_on_flush`), and also from
    /// its destructor while the original panic is unwinding.
    struct PanicAndDropPanic {
        panic_on_flush: bool,
    }

    impl Pusher for PanicAndDropPanic {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            assert!(self.panic_on_flush, "push panic");
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            assert!(!self.panic_on_flush, "flush panic");
            Ok(())
        }
    }

    impl Drop for PanicAndDropPanic {
        fn drop(&mut self) {
            panic!("pusher drop panic");
        }
    }

    #[test]
    fn a_pusher_drop_panic_during_a_push_or_flush_unwind_is_swallowed() {
        // A second panic while unwinding aborts the process. `Ctx::run` wraps
        // the pusher so its destructor's panic is swallowed, the token is
        // cancelled, and the original push/flush panic still propagates.
        for panic_on_flush in [false, true] {
            let clock = Arc::new(ProgressClock::new());
            let token = CancellationToken::new();
            let stop = CancellationToken::new();
            let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
            let guard = FlushGuard::new();
            let ctx = Ctx {
                tx: &tx,
                clock: &clock,
                token: &token,
                watch_stop: &stop,
                guard: &guard,
                retry_gap: Duration::ZERO,
                stall_timeout: Duration::ZERO,
                max_unproductive_pushes: 0,
            };
            let mut first = !panic_on_flush;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ctx.run(PanicAndDropPanic { panic_on_flush }, || {
                    if std::mem::take(&mut first) {
                        Received::Item((0, 0..10, Bytes::from_static(b"0123456789")))
                    } else {
                        Received::Closed
                    }
                });
            }));
            let payload = result.expect_err("the original panic must still unwind");
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
            assert_eq!(
                message,
                Some(if panic_on_flush {
                    "flush panic"
                } else {
                    "push panic"
                })
            );
            assert!(token.is_cancelled(), "the session must be aborted");
        }
    }

    /// Succeeds at every operation, but panics from its destructor.
    struct DropPanickingPusher;

    impl Pusher for DropPanickingPusher {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl Drop for DropPanickingPusher {
        fn drop(&mut self) {
            panic!("pusher drop panic");
        }
    }

    #[test]
    fn a_pusher_drop_panic_on_the_normal_path_cancels_and_propagates() {
        // The driver returned from `run` after a successful flush; dropping the
        // pusher then panics. The guard must cancel the token before re-raising
        // so the session is not reported as a clean completion.
        let clock = Arc::new(ProgressClock::new());
        let token = CancellationToken::new();
        let stop = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let guard = FlushGuard::new();
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
            retry_gap: Duration::ZERO,
            stall_timeout: Duration::ZERO,
            max_unproductive_pushes: 0,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ctx.run(DropPanickingPusher, || Received::Closed);
        }));
        assert!(
            result.is_err(),
            "a destructor panic on a normal return must still propagate"
        );
        assert!(
            token.is_cancelled(),
            "the session must be cancelled before the panic escapes"
        );
    }
}
