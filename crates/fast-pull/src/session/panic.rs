//! Cancels a session whose owning task unwinds.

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
