//! The worker state machine both download engines run.
//!
//! A session is one pull side (or a pool of them) filling the push queue. The
//! control flow around an attempt — announce, request, stream, back off,
//! rebuild the client, claim the next piece — is the same for the sequential
//! and the concurrent engine, so it is written once, here. What actually
//! differs is *where the next request comes from* and *what an ended attempt
//! means*; that is the [`Sequential`] and [`Shared`] modes behind [`Mode`], and
//! it stays in their hooks.
//!
//! The pull stream is deliberately **not** a state: [`Puller::pull`] takes
//! `&mut self`, so the stream borrows the puller, and holding it in the state
//! enum across a transition would make rebuilding the puller between attempts
//! impossible. Each mode's `attempt` owns its stream for exactly one request
//! and reports what to do next only after that borrow has ended.

pub mod multi;
pub mod single;
pub mod write;

use crate::multi::TokioHandle;
use crate::session::clock::ProgressClock;
use crate::session::panic::CatchUnwindDrop;
use crate::{Event, ProgressEntry, PullStream, Puller, PullerError, WorkerId};
use bytes::Bytes;
use core::time::Duration;
use crossfire::{AsyncTx, MAsyncTx, MTx, mpmc, mpsc, spsc};
use fast_steal::{ArmedTask, Claim, StealOutcome, TaskQueue};
use futures::TryStreamExt;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

/// Worker id reported by the one pull task of a sequential session.
const SEQUENTIAL_ID: usize = 0;

/// Upper bound on the pull→push queue's slot count.
///
/// The queue allocates every slot when the session is built, not as chunks
/// arrive, so accepting the underlying channel's own `u32::MAX` bound would
/// reserve about 256 GiB for a single mistyped option (and abort the process
/// when the allocation fails). `2^20` slots is already about 64 MiB of
/// preallocated slots and far more in-flight chunks than any working session
/// keeps; the bytes those slots pin are bounded separately by the chunk size
/// (see each engine's `DownloadOptions::push_queue_cap`).
pub const MAX_PUSH_QUEUE_SLOTS: usize = 1 << 20;

/// Clamp a requested `push_queue_cap` to `1..=MAX_PUSH_QUEUE_SLOTS`.
///
/// Both engines use this so the documented bound and the actual channel bound
/// cannot drift apart.
pub fn push_queue_slots(requested: usize) -> usize {
    requested.clamp(1, MAX_PUSH_QUEUE_SLOTS)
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
/// Only [`Sequential`] keeps this bound. A concurrent worker re-requests its
/// range without an attempt limit, exactly as the session did before the two
/// engines shared a loop; a source that delivers nothing is bounded by the
/// stall watchdog (and the caller's abort) — the queue only applies
/// backpressure — while a delivered prefix advances the shared cursor and the
/// range still completes.
pub struct Attempts {
    furthest: u64,
    unproductive: u32,
    max: u32,
}

impl Attempts {
    /// Start counting from zero and tolerate at most `max` consecutive
    /// unproductive restarts: the `max + 1`-th one ends the session.
    ///
    /// `max` of `0` disables the bound and leaves the stall watchdog as the only
    /// terminating condition.
    pub const fn new(max: u32) -> Self {
        Self {
            furthest: 0,
            unproductive: 0,
            max,
        }
    }

    /// The furthest byte any failed or aborted attempt has reached.
    ///
    /// A successful attempt ends the session instead of being recorded here, so
    /// this is not "the furthest byte ever reached".
    pub const fn furthest(&self) -> u64 {
        self.furthest
    }

    /// Record a finished attempt and report whether the session must give up.
    ///
    /// The first `max` consecutive unproductive attempts are allowed to retry;
    /// the one that takes the count past `max` gives up. Cancels `token` when
    /// that happens, so the caller only has to return. The bound is compared
    /// before incrementing, so `max == u32::MAX` still gives up on the next
    /// attempt instead of saturating and never exceeding the maximum.
    pub fn note(&mut self, downloaded: u64, token: &CancellationToken) -> bool {
        if downloaded > self.furthest {
            self.furthest = downloaded;
            self.unproductive = 0;
            return false;
        }
        if self.max != 0 && self.unproductive >= self.max {
            token.cancel();
            return true;
        }
        self.unproductive = self.unproductive.saturating_add(1);
        false
    }
}

/// Resolve the backoff before a retry.
///
/// A server-provided `Retry-After` may lengthen the wait, never shorten the
/// caller's configured gap: a `Retry-After: 0` must not turn a configured
/// backoff into a hot retry loop.
fn resolve_retry_gap(server: Option<Duration>, configured: Duration) -> Duration {
    server.map_or(configured, |server| server.max(configured))
}

/// Sleep for `duration`, or stay pending forever when it is zero.
///
/// `tokio::time::sleep` asks the runtime for a time driver even when the
/// duration is [`Duration::ZERO`], and `tokio::select!` evaluates a branch's
/// async expression even when its `if` guard is false. A zero value means "no
/// timeout", so it must neither construct a timer nor become an always-ready
/// branch that wins every poll.
async fn sleep_or_pending(duration: Duration) {
    if duration.is_zero() {
        std::future::pending::<()>().await;
    } else {
        tokio::time::sleep(duration).await;
    }
}

/// Wait out `duration`, yielding instead of constructing a zero-long timer.
async fn sleep_or_yield(duration: Duration) {
    if duration.is_zero() {
        tokio::task::yield_now().await;
    } else {
        tokio::time::sleep(duration).await;
    }
}

/// Wait out `gap` while watching `token`; a zero gap yields instead of
/// constructing a timer. Returns `true` when the token was cancelled.
async fn wait_cancellable(token: &CancellationToken, gap: Duration) -> bool {
    if gap.is_zero() {
        tokio::select! {
            () = token.cancelled() => true,
            () = tokio::task::yield_now() => false,
        }
    } else {
        tokio::select! {
            () = token.cancelled() => true,
            () = tokio::time::sleep(gap) => false,
        }
    }
}

/// What a worker asks the driver to do after a claim.
enum Next {
    /// Issue the request the claim just selected and announced.
    Request,
    /// Nothing left to do; the worker leaves without another event.
    Done,
}

/// What one request attempt leaves behind, once the stream's borrow has ended.
enum Outcome {
    /// Claim again, optionally on a rebuilt puller.
    Claim {
        /// Whether the attempt failed (error or stall) and the next request
        /// needs a fresh puller — new client, next local source IP — instead of
        /// the one that just failed.
        rebuild: bool,
    },
    /// Wait out `gap`, then (when `rebuild`) replace the puller before claiming
    /// again.
    Backoff { gap: Duration, rebuild: bool },
    /// The worker is leaving; nothing else is reported.
    Done,
}

/// One step of a worker's life: what it is doing right now.
///
/// Every arm performs at most one await, so cancellation and the retry policy
/// can be read in one place instead of following `continue` labels through
/// nested loops. The streaming phase lives inside [`Mode::attempt`] — between
/// [`State::Request`] and the [`Outcome`] it returns — for the borrow reason in
/// the module docs, not as a variant here.
enum State {
    /// Read the cursor, steal fresh work, announce the request, or finish.
    Claim,
    /// Issue the request and drain the stream it returns.
    Request,
    /// Wait out `gap`, then (when `rebuild`) replace the puller before claiming
    /// again.
    Backoff { gap: Duration, rebuild: bool },
    /// The worker is leaving; nothing else is reported.
    Done,
}

/// Which download engine a worker belongs to.
///
/// The enum exists so [`drive`] can be monomorphised over the concrete channel
/// types of either engine without a trait object, and so the helper functions
/// that own a pull stream can sit next to the state they feed.
pub enum Mode<R: Puller, WE: Send + Unpin + 'static> {
    /// One puller fetching the whole source sequentially.
    Sequential(Sequential<R, WE>),
    /// One worker of a work-stealing pool, filling a slice of a shared range.
    Shared(Shared<R, WE>),
}

