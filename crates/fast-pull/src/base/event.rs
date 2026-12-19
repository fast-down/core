//! Download lifecycle events emitted on the
//! [`event_chain`](crate::DownloadResult::event_chain).

use crate::ProgressEntry;

/// Numeric identifier assigned to each worker thread/task.
pub type WorkerId = usize;

/// Events emitted during a download session, received via [`DownloadResult::event_chain`](crate::DownloadResult::event_chain).
///
/// Covers state changes (progress, errors, completion) and **attempts**: a retry
/// reports `Pulling` / `Pushing` again, so counting them counts attempts, not
/// ranges. A range can produce several of either.
///
/// Deliberately **not** `#[non_exhaustive]`: `fast-down-api`'s `forward`
/// (`crates/fast-down-api/src/engine/runner.rs`) matches it exhaustively, so a
/// new variant forces that layer to be updated rather than letting the event be
/// dropped silently. Behavioural consumers such as `engine/stats.rs` match with
/// `_ =>` and have to be extended by hand.
#[derive(Debug)]
pub enum Event<RE, WE> {
    /// A worker started fetching its assigned range (carries its id).
    ///
    /// Sent once per attempt: a retry, a steal, or a re-request after a stream
    /// ended early reports it again. It does not carry the range, so it cannot
    /// tell which span was requested.
    Pulling(WorkerId),
    /// A worker's pull attempt failed.
    ///
    /// Covers both a request error and a stream error after part of the range
    /// was already delivered. An **irrecoverable** error ends the attempt, and a
    /// later one may restart from byte 0 (sequential) or re-request the range
    /// (concurrent). A **recoverable** one leaves the stream usable: both engines
    /// sleep for the backoff and keep reading the same stream, so it does not end
    /// the attempt and does not count against the sequential attempt bound.
    PullError(WorkerId, RE),
    /// A worker's fetch exceeded its time budget and was aborted.
    PullTimeout(WorkerId),
    /// A worker pulled a range into memory (not yet written).
    PullProgress(WorkerId, ProgressEntry),
    /// A pulled range is being handed to the sink (carries the worker that
    /// pulled it).
    ///
    /// Sent before every push attempt of that chunk, including retries, so one
    /// chunk can produce several of these with an advancing start.
    ///
    /// Emitted by the session's single write driver, **not** by the worker, so
    /// the write side does not share the worker's event order: this can arrive
    /// after that worker's next `Pulling`/`PullProgress` (it re-claims as soon as
    /// the chunk is queued) and after its `Finished`. Do not use it as a
    /// per-worker state; correlate write events by range instead.
    Pushing(WorkerId, ProgressEntry),
    /// A write attempt failed.
    ///
    /// The range is the one handed to the sink for this attempt (already shifted
    /// past the bytes an earlier attempt wrote). With a cache decorator the range
    /// that actually failed may lie elsewhere, and the reported one is not a
    /// statement about which bytes are bad.
    ///
    /// Sent for every failed attempt. When the sink marks the error permanent
    /// ([`PushError::is_irrecoverable`](crate::PushError::is_irrecoverable)),
    /// this is the only report: the session is cancelled and the final flush is
    /// skipped. Otherwise the driver retries, bounded by
    /// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes)
    /// and the stall window. Emitted by the write driver, with the same ordering
    /// caveat as [`Pushing`](Self::Pushing).
    PushError(WorkerId, ProgressEntry, WE),
    /// A range was successfully written to the sink.
    ///
    /// A buffering decorator reports the range it flush-wrote, which may be
    /// merged with neighbouring ranges and later than the push that buffered the
    /// bytes. Such a report can therefore arrive *after*
    /// [`Flushing`](Self::Flushing), which is not a terminal marker for the
    /// write side. Emitted by the write driver, with the same ordering caveat as
    /// [`Pushing`](Self::Pushing).
    PushProgress(ProgressEntry),
    /// The sink is being flushed.
    ///
    /// Sent before every flush attempt, including retries, so a session whose
    /// flush keeps failing reports one per attempt.
    ///
    /// Not a completion marker: a buffering decorator emits
    /// [`PushProgress`](Self::PushProgress) for the ranges it writes *during*
    /// this flush, after this event.
    Flushing,
    /// Flushing the sink failed.
    ///
    /// Sent for every failed attempt, so a flush that keeps failing reports one
    /// event per retry. A permanent error
    /// ([`PushError::is_irrecoverable`](crate::PushError::is_irrecoverable)) is
    /// reported once and ends the session; otherwise the retries are bounded by
    /// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes)
    /// and [`stall_timeout`](crate::multi::DownloadOptions::stall_timeout).
    FlushError(WE),
    /// A worker left its pull loop and exited.
    ///
    /// Sent when a worker runs out of work: the sequential engine's stream
    /// ended, or a shared worker found nothing left to claim and steal. It
    /// describes the **pull side**: every byte the worker took has been handed
    /// to the write queue, but the sink may still be writing them. `Pushing` /
    /// `PushProgress` for that worker's last chunks can therefore arrive *after*
    /// this event, and a buffering decorator reports their data on the final
    /// `Flush*`. It is not a statement that the bytes reached the destination.
    ///
    /// Nor is it a statement that the **range** was completed. A cancellation
    /// that lands between the last chunk and this exit — an
    /// [`abort`](crate::DownloadResult::abort), a
    /// [`set_threads`](crate::DownloadResult::set_threads) shrink, a
    /// stall-timeout cancellation — no longer suppresses the event, so a
    /// cancelled or aborted session can contain one. A worker stopped at a
    /// cancellation point (a cancelled request, an abandoned attempt, a stalled
    /// stream) normally exits without one. A speculative twin that drains the
    /// shared range reports it; a twin whose peer drained the range first is
    /// cancelled the same way (it can still observe the emptied range before
    /// the cancellation lands and report it too).
    ///
    /// Judge completeness by draining the event chain first and then reading
    /// [`is_aborted`](crate::DownloadResult::is_aborted) — never by this event.
    Finished(WorkerId),
    /// No progress was made for the session's stall timeout, so the engine
    /// cancelled the session. Carries the configured timeout.
    ///
    /// Emitted once, right before the session-wide cancellation token is
    /// triggered; every worker and the write driver then wind down on their next
    /// poll. Two sources produce it, for two different meanings of "no
    /// progress": the stall watchdog, when no progress was recorded for the
    /// whole window (no accepted chunk, completed write, persisted prefix of a
    /// failed write, or listener-reported write), and the final flush, when
    /// every chunk had been pulled but the sink persisted nothing for the
    /// window (a full disk, a dead device).
    ///
    /// A caller's [`abort`](crate::DownloadResult::abort) does not itself emit
    /// it: the abort claims the session's end-of-run decision before cancelling,
    /// so a flush that was about to report `Stalled` sees the claim and returns
    /// without reporting. An abort that races a decision the engine has already
    /// taken may observe that `Stalled`, but the abort did not produce it.
    Stalled(core::time::Duration),
}
