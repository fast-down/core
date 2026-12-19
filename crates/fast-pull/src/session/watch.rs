//! The session's stall watchdog, and the flush/stall decision it shares with
//! the write driver.

use crate::Event;
use crate::session::clock::ProgressClock;
use crossfire::mpmc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The session's one irreversible end-of-download decision, shared by the stall
/// watchdog and the write driver.
///
/// Two independent sides can decide that a session is over: the write driver
/// when it enters the final flush (the pull side delivered everything, so the
/// sink must not be cut short), and the watchdog when the clock has been idle
/// for the whole stall window (the session is stalled, so its buffered bytes are
/// discarded). They must not both succeed, and the loser's decision must not
/// half-apply. Cancelling `watch_stop` alone does not order them: the watchdog
/// only observes that token at the top of its next `select!`, so a check that
/// returns "still idle" can be followed by a cancellation that lands after the
/// writer already began flushing.
///
/// A single atomic phase closes that window. Every transition is a
/// compare-and-swap out of [`RUNNING`](Self::RUNNING) (or, for a caller's abort,
/// out of the phase it finds), so exactly one side wins:
///
/// * [`begin_flush`](Self::begin_flush) (`running` → `flushing`) — the writer
///   owns the sink; the watchdog must leave the session alone.
/// * [`stall`](Self::stall) (`running` → `stalled`) — the watchdog cancels the
///   session; the writer must not flush bytes nobody will finalise.
/// * [`stall_after_flush`](Self::stall_after_flush) (`flushing` → `stalled`) —
///   the flush gave up on its own window; it may report `Stalled`.
/// * [`abort`](Self::abort) (`running` or `flushing` → `aborted`) — the session
///   was ended without a stall decision: a caller's `abort()`, or the write
///   driver giving up on a dead sink. Neither the watchdog nor the flush may
///   report that end as an engine stall.
///
/// The state is never reset: every decision is final for one session.
#[derive(Debug)]
pub struct FlushGuard {
    state: AtomicU8,
}

impl FlushGuard {
    /// No decision yet.
    pub const RUNNING: u8 = 0;
    /// The write driver entered the final flush.
    pub const FLUSHING: u8 = 1;
    /// The engine judged the session stalled and cancels it.
    pub const STALLED: u8 = 2;
    /// The session ended without a stall decision: a caller called
    /// [`abort`](crate::DownloadResult::abort), or the write driver gave up on
    /// the sink (a permanent push or flush error, or a zero-progress bound).
    pub const ABORTED: u8 = 3;

