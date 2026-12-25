//! Pure retry and give-up policies shared by the pull and write sides.
//!
//! Nothing here touches a token, clock, event channel, thread or timer: the
//! shells in [`engine::write`](crate::engine::write) and
//! [`engine`](crate::engine) feed in results and instant/stamp readings and
//! execute the returned decisions. That keeps every termination rule, including
//! the ordering rules that decide whether a failure ends as a give-up or a
//! stall, unit-testable without sleeping.

use std::time::{Duration, Instant};

/// Lower bound on the interval between flush retries.
///
/// A zero `retry_gap` means "retry as soon as possible" for pulls and pushes; in
/// the flush loop it would spin at full speed for the whole stall window.
/// Flooring the wait at a millisecond caps the retry rate at about 1000
/// attempts/s (and about 2000 events/s, `Flushing` plus `FlushError`), but it
/// does **not** bound the total: with both `stall_timeout` and
/// `max_unproductive_pushes` disabled the loop keeps retrying — and the event
/// channel keeps growing — until the caller aborts.
const FLUSH_RETRY_FLOOR: Duration = Duration::from_millis(1);

/// Resolve the backoff before a retry.
///
/// A server-provided `Retry-After` may lengthen the wait, never shorten the
/// caller's configured gap: a `Retry-After: 0` must not turn a configured
/// backoff into a hot retry loop.
pub fn resolve_retry_gap(server: Option<Duration>, configured: Duration) -> Duration {
    server.map_or(configured, |server| server.max(configured))
}

/// Counts consecutive attempts that moved no byte against the configured bound.
///
/// The rule is "tolerate `max`, give up on the next one": a nonzero `max`
/// allows `max` zero-progress attempts and reports the `(max + 1)`-th. `0`
/// disables the bound. The counter is compared *before* incrementing so
/// `max == u32::MAX` still gives up on the next attempt instead of saturating
/// at `u32::MAX` and never exceeding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnproductiveBound {
    count: u32,
    max: u32,
}

impl UnproductiveBound {
    /// Start with a fresh run against `max` (`0` disables the bound).
    #[must_use]
    pub const fn new(max: u32) -> Self {
        Self { count: 0, max }
    }

    /// Record one unproductive attempt; returns `true` when the session must
    /// give up.
    pub const fn note(&mut self) -> bool {
        if self.max == 0 {
            return false;
        }
        if self.count >= self.max {
            return true;
        }
        // The checks above guarantee `count < max <= u32::MAX`, so this cannot
        // overflow; the disabled bound returns before touching the counter.
        self.count += 1;
        false
    }

    /// Clear the run after a productive attempt.
    pub const fn reset(&mut self) {
        self.count = 0;
    }
}

/// Consecutive restarts that failed to get further than the best attempt.
///
/// An attempt is productive only when it reaches past the furthest byte any
/// earlier attempt reached; everything else counts against `max`, whichever way
/// the attempt ended: a failed `pull` request, an irrecoverable stream error, or
/// a stream that ended early after a previous attempt had written further.
/// `max` consecutive unproductive attempts are tolerated; the next one ends the
/// session, so `1` allows a single retry.
///
/// Only [`PullPolicy`] keeps this bound. A concurrent worker re-requests its
/// range without an attempt limit; a source that delivers nothing is bounded by
/// the stall window (and the caller's abort) — the queue only applies
/// backpressure — while a delivered prefix advances the shared cursor and the
/// range still completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attempts {
    furthest: u64,
    unproductive: UnproductiveBound,
}

impl Attempts {
    /// Start counting from zero and tolerate at most `max` consecutive
    /// unproductive restarts: the `max + 1`-th one ends the session.
    ///
    /// `max` of `0` disables the bound and leaves the stall timer as the only
    /// terminating condition.
    #[must_use]
    pub const fn new(max: u32) -> Self {
        Self {
            furthest: 0,
            unproductive: UnproductiveBound::new(max),
        }
    }

    /// The furthest byte any failed or aborted attempt has reached.
    ///
    /// A successful attempt ends the session instead of being recorded here, so
    /// this is not "the furthest byte ever reached".
    #[must_use]
    pub const fn furthest(&self) -> u64 {
        self.furthest
    }

