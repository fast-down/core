//! The session's stall watchdog.

use crate::Event;
use crate::session::clock::ProgressClock;
use crossfire::mpmc;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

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
pub fn spawn_stall_watch<PullError, PushError>(
    tx: &crossfire::MTx<mpmc::List<Event<PullError, PushError>>>,
    abort: CancellationToken,
    stop: CancellationToken,
    clock: Arc<ProgressClock>,
    timeout: Duration,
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
                let _ = tx.send(Event::Stalled(timeout));
                abort.cancel();
                return;
            }
        }
    });
}
