//! Cancels a session whose owning task unwinds or is dropped before finishing.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::task::{Context, Poll};

/// Drops a value without letting a panicking destructor escape an existing
/// unwind.
///
/// A panic from the wrapped value's `Drop` is re-raised when the thread was not
/// already unwinding; while another panic is already unwinding it is swallowed
/// (a second panic aborts the process). When a cancellation target is attached,
/// it is told before the panic escapes or is swallowed, and also when the
/// enclosing scope is already unwinding but the value itself drops cleanly, so
/// the session is marked aborted before any other field drops. A unit value
/// makes the wrapper a plain scope guard that only reacts to that unwind.
///
/// The write driver owns the sink and, at flush time, is one of the last event
/// senders: a panic would otherwise look like a finished stream to the event
/// consumer, so the session could end as a clean download with a truncated
/// file. Unwinding cancels the session before the sender goes away, making the
/// failure observable as [`is_aborted`](crate::DownloadResult::is_aborted).
pub struct CatchUnwindDrop<T, C: CancelOnIncompleteDrop> {
    value: Option<T>,
    cancel: Option<C>,
}

impl<T, C: CancelOnIncompleteDrop> CatchUnwindDrop<T, C> {
    /// Wrap `value`, notifying `cancel` if the enclosing scope unwinds or the
    /// value's destructor panics.
    #[must_use]
    pub const fn with_cancel(value: T, cancel: C) -> Self {
        Self {
            value: Some(value),
            cancel: Some(cancel),
        }
    }

    /// Take the wrapped value out without running the unwind-safe destructor.
    ///
    /// # Panics
    ///
    /// Never in practice: `disarm` consumes the wrapper, so the value cannot
    /// have been taken by `Drop` already.
    #[must_use]
    pub fn disarm(mut self) -> T {
        self.value
            .take()
            .expect("CatchUnwindDrop is always armed until disarmed")
    }
}

impl<T> CatchUnwindDrop<T, ()> {
    /// Wrap `value` without a shutdown target.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value: Some(value),
            cancel: None,
        }
    }
}

impl CancelOnIncompleteDrop for () {
    fn cancel_on_incomplete_drop(&self) {}
}

impl<T, C: CancelOnIncompleteDrop> Deref for CatchUnwindDrop<T, C> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value
            .as_ref()
            .expect("CatchUnwindDrop is armed until dropped")
    }
}

impl<T, C: CancelOnIncompleteDrop> DerefMut for CatchUnwindDrop<T, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value
            .as_mut()
            .expect("CatchUnwindDrop is armed until dropped")
    }
}

impl<T, C: CancelOnIncompleteDrop> Drop for CatchUnwindDrop<T, C> {
    fn drop(&mut self) {
        let Some(value) = self.value.take() else {
            return;
        };
        let panicking = std::thread::panicking();
        if panicking && let Some(cancel) = &self.cancel {
            cancel.cancel_on_panic();
        }
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(value)))
            && !panicking
        {
            if let Some(cancel) = &self.cancel {
                cancel.cancel_on_panic();
            }
            std::panic::resume_unwind(payload);
        }
    }
}

/// The action a guard takes when it is dropped incomplete or a panicking drop
/// must end the session.
///
/// The session control is the target so an incomplete drop claims the
/// `aborted` end state before triggering shutdown and leaves a completed
/// session alone, while a panic also shuts down a completed session (an
/// aborted/unwinding task must remain observable). This is a small trait rather
/// than a type parameter everywhere because only the action differs.
pub trait CancelOnIncompleteDrop {
    /// Called once when the guarded future is dropped before completing.
    fn cancel_on_incomplete_drop(&self);

    /// Called when the guarded user value or driver panics.
    ///
    /// Defaults to [`cancel_on_incomplete_drop`](Self::cancel_on_incomplete_drop);
    /// the session control overrides this to abort unconditionally, so a
    /// panicking destructor still shuts down a session that had reached
    /// `completed`.
    fn cancel_on_panic(&self) {
        self.cancel_on_incomplete_drop();
    }
}