impl<R, WE> Mode<R, WE>
where
    R: Puller,
    WE: Send + Unpin + 'static,
{
    /// Take the next unit of work and announce it (`Pulling`), or finish.
    fn claim(&mut self) -> Next {
        match self {
            Self::Sequential(mode) => mode.claim(),
            Self::Shared(mode) => mode.claim(),
        }
    }

    /// Issue one request and drain the stream it returns, if any.
    async fn attempt(&mut self) -> Outcome {
        match self {
            Self::Sequential(mode) => mode.attempt().await,
            Self::Shared(mode) => mode.attempt().await,
        }
    }

    /// The token a backoff waits on, if this mode observes cancellation while
    /// waiting.
    ///
    /// The sequential engine does not: its supervisor force-aborts the whole
    /// pull task instead, so there is nothing to select against there. A
    /// concurrent worker watches its own token.
    const fn backoff_token(&self) -> Option<&CancellationToken> {
        match self {
            Self::Sequential(_) => None,
            Self::Shared(mode) => Some(&mode.token),
        }
    }

    /// Replace the puller before the next attempt.
    fn rebuild(&mut self) {
        match self {
            Self::Sequential(mode) => mode.rebuild(),
            Self::Shared(mode) => mode.rebuild(),
        }
    }

    /// Drive one worker until it finishes or the session is cancelled.
    ///
    /// This is the whole difference between the engines' control flow: each mode
    /// only says what to claim, what one attempt did, and how to wait it out.
    pub async fn drive(&mut self) {
        let mut state = State::Claim;
        loop {
            state = match state {
                State::Done => break,
                State::Claim => match self.claim() {
                    Next::Request => State::Request,
                    Next::Done => State::Done,
                },
                State::Request => match self.attempt().await {
                    Outcome::Claim { rebuild } => {
                        if rebuild {
                            self.rebuild();
                        }
                        State::Claim
                    }
                    Outcome::Backoff { gap, rebuild } => State::Backoff { gap, rebuild },
                    Outcome::Done => State::Done,
                },
                State::Backoff { gap, rebuild } => {
                    // Wait out the backoff first: cancelling during it must not pay
                    // for building a client that will never be used. Rebuilding
                    // after the wait also hands the next attempt a client that is
                    // fresh at the moment it is needed, rather than one that has
                    // been idle for the whole gap.
                    let cancelled = if let Some(token) = self.backoff_token() {
                        wait_cancellable(token, gap).await
                    } else {
                        sleep_or_yield(gap).await;
                        false
                    };
                    if cancelled {
                        break;
                    }
                    if rebuild {
                        self.rebuild();
                    }
                    State::Claim
                }
            };
        }
    }
}

