//! The session's end-of-download control: private shutdown signal, one
//! irreversible state machine, progress clock and event emission.
//!
//! Two independent sides can decide that a session is over: the write driver
//! when it enters the final flush (the pull side delivered everything, so the
//! sink must not be cut short), and the supervisor's stall timer when the clock
//! has been idle for the whole stall window (the session is stalled, so its
//! buffered bytes are discarded). They must not both succeed, and the loser's
//! decision must not half-apply.
//!
//! A single atomic phase closes that window. Every transition is a
//! compare-and-swap, so exactly one side wins:
//!
//! * [`begin_flush`](SessionControl::begin_flush) (`running` → `flushing`) —
//!   the writer owns the sink; the stall timer must leave the session alone.
//! * [`on_stall_timeout`](SessionControl::on_stall_timeout) (`running` →
//!   `stalled`) — the supervisor cancels the session; the writer must not flush
//!   bytes nobody will finalise.
//! * [`expire_flush_window`](SessionControl::expire_flush_window) (`flushing` →
//!   `stalled`) — the flush gave up on its own window; it may report `Stalled`.
//! * [`on_incomplete_drop`](SessionControl::on_incomplete_drop) (or the
//!   private claim behind [`abort`](SessionControl::abort), `running` or
//!   `flushing` → `aborted`) — the session ended without a stall decision (a
//!   caller's `abort()`/drop, a guard whose task ended incomplete, or the write
//!   driver giving up on a sink), so neither the stall timer nor the flush may
//!   report it as an engine stall.
//! * [`complete`](SessionControl::complete) (`flushing` → `completed`) — the
//!   final flush succeeded; a supervisor dropped afterwards must not cancel the
//!   finished session.
//!
//! The state is never reset: every decision is final for one session.

