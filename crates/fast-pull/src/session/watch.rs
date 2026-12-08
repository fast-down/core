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
/// compare-and-swap out of [`RUNNING`](Self::RUNNING), so exactly one side wins:
///
/// * [`begin_flush`](Self::begin_flush) (`running` → `flushing`) — the writer
///   owns the sink; the watchdog must leave the session alone.
/// * [`stall`](Self::stall) (`running` → `stalled`) — the watchdog cancels the
///   session; the writer must not flush bytes nobody will finalise.
///
/// The state is never reset: both decisions are final for one session.
#[derive(Debug)]
pub struct FlushGuard {
    state: AtomicU8,
}

impl FlushGuard {
    /// No decision yet.
    pub const RUNNING: u8 = 0;
    /// The write driver entered the final flush.
    pub const FLUSHING: u8 = 1;
    /// The watchdog judged the session stalled and cancels it.
    pub const STALLED: u8 = 2;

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
    /// watchdog stalled the session, so the buffered bytes are being discarded
    /// and there is nothing left to finalise. A successful claim makes every
    /// later [`stall`](Self::stall) fail, so the watchdog cannot cancel a flush
    /// that is already running.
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
    /// guard must not cut short) or when this watchdog already fired.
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
pub fn spawn_stall_watch<PullError, PushError>(
    tx: &crossfire::MTx<mpmc::List<Event<PullError, PushError>>>,
    abort: CancellationToken,
    stop: CancellationToken,
    clock: Arc<ProgressClock>,
    timeout: Duration,
    guard: Arc<FlushGuard>,
) where
    PullError: Send + Unpin + 'static,
    PushError: Send + Unpin + 'static,
{
    if timeout.is_zero() {
        return;
    }
    // Hold only a weak sender: a strong one would keep the event channel open
    // and make every consumer's final drain wait forever on a finished session.
    let tx = tx.downgrade();
    // Check several times per window so the session ends close to `timeout`
    // without spinning on very short test timeouts.
    let tick = (timeout / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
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