/// Cancels the session when a worker future is dropped before it finished.
///
/// [`CatchUnwindDrop`] only reacts while unwinding. A future can also be
/// **dropped without unwinding** — a runtime shutdown drops every spawned task
/// — and the worker's queue sender then goes away exactly as if the worker had
/// finished, so the push driver flushes and the session can end as a clean,
/// truncated download. This guard is told when the worker reached its normal
/// exit ([`complete`](Self::complete)); any other drop cancels the token. That
/// includes a future dropped **before its first poll** — a spawn onto a runtime
/// that is already shutting down — as long as the guard is constructed before
/// the spawn and moved into the future: the future owns its captures, so
/// dropping it drops the guard even when its body never ran.
///
/// Declare it **after** the worker state so it drops first: the cancellation
/// must land before the state's senders go away, or the driver can observe the
/// disconnect while the token is still live. Inside a task body construct it
/// from a clone of the token and declare it after the state; the state then
/// drops after it.
///
/// The session supervisor uses a guard whose target is the shared session
/// control: a completed session stays complete, while an incomplete drop
/// cancels the token.
///
/// For a future that may be dropped **before its first poll**, the drop order of
/// an `async move` block's captured fields cannot be relied on — the language
/// does not specify it, and rustc currently orders captures by first use, which
/// puts the senders ahead of a captured guard. Wrap such a future in
/// [`ArmedFuture`], whose guard field is declared before the future and is
/// therefore dropped first; keep a body-local guard as well so a panic after
/// polling still cancels before the state unwinds.
pub struct CompletionGuard<T: CancelOnIncompleteDrop> {
    target: T,
    completed: bool,
}

impl<T: CancelOnIncompleteDrop> CompletionGuard<T> {
    /// Start guarding a future that owns `target`.
    #[must_use]
    pub const fn new(target: T) -> Self {
        Self {
            target,
            completed: false,
        }
    }

    /// Mark the worker as finished normally; the drop is then a no-op.
    pub const fn complete(&mut self) {
        self.completed = true;
    }
}

impl<T: CancelOnIncompleteDrop> Drop for CompletionGuard<T> {
    fn drop(&mut self) {
        if !self.completed {
            self.target.cancel_on_incomplete_drop();
        }
    }
}

/// A future paired with a [`CompletionGuard`] that is armed before the future's
/// first poll.
///
/// Field order is part of the contract: `guard` is declared first, so it is
/// dropped **before** `inner` when the future is dropped without completing. That
/// cancels the session before the captured state's senders go away, including
/// when the future was never polled (a runtime shutdown right after the spawn).
/// The guard is completed automatically when `inner` returns `Poll::Ready`, so
/// dropping the finished future does not cancel anything.
pub struct ArmedFuture<F, T: CancelOnIncompleteDrop> {
    guard: CompletionGuard<T>,
    inner: F,
}

impl<F, T: CancelOnIncompleteDrop> ArmedFuture<F, T> {
    /// Arm `guard` for `inner`.
    pub const fn new(guard: CompletionGuard<T>, inner: F) -> Self {
        Self { guard, inner }
    }
}