    /// Record a finished attempt and report whether the session must give up.
    ///
    /// An attempt that got past `furthest` resets the unproductive run; any
    /// other attempt advances the [`UnproductiveBound`]. The caller cancels the
    /// session's token when this returns `true`; the bound itself never touches
    /// cancellation state.
    pub const fn note(&mut self, downloaded: u64) -> bool {
        if downloaded > self.furthest {
            self.furthest = downloaded;
            self.unproductive.reset();
            return false;
        }
        self.unproductive.note()
    }
}

/// One push attempt's result, normalized by the write driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// The sink accepted the chunk.
    Accepted,
    /// The sink rejected it; `progressed` covers a persisted prefix (bytes
    /// moved) or a listener report (a cache decorator persisted something).
    Failed {
        irrecoverable: bool,
        progressed: bool,
    },
}

/// What the write driver should do after one push result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushAction {
    /// The chunk is done; the driver moves on to the next item.
    Accepted,
    /// Retry the remaining payload after `gap`.
    Retry { gap: Duration },
    /// End the session without flushing the sink.
    GiveUp,
}

/// Push retry and zero-progress policy.
#[derive(Debug, Clone, Copy)]
pub struct PushPolicy {
    retry_gap: Duration,
    unproductive: UnproductiveBound,
}

impl PushPolicy {
    /// Build a policy with the configured retry delay and zero-progress bound.
    #[must_use]
    pub const fn new(retry_gap: Duration, max_unproductive_pushes: u32) -> Self {
        Self {
            retry_gap,
            unproductive: UnproductiveBound::new(max_unproductive_pushes),
        }
    }

    /// Decide what one push outcome means.
    pub const fn decide(&mut self, outcome: PushOutcome) -> PushAction {
        match outcome {
            PushOutcome::Accepted => {
                self.unproductive.reset();
                PushAction::Accepted
            }
            PushOutcome::Failed {
                irrecoverable: true,
                ..
            } => PushAction::GiveUp,
            PushOutcome::Failed {
                irrecoverable: false,
                progressed: true,
            } => {
                self.unproductive.reset();
                PushAction::Retry {
                    gap: self.retry_gap,
                }
            }
            PushOutcome::Failed {
                irrecoverable: false,
                progressed: false,
            } => {
                if self.unproductive.note() {
                    PushAction::GiveUp
                } else {
                    PushAction::Retry {
                        gap: self.retry_gap,
                    }
                }
            }
        }
    }
}

/// What the final flush loop should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushStep {
    /// Start a flush attempt (announce `Flushing`, then call the sink).
    TryFlush,
    /// A failure was recorded and the flush should retry after `wait`.
    Retry { wait: Duration },
    /// The stall window has expired; the shell asks [`SessionControl`] to claim
    /// the stall (which rechecks a racing caller abort) and stops.
    ///
    /// [`SessionControl`]: crate::session::control::SessionControl
    Stalled,
    /// A permanent error or the zero-progress bound ended the flush.
    GiveUp,
    /// The caller cancelled the session before an attempt could start. The
    /// shell stops without claiming a stall.
    Aborted,
}

/// Final-flush retry, zero-progress and stall-window policy.
///
/// The shell reports stamps and the current instant; this state machine keeps
/// `first_failure`, the last-seen beat/push stamps and the zero-progress bound.
#[derive(Debug, Clone, Copy)]
pub struct FlushPolicy {
    retry_gap: Duration,
    stall_timeout: Duration,
    first_failure: Option<Instant>,
    seen_beat: u64,
    seen_push: u64,
    unproductive: UnproductiveBound,
}

impl FlushPolicy {
    /// Start watching a flush that is about to begin with the current clock
    /// stamps.
    #[must_use]
    pub fn new(
        retry_gap: Duration,
        stall_timeout: Duration,
        max_unproductive_pushes: u32,
        seen_beat: u64,
        seen_push: u64,
    ) -> Self {
        Self {
            retry_gap: retry_gap.max(FLUSH_RETRY_FLOOR),
            stall_timeout,
            first_failure: None,
            seen_beat,
            seen_push,
            unproductive: UnproductiveBound::new(max_unproductive_pushes),
        }
    }

