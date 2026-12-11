//! Cancels a session whose owning task unwinds or is dropped before finishing.

use tokio_util::sync::CancellationToken;

/// Cancels the session when the task holding it is dropped by a panic.
///
/// The task owns its queue sender — the pull task of a single-threaded session,
/// or one worker of a multi-threaded one — so a panic would otherwise look like
/// a finished stream to the push driver: it flushes, returns, and the session
/// can end as a clean download with a truncated file. Running during the unwind
/// marks the session aborted before the sender goes away, so the failure is
/// observable as [`is_aborted`](crate::DownloadResult::is_aborted) instead of a
/// successful result.
///
/// `std::thread::panicking()` tells a panic apart from a normal exit, including
/// the one caused by `abort`.
///
/// It does not hand a worker's unclaimed range back: `TaskQueue::set_threads`
/// sweeps dead workers and takes their remaining interval into `waiting`, which
/// covers both a panic and an exit that dropped work.
pub struct PanicGuard(pub CancellationToken);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.cancel();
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
/// ([`complete`](Self::complete)); any other drop cancels the token.
///
/// Declare it **after** the worker state so it drops first: the cancellation
/// must land before the state's senders go away, or the driver can observe the
/// disconnect while the token is still live.
pub struct CompletionGuard {
    token: CancellationToken,
    completed: bool,
}

impl CompletionGuard {
    /// Start guarding a worker that owns a clone of `token`.
    #[must_use]
    pub const fn new(token: CancellationToken) -> Self {
        Self {
            token,
            completed: false,
        }
    }

    /// Mark the worker as finished normally; the drop is then a no-op.
    pub const fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.token.cancel();
        }
    }
}
