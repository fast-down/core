//! Retry waits shared by the pull and write sides.
//!
//! The pure planning piece (`RetryPlan`) can be tested without sleeping or a
//! timer; the wait implementations below are thin wrappers that honour the
//! private shutdown flag and never construct a tokio timer for a zero or
//! disabled duration.

use crate::session::shutdown::ShutdownFlag;
use std::time::{Duration, Instant};

/// How often a blocked write driver wakes up to observe cancellation.
pub const PUSH_POLL: Duration = Duration::from_millis(500);

/// A planned wait: `None` means the deadline is too far in the future to
/// represent (for example `Duration::MAX`), so the waiter polls in `PUSH_POLL`
/// slices until shutdown is triggered instead of panicking on the overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPlan {
    deadline: Option<Instant>,
}

impl RetryPlan {
    /// Plan a wait of `delay` starting at `now`, saturating an unrepresentable
    /// deadline to `None` instead of panicking on `Instant` overflow.
    #[must_use]
    pub fn after(now: Instant, delay: Duration) -> Self {
        Self {
            deadline: now.checked_add(delay),
        }
    }

    /// The absolute deadline, or `None` for an indefinite wait.
    #[must_use]
    pub const fn deadline(self) -> Option<Instant> {
        self.deadline
    }
}

/// Blocking-side waiter bound to one private shutdown flag.
#[derive(Debug, Clone, Copy)]
pub struct Waiter<'a> {
    shutdown: &'a ShutdownFlag,
}

impl<'a> Waiter<'a> {
    /// Build a waiter that observes `shutdown`.
    #[must_use]
    pub const fn new(shutdown: &'a ShutdownFlag) -> Self {
        Self { shutdown }
    }

    /// Wait out a planned retry until its deadline, waking at least every
    /// `PUSH_POLL` to notice a triggered shutdown when no supervisor is left to
    /// `unpark` the driver.
    ///
    /// A `RetryPlan` whose deadline is `None` (unrepresentable, for example
    /// `Duration::MAX`) is polled in `PUSH_POLL` slices until shutdown is
    /// triggered instead of panicking on the overflow. An `unpark` or a spurious
    /// wake does not end the wait early: if shutdown has not been triggered yet,
    /// the remaining time is recomputed from the deadline and the thread parks
    /// again until the deadline has actually passed.
    pub fn park(self, plan: RetryPlan) {
        let deadline = plan.deadline();
        loop {
            if self.shutdown.is_triggered() {
                return;
            }
            let Some(deadline) = deadline else {
                std::thread::park_timeout(PUSH_POLL);
                continue;
            };
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            if remaining.is_zero() {
                return;
            }
            std::thread::park_timeout(remaining.min(PUSH_POLL));
        }
    }
}

/// Sleep for `duration`, or stay pending forever when it is zero.
///
/// `tokio::time::sleep` asks the runtime for a time driver even when the
/// duration is [`Duration::ZERO`], and `tokio::select!` evaluates a branch's
/// async expression even when its `if` guard is false. A zero value means "no
/// timeout", so it must neither construct a timer nor become an always-ready
/// branch that wins every poll.
pub async fn sleep_or_pending(duration: Duration) {
    if duration.is_zero() {
        std::future::pending::<()>().await;
    } else {
        tokio::time::sleep(duration).await;
    }
}

/// Wait out `duration`, yielding instead of constructing a zero-long timer.
pub async fn sleep_or_yield(duration: Duration) {
    if duration.is_zero() {
        tokio::task::yield_now().await;
    } else {
        tokio::time::sleep(duration).await;
    }
}

/// Wait out `gap` while watching `shutdown`; a zero gap yields instead of
/// constructing a timer. Returns `true` when shutdown was triggered.
#[cfg(test)]
pub async fn wait_cancellable(shutdown: &ShutdownFlag, gap: Duration) -> bool {
    if gap.is_zero() {
        tokio::select! {
            () = shutdown.notified() => true,
            () = tokio::task::yield_now() => false,
        }
    } else {
        tokio::select! {
            () = shutdown.notified() => true,
            () = tokio::time::sleep(gap) => false,
        }
    }
}