    /// Start with no decision taken.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::RUNNING),
        }
    }

    /// Claim the final flush for the write driver.
    ///
    /// Returns `false` when the decision already went the other way: the
    /// watchdog stalled the session, or the session was ended without a stall
    /// decision (a caller's `abort()`, or the write driver giving up on the
    /// sink through a permanent push/flush error or a zero-progress bound), so
    /// the buffered bytes are being discarded and there is nothing left to
    /// finalise. A successful claim makes every later [`stall`](Self::stall)
    /// fail, so the watchdog cannot cancel a flush that is already running.
    pub fn begin_flush(&self) -> bool {
        self.state
            .compare_exchange(
                Self::RUNNING,
                Self::FLUSHING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Claim the session's stall cancellation for the watchdog.
    ///
    /// Returns `false` when the write driver already entered the final flush
    /// (the pull side is done and only the sink's own flush is left, which the
    /// guard must not cut short), when a caller aborted, when the write driver
    /// gave up on the sink (a permanent push or flush error, or a zero-progress
    /// bound), or when this watchdog already fired.
    pub fn stall(&self) -> bool {
        self.state
            .compare_exchange(
                Self::RUNNING,
                Self::STALLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Claim the stall for a flush that gave up on its own window.
    ///
    /// Only succeeds while this flush owns the session (`flushing`): a caller
    /// abort that landed first turned the phase into `aborted`, and the flush
    /// must then return without reporting `Stalled`. The watchdog's own
    /// [`stall`](Self::stall) cannot race this claim because it only fires from
    /// `running`.
    pub fn stall_after_flush(&self) -> bool {
        self.state
            .compare_exchange(
                Self::FLUSHING,
                Self::STALLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Record that the session ended without a stall decision.
    ///
    /// Called by a caller's `abort()` and by the write driver when it gives up
    /// on a sink: a permanent push or flush error, or the zero-progress bound
    /// on either. This claims the end of the session before the token is
    /// cancelled, so a flush or watchdog that is about to report `Stalled`
    /// loses the claim and stays silent: the engine's own give-up is not the
    /// stall window's verdict. A stall the engine already decided is left
    /// alone: the abort did not cause that end.
    pub fn abort(&self) {
        let _ = self
            .state
            .compare_exchange(
                Self::RUNNING,
                Self::ABORTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .or_else(|_| {
                self.state.compare_exchange(
                    Self::FLUSHING,
                    Self::ABORTED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
            });
    }

    /// The current phase, for tests.
    #[cfg(test)]
    pub fn state(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }
}

impl Default for FlushGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// How often the stall watchdog checks an idle clock for a window of `timeout`.
///
/// A quarter of the window, clamped to `1 ms..=1 s` and never longer than the
/// window itself, so the session ends close to `timeout` without spinning: for
/// a `timeout` of at least `1 ms`, a window at or below 1 ms ticks once per
/// window and can fire up to one window late, while a 2–4 ms window ticks every
/// 1 ms (and a window over 4 s ticks once per second). The progress clock is
/// quantized to whole milliseconds (`ProgressClock`), so a sub-millisecond
/// timeout can fire up to about 1 ms late no matter how often the watchdog
/// ticks. The old 10 ms floor made a 1 ms window fire at ~10 ms and a 30 ms one
/// at 30–40 ms.
fn watch_tick(timeout: Duration) -> Duration {
    (timeout / 4)
        .clamp(Duration::from_millis(1), Duration::from_secs(1))
        .min(timeout)
}

/// Spawn the session's stall watchdog.
///
/// Once `clock` has not been beaten for `timeout`, it reports
/// [`Event::Stalled`] and cancels the session's root token, so every worker and
/// the write driver wind down on their next poll. `stop` ends the watch without
/// firing (the pull side is done and only the flush remains), and cancelling
/// `abort` ends it too.
///
/// The clock is beaten by an accepted chunk and by a write that completes (so a
/// sink need not forward `set_listener` to stay alive), so the guard watches
/// actual progress rather than error frequency: a burst of retries inside the
/// window does not end a download that is still moving. The window starts with
/// the session, so it has to exceed the time to first byte. A zero timeout
/// disables it.
///
/// The stall decision is serialised with the final flush through `guard`: a
/// writer that already entered the flush wins, and the watchdog then leaves the
/// session alone instead of cancelling it mid-flush.
///
/// A nonzero `timeout` spawns a task driven by a `tokio::time` timer, so the
/// runtime must have a time driver enabled (`enable_time` or `enable_all`); on
/// a runtime without one the watchdog task panics instead of firing. A zero
/// timeout returns before spawning anything and needs no runtime or timer.
pub fn spawn_stall_watch<RE, WE>(
    tx: &crossfire::MTx<mpmc::List<Event<RE, WE>>>,
    abort: CancellationToken,
    stop: CancellationToken,
    clock: Arc<ProgressClock>,
    timeout: Duration,
    guard: Arc<FlushGuard>,
) where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    if timeout.is_zero() {
        return;
    }
    // Hold only a weak sender: a strong one would keep the event channel open
    // and make every consumer's final drain wait forever on a finished session.
    let tx = tx.downgrade();
    let tick = watch_tick(timeout);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = abort.cancelled() => return,
                // The pull side is done; only the final flush is left, which the
                // guard must not cut short.
                () = stop.cancelled() => return,
                () = tokio::time::sleep(tick) => {}
            }
            if clock.idle() >= timeout {
                let upgraded: Option<crossfire::MTx<_>> = tx.upgrade();
                // No strong sender left means the session already ended: there
                // is no one to report to, and nothing left to cancel.
                let Some(tx) = upgraded else { return };
                // Losing the claim to the write driver is not a stall: it means
                // the flush already began, which is exactly the state the guard
                // exists to protect. Losing it to an earlier fire of this same
                // task is impossible (the task returns after winning), but the
                // check is the same either way.
                if !guard.stall() {
                    return;
                }
                let _ = tx.send(Event::Stalled(timeout));
                abort.cancel();
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Drive one watchdog with a clock that has already been idle for longer
    /// than `timeout`, and report whether it fired within a few ticks.
    async fn run_watchdog(guard: Arc<FlushGuard>, stop: CancellationToken) -> bool {
        let clock = Arc::new(ProgressClock::new());
        let (tx, rx) = mpmc::unbounded_async::<Event<(), ()>>();
        let abort = CancellationToken::new();
        let timeout = Duration::from_millis(20);
        // The clock's stamp starts at 0 and nothing beats it, so this sleep
        // makes `idle()` exceed the window before the first tick lands.
        std::thread::sleep(timeout + Duration::from_millis(10));
        spawn_stall_watch(&tx, abort.clone(), stop.clone(), clock, timeout, guard);
        let fired = tokio::time::timeout(Duration::from_millis(500), async {
            matches!(rx.recv().await, Ok(Event::Stalled(_)))
        })
        .await
        .unwrap_or(false);
        // A watchdog that did not fire is still parked on the stop token.
        stop.cancel();
        assert!(
            !abort.is_cancelled() || fired,
            "the session may only be cancelled together with `Stalled`"
        );
        fired
    }

    #[tokio::test]
    async fn a_watchdog_that_wins_the_claim_stalls_and_cancels() {
        let guard = Arc::new(FlushGuard::new());
        let fired = run_watchdog(guard.clone(), CancellationToken::new()).await;
        assert!(fired, "an idle session must be reported as stalled");
        assert_eq!(guard.state(), FlushGuard::STALLED);
    }

    #[tokio::test]
    async fn a_flush_already_running_keeps_the_watchdog_from_cancelling() {
        // The writer's claim came first, so an idle clock must not end the
        // session: the pull side is done and only the sink's flush is left.
        let guard = Arc::new(FlushGuard::new());
        assert!(guard.begin_flush(), "the writer claims a fresh session");
        let fired = run_watchdog(guard.clone(), CancellationToken::new()).await;
        assert!(
            !fired,
            "the watchdog must not cancel a session whose final flush is running"
        );
        assert_eq!(guard.state(), FlushGuard::FLUSHING);
    }

    #[tokio::test]
    async fn a_caller_abort_wins_over_the_watchdog() {
        // The caller claims the end of the session before cancelling the token.
        // A watchdog that wakes with an idle clock afterwards must not report
        // `Stalled`: the engine did not decide this end.
        let guard = Arc::new(FlushGuard::new());
        guard.abort();
        let fired = run_watchdog(guard.clone(), CancellationToken::new()).await;
        assert!(!fired, "a caller abort must not be reported as a stall");
        assert_eq!(guard.state(), FlushGuard::ABORTED);
    }

    #[tokio::test]
    async fn an_abort_after_the_flush_claim_blocks_the_flush_stall() {
        // The flush already owns the session; the caller aborts while the sink
        // is inside `flush()`. The flush's own stall claim must fail, so it
        // cannot report the end as an engine timeout.
        let guard = FlushGuard::new();
        assert!(guard.begin_flush(), "the writer claims a fresh session");
        guard.abort();
        assert_eq!(guard.state(), FlushGuard::ABORTED);
        assert!(
            !guard.stall_after_flush(),
            "a caller abort must suppress the flush's `Stalled`"
        );
        assert!(!guard.stall(), "the watchdog must lose to the abort too");
    }

    #[tokio::test]
    async fn the_stall_claim_is_one_shot() {
        let guard = FlushGuard::new();
        assert!(guard.stall());
        assert_eq!(guard.state(), FlushGuard::STALLED);
        assert!(
            !guard.begin_flush(),
            "a stalled session has no flush to run"
        );
        assert!(!guard.stall(), "only one watchdog may report the stall");
    }

    #[test]
    fn watch_tick_clamps_short_and_long_windows() {
        // A window at or below 1 ms ticks once per window; 2–4 ms windows tick
        // every 1 ms (the clamp floor), not once per window.
        assert_eq!(
            watch_tick(Duration::from_millis(1)),
            Duration::from_millis(1)
        );
        assert_eq!(
            watch_tick(Duration::from_millis(2)),
            Duration::from_millis(1)
        );
        assert_eq!(
            watch_tick(Duration::from_millis(3)),
            Duration::from_millis(1)
        );
        assert_eq!(
            watch_tick(Duration::from_millis(4)),
            Duration::from_millis(1)
        );
        assert_eq!(
            watch_tick(Duration::from_millis(8)),
            Duration::from_millis(2)
        );
        assert_eq!(
            watch_tick(Duration::from_millis(100)),
            Duration::from_millis(25)
        );
        assert_eq!(watch_tick(Duration::from_secs(4)), Duration::from_secs(1));
        assert_eq!(watch_tick(Duration::from_secs(60)), Duration::from_secs(1));
        assert_eq!(watch_tick(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn a_zero_timeout_never_spawns_a_watchdog() {
        // `stall_timeout == ZERO` disables the guard: no task, no claim, so a
        // later flush still owns the session.
        let guard = Arc::new(FlushGuard::new());
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), ()>>();
        let abort = CancellationToken::new();
        let stop = CancellationToken::new();
        let clock = Arc::new(ProgressClock::new());
        // Not inside a runtime on purpose: a disabled guard must not need one.
        spawn_stall_watch(
            &tx,
            abort.clone(),
            stop,
            clock,
            Duration::ZERO,
            guard.clone(),
        );
        assert_eq!(guard.state(), FlushGuard::RUNNING);
        assert!(!abort.is_cancelled());
    }
}