use crate::Event;
use crate::session::clock::ProgressClock;
use crate::session::panic::{CancelOnIncompleteDrop, CatchUnwindDrop};
use crate::session::shutdown::ShutdownFlag;
use crossfire::{MTx, WeakTx, mpmc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// User state wrapped so a panicking destructor aborts the session.
///
/// The guard claims `aborted` and triggers the shutdown signal before the panic
/// escapes, and swallows a second panic while the thread is already unwinding.
pub type SessionGuard<T, RE, WE> = CatchUnwindDrop<T, Arc<SessionControl<RE, WE>>>;

/// A snapshot of the session's end-of-download phase.
///
/// Kept as a non-generic value so tests and other modules can name the phases
/// without supplying the event type parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionState(u8);

impl SessionState {
    /// No decision yet.
    pub const RUNNING: Self = Self(0);
    /// The write driver entered the final flush.
    pub const FLUSHING: Self = Self(1);
    /// The engine judged the session stalled and cancels it.
    pub const STALLED: Self = Self(2);
    /// The session ended without a stall decision.
    pub const ABORTED: Self = Self(3);
    /// The final flush succeeded and the sink has been dropped.
    pub const COMPLETED: Self = Self(4);
}

/// Atomic storage for [`SessionState`], keeping the raw encoding and the
/// acquire/release ordering policy in one place.
struct StateCell(AtomicU8);

impl StateCell {
    const fn new(state: SessionState) -> Self {
        Self(AtomicU8::new(state.0))
    }

    fn load(&self) -> SessionState {
        SessionState(self.0.load(Ordering::Acquire))
    }

    /// Move the state from `from` to `to` only while it is still `from`.
    fn transition(&self, from: SessionState, to: SessionState) -> bool {
        self.0
            .compare_exchange(from.0, to.0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// The session's one end-of-download state machine, private shutdown signal,
/// event sender, progress clock and stall window.
///
/// The event sender is deliberately weak: a strong sender owned here would
/// keep the event channel open for the lifetime of [`DownloadResult`] and make
/// every consumer's final drain hang on a finished session. Event sends are
/// best effort; a failed send (no strong sender left) is ignored.
pub struct SessionControl<RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    shutdown: ShutdownFlag,
    state: StateCell,
    tx: WeakTx<mpmc::List<Event<RE, WE>>>,
    clock: Arc<ProgressClock>,
    stall_timeout: Duration,
}

impl<RE, WE> SessionControl<RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    /// Start with no decision taken, holding only a weak sender for `tx`.
    #[must_use]
    pub fn new(
        tx: &MTx<mpmc::List<Event<RE, WE>>>,
        shutdown: ShutdownFlag,
        clock: Arc<ProgressClock>,
        stall_timeout: Duration,
    ) -> Self {
        Self {
            shutdown,
            state: StateCell::new(SessionState::RUNNING),
            tx: tx.downgrade(),
            clock,
            stall_timeout,
        }
    }

    /// The session's private shutdown signal.
    #[must_use]
    pub const fn shutdown(&self) -> &ShutdownFlag {
        &self.shutdown
    }

    /// The session's shared progress clock.
    #[must_use]
    pub fn clock(&self) -> &ProgressClock {
        &self.clock
    }

    /// The configured stall window (`Duration::ZERO` disables the timer).
    #[must_use]
    pub const fn stall_timeout(&self) -> Duration {
        self.stall_timeout
    }

    /// The current phase.
    #[must_use]
    pub fn state(&self) -> SessionState {
        self.state.load()
    }

    /// Whether the session has been (or is being) shut down.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.shutdown.is_triggered()
    }

    /// Emit one session event; failures (no receiver side left) are ignored.
    pub fn emit(&self, event: Event<RE, WE>) {
        let upgraded: Option<MTx<mpmc::List<Event<RE, WE>>>> = self.tx.upgrade();
        if let Some(tx) = upgraded {
            let _ = tx.send(event);
        }
    }

    /// Claim the final flush for the write driver.
    ///
    /// Returns `false` when the decision already went the other way: the stall
    /// timer stalled the session, or the session was ended without a stall
    /// decision (a caller's `abort()`, or the write driver giving up on the
    /// sink through a permanent error or a zero-progress bound), so the
    /// buffered bytes are being discarded and there is nothing left to
    /// finalise. A successful claim makes every later stall check fail, so the
    /// supervisor cannot cancel a flush that is already running.
    pub fn begin_flush(&self) -> bool {
        self.state
            .transition(SessionState::RUNNING, SessionState::FLUSHING)
    }

    /// Mark the session complete after the final flush succeeded and the sink
    /// has been dropped.
    ///
    /// Returns `true` when the flush still owned the session. If shutdown is
    /// already triggered (a caller's abort or a guard), or the session left
    /// `flushing` in the meantime, the session is not completed and this
    /// returns `false` (a running/flushing state is claimed `aborted`).
    pub fn complete(&self) -> bool {
        if self.shutdown.is_triggered() {
            self.claim_aborted();
            return false;
        }
        self.state
            .transition(SessionState::FLUSHING, SessionState::COMPLETED)
    }

    /// End the session without a stall verdict: claim `aborted` if still running
    /// or flushing, then trigger shutdown.
    ///
    /// Called by a caller's explicit `abort()`/last-handle drop and by the write
    /// driver giving up on a sink (a permanent push/flush error or an exhausted
    /// zero-progress bound). A stall the engine already decided, or a completed
    /// session, is left in its state; shutdown is still triggered, preserving
    /// the old `is_aborted()` behaviour of an explicit abort. The caller emits
    /// any error event first and adds `Stalled` only through
    /// [`expire_flush_window`](Self::expire_flush_window); this method emits
    /// nothing itself.
    pub fn abort(&self) {
        self.claim_aborted();
        self.shutdown.trigger();
    }

    /// Claim that a guarded task (the supervisor, the setup guard, a pull task
    /// or a worker) ended without completing.
    ///
    /// The state is claimed `aborted` if the session is still running or
    /// flushing, so a concurrent `complete()` loses. Shutdown is then
    /// triggered, unless `complete()` already won and the session is
    /// `completed`.
    pub fn on_incomplete_drop(&self) {
        self.claim_aborted();
        if self.state() != SessionState::COMPLETED {
            self.shutdown.trigger();
        }
    }

    /// When the supervisor's stall timer should next wake, or `None` when the
    /// stall window does not apply right now.
    ///
    /// `None` covers a disabled timeout, every phase other than `running`, and
    /// a timeout too large to add to `now` without overflowing `Instant` (such
    /// a deadline never fires, like a disabled timer). A final flush is
    /// protected, and a finished, stalled or aborted session needs no timer.
    #[must_use]
    pub fn stall_deadline(&self) -> Option<Instant> {
        if self.stall_timeout.is_zero() || self.state() != SessionState::RUNNING {
            return None;
        }
        let now = Instant::now();
        let remaining = self.stall_timeout.saturating_sub(self.clock.idle_at(now));
        now.checked_add(remaining)
    }

    /// Judge a fired stall timer.
    ///
    /// Only a still-`running` session with an idle clock for the whole window
    /// and no shutdown yet can win: the state moves to `stalled`,
    /// [`Event::Stalled`] is emitted with the configured window, and shutdown
    /// is triggered. Returns `true` when this call decided the stall. A
    /// shutdown triggered directly in the meantime claims `aborted` instead
    /// and suppresses `Event::Stalled`.
    pub fn on_stall_timeout(&self, now: Instant) -> bool {
        if self.shutdown.is_triggered() {
            self.claim_aborted();
            return false;
        }
        if self.stall_timeout.is_zero() || self.clock.idle_at(now) < self.stall_timeout {
            return false;
        }
        if !self
            .state
            .transition(SessionState::RUNNING, SessionState::STALLED)
        {
            return false;
        }
        self.emit(Event::Stalled(self.stall_timeout));
        self.shutdown.trigger();
        true
    }

    /// Judge the final flush's own expired stall window.
    ///
    /// A caller abort wins: if shutdown is already triggered, the state is
    /// claimed `aborted` (if still running/flushing) and no `Stalled` event is
    /// emitted. Otherwise only a `flushing` session can become `stalled`; that
    /// path emits [`Event::Stalled`] and triggers shutdown.
    pub fn expire_flush_window(&self) {
        if self.shutdown.is_triggered() {
            self.claim_aborted();
            return;
        }
        if !self
            .state
            .transition(SessionState::FLUSHING, SessionState::STALLED)
        {
            return;
        }
        self.emit(Event::Stalled(self.stall_timeout));
        self.shutdown.trigger();
    }

    /// Record that the session ended without a stall decision, leaving a stall
    /// the engine already decided alone.
    fn claim_aborted(&self) {
        let _ = self
            .state
            .transition(SessionState::RUNNING, SessionState::ABORTED)
            || self
                .state
                .transition(SessionState::FLUSHING, SessionState::ABORTED);
    }
}

impl<RE, WE> CancelOnIncompleteDrop for Arc<SessionControl<RE, WE>>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn cancel_on_incomplete_drop(&self) {
        self.on_incomplete_drop();
    }

    fn cancel_on_panic(&self) {
        self.abort();
    }
}