impl<F: Future, T: CancelOnIncompleteDrop> Future for ArmedFuture<F, T> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `ArmedFuture` has no `Drop` impl and does not move `inner`;
        // only `inner` is projected as structurally pinned, and `guard` is
        // never moved out or pinned. `ArmedFuture` is `Unpin` exactly when `F`
        // and `T` are `Unpin` (it has no `PhantomPinned` and no manual `Unpin`
        // impl), so when `F: !Unpin` the pinning guarantee of `self` is
        // preserved, and when `F: Unpin` the projection requires no pinning
        // guarantee.
        let this = unsafe { self.get_unchecked_mut() };
        // SAFETY: `inner` is structurally pinned for as long as `self` is.
        let inner = unsafe { Pin::new_unchecked(&mut this.inner) };
        match inner.poll(cx) {
            Poll::Ready(output) => {
                this.guard.complete();
                Poll::Ready(output)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PanickingDrop(Arc<AtomicUsize>);

    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("drop panic");
        }
    }

    struct CountedDrop(Arc<AtomicUsize>);

    impl Drop for CountedDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Clone, Default)]
    struct TestTarget(Arc<AtomicUsize>);

    impl CancelOnIncompleteDrop for TestTarget {
        fn cancel_on_incomplete_drop(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl TestTarget {
        fn is_cancelled(&self) -> bool {
            self.0.load(Ordering::SeqCst) > 0
        }
    }

    #[test]
    fn catch_unwind_drop_rethrows_a_normal_drop_panic() {
        let drops = Arc::new(AtomicUsize::new(0));
        let guard = CatchUnwindDrop::new(PanickingDrop(drops.clone()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard)));
        assert!(result.is_err(), "a normal drop panic must propagate");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn catch_unwind_drop_cancels_the_target_before_rethrowing() {
        let drops = Arc::new(AtomicUsize::new(0));
        let target = TestTarget::default();
        let guard = CatchUnwindDrop::with_cancel(PanickingDrop(drops), target.clone());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard)));
        assert!(result.is_err(), "a normal drop panic must propagate");
        assert!(target.is_cancelled(), "the target must be notified first");
    }

    #[test]
    fn catch_unwind_drop_swallows_a_second_panic_during_unwind() {
        let drops = Arc::new(AtomicUsize::new(0));
        let target = TestTarget::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = CatchUnwindDrop::with_cancel(PanickingDrop(drops.clone()), target.clone());
            panic!("first panic");
        }));
        let payload = result.expect_err("the original panic must still unwind");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
        assert_eq!(message, Some("first panic"));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(target.is_cancelled());
    }

    #[test]
    fn disarm_returns_the_value_without_running_the_guard() {
        let drops = Arc::new(AtomicUsize::new(0));
        let guard = CatchUnwindDrop::new(CountedDrop(drops.clone()));
        let value = guard.disarm();
        assert_eq!(drops.load(Ordering::SeqCst), 0, "disarm must not drop");
        drop(value);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_completion_guard_cancels_an_incomplete_drop() {
        let target = TestTarget::default();
        let mut completed = CompletionGuard::new(target.clone());
        completed.complete();
        drop(completed);
        assert!(
            !target.is_cancelled(),
            "a completed guard must not cancel the session"
        );

        let target = TestTarget::default();
        drop(CompletionGuard::new(target.clone()));
        assert!(
            target.is_cancelled(),
            "an incomplete guard must cancel the session"
        );
    }

    #[test]
    fn an_unwind_guard_cancels_only_while_unwinding() {
        let target = TestTarget::default();
        drop(CatchUnwindDrop::with_cancel((), target.clone()));
        assert!(
            !target.is_cancelled(),
            "a normal guard drop must not cancel the session"
        );

        let target = TestTarget::default();
        let guard_target = target.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = CatchUnwindDrop::with_cancel((), guard_target);
            panic!("write driver panic");
        }));
        assert!(result.is_err(), "the panic must still unwind");
        assert!(
            target.is_cancelled(),
            "a panicking unwind must cancel the session"
        );
    }

    #[test]
    fn an_unwind_guard_cancels_when_a_wrapped_value_drops_cleanly() {
        let drops = Arc::new(AtomicUsize::new(0));
        let target = TestTarget::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = CatchUnwindDrop::with_cancel(CountedDrop(drops.clone()), target.clone());
            panic!("write driver panic");
        }));
        assert!(result.is_err(), "the panic must still unwind");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(
            target.is_cancelled(),
            "the enclosing unwind must cancel even if the value drop is clean"
        );
    }

    #[test]
    fn an_armed_future_dropped_before_its_first_poll_cancels_the_guard() {
        let target = TestTarget::default();
        let armed = ArmedFuture::new(
            CompletionGuard::new(target.clone()),
            std::future::pending::<()>(),
        );
        drop(armed);
        assert!(
            target.is_cancelled(),
            "dropping the future before its first poll must cancel"
        );
    }

    #[tokio::test]
    async fn an_armed_future_completes_the_guard_when_the_inner_finishes() {
        let target = TestTarget::default();
        let mut armed =
            ArmedFuture::new(CompletionGuard::new(target.clone()), std::future::ready(7));
        assert_eq!((&mut armed).await, 7);
        drop(armed);
        assert!(
            !target.is_cancelled(),
            "a normally completed future must not cancel the session"
        );
    }
}
