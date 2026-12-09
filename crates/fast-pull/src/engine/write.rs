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
use crate::session::watch::FlushGuard;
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
    /// The flush/stall decision shared with the stall watchdog.
    pub guard: &'a FlushGuard,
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
    /// keeps failing ends instead of looping forever.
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
    /// The window restarts on every beat of the progress clock: a sink that
    /// keeps failing *after* persisting a prefix is still moving, exactly like a
    /// slow sink on the push path, and cutting it off `stall_timeout` after its
    /// first failure would abort a download the disk is draining. Only a flush
    /// that moves nothing ends, and it reports [`Event::Stalled`] before
    /// cancelling — the same signal the watchdog sends, so a consumer can tell an
    /// engine timeout from a caller's `abort()`.
    ///
    /// Events describe attempts rather than state changes: every attempt
    /// reports `Flushing` before it starts and `FlushError` if it fails.
    fn flush<W>(&self, pusher: &mut W)
    where
        W: Pusher<Error = E2>,
    {
        // Serialise with the watchdog's stall decision. Claiming first is what
        // makes "the flush has begun" and "the session is stalled" mutually
        // exclusive; a failed claim means the watchdog already cancelled the
        // session, so the sink must not be flushed and the buffered bytes are
        // discarded.
        if !self.guard.begin_flush() {
            return;
        }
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
                    // A caller may abort while this attempt is inside
                    // `pusher.flush()`, where no cancellation point exists. The
                    // window has run out too, but the end was the caller's
                    // decision: reporting `Stalled` here would claim the engine
                    // gave up on its own, exactly the distinction the event is
                    // for. The check at the top of the loop cannot see that
                    // abort because it happened after that check.
                    if self.token.is_cancelled() {
                        return;
                    }
                    // Same report the watchdog makes, and for the same reason:
                    // the session was cancelled by its own stall window, not by
                    // the caller. The watchdog is already stopped by now, so
                    // without this the only signal would be a stream of
                    // `FlushError`s followed by `is_aborted()`.
                    let _ = self.tx.send(Event::Stalled(self.stall_timeout));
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
        let guard = FlushGuard::new();
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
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
        let guard = FlushGuard::new();
        let ctx = Ctx {
            tx: &tx,
            clock: &clock,
            token: &token,
            watch_stop: &stop,
            guard: &guard,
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
}