/// The sequential engine: one puller, no work queue, every attempt from byte 0.
pub struct Sequential<R: Puller, WE: Send + Unpin + 'static> {
    /// Rebuilt between attempts that failed; the source may not support Range,
    /// so there is no cursor to resume from. Wrapped so a panicking destructor
    /// cancels the session before the senders below drop.
    pub puller: CatchUnwindDrop<R>,
    /// The prefetched response handed to the first attempt. Every attempt of a
    /// sequential download starts at byte 0, so the first one consumes it (if
    /// it is still there) and later attempts get `None`. Wrapped like `puller`.
    pub prefetched: CatchUnwindDrop<Option<R::Prefetched>>,
    /// Session event channel.
    pub tx: MTx<mpmc::List<Event<R::Error, WE>>>,
    /// Pull → push queue.
    pub tx_push: AsyncTx<spsc::Array<(ProgressEntry, Bytes)>>,
    /// Progress clock, beaten for every accepted chunk.
    pub clock: Arc<ProgressClock>,
    /// Session cancellation; only [`Attempts::note`] fires it here.
    pub token: CancellationToken,
    /// Delay before retrying a failed pull or restarting an early-ended stream.
    pub retry_gap: Duration,
    /// Consecutive-unproductive-restart counter; the session gives up when it
    /// passes the configured tolerance.
    pub attempts: Attempts,
    /// Bytes delivered by the attempt in progress; reset at every claim.
    pub downloaded: u64,
}

impl<R: Puller, WE: Send + Unpin + 'static> Sequential<R, WE> {
    fn claim(&mut self) -> Next {
        let _ = self.tx.send(Event::Pulling(SEQUENTIAL_ID));
        // Every attempt of a sequential download starts at byte 0: the path
        // exists for servers without Range support, so there is no cursor to
        // resume from.
        self.downloaded = 0;
        Next::Request
    }

    /// Request the whole source and drain it until the attempt ends.
    ///
    /// This hook keeps the sequential policy intact:
    ///
    /// * an empty chunk is skipped, everything else is announced, the clock is
    ///   beaten, and the bytes are queued before the cursor advances;
    /// * `Ok(None)` normally ends the download, unless the stream stopped short
    ///   of the furthest byte an earlier attempt reached — the sink then still
    ///   holds stale bytes past the end, so that attempt counts as unproductive
    ///   and the download restarts from byte 0;
    /// * a recoverable error leaves the stream usable and keeps reading it,
    ///   while an irrecoverable one abandons the attempt and rebuilds the puller
    ///   for the next request;
    /// * a failed `pull` request is a restart that made no progress and counts
    ///   as unproductive too.
    async fn attempt(&mut self) -> Outcome {
        let mut stream = match self.puller.pull(None, self.prefetched.take()).await {
            Ok(stream) => stream,
            Err((e, retry_gap)) => {
                let _ = self.tx.send(Event::PullError(SEQUENTIAL_ID, e));
                // A request that never produced a stream is a restart that made
                // no progress; without counting it here a puller that always
                // fails would only be stopped by the stall watchdog (and never
                // with `stall_timeout` off).
                if self.attempts.note(self.downloaded, &self.token) {
                    return Outcome::Done;
                }
                return Outcome::Backoff {
                    gap: resolve_retry_gap(retry_gap, self.retry_gap),
                    rebuild: true,
                };
            }
        };
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        // A chunk that carries no bytes is not progress, and a
                        // source may legally deliver an endless run of them.
                        // Cancellation is the supervisor's `abort` of the pull
                        // task, and that only lands at a suspension point, so
                        // this yield is what lets it in; it also keeps a
                        // single-threaded runtime scheduling the watchdog and
                        // the caller. There is deliberately no token check here:
                        // the sequential engine is stopped by abort, not by a
                        // cancellation token it polls itself.
                        tokio::task::yield_now().await;
                        continue;
                    }
                    let len = chunk.len() as u64;
                    let span = self.downloaded..(self.downloaded + len);
                    let _ = self
                        .tx
                        .send(Event::PullProgress(SEQUENTIAL_ID, span.clone()));
                    self.clock.beat();
                    if self.tx_push.send((span, chunk)).await.is_err() {
                        // The driver is gone (cancelled, panicked, or its
                        // receiver dropped), so no chunk can reach the sink
                        // any more. Keep reading the rest of the source and the
                        // session's byte counters would keep moving in a loop
                        // that has nowhere to deliver; stop instead.
                        return Outcome::Done;
                    }
                    self.downloaded += len;
                }
                Ok(None) => {
                    // The stream ended, but an earlier attempt got further: the
                    // sink still holds bytes past `downloaded` that this attempt
                    // never overwrote, so they may not match the source any more.
                    // Treat it as a restart without progress instead of
                    // reporting a corrupt file as complete.
                    if self.downloaded < self.attempts.furthest() {
                        if self.attempts.note(self.downloaded, &self.token) {
                            return Outcome::Done;
                        }
                        // Pace the restart like the error paths: a source that
                        // keeps ending its stream early would otherwise be
                        // re-requested at round-trip speed, and with
                        // `max_unproductive_attempts == 0` (retry forever) that
                        // loop is bounded only by the stall watchdog, which every
                        // delivered prefix keeps at bay.
                        return Outcome::Backoff {
                            gap: self.retry_gap,
                            rebuild: true,
                        };
                    }
                    // Reported unconditionally: `Finished` marks the worker's
                    // exit, not a complete range, so a cancel that lands between
                    // the last chunk and this point (an `abort`, a shrink, the
                    // stall watchdog) must not change which events the worker
                    // sent. The caller reads `is_aborted()` after draining the
                    // events to tell a completed download from an interrupted
                    // one.
                    let _ = self.tx.send(Event::Finished(SEQUENTIAL_ID));
                    return Outcome::Done;
                }
                Err((e, retry_gap)) => {
                    let is_irrecoverable = e.is_irrecoverable();
                    let _ = self.tx.send(Event::PullError(SEQUENTIAL_ID, e));
                    let gap = resolve_retry_gap(retry_gap, self.retry_gap);
                    if is_irrecoverable {
                        // The error left this stream unusable, so the attempt is
                        // abandoned: drop it and restart on a rebuilt puller
                        // (fresh client, next local source IP). Decide the
                        // attempt bound *before* sleeping: when this attempt is
                        // the one that ends the session there is no retry to
                        // pace, and sleeping first would delay the end by the
                        // whole gap (a long `Retry-After` could even let the
                        // stall watchdog fire first and change the ending).
                        if self.attempts.note(self.downloaded, &self.token) {
                            // Nothing was gained by restarting, so the next
                            // attempt would repeat the same prefix again. Cancel
                            // the session instead; the caller sees `is_aborted()`
                            // and the API reports the download as incomplete.
                            return Outcome::Done;
                        }
                        sleep_or_yield(gap).await;
                        return Outcome::Claim { rebuild: true };
                    }
                    // A recoverable error leaves the stream usable: keep reading
                    // it instead of requesting the source again.
                    sleep_or_yield(gap).await;
                }
            }
        }
    }

    fn rebuild(&mut self) {
        let puller = R::clone(&self.puller);
        self.puller = CatchUnwindDrop::with_token(puller, self.token.clone());
    }
}

