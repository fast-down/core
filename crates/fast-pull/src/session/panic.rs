//! Cancels a session whose owning task unwinds or is dropped before finishing.

use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use tokio_util::sync::CancellationToken;

/// Cancels the session when the write driver unwinds.
///
/// The write driver owns the sink and, at flush time, is one of the last event
/// senders: a panic would otherwise look like a finished stream to the event
/// consumer, so the session could end as a clean download with a truncated file.
/// Running during the unwind marks the session aborted before the sender goes
/// away, so the failure is observable as
/// [`is_aborted`](crate::DownloadResult::is_aborted) instead of a successful
/// result.
///
/// Only the write driver uses this guard: pull and worker tasks use
/// [`CompletionGuard`], which covers both an unwind and a drop without
/// unwinding. A worker's unclaimed range is not this guard's concern; the
/// queue's liveness sweep (`sweep_dead`, run by its operations) reclaims a dead
/// worker's interval into `waiting`.
///
/// `std::thread::panicking()` tells an unwind from every other exit — a normal
/// return, and a future dropped by `abort` or by a runtime shutdown. It covers
/// **only** the unwind: a dropped future does not unwind, so this guard does
/// nothing there and a [`CompletionGuard`] is needed for that path.
pub struct PanicGuard(pub CancellationToken);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
        }
    }
}

/// Drops a value without letting a panicking destructor escape an existing
/// unwind.
///
/// A panic from the wrapped value's `Drop` is re-raised when the thread was not
/// already unwinding; while another panic is already unwinding it is swallowed
/// (a second panic aborts the process). When a token is attached, it is
/// cancelled before the panic escapes or is swallowed, so the session is marked
/// aborted before any other field drops.
pub struct CatchUnwindDrop<T> {
    value: Option<T>,
    token: Option<CancellationToken>,
}

impl<T> CatchUnwindDrop<T> {
    /// Wrap `value` without a cancellation token.
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self {
            value: Some(value),
            token: None,
        }
    }

    /// Wrap `value`, cancelling `token` if its destructor panics.
    #[must_use]
    pub const fn with_token(value: T, token: CancellationToken) -> Self {
        Self {
            value: Some(value),
            token: Some(token),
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

impl<T> Deref for CatchUnwindDrop<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value
            .as_ref()
            .expect("CatchUnwindDrop is armed until dropped")
    }
}

impl<T> DerefMut for CatchUnwindDrop<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value
            .as_mut()
            .expect("CatchUnwindDrop is armed until dropped")
    }
}

impl<T> Drop for CatchUnwindDrop<T> {
    fn drop(&mut self) {
        let Some(value) = self.value.take() else {
            return;
        };
        let panicking = std::thread::panicking();
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(value)))
        {
            if let Some(token) = &self.token {
                token.cancel();
            }
            if !panicking {
                std::panic::resume_unwind(payload);
            }
        }
    }
}

/// Cancels the session when a worker future is dropped before it finished.
///
/// [`PanicGuard`] only covers an unwind. A future can also be **dropped without
/// unwinding** — a runtime shutdown drops every spawned task — and the worker's
/// queue sender then goes away exactly as if the worker had finished, so the
/// push driver flushes and the session can end as a clean, truncated download.
/// This guard is told when the worker reached its normal exit
/// ([`complete`](Self::complete)); any other drop cancels the token. That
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
/// For a future that may be dropped **before its first poll**, the drop order of
/// an `async move` block's captured fields cannot be relied on — the language
/// does not specify it, and rustc currently orders captures by first use, which
/// puts the senders ahead of a captured guard. Wrap such a future in
/// [`ArmedFuture`], whose guard field is declared before the future and is
/// therefore dropped first; keep a body-local guard as well so a panic after
/// polling still cancels before the state unwinds.
pub struct CompletionGuard {
    token: CancellationToken,
    completed: bool,
    /// Shared with the write driver by the session's supervisor only: set once
    /// the final flush has succeeded, before the driver drops its last event
    /// sender. A supervisor dropped after that point must not cancel a completed
    /// session; every other guard leaves this unset and cancels on any
    /// incomplete drop.
    session_completed: Option<Arc<AtomicBool>>,
}

impl CompletionGuard {
    /// Start guarding a worker that owns a clone of `token`.
    #[must_use]
    pub const fn new(token: CancellationToken) -> Self {
        Self {
            token,
            completed: false,
            session_completed: None,
        }
    }

    /// Guard the session's supervisor, which must leave a session alone once
    /// the write driver has marked `session_completed`.
    #[must_use]
    pub const fn supervising(token: CancellationToken, session_completed: Arc<AtomicBool>) -> Self {
        Self {
            token,
            completed: false,
            session_completed: Some(session_completed),
        }
    }

    /// Mark the worker as finished normally; the drop is then a no-op.
    pub const fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if self
            .session_completed
            .as_ref()
            .is_some_and(|completed| completed.load(Ordering::Acquire))
        {
            return;
        }
        self.token.cancel();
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
pub struct ArmedFuture<F> {
    guard: CompletionGuard,
    inner: F,
}

impl<F> ArmedFuture<F> {
    /// Arm `guard` for `inner`.
    pub const fn new(guard: CompletionGuard, inner: F) -> Self {
        Self { guard, inner }
    }
}

impl<F: Future> Future for ArmedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `ArmedFuture` has no `Drop` impl and does not move `inner`;
        // only `inner` is projected as structurally pinned, and `guard` is
        // never moved out or pinned. `ArmedFuture` is `Unpin` exactly when `F`
        // is `Unpin` (it has no `PhantomPinned` and no manual `Unpin` impl), so
        // when `F: !Unpin` the pinning guarantee of `self` is preserved, and
        // when `F: Unpin` the projection requires no pinning guarantee.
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
    use std::sync::atomic::AtomicUsize;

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

    #[test]
    fn catch_unwind_drop_rethrows_a_normal_drop_panic() {
        let drops = Arc::new(AtomicUsize::new(0));
        let guard = CatchUnwindDrop::new(PanickingDrop(drops.clone()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard)));
        assert!(result.is_err(), "a normal drop panic must propagate");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn catch_unwind_drop_cancels_the_token_before_rethrowing() {
        let drops = Arc::new(AtomicUsize::new(0));
        let token = CancellationToken::new();
        let guard = CatchUnwindDrop::with_token(PanickingDrop(drops), token.clone());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard)));
        assert!(result.is_err(), "a normal drop panic must propagate");
        assert!(token.is_cancelled(), "the token must be cancelled first");
    }

    #[test]
    fn catch_unwind_drop_swallows_a_second_panic_during_unwind() {
        let drops = Arc::new(AtomicUsize::new(0));
        let token = CancellationToken::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = CatchUnwindDrop::with_token(PanickingDrop(drops.clone()), token.clone());
            panic!("first panic");
        }));
        let payload = result.expect_err("the original panic must still unwind");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
        assert_eq!(message, Some("first panic"));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(token.is_cancelled());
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
    fn a_supervising_guard_leaves_a_completed_session_alone() {
        let token = CancellationToken::new();
        let completed = Arc::new(AtomicBool::new(true));
        drop(CompletionGuard::supervising(token.clone(), completed));
        assert!(
            !token.is_cancelled(),
            "a completed session must stay complete when its supervisor is dropped"
        );

        let token = CancellationToken::new();
        let completed = Arc::new(AtomicBool::new(false));
        drop(CompletionGuard::supervising(token.clone(), completed));
        assert!(
            token.is_cancelled(),
            "an incomplete session must still be cancelled"
        );
    }
}
