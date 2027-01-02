//! Private one-shot shutdown notification for control handles and queues.
//!
//! There is no public cancellation token in this crate: cancellation is
//! ownership-based (`Ctx::cancel`, `RunHandle::abort` and `Queue::cancel`)
//! claim the end state and trigger this internal signal, which aborts the
//! owned `JoinSet` of spawned run/drive futures. The signal is exposed only
//! inside the crate so `build_pipeline`, `drive_session` and `Queue::drive` can
//! observe a triggered shutdown synchronously or in a `select!`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// A one-shot, crate-private shutdown signal.
#[derive(Debug, Clone)]
pub struct CtlShutdown(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    set: AtomicBool,
    notify: Notify,
}

impl CtlShutdown {
    /// Create an untriggered signal.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            set: AtomicBool::new(false),
            notify: Notify::new(),
        }))
    }

    /// Trigger shutdown, waking every waiter. Idempotent and terminal.
    pub fn trigger(&self) {
        self.0.set.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    /// Whether shutdown has been triggered.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.0.set.load(Ordering::Acquire)
    }

    /// Await shutdown. Stores a permit *before* checking the flag, so a
    /// `trigger` that races this call is never missed.
    pub async fn notified(&self) {
        let notified = self.0.notify.notified();
        if self.is_triggered() {
            return;
        }
        notified.await;
    }

    /// Run `fut` until shutdown is triggered, returning `None` in that case.
    pub async fn run_until_cancelled<F: std::future::Future>(&self, fut: F) -> Option<F::Output> {
        tokio::select! {
            () = self.notified() => None,
            out = fut => Some(out),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn a_trigger_before_notified_is_never_missed() {
        let flag = CtlShutdown::new();
        let waiter = flag.clone();
        let task = tokio::spawn(async move {
            waiter.notified().await;
        });
        tokio::task::yield_now().await;
        flag.trigger();
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(flag.is_triggered());
    }
}