/// The concurrent engine: one worker of a work-stealing pool.
///
/// Every range, cursor and cancellation decision is the one
/// [`TokioExecutor`](crate::multi::TokioExecutor) used before the two engines
/// shared a loop; only the surrounding control flow moved here.
pub struct Shared<R: Puller, WE: Send + Unpin + 'static> {
    /// Rebuilt between attempts that failed, so a retry leaves the rejected or
    /// wedged client and source IP behind. Wrapped so a panicking destructor
    /// cancels the session before the senders below drop.
    pub puller: CatchUnwindDrop<R>,
    /// The prefetched response, taken by the worker whose task starts at byte 0.
    /// Every worker shares it; once taken no other pull can consume it. If no
    /// task starts at 0 the session drops it before spawning anyone, and a value
    /// kept for a task is released when the write driver exits. Wrapped like
    /// `puller`.
    pub prefetched: CatchUnwindDrop<Arc<Mutex<Option<R::Prefetched>>>>,
    /// The armed task this worker fills.
    pub task: ArmedTask,
    /// Queue the completed range is deregistered from and fresh work is stolen
    /// from.
    pub task_queue: TaskQueue<TokioHandle>,
    /// This worker's id, used in events and in queue calls.
    pub id: usize,
    /// Session event channel.
    pub tx: MTx<mpmc::List<Event<R::Error, WE>>>,
    /// Pull → push queue.
    pub tx_push: MAsyncTx<mpsc::Array<(WorkerId, ProgressEntry, Bytes)>>,
    /// Progress clock, beaten for every accepted chunk.
    pub clock: Arc<ProgressClock>,
    /// Worker-local cancellation token.
    pub token: CancellationToken,
    /// Session-wide cancellation token, used by the user-field drop guards.
    pub session_token: CancellationToken,
    /// Maximum time to wait for the request and for each next chunk.
    pub pull_timeout: Duration,
    /// Backoff for a clean end of the stream.
    pub cfg_retry_gap: Duration,
    /// Live lower bound on how finely a worker may split a range when it steals.
    pub min_chunk_size: Arc<AtomicU64>,
    /// Maximum number of workers allowed to speculatively share one range.
    pub max_speculative: usize,
    /// The single snapshot a claim selected, from which the request's cursor
    /// starts. Replaced at every claim.
    pub current: ProgressEntry,
}