    /// Check the caller and the window before starting an attempt.
    ///
    /// A cancelled token stops first (matching the old loop-top check before
    /// the window check, with no stall claim); a non-cancelled session whose
    /// window already expired asks to claim `Stalled` without launching another
    /// attempt. The shell's stall claim rechecks the token to close the race
    /// between this check and the transition.
    pub fn next(&self, now: Instant, cancelled: bool) -> FlushStep {
        if cancelled {
            return FlushStep::Aborted;
        }
        if self.window_expired(now) {
            return FlushStep::Stalled;
        }
        FlushStep::TryFlush
    }

    /// Record a failed flush attempt and decide what follows.
    ///
    /// The ordering matches the driver contract: a moved stamp resets the
    /// window and the bound; an irrecoverable error ends first; then the
    /// zero-progress bound is checked on a non-moving failure; only then does
    /// the elapsed window decide `Stalled` (so a failure that crosses the window
    /// and exhausts the bound ends through the bound), and otherwise the retry
    /// wait is truncated to the remaining window while keeping the minimum
    /// floor.
    pub fn on_failure(
        &mut self,
        now: Instant,
        irrecoverable: bool,
        beat: u64,
        push: u64,
    ) -> FlushStep {
        let moved = beat != self.seen_beat || push != self.seen_push;
        if moved {
            self.seen_beat = beat;
            self.seen_push = push;
            self.first_failure = None;
            self.unproductive.reset();
        }
        if irrecoverable {
            return FlushStep::GiveUp;
        }
        if !moved && self.unproductive.note() {
            return FlushStep::GiveUp;
        }
        let since = *self.first_failure.get_or_insert(now);
        let mut wait = self.retry_gap;
        if !self.stall_timeout.is_zero() {
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= self.stall_timeout {
                return FlushStep::Stalled;
            }
            wait = wait
                .min(self.stall_timeout.saturating_sub(elapsed))
                .max(FLUSH_RETRY_FLOOR);
        }
        FlushStep::Retry { wait }
    }

    fn window_expired(&self, now: Instant) -> bool {
        !self.stall_timeout.is_zero()
            && self
                .first_failure
                .is_some_and(|since| now.saturating_duration_since(since) >= self.stall_timeout)
    }
}

/// What the sequential pull loop should do after a decision point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullDecision {
    /// The stream ended at or past the furthest byte reached: announce
    /// `Finished` and stop.
    Finished,
    /// Wait `gap` before claiming again; rebuild the puller when `rebuild`.
    Backoff { gap: Duration, rebuild: bool },
    /// A recoverable stream error: wait `gap` and keep reading the same stream.
    Continue { gap: Duration },
    /// The attempt bound was exhausted: cancel the session and stop.
    GiveUp,
}

/// Sequential-pull retry and unproductive-attempt policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullPolicy {
    attempts: Attempts,
    retry_gap: Duration,
}

impl PullPolicy {
    /// Start with no attempts counted and the configured retry delay.
    #[must_use]
    pub const fn new(max_unproductive_attempts: u32, retry_gap: Duration) -> Self {
        Self {
            attempts: Attempts::new(max_unproductive_attempts),
            retry_gap,
        }
    }

    /// Decide after a `pull` request failed before returning a stream.
    pub fn request_failed(
        &mut self,
        downloaded: u64,
        server_gap: Option<Duration>,
    ) -> PullDecision {
        if self.attempts.note(downloaded) {
            return PullDecision::GiveUp;
        }
        PullDecision::Backoff {
            gap: resolve_retry_gap(server_gap, self.retry_gap),
            rebuild: true,
        }
    }

    /// Decide after a stream returned `Ok(None)`.
    ///
    /// An end below the furthest byte an earlier attempt reached is a restart
    /// without progress and is paced like an error; otherwise the download
    /// finished.
    pub const fn stream_ended(&mut self, downloaded: u64) -> PullDecision {
        if downloaded >= self.attempts.furthest() {
            return PullDecision::Finished;
        }
        if self.attempts.note(downloaded) {
            return PullDecision::GiveUp;
        }
        PullDecision::Backoff {
            gap: self.retry_gap,
            rebuild: true,
        }
    }