impl<RE, WE> CancelOnIncompleteDrop for &SessionControl<RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn cancel_on_incomplete_drop(&self) {
        (*self).on_incomplete_drop();
    }

    fn cancel_on_panic(&self) {
        (*self).abort();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::session::panic::CompletionGuard;
    use crossfire::MAsyncRx;

    type Rx = MAsyncRx<mpmc::List<Event<(), ()>>>;
    type ControlParts = (
        Arc<SessionControl<(), ()>>,
        MTx<mpmc::List<Event<(), ()>>>,
        Rx,
    );

    fn new_control(timeout: Duration) -> ControlParts {
        let (tx, rx) = mpmc::unbounded_async::<Event<(), ()>>();
        let shutdown = ShutdownFlag::new();
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(&tx, shutdown, clock, timeout));
        (control, tx, rx)
    }

    /// A point in time at which a session with `window` has been idle for the
    /// whole window, without sleeping in the test.
    fn after(window: Duration) -> Instant {
        Instant::now() + window + Duration::from_millis(1)
    }

    #[test]
    fn a_stall_claim_wins_stalls_and_cancels() {
        let timeout = Duration::from_millis(20);
        let (control, _tx, rx) = new_control(timeout);
        assert!(
            !control.on_stall_timeout(Instant::now()),
            "a fresh clock is not idle for the whole window"
        );
        assert_eq!(control.state(), SessionState::RUNNING);
        assert!(control.on_stall_timeout(after(timeout)));
        assert_eq!(control.state(), SessionState::STALLED);
        assert!(control.is_cancelled());
        assert!(matches!(rx.try_recv(), Ok(Event::Stalled(t)) if t == timeout));
    }

    #[test]
    fn a_flush_already_running_keeps_the_stall_timer_from_cancelling() {
        let timeout = Duration::from_millis(20);
        let (control, _tx, rx) = new_control(timeout);
        assert!(control.begin_flush(), "the writer claims a fresh session");
        assert!(
            !control.on_stall_timeout(after(timeout)),
            "an idle clock must not end a session whose final flush is running"
        );
        assert_eq!(control.state(), SessionState::FLUSHING);
        assert!(!control.is_cancelled());
        assert!(rx.try_recv().is_err(), "no `Stalled` may be emitted");
    }

    #[test]
    fn a_caller_abort_wins_over_the_stall_timer() {
        let timeout = Duration::from_millis(20);
        let (control, _tx, rx) = new_control(timeout);
        control.abort();
        assert!(
            !control.on_stall_timeout(after(timeout)),
            "a caller abort must not be reported as a stall"
        );
        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(control.is_cancelled());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_direct_shutdown_suppresses_the_stall_claim() {
        // A guard or sink that triggers shutdown directly (without
        // going through `abort`) must still claim `aborted` and stay silent
        // instead of being reported as an engine stall.
        let timeout = Duration::from_millis(20);
        let (control, _tx, rx) = new_control(timeout);
        control.shutdown().trigger();
        assert!(
            !control.on_stall_timeout(after(timeout)),
            "a triggered shutdown must not be judged as a stall"
        );
        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(control.is_cancelled());
        assert!(rx.try_recv().is_err(), "no `Stalled` may be emitted");
    }

    #[test]
    fn an_abort_after_the_flush_claim_blocks_the_flush_stall() {
        let (control, _tx, rx) = new_control(Duration::from_secs(1));
        assert!(control.begin_flush(), "the writer claims a fresh session");
        control.abort();
        assert_eq!(control.state(), SessionState::ABORTED);
        control.expire_flush_window();
        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(!control.on_stall_timeout(Instant::now()));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_raw_shutdown_during_the_flush_is_attributed_to_the_caller() {
        // A sink or test can trigger shutdown directly, without going
        // through `DownloadResult::abort`. When the flush window has expired,
        // that cancellation must still claim `aborted` and stay silent instead
        // of reporting `Stalled`.
        let (control, _tx, rx) = new_control(Duration::from_millis(10));
        assert!(control.begin_flush());
        control.shutdown().trigger();
        control.expire_flush_window();
        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_flush_window_owner_reports_a_stall_once() {
        let timeout = Duration::from_millis(10);
        let (control, _tx, rx) = new_control(timeout);
        assert!(control.begin_flush());
        control.expire_flush_window();
        assert_eq!(control.state(), SessionState::STALLED);
        assert!(control.is_cancelled());
        assert!(matches!(rx.try_recv(), Ok(Event::Stalled(t)) if t == timeout));
        control.expire_flush_window();
        assert!(
            rx.try_recv().is_err(),
            "the session is already stalled, so a second check changes nothing"
        );
    }

    #[test]
    fn the_stall_claim_is_one_shot() {
        let timeout = Duration::from_millis(20);
        let (control, _tx, _rx) = new_control(timeout);
        assert!(control.on_stall_timeout(after(timeout)));
        assert_eq!(control.state(), SessionState::STALLED);
        assert!(
            !control.begin_flush(),
            "a stalled session has no flush to run"
        );
        assert!(!control.on_stall_timeout(after(timeout)));
        assert_eq!(control.state(), SessionState::STALLED);
    }

    #[test]
    fn a_zero_timeout_disables_the_stall_timer() {
        let (control, _tx, rx) = new_control(Duration::ZERO);
        assert_eq!(control.stall_deadline(), None);
        assert!(!control.on_stall_timeout(after(Duration::from_millis(10))));
        assert_eq!(control.state(), SessionState::RUNNING);
        assert!(!control.is_cancelled());
        assert!(rx.try_recv().is_err());
        assert!(
            control.begin_flush(),
            "a later flush still owns the session"
        );
    }

    #[test]
    fn a_stall_timeout_too_large_for_an_instant_never_fires() {
        // `Instant::checked_add` overflows for such a window; the deadline is
        // treated like a disabled timer rather than silently wrapping or
        // firing immediately.
        let (control, _tx, _rx) = new_control(Duration::MAX);
        assert_eq!(control.stall_deadline(), None);
        assert!(!control.on_stall_timeout(after(Duration::from_secs(60))));
        assert_eq!(control.state(), SessionState::RUNNING);
        assert!(!control.is_cancelled());
    }

    #[test]
    fn the_stall_deadline_only_applies_while_running() {
        let (control, _tx, _rx) = new_control(Duration::from_millis(50));
        assert!(control.stall_deadline().is_some());
        assert!(control.begin_flush());
        assert_eq!(control.stall_deadline(), None);
        assert!(control.complete());
        assert_eq!(control.state(), SessionState::COMPLETED);
        assert_eq!(control.stall_deadline(), None);

        let (aborted, _tx, _rx) = new_control(Duration::from_millis(50));
        aborted.abort();
        assert_eq!(aborted.state(), SessionState::ABORTED);
        assert_eq!(aborted.stall_deadline(), None);

        let (stalled, _tx, _rx) = new_control(Duration::ZERO);
        assert_eq!(stalled.stall_deadline(), None);
    }

    #[test]
    fn a_completed_session_ignores_a_late_supervisor_drop() {
        let (control, _tx, _rx) = new_control(Duration::from_millis(10));
        assert!(control.begin_flush());
        assert!(control.complete(), "the flush owns the session");
        control.on_incomplete_drop();
        assert!(
            !control.is_cancelled(),
            "a completed session must stay complete when its supervisor is dropped"
        );
        control.expire_flush_window();
        assert_eq!(control.state(), SessionState::COMPLETED);
        assert!(!control.is_cancelled());
        assert!(!control.on_stall_timeout(Instant::now()));

        let (incomplete, _tx, _rx) = new_control(Duration::from_millis(10));
        incomplete.on_incomplete_drop();
        assert!(
            incomplete.is_cancelled(),
            "an incomplete session must still be cancelled"
        );
        assert_eq!(incomplete.state(), SessionState::ABORTED);

        // An incomplete drop while the final flush is running claims
        // `aborted` before cancelling, so a concurrent `complete()` loses.
        let (flushing, _tx, _rx) = new_control(Duration::from_millis(10));
        assert!(flushing.begin_flush());
        flushing.on_incomplete_drop();
        assert_eq!(flushing.state(), SessionState::ABORTED);
        assert!(flushing.is_cancelled());
        assert!(!flushing.complete());
        assert_eq!(flushing.state(), SessionState::ABORTED);
    }

    #[test]
    fn a_shutdown_before_completion_keeps_the_session_aborted() {
        let (control, _tx, rx) = new_control(Duration::from_millis(10));
        assert!(control.begin_flush());
        control.shutdown().trigger();
        assert!(
            !control.complete(),
            "a flush cannot complete a session whose shutdown was triggered"
        );
        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(rx.try_recv().is_err(), "no `Stalled` may be emitted");
    }

    #[test]
    fn a_completion_guard_supervises_the_control_state() {
        let (control, _tx, _rx) = new_control(Duration::from_millis(10));
        assert!(control.begin_flush());
        let mut guard = CompletionGuard::new(control.clone());
        assert!(control.complete());
        guard.complete();
        drop(guard);
        assert!(!control.is_cancelled());

        let (other, _tx, _rx) = new_control(Duration::from_secs(1));
        drop(CompletionGuard::new(other.clone()));
        assert!(other.is_cancelled());
        assert_eq!(other.state(), SessionState::ABORTED);
    }

    #[test]
    fn a_panicking_unwind_cancels_even_a_completed_session() {
        let (control, _tx, _rx) = new_control(Duration::from_secs(1));
        assert!(control.begin_flush());
        assert!(control.complete());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = crate::session::panic::CatchUnwindDrop::with_cancel((), control.clone());
            panic!("write driver panic");
        }));
        assert!(result.is_err(), "the panic must still unwind");
        assert_eq!(
            control.state(),
            SessionState::COMPLETED,
            "a panic must not rewrite the state of a finished session"
        );
        assert!(
            control.is_cancelled(),
            "a panicking unwind must trigger shutdown even after completion"
        );
    }

    #[test]
    fn an_abort_claims_aborted_before_cancelling() {
        let (control, _tx, _rx) = new_control(Duration::from_secs(1));
        assert!(control.begin_flush());
        control.abort();
        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(control.is_cancelled());

        let (running, _tx, _rx) = new_control(Duration::from_secs(1));
        running.abort();
        assert_eq!(running.state(), SessionState::ABORTED);
        assert!(running.is_cancelled());
    }

    #[tokio::test]
    async fn the_control_holds_only_a_weak_event_sender() {
        let (tx, rx) = mpmc::unbounded_async::<Event<(), ()>>();
        let shutdown = ShutdownFlag::new();
        let clock = Arc::new(ProgressClock::new());
        let control = SessionControl::new(&tx, shutdown, clock, Duration::from_secs(1));
        drop(tx);
        assert!(
            rx.recv().await.is_err(),
            "the control must not keep the event channel open"
        );
        // Emitting without any strong sender left is silently ignored.
        control.emit(Event::Flushing);
        assert_eq!(control.state(), SessionState::RUNNING);
    }
}
