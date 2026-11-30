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
pub enum Event<PullError, PushError> {
    /// A worker started fetching its assigned range (carries its id).
    ///
    /// Sent once per attempt: a retry, a steal, or a re-request after a stream
    /// ended early reports it again. It does not carry the range, so it cannot
    /// tell which span was requested.
    Pulling(WorkerId),
    /// A worker failed to fetch its range.
    PullError(WorkerId, PullError),
    /// A worker's fetch exceeded its time budget and was aborted.
    PullTimeout(WorkerId),
    /// A worker pulled a range into memory (not yet written).
    PullProgress(WorkerId, ProgressEntry),
    /// A worker is handing a pulled range to the sink.
    ///
    /// Sent before every push attempt of that chunk, including retries, so one
    /// chunk can produce several of these with an advancing start.
    Pushing(WorkerId, ProgressEntry),
    /// A worker failed to write a range to the sink.
    ///
    /// The range is the one handed to the sink for this attempt (already shifted
    /// past the bytes an earlier attempt wrote). With a cache decorator the range
    /// that actually failed may lie elsewhere, and the reported one is not a
    /// statement about which bytes are bad.
    PushError(WorkerId, ProgressEntry, PushError),
    /// A range was successfully written to the sink.
    ///
    /// A buffering decorator reports the range it flush-wrote, which may be
    /// merged with neighbouring ranges and later than the push that buffered the
    /// bytes.
    PushProgress(ProgressEntry),
    /// The sink is being flushed.
    ///
    /// Sent before every flush attempt, including retries.
    Flushing,
    /// Flushing the sink failed.
    ///
    /// Sent for every failed attempt, so a flush that keeps failing reports one
    /// event per retry.
    FlushError(PushError),
    /// A worker completed its assigned range and exited.
    ///
    /// Sent only when a worker runs out of work. It describes the **pull side**:
    /// every byte of the range has been handed to the write queue, but the sink
    /// may still be writing them. `Pushing` / `PushProgress` for that worker's
    /// last chunks can therefore arrive *after* this event, and a buffering
    /// decorator reports their data on the final `Flush*`. It is not a
    /// statement that the bytes reached the destination.
    ///
    /// A cancelled worker (an [`abort`](crate::DownloadResult::abort), a
    /// [`set_threads`](crate::DownloadResult::set_threads) shrink, a
    /// stall-timeout cancellation) exits without one. A speculative twin that
    /// drains the shared range reports it; a twin whose peer drained the range
    /// first is cancelled and normally exits without one (it can still observe
    /// the emptied range before the cancellation lands and report it too).
    Finished(WorkerId),
    /// No progress was made for the session's stall timeout, so the session was
    /// cancelled. Carries the configured timeout.
    ///
    /// Emitted once, right before the session-wide cancellation token is
    /// triggered; every worker and the write driver then wind down on their
    /// next poll.
    Stalled(core::time::Duration),
}