    /// Decide after a stream yielded an error.
    ///
    /// An irrecoverable error counts the attempt *before* the shell decides to
    /// sleep and rebuild: when this attempt exhausts the bound there is no
    /// retry to pace and the shell must not wait out the gap first. A
    /// recoverable error keeps the stream and only paces the next read.
    pub fn stream_error(
        &mut self,
        downloaded: u64,
        irrecoverable: bool,
        server_gap: Option<Duration>,
    ) -> PullDecision {
        let gap = resolve_retry_gap(server_gap, self.retry_gap);
        if irrecoverable {
            if self.attempts.note(downloaded) {
                return PullDecision::GiveUp;
            }
            return PullDecision::Backoff { gap, rebuild: true };
        }
        PullDecision::Continue { gap }
    }
}

/// A backoff chosen by the shared-worker policy, executed by the worker state
/// machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// Delay before the next claim.
    pub gap: Duration,
    /// Whether to rebuild the puller before claiming again.
    pub rebuild: bool,
}

/// What a shared worker should do after a stream ends or errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDecision {
    /// Wait `gap` (cancellable) and keep reading the same stream.
    ContinueAfter { gap: Duration },
    /// Wait `gap` (cancellable), then leave the stream and claim again;
    /// rebuild the puller when `rebuild`.
    ClaimAfter { gap: Duration, rebuild: bool },
}

/// Shared-worker retry/backoff policy.
///
/// There is no attempt bound on the concurrent path: only the configured gap,
/// server-provided retry hints and the worker token apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedPullPolicy {
    retry_gap: Duration,
}

impl SharedPullPolicy {
    /// Build a policy for a worker with the configured retry delay.
    #[must_use]
    pub const fn new(retry_gap: Duration) -> Self {
        Self { retry_gap }
    }

    /// Decide after a range request failed.
    #[must_use]
    pub fn request_failed(&self, server_gap: Option<Duration>) -> Backoff {
        Backoff {
            gap: resolve_retry_gap(server_gap, self.retry_gap),
            rebuild: true,
        }
    }

    /// Decide after a request exceeded `pull_timeout`: the timeout already
    /// consumed the wait, so retry immediately (a zero-gap wait still yields)
    /// with a fresh puller.
    #[must_use]
    pub const fn request_timed_out() -> Backoff {
        Backoff {
            gap: Duration::ZERO,
            rebuild: true,
        }
    }

    /// Decide after a stream ended cleanly: pace the re-request by the
    /// configured gap, and keep the puller (a clean end is not a failure).
    #[must_use]
    pub const fn stream_ended(&self) -> StreamDecision {
        StreamDecision::ClaimAfter {
            gap: self.retry_gap,
            rebuild: false,
        }
    }