impl<R: Puller, WE: Send + Unpin + 'static> Shared<R, WE> {
    fn claim(&mut self) -> Next {
        loop {
            if self.token.is_cancelled() {
                return Next::Done;
            }
            // One load for both bounds: `start` and `end` move independently
            // under a steal, so reading them separately can mix two snapshots.
            let current = self.task.get();
            if current.start >= current.end {
                let current_min = self.min_chunk_size.load(Ordering::Relaxed);
                let outcome =
                    self.task_queue
                        .steal(&mut self.task, current_min, self.max_speculative);
                match outcome {
                    // Fresh work is registered against this worker: re-read the
                    // cursor and issue the request the claim now holds.
                    StealOutcome::Refilled => continue,
                    // Only this exit means the worker ran out of work: the queue
                    // deregisters a worker that finds nothing to steal.
                    StealOutcome::NoWork => {
                        // `steal` is not atomic with the token check at the top
                        // of the loop, so a cancel can land in between; the
                        // event is sent either way. `Finished` marks the
                        // worker's exit, not a complete range: an aborted
                        // session can contain one, and `is_aborted()` is what
                        // tells the two apart after the events are drained.
                        let _ = self.tx.send(Event::Finished(self.id));
                        return Next::Done;
                    }
                    // Not "no work": this worker's `ArmedTask` has no
                    // registration any more. A shrink reclaimed the range into
                    // `waiting`, where a survivor can pick it up; a worker that
                    // already left (a failed steal) leaves it there too, but with
                    // nobody downloading it. Either way the range is not this
                    // worker's to report, so it must not be `Finished`, and the
                    // worker leaves.
                    StealOutcome::Unregistered => return Next::Done,
                }
            }
            let _ = self.tx.send(Event::Pulling(self.id));
            // `current` is the single snapshot: the streaming phase derives its
            // cursor from it and the request is bounded by it, so a steal that
            // moves the cursor between two loads cannot produce a range mixing
            // an older start with a newer end.
            self.current = current;
            return Next::Request;
        }
    }

    /// Request the claimed range and drain it until the attempt ends.
    async fn attempt(&mut self) -> Outcome {
        let current = &self.current;
        // A prefetched response is rooted at byte 0, so only the task starting
        // there can consume it. Taking it out of the shared slot leaves every
        // other worker with `None`; if no task starts at 0 the slot keeps it
        // until the session drops it.
        let prefetched = if current.start == 0 {
            self.prefetched.lock().take()
        } else {
            None
        };
        let t = tokio::select! {
            () = self.token.cancelled() => return Outcome::Done,
            // A zero timeout disables the guard instead of arming an
            // always-ready timer; `sleep_or_pending` never constructs a `Sleep`
            // for zero (which `select!` would evaluate even behind the guard).
            () = sleep_or_pending(self.pull_timeout), if !self.pull_timeout.is_zero() => None,
            t = self.puller.pull(Some(current), prefetched) => Some(t)
        };
        match t {
            Some(Ok(stream)) => {
                let ctx = StreamCtx {
                    task: &self.task,
                    task_queue: &self.task_queue,
                    id: self.id,
                    tx: &self.tx,
                    tx_push: &self.tx_push,
                    clock: &self.clock,
                    worker_token: &self.token,
                    pull_timeout: self.pull_timeout,
                    cfg_retry_gap: self.cfg_retry_gap,
                };
                match run_stream(stream, current.start, &ctx).await {
                    StreamExit::Cancelled => Outcome::Done,
                    StreamExit::Claim { rebuild } => Outcome::Claim { rebuild },
                }
            }
            Some(Err((e, retry_gap))) => {
                let _ = self.tx.send(Event::PullError(self.id, e));
                Outcome::Backoff {
                    gap: resolve_retry_gap(retry_gap, self.cfg_retry_gap),
                    rebuild: true,
                }
            }
            None => {
                let _ = self.tx.send(Event::PullTimeout(self.id));
                // The stall already consumed `pull_timeout`; waiting again
                // would only double the gap.
                Outcome::Backoff {
                    gap: Duration::ZERO,
                    rebuild: true,
                }
            }
        }
    }

    fn rebuild(&mut self) {
        let puller = R::clone(&self.puller);
        self.puller = CatchUnwindDrop::with_token(puller, self.session_token.clone());
    }
}

/// What a worker has to do once its streaming phase ends.
enum StreamExit {
    /// Re-read the cursor, which may steal fresh work or finish the range.
    Claim {
        /// Whether the attempt failed (error or stall) and the next request
        /// needs a fresh puller instead of the one that just failed.
        rebuild: bool,
    },
    /// The session was cancelled.
    Cancelled,
}

/// The worker side of a streaming phase, borrowed for its duration.
struct StreamCtx<'a, E: 'static, WE: 'static> {
    /// The armed task the stream is filling.
    task: &'a ArmedTask,
    /// Queue the completed range is deregistered from.
    task_queue: &'a TaskQueue<TokioHandle>,
    /// This worker's id, used in events.
    id: usize,
    /// Session event channel.
    tx: &'a MTx<mpmc::List<Event<E, WE>>>,
    /// Pull → push queue.
    tx_push: &'a MAsyncTx<mpsc::Array<(WorkerId, ProgressEntry, Bytes)>>,
    /// Progress clock, beaten for every accepted chunk.
    clock: &'a ProgressClock,
    /// Worker-local cancellation token.
    worker_token: &'a CancellationToken,
    /// Maximum time to wait for the next chunk.
    pull_timeout: Duration,
    /// Backoff for a clean end of the stream.
    cfg_retry_gap: Duration,
}