/// Wait out `gap` while watching either of two shutdown flags; a zero gap
/// yields instead of constructing a timer. Returns `true` when either fired.
pub async fn wait_cancellable_any(a: &ShutdownFlag, b: &ShutdownFlag, gap: Duration) -> bool {
    if gap.is_zero() {
        tokio::select! {
            () = a.notified() => true,
            () = b.notified() => true,
            () = tokio::task::yield_now() => false,
        }
    } else {
        tokio::select! {
            () = a.notified() => true,
            () = b.notified() => true,
            () = tokio::time::sleep(gap) => false,
        }
    }
}

/// Wake at `deadline`, or stay pending forever when there is none.
///
/// A `None` deadline (a disabled timer or a session phase where the stall
/// timer does not apply) must not construct a tokio `Sleep`: the supervisor
/// polls this branch even on a runtime without a time driver.
pub async fn sleep_until_or_pending(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn retry_plan_saturates_unrepresentable_deadlines() {
        let now = Instant::now();
        let plan = RetryPlan::after(now, Duration::from_millis(10));
        assert!(plan.deadline().is_some());
        assert_eq!(
            RetryPlan::after(now, Duration::ZERO).deadline(),
            Some(now),
            "a zero delay is a deadline that has already arrived"
        );
        let indefinite = RetryPlan::after(now, Duration::MAX);
        assert!(
            indefinite.deadline().is_none(),
            "Duration::MAX must become an indefinite wait, not a panic"
        );
    }

    #[test]
    fn an_unpark_without_cancellation_does_not_end_the_wait() {
        // An `unpark` (or a spurious wake) must only make `Waiter::park` re-check
        // shutdown: without a trigger it recomputes the remaining time
        // from the deadline and keeps waiting. Repeatedly unpark the waiter
        // while it runs so the result does not depend on catching the thread at
        // one exact parked instant.
        let shutdown = ShutdownFlag::new();
        let gap = Duration::from_millis(200);
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let plan = RetryPlan::after(started, gap);
            Waiter::new(&shutdown).park(plan);
            (started.elapsed(), shutdown.is_triggered())
        });
        // Keep waking the waiter while it runs; the deadline is still in the
        // future, so it must re-park until the whole gap has passed.
        while !waiter.is_finished() {
            waiter.thread().unpark();
            std::thread::sleep(Duration::from_millis(1));
        }
        let (elapsed, triggered) = waiter.join().unwrap();
        assert!(
            elapsed >= gap,
            "an unpark without shutdown shortened the wait: {elapsed:?} < {gap:?}"
        );
        assert!(!triggered);
    }

    #[test]
    fn a_duration_max_plan_wakes_promptly_on_shutdown() {
        let shutdown = ShutdownFlag::new();
        let plan = RetryPlan::after(Instant::now(), Duration::MAX);
        let waiter_shutdown = shutdown.clone();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            Waiter::new(&waiter_shutdown).park(plan);
        });
        std::thread::sleep(Duration::from_millis(40));
        shutdown.trigger();
        waiter.join().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(30),
            "returned early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown did not wake promptly: {elapsed:?}"
        );
    }

    #[test]
    fn zero_waits_need_no_time_driver() {
        // None of the zero/disabled waits may construct a `Sleep`; this
        // runtime has no time driver, so constructing one would panic.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        rt.block_on(async {
            let shutdown = ShutdownFlag::new();
            let triggered = ShutdownFlag::new();
            triggered.trigger();

            // Every pending branch is paired with an immediately-ready branch
            // so the test ends without a timer.
            tokio::select! {
                biased;
                () = sleep_or_pending(Duration::ZERO) => unreachable!(),
                () = sleep_or_pending(Duration::ZERO) => unreachable!(),
                () = sleep_until_or_pending(None) => unreachable!(),
                () = std::future::ready(()) => {}
            }
            sleep_or_yield(Duration::ZERO).await;
            assert!(
                !wait_cancellable(&shutdown, Duration::ZERO).await,
                "a zero gap yields and reports an untriggered shutdown"
            );
            assert!(
                wait_cancellable(&triggered, Duration::ZERO).await,
                "a triggered shutdown wins the zero-gap wait"
            );
        });
    }
}