    /// Decide after a stream error: pace the next action by the resolved gap;
    /// only an irrecoverable error rebuilds the puller.
    #[must_use]
    pub fn stream_failed(
        &self,
        irrecoverable: bool,
        server_gap: Option<Duration>,
    ) -> StreamDecision {
        let gap = resolve_retry_gap(server_gap, self.retry_gap);
        if irrecoverable {
            StreamDecision::ClaimAfter { gap, rebuild: true }
        } else {
            StreamDecision::ContinueAfter { gap }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn resolve_retry_gap_never_shortens_the_configured_gap() {
        let configured = Duration::from_millis(50);
        assert_eq!(resolve_retry_gap(None, configured), configured);
        assert_eq!(
            resolve_retry_gap(Some(Duration::ZERO), configured),
            configured,
            "Retry-After: 0 must not clear the configured backoff"
        );
        assert_eq!(
            resolve_retry_gap(Some(Duration::from_millis(10)), configured),
            configured
        );
        assert_eq!(
            resolve_retry_gap(Some(Duration::from_secs(5)), configured),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn unproductive_bound_tolerates_max_and_gives_up_on_the_next() {
        let mut bound = UnproductiveBound::new(3);
        assert!(!bound.note());
        assert!(!bound.note());
        assert!(!bound.note());
        assert!(bound.note(), "the fourth zero-progress attempt ends");
        bound.reset();
        assert!(!bound.note(), "reset starts a fresh run");

        let mut disabled = UnproductiveBound::new(0);
        for _ in 0..10 {
            assert!(!disabled.note());
        }
    }

    #[test]
    fn zero_progress_u32_max_bound_gives_up_on_the_next_attempt() {
        // Both the push loop and the flush loop use this counter. `u32::MAX`
        // must mean "tolerate `u32::MAX` zero-progress attempts, give up on the
        // next one", not saturate at `u32::MAX` and never exceed it (which
        // would silently disable the bound like `0`).
        let mut bound = UnproductiveBound::new(u32::MAX);
        bound.count = u32::MAX - 1;
        assert!(
            !bound.note(),
            "the u32::MAX-th zero-progress attempt is tolerated"
        );
        assert_eq!(bound.count, u32::MAX);
        assert!(
            bound.note(),
            "the attempt after u32::MAX zero-progress attempts must end the session"
        );
        assert_eq!(
            bound.count,
            u32::MAX,
            "giving up does not increment past the ceiling"
        );

        let mut disabled = UnproductiveBound::new(0);
        disabled.count = u32::MAX;
        assert!(
            !disabled.note(),
            "zero disables the bound even at the counter's ceiling"
        );
    }

    #[test]
    fn attempts_u32_max_gives_up_on_the_next_unproductive_attempt() {
        let mut attempts = Attempts::new(u32::MAX);
        attempts.unproductive = UnproductiveBound {
            count: u32::MAX - 1,
            max: u32::MAX,
        };
        assert!(
            !attempts.note(0),
            "the u32::MAX-th unproductive attempt is tolerated"
        );
        assert_eq!(attempts.unproductive.count, u32::MAX);
        assert!(
            attempts.note(0),
            "the next unproductive attempt must give up"
        );
        assert_eq!(attempts.unproductive.count, u32::MAX);
    }

    #[test]
    fn attempts_reset_only_when_past_the_furthest_byte() {
        let mut attempts = Attempts::new(1);
        assert!(!attempts.note(0));
        assert!(attempts.note(0), "an equal progress is unproductive");
        assert_eq!(attempts.furthest(), 0);

        let mut attempts = Attempts::new(1);
        assert!(!attempts.note(100));
        assert_eq!(attempts.furthest(), 100);
        assert!(
            !attempts.note(50),
            "the first attempt after progress is tolerated"
        );
        assert!(
            attempts.note(100),
            "matching the furthest byte is still unproductive and exhausts max = 1"
        );
        assert_eq!(attempts.furthest(), 100);
    }

    #[test]
    fn push_policy_matches_the_tolerate_n_end_on_n_plus_one_rule() {
        let gap = Duration::from_millis(7);
        let mut policy = PushPolicy::new(gap, 1);
        assert_eq!(
            policy.decide(PushOutcome::Failed {
                irrecoverable: false,
                progressed: false,
            }),
            PushAction::Retry { gap }
        );
        assert_eq!(
            policy.decide(PushOutcome::Failed {
                irrecoverable: false,
                progressed: false,
            }),
            PushAction::GiveUp
        );

        let mut policy = PushPolicy::new(gap, 3);
        assert_eq!(policy.decide(PushOutcome::Accepted), PushAction::Accepted);
        assert_eq!(
            policy.decide(PushOutcome::Failed {
                irrecoverable: true,
                progressed: true,
            }),
            PushAction::GiveUp,
            "a permanent error ignores the bound and any progress"
        );

        let mut policy = PushPolicy::new(gap, 1);
        assert_eq!(
            policy.decide(PushOutcome::Failed {
                irrecoverable: false,
                progressed: true,
            }),
            PushAction::Retry { gap }
        );
        assert_eq!(policy.decide(PushOutcome::Accepted), PushAction::Accepted);
        // Progress reset the bound, so the next two zero-progress failures
        // still follow the tolerate-1 rule.
        assert_eq!(
            policy.decide(PushOutcome::Failed {
                irrecoverable: false,
                progressed: false,
            }),
            PushAction::Retry { gap }
        );
        assert_eq!(
            policy.decide(PushOutcome::Failed {
                irrecoverable: false,
                progressed: false,
            }),
            PushAction::GiveUp
        );
    }

    #[test]
    fn flush_policy_checks_the_window_before_starting_an_attempt() {
        let t0 = Instant::now();
        let mut policy =
            FlushPolicy::new(Duration::from_secs(10), Duration::from_millis(10), 0, 0, 0);
        assert_eq!(policy.next(t0, false), FlushStep::TryFlush);
        assert_eq!(
            policy.next(t0 + Duration::from_secs(3600), false),
            FlushStep::TryFlush,
            "no failure has started a window yet"
        );
        assert_eq!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry {
                wait: Duration::from_millis(10)
            }
        );
        assert_eq!(
            policy.next(t0 + Duration::from_millis(9), false),
            FlushStep::TryFlush
        );
        assert_eq!(
            policy.next(t0 + Duration::from_millis(10), false),
            FlushStep::Stalled,
            "an expired window must not launch another attempt"
        );
        assert_eq!(
            policy.next(t0 + Duration::from_millis(10), true),
            FlushStep::Aborted,
            "a caller cancellation is not a stall"
        );
    }

    #[test]
    fn flush_policy_prefers_the_zero_progress_bound_over_a_crossed_window() {
        let t0 = Instant::now();
        let mut policy = FlushPolicy::new(Duration::ZERO, Duration::from_millis(10), 1, 0, 0);
        assert_eq!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry {
                wait: Duration::from_millis(1)
            }
        );
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(20), false, 0, 0),
            FlushStep::GiveUp,
            "the second zero-progress failure crosses the window and exhausts \
             the bound: the bound decides, without `Stalled`"
        );
    }

