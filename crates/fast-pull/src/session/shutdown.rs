//! Private shutdown notification shared between async tasks and the blocking
//! write driver.
//!
//! Cancellation in this crate is **ownership-based**: dropping the handle drops
//! the `JoinSet` that owns the session's tasks, which aborts their futures
//! directly. There is no public cancellation token. The only thing tasks can
//! observe is this one-shot, monotonically-set notification, used for:
//!
//! * cooperative shutdown of the `spawn_blocking` write driver (which a
//!   `JoinSet` cannot abort), woken promptly through `UnparkDriver`;
//! * separating an engine-side give-up from a caller abort in the five-state
//!   [`SessionControl`](crate::SessionControl::abort) machine;
//! * letting a worker finish publishing an in-flight span on a cooperative
//!   per-worker shutdown before its future is torn down.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// A one-shot, private shutdown signal.
///
/// Cloning shares the same flag; [`trigger`](Self::trigger) is idempotent and
/// terminal. [`notified`](Self::notified) is a future that resolves once the
/// flag is set, and [`is_triggered`](Self::is_triggered) is its synchronous
/// counterpart for blocking code.
#[derive(Debug, Clone)]
pub struct ShutdownFlag(Arc<ShutdownInner>);

#[derive(Debug)]
struct ShutdownInner {
    set: AtomicBool,
    notify: Notify,
}

impl ShutdownFlag {
    /// Create an untriggered shutdown flag.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(ShutdownInner {
            set: AtomicBool::new(false),
            notify: Notify::new(),
        }))
    }

    /// Trigger shutdown, waking every waiter. Safe to call repeatedly.
    pub fn trigger(&self) {
        self.0.set.store(true, Ordering::Release);
        self.0.notify.notify_waiters();
    }

    /// Whether shutdown has been triggered.
    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.0.set.load(Ordering::Acquire)
    }

    /// Await shutdown. Registers on the wait list before the second flag check,
    /// so a `trigger` that races this call is never missed.
    pub async fn notified(&self) {
        if self.is_triggered() {
            return;
        }
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_triggered() {
            return;
        }
        notified.await;
    }
}

impl Default for ShutdownFlag {
    fn default() -> Self {
        Self::new()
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
        let flag = ShutdownFlag::new();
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

    #[tokio::test]
    async fn a_trigger_after_notified_wakes_the_waiter() {
        let flag = ShutdownFlag::new();
        let waiter = flag.clone();
        let task = tokio::spawn(async move {
            waiter.notified().await;
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        flag.trigger();
        timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }
}