/// Drain `stream` into the push queue until the range is complete, the stream
/// ends, the pull timeout fires, or the session is cancelled.
///
/// The stream borrows the puller, so this owns it for one attempt and reports
/// what the worker loop should do next instead of jumping back into it.
async fn run_stream<S, E, WE>(
    mut stream: S,
    mut start: u64,
    ctx: &StreamCtx<'_, E, WE>,
) -> StreamExit
where
    S: PullStream<E>,
    E: PullerError,
    WE: Send + Unpin + 'static,
{
    loop {
        let t = tokio::select! {
            () = ctx.worker_token.cancelled() => return StreamExit::Cancelled,
            // Same guard as the request: a zero timeout means "wait for the
            // chunk indefinitely", and the zero branch must not construct a
            // timer (see `sleep_or_pending`).
            () = sleep_or_pending(ctx.pull_timeout), if !ctx.pull_timeout.is_zero() => {
                let _ = ctx.tx.send(Event::PullTimeout(ctx.id));
                // The attempt is abandoned, so its client is stale: rebuild it
                // rather than retry the wedged path on the same one.
                return StreamExit::Claim { rebuild: true };
            },
            t = stream.try_next() => t,
        };
        match t {
            Ok(Some(mut chunk)) => {
                if chunk.is_empty() {
                    // Same rule as the sequential engine: an always-ready source
                    // of empty chunks must not keep this task inside one poll.
                    // Cancellation arrives through `worker_token` at the
                    // `select!` above (a supervisor aborts this task, which
                    // cancels its token); this yield is only what lets the
                    // runtime — or a single-core one — run that canceller, the
                    // watchdog and the other workers.
                    tokio::task::yield_now().await;
                    continue;
                }
                let len = chunk.len() as u64;
                let (span, last) = match ctx.task.safe_add_start(start, len) {
                    Claim::Span(span) => (span, false),
                    Claim::Last(span) => (span, true),
                    Claim::Exhausted => {
                        // Nothing is claimable. In the states this loop can
                        // reach, `safe_add_start` refuses for one of two
                        // reasons, and they mean opposite things:
                        //
                        // * The range itself is empty (`cursor.start >=
                        //   cursor.end`): a twin drained it to the end, or a
                        //   steal split the rest away. `safe_add_start` cannot
                        //   return a span for an empty range, so the attempt ends
                        //   here — whatever the local cursor says. It is often
                        //   still far behind: it only advances per delivered
                        //   chunk, and a twin can be several chunks ahead.
                        // * The local cursor has not caught up with the shared
                        //   one (`start + len <= cursor.start`): a twin simply
                        //   overtook us. This is *not* an end — once the cursor
                        //   reaches the shared start, a later chunk can still
                        //   claim the remaining span — so the bytes this chunk
                        //   covers are skipped and reading continues.
                        //
                        // A caller cursor *ahead* of the shared one is refused
                        // too, but `start` only ever holds a cursor this worker
                        // observed (a claim never moves it past the shared end,
                        // and a split lowers that end only to a midpoint above
                        // the shared cursor), so it cannot happen here. That is
                        // why there is no `start >= cursor.end` arm: with a
                        // non-empty range the only reachable `Exhausted` is the
                        // overtaken-cursor case, which must keep reading.
                        let cursor = ctx.task.get();
                        if cursor.start >= cursor.end {
                            return StreamExit::Claim { rebuild: false };
                        }
                        start += len;
                        continue;
                    }
                };
                if last {
                    ctx.task_queue.cancel_task(ctx.task);
                }
                #[allow(clippy::cast_possible_truncation)]
                let slice_span = (span.start - start) as usize..(span.end - start) as usize;
                chunk = chunk.slice(slice_span);
                start = span.end;
                let _ = ctx.tx.send(Event::PullProgress(ctx.id, span.clone()));
                ctx.clock.beat();
                if ctx.tx_push.send((ctx.id, span, chunk)).await.is_err() {
                    // The write driver is gone, so no chunk can reach the sink
                    // any more and the span just claimed would be dropped
                    // silently. Every driver exit path cancels the session
                    // first, so a closed queue means the session is over; stop
                    // this worker instead of reading on into a queue nobody
                    // drains.
                    return StreamExit::Cancelled;
                }
                if last {
                    // The claim consumed the range's end, so the range is
                    // complete: re-read the cursor at the top of the worker loop
                    // so a steal is picked up.
                    return StreamExit::Claim { rebuild: false };
                }
            }
            Ok(None) => {
                // The stream ended without finishing the range, so the worker
                // re-requests it (unlike `single`, where `Ok(None)` may end the
                // download). Back off before retrying, like the error paths: a
                // server that keeps answering with an empty body would otherwise
                // be hit once per request round trip. A zero gap still yields,
                // because an immediately-ready stream would leave the stall
                // watchdog — and cancellation — no chance to run on a
                // single-threaded runtime.
                drop(stream);
                if wait_cancellable(ctx.worker_token, ctx.cfg_retry_gap).await {
                    return StreamExit::Cancelled;
                }
                // A *clean* end is not a failure of the client, so the puller is
                // kept: `pull` issues a fresh request anyway. Rebuilding here
                // would cost a new TLS/connection pool per empty body and rotate
                // the local source address for a non-failure. Only the error
                // paths rebuild.
                return StreamExit::Claim { rebuild: false };
            }
            Err((e, retry_gap)) => {
                let is_irrecoverable = e.is_irrecoverable();
                let _ = ctx.tx.send(Event::PullError(ctx.id, e));
                let gap = resolve_retry_gap(retry_gap, ctx.cfg_retry_gap);
                if wait_cancellable(ctx.worker_token, gap).await {
                    return StreamExit::Cancelled;
                }
                if is_irrecoverable {
                    // Nothing left in this stream: the attempt is abandoned.
                    // Rebuild the puller so the retry leaves the current client
                    // and source IP behind. As with a recoverable error this
                    // only re-requests the range; it does not end the session.
                    return StreamExit::Claim { rebuild: true };
                }
                // A recoverable error leaves the stream usable: keep reading it
                // instead of requesting the range again.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::Stream;
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    #[test]
    fn push_queue_slots_clamps_both_ends() {
        // `0` is what a caller leaves behind when it means "no queue"; the
        // channel itself normalises it to one slot, so the clamp must too.
        assert_eq!(push_queue_slots(0), 1);
        assert_eq!(push_queue_slots(1), 1);
        assert_eq!(push_queue_slots(1024), 1024);
        // The channel's own bound (`u32::MAX` slots) is about 256 GiB of
        // preallocated slots; a typo must not reach it.
        assert_eq!(push_queue_slots(usize::MAX), MAX_PUSH_QUEUE_SLOTS);
    }

    // ---------------------------------------------------------------------
    // Terminating the sequential pull without a session around it.
    //
    // `Mode::drive` is driven directly so the pull loop's own termination
    // conditions (cancellation and a closed push queue) are observed without
    // the supervisor's force-abort, which would hide them.
    // ---------------------------------------------------------------------

    /// What the direct puller's stream yields.
    #[derive(Clone)]
    enum Shape {
        /// `chunks` chunks of two bytes.
        Data(usize),
        /// Empty chunks, cancelling `token` while polling chunk `cancel_after`.
        Empty {
            token: CancellationToken,
            cancel_after: usize,
            /// Bounded stand-in for an endless source: the stream ends here so a
            /// test that drives the engine directly always terminates.
            limit: usize,
        },
    }

    #[derive(Clone)]
    struct DirectPuller {
        shape: Shape,
        reads: Arc<AtomicUsize>,
    }

    impl Puller for DirectPuller {
        type Error = Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = crate::PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            std::future::ready(Ok(DirectStream {
                shape: self.shape.clone(),
                reads: self.reads.clone(),
            }))
        }
    }

    struct DirectStream {
        shape: Shape,
        reads: Arc<AtomicUsize>,
    }

    impl Stream for DirectStream {
        type Item = crate::PullResult<Bytes, Infallible>;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            let n = this.reads.fetch_add(1, Ordering::SeqCst) + 1;
            match &this.shape {
                Shape::Data(chunks) => {
                    if n > *chunks {
                        Poll::Ready(None)
                    } else {
                        Poll::Ready(Some(Ok(Bytes::from_static(b"ab"))))
                    }
                }
                Shape::Empty {
                    token,
                    cancel_after,
                    limit,
                } => {
                    if n > *limit {
                        return Poll::Ready(None);
                    }
                    if n == *cancel_after {
                        // Cancelled from inside the stream, so the pull loop
                        // passes the cancellation point with no external timing
                        // involved.
                        token.cancel();
                    }
                    Poll::Ready(Some(Ok(Bytes::new())))
                }
            }
        }
    }

    type DirectEvents = crossfire::MAsyncRx<mpmc::List<Event<Infallible, ()>>>;

    fn drive_sequential(
        shape: Shape,
        reads: Arc<AtomicUsize>,
        tx_push: AsyncTx<spsc::Array<(ProgressEntry, Bytes)>>,
        token: CancellationToken,
    ) -> (Mode<DirectPuller, ()>, DirectEvents) {
        let (tx, rx) = mpmc::unbounded_async::<Event<Infallible, ()>>();
        let mode = Mode::Sequential(Sequential {
            puller: CatchUnwindDrop::with_token(DirectPuller { shape, reads }, token.clone()),
            prefetched: CatchUnwindDrop::with_token(None, token.clone()),
            tx,
            tx_push,
            clock: Arc::new(ProgressClock::new()),
            token,
            retry_gap: Duration::ZERO,
            attempts: Attempts::new(0),
            downloaded: 0,
        });
        (mode, rx)
    }

    #[tokio::test]
    async fn an_always_ready_empty_stream_ends_at_its_own_limit() {
        // An empty chunk is not progress, and a source may legally deliver an
        // endless run of them. The sequential loop no longer polls a
        // cancellation token (cancellation is the supervisor aborting the pull
        // task, which lands at the empty-chunk branch's `yield_now`); the stream
        // itself ends after `limit` chunks, so the loop must stop there rather
        // than hang. That it ignores the token is deliberate: `abort` is the
        // cancellation mechanism, and the single-engine test of that lives in
        // `engine::single`.
        let reads = Arc::new(AtomicUsize::new(0));
        let token = CancellationToken::new();
        let shape = Shape::Empty {
            token: token.clone(),
            cancel_after: 3,
            limit: 200,
        };
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let (mut mode, _events) = drive_sequential(shape, reads.clone(), tx_push, token.clone());
        tokio::time::timeout(Duration::from_secs(5), mode.drive())
            .await
            .expect("an empty-chunk loop must end at the stream's own bound");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            201,
            "the loop reads every chunk up to the stream's end (the token is not polled)"
        );
        assert!(
            token.is_cancelled(),
            "the stream cancelled the token, and the loop simply did not watch it"
        );
    }

    #[tokio::test]
    async fn a_closed_push_queue_stops_the_sequential_pull() {
        // The write driver exits (cancel, panic, or a dropped receiver) and the
        // push queue disconnects. Every later `send` fails, so reading on would
        // pull the rest of the source into a queue nobody drains — and the
        // session's event channel could not close while this task lives.
        let reads = Arc::new(AtomicUsize::new(0));
        let token = CancellationToken::new();
        let shape = Shape::Data(1_000);
        let (tx_push, rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        // The driver is gone: close the receiving end before the pull starts.
        drop(rx_push);
        let (mut mode, events) = drive_sequential(shape, reads.clone(), tx_push, token.clone());
        tokio::time::timeout(Duration::from_secs(5), mode.drive())
            .await
            .expect("a disconnected push queue must end the pull");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the first failed send must stop the pull instead of draining the source"
        );
        assert!(
            !token.is_cancelled(),
            "a closed queue is a driver exit, not a cancellation"
        );
        let mut finished = false;
        while let Ok(event) = events.try_recv() {
            if matches!(event, Event::Finished(_)) {
                finished = true;
            }
        }
        assert!(
            !finished,
            "a driven-out session reports no `Finished`, exactly like a cancelled one"
        );
    }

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
    fn attempts_u32_max_gives_up_on_the_next_unproductive_attempt() {
        let token = CancellationToken::new();
        let mut attempts = Attempts::new(u32::MAX);
        attempts.unproductive = u32::MAX - 1;
        assert!(
            !attempts.note(0, &token),
            "the u32::MAX-th unproductive attempt is tolerated"
        );
        assert_eq!(attempts.unproductive, u32::MAX);
        assert!(!token.is_cancelled());
        assert!(
            attempts.note(0, &token),
            "the next unproductive attempt must give up"
        );
        assert!(token.is_cancelled());
        assert_eq!(attempts.unproductive, u32::MAX);
    }

    #[derive(Debug)]
    struct FatalStreamError;

    impl std::fmt::Display for FatalStreamError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("fatal stream error")
        }
    }

    impl std::error::Error for FatalStreamError {}

    impl PullerError for FatalStreamError {
        fn is_irrecoverable(&self) -> bool {
            true
        }
    }

    #[derive(Clone)]
    struct FailingStreamPuller;

    impl Puller for FailingStreamPuller {
        type Error = FatalStreamError;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = crate::PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            let items: Vec<crate::PullResult<Bytes, FatalStreamError>> =
                vec![Err((FatalStreamError, None))];
            std::future::ready(Ok(futures::stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn an_irrecoverable_stream_error_at_the_attempt_bound_does_not_sleep_the_gap() {
        // One unproductive attempt is already counted against `max = 1`, so
        // this irrecoverable stream error is the attempt that ends the session.
        // It must cancel and return without sleeping the 60 s retry gap first.
        let token = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<FatalStreamError, ()>>();
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let mut attempts = Attempts::new(1);
        assert!(
            !attempts.note(0, &token),
            "seed one tolerated unproductive attempt"
        );
        let mut mode = Mode::Sequential(Sequential {
            puller: CatchUnwindDrop::with_token(FailingStreamPuller, token.clone()),
            prefetched: CatchUnwindDrop::with_token(None, token.clone()),
            tx,
            tx_push,
            clock: Arc::new(ProgressClock::new()),
            token: token.clone(),
            retry_gap: Duration::from_secs(60),
            attempts,
            downloaded: 0,
        });
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), mode.drive())
            .await
            .expect("the give-up must not sleep the 60 s retry gap");
        assert!(
            token.is_cancelled(),
            "the attempt bound cancels the session"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the give-up slept the retry gap: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn an_irrecoverable_stream_error_below_the_attempt_bound_sleeps_the_gap() {
        // Control for the test above: the first irrecoverable stream error is
        // tolerated, so the loop really waits out the configured retry gap
        // before re-requesting; only the second error (which takes the count
        // past `max = 1`) ends the session without sleeping.
        let token = CancellationToken::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<FatalStreamError, ()>>();
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let attempts = Attempts::new(1);
        let mut mode = Mode::Sequential(Sequential {
            puller: CatchUnwindDrop::with_token(FailingStreamPuller, token.clone()),
            prefetched: CatchUnwindDrop::with_token(None, token.clone()),
            tx,
            tx_push,
            clock: Arc::new(ProgressClock::new()),
            token: token.clone(),
            retry_gap: Duration::from_millis(120),
            attempts,
            downloaded: 0,
        });
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), mode.drive())
            .await
            .expect("the tolerated retry must sleep the gap and then give up at the bound");
        let elapsed = started.elapsed();
        assert!(
            token.is_cancelled(),
            "the second unproductive attempt cancels the session"
        );
        assert!(
            elapsed >= Duration::from_millis(80),
            "the tolerated irrecoverable error did not sleep the retry gap: {elapsed:?}"
        );
    }
}