    #[test]
    fn flush_policy_truncates_the_retry_wait_to_the_remaining_window_but_keeps_the_floor() {
        let t0 = Instant::now();
        // A huge `retry_gap` must not sleep past the stall window.
        let mut policy =
            FlushPolicy::new(Duration::from_secs(10), Duration::from_millis(10), 0, 0, 0);
        assert_eq!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry {
                wait: Duration::from_millis(10)
            },
            "the first retry is capped at the whole remaining window"
        );
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(6), false, 0, 0),
            FlushStep::Retry {
                wait: Duration::from_millis(4)
            },
            "the retry is capped at the remaining 4 ms"
        );
        assert_eq!(
            policy.on_failure(t0 + Duration::from_micros(9_500), false, 0, 0),
            FlushStep::Retry {
                wait: Duration::from_millis(1)
            },
            "a sub-millisecond remaining window is raised to the retry floor"
        );
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(10), false, 0, 0),
            FlushStep::Stalled
        );
    }

    #[test]
    fn flush_policy_applies_the_retry_floor_to_a_zero_gap() {
        let t0 = Instant::now();
        let mut policy = FlushPolicy::new(Duration::ZERO, Duration::from_secs(1), 0, 0, 0);
        assert_eq!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry {
                wait: Duration::from_millis(1)
            },
            "a zero retry gap is raised to the 1 ms flush floor"
        );
    }

    #[test]
    fn flush_policy_window_expiry_after_a_non_moving_failure_is_stalled() {
        let t0 = Instant::now();
        let mut policy =
            FlushPolicy::new(Duration::from_secs(10), Duration::from_millis(10), 0, 0, 0);
        assert!(matches!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry { .. }
        ));
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(10), false, 0, 0),
            FlushStep::Stalled
        );
    }

    #[test]
    fn flush_policy_progress_resets_the_window_and_the_bound() {
        let t0 = Instant::now();
        let mut policy = FlushPolicy::new(Duration::ZERO, Duration::from_millis(10), 1, 0, 0);
        assert!(matches!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry { .. }
        ));
        // A listener report moves `push_stamp` even while the millisecond beat
        // is pinned, so it is progress and resets both the bound and window.
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(20), false, 0, 1),
            FlushStep::Retry {
                wait: Duration::from_millis(1)
            }
        );
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(25), false, 0, 1),
            FlushStep::Retry {
                wait: Duration::from_millis(1)
            },
            "the first failure after progress starts a fresh window and count"
        );
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(35), false, 0, 1),
            FlushStep::GiveUp
        );
    }

    #[test]
    fn flush_policy_permanent_error_wins_over_the_bound_and_window() {
        let t0 = Instant::now();
        let mut policy = FlushPolicy::new(Duration::ZERO, Duration::from_millis(10), 0, 0, 0);
        assert!(matches!(
            policy.on_failure(t0, false, 0, 0),
            FlushStep::Retry { .. }
        ));
        assert_eq!(
            policy.on_failure(t0 + Duration::from_millis(20), true, 0, 0),
            FlushStep::GiveUp
        );
    }

    #[test]
    fn pull_policy_counts_request_failures_and_honours_server_gaps() {
        let configured = Duration::from_millis(50);
        let mut policy = PullPolicy::new(1, configured);
        assert_eq!(
            policy.request_failed(0, Some(Duration::ZERO)),
            PullDecision::Backoff {
                gap: configured,
                rebuild: true
            },
            "Retry-After: 0 must not shorten the configured gap"
        );
        assert_eq!(
            policy.request_failed(0, Some(Duration::from_secs(5))),
            PullDecision::GiveUp,
            "the second unproductive request failure exhausts max = 1"
        );
    }

    #[test]
    fn pull_policy_early_end_below_furthest_restarts_and_counts() {
        let configured = Duration::from_millis(20);
        let mut policy = PullPolicy::new(1, configured);
        assert_eq!(
            policy.stream_error(10, true, None),
            PullDecision::Backoff {
                gap: configured,
                rebuild: true
            }
        );
        assert_eq!(policy.attempts.furthest(), 10);
        assert_eq!(
            policy.stream_ended(5),
            PullDecision::Backoff {
                gap: configured,
                rebuild: true
            },
            "ending below the furthest byte is a restart without progress"
        );
        assert_eq!(
            policy.stream_ended(5),
            PullDecision::GiveUp,
            "the second unproductive restart exhausts max = 1"
        );

        let mut policy = PullPolicy::new(1, configured);
        assert_eq!(policy.stream_ended(0), PullDecision::Finished);
    }

    #[test]
    fn pull_policy_recoverable_error_continues_without_counting() {
        let configured = Duration::from_millis(20);
        let mut policy = PullPolicy::new(1, configured);
        assert_eq!(
            policy.stream_error(5, false, Some(Duration::from_millis(1))),
            PullDecision::Continue { gap: configured }
        );
        assert_eq!(
            policy.stream_error(5, false, Some(Duration::from_secs(3))),
            PullDecision::Continue {
                gap: Duration::from_secs(3)
            }
        );
        // No recoverable error was counted. The first irrecoverable one gets
        // past the previous furthest (0), so it is productive and resets the
        // run; then the next unproductive restart is tolerated once and the
        // one after it exhausts max = 1.
        assert_eq!(
            policy.stream_error(5, true, None),
            PullDecision::Backoff {
                gap: configured,
                rebuild: true
            }
        );
        assert_eq!(
            policy.stream_error(5, true, None),
            PullDecision::Backoff {
                gap: configured,
                rebuild: true
            }
        );
        assert_eq!(policy.stream_error(5, true, None), PullDecision::GiveUp);
    }

    #[test]
    fn pull_policy_irrecoverable_error_at_the_bound_does_not_pace() {
        // The decision is `GiveUp`, so the shell cancels and returns without
        // sleeping the configured/server gap (U8 ordering).
        let mut policy = PullPolicy::new(1, Duration::from_secs(60));
        assert!(!policy.attempts.note(0));
        assert_eq!(
            policy.stream_error(0, true, Some(Duration::from_secs(300))),
            PullDecision::GiveUp
        );
    }

    #[test]
    fn shared_pull_policy_keeps_retry_and_rebuild_decisions() {
        let gap = Duration::from_millis(30);
        let policy = SharedPullPolicy::new(gap);
        assert_eq!(
            policy.request_failed(Some(Duration::ZERO)),
            Backoff { gap, rebuild: true }
        );
        assert_eq!(
            policy.request_failed(Some(Duration::from_secs(2))),
            Backoff {
                gap: Duration::from_secs(2),
                rebuild: true
            }
        );
        assert_eq!(
            SharedPullPolicy::request_timed_out(),
            Backoff {
                gap: Duration::ZERO,
                rebuild: true
            }
        );
        assert_eq!(
            policy.stream_ended(),
            StreamDecision::ClaimAfter {
                gap,
                rebuild: false
            }
        );
        assert_eq!(
            policy.stream_failed(false, None),
            StreamDecision::ContinueAfter { gap }
        );
        assert_eq!(
            policy.stream_failed(true, Some(Duration::from_secs(1))),
            StreamDecision::ClaimAfter {
                gap: Duration::from_secs(1),
                rebuild: true
            }
        );
    }
}
