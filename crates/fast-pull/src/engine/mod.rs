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
pub mod policy;
pub mod single;
pub mod wait;
pub mod write;

use crate::engine::policy::{PullDecision, PullPolicy, SharedPullPolicy, StreamDecision};
use crate::engine::wait::{sleep_or_pending, sleep_or_yield, wait_cancellable_any};
use crate::multi::TokioHandle;
use crate::session::clock::ProgressClock;
use crate::session::control::{SessionControl, SessionGuard};
use crate::session::panic::CatchUnwindDrop;
use crate::session::shutdown::ShutdownFlag;
use crate::{Event, ProgressEntry, PullStream, Puller, PullerError, WorkerId};
use bytes::Bytes;
use core::time::Duration;
use crossfire::{AsyncTx, MAsyncTx, MTx, mpmc, mpsc, spsc};
use fast_steal::{ArmedTask, StealOutcome, TaskQueue};
use futures::TryStreamExt;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Shared slot holding the session's prefetched response for workers.
pub type PrefetchedSlot<R> = Arc<Mutex<Option<<R as Puller>::Prefetched>>>;

/// Worker id reported by the one pull task of a sequential session.
const SEQUENTIAL_ID: usize = 0;

/// Number of immediately ready non-empty chunks a pull loop handles before
/// yielding so the runtime can schedule other tasks.
///
/// An always-ready stream and a push queue with free slots make both `await`
/// points inside the loop complete without suspending. Without this periodic
/// yield the loop would hold its runtime thread inside one poll: other tasks
/// (including the session supervisor) could not run and the supervisor's
/// `JoinHandle::abort` would never find a suspension point to land on.
const STREAM_YIELD_INTERVAL: u32 = 16;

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

    /// The two shutdown flags a backoff observes, if this mode observes any.
    ///
    /// The sequential engine does not: its supervisor force-aborts the whole
    /// pull task instead. A concurrent worker stops on either its own
    /// cooperative shutdown or the session's shutdown.
    fn backoff_flags(&self) -> Option<(ShutdownFlag, ShutdownFlag)> {
        match self {
            Self::Sequential(_) => None,
            Self::Shared(mode) => Some((mode.shutdown.clone(), mode.control.shutdown().clone())),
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
                    let cancelled = if let Some((worker, session)) = self.backoff_flags() {
                        wait_cancellable_any(&worker, &session, gap).await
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
    /// aborts the session before the senders below drop.
    pub puller: SessionGuard<R, R::Error, WE>,
    /// The prefetched response handed to the first attempt. Every attempt of a
    /// sequential download starts at byte 0, so the first one consumes it (if
    /// it is still there) and later attempts get `None`. Wrapped like `puller`.
    pub prefetched: SessionGuard<Option<R::Prefetched>, R::Error, WE>,
    /// Session event channel.
    pub tx: MTx<mpmc::List<Event<R::Error, WE>>>,
    /// Pull → push queue.
    pub tx_push: AsyncTx<spsc::Array<(ProgressEntry, Bytes)>>,
    /// Progress clock, beaten for every accepted chunk.
    pub clock: Arc<ProgressClock>,
    /// Session end-state control; the sequential pull policy aborts it when an
    /// attempt bound gives up (the supervisor force-aborts the task otherwise).
    pub control: Arc<SessionControl<R::Error, WE>>,
    /// Retry and consecutive-unproductive-restart policy; the session gives up
    /// when it passes the configured tolerance.
    pub policy: PullPolicy,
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
                // fails would only be stopped by the stall timer (and never
                // with `stall_timeout` off).
                return match self.policy.request_failed(self.downloaded, retry_gap) {
                    PullDecision::GiveUp => {
                        self.control.abort();
                        Outcome::Done
                    }
                    PullDecision::Backoff { gap, rebuild } => Outcome::Backoff { gap, rebuild },
                    _ => unreachable!("request_failed yields GiveUp or Backoff"),
                };
            }
        };
        let mut ready_chunks: u32 = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        // A chunk that carries no bytes is not progress, and a
                        // source may legally deliver an endless run of them.
                        // Cancellation is the supervisor's `abort` of the pull
                        // task, and that only lands at a suspension point, so
                        // this yield is what lets it in; it also keeps a
                        // single-threaded runtime scheduling the supervisor and
                        // the caller. There is deliberately no shutdown check here:
                        // the sequential engine is stopped by abort, not by a
                        // private shutdown signal it polls itself.
                        tokio::task::yield_now().await;
                        continue;
                    }
                    ready_chunks = ready_chunks.wrapping_add(1);
                    if ready_chunks.is_multiple_of(STREAM_YIELD_INTERVAL) {
                        // An always-ready non-empty stream with room in the
                        // push queue never suspends on either await below, so
                        // periodically yield for the same reason as the empty
                        // branch.
                        tokio::task::yield_now().await;
                    }
                    let len = chunk.len() as u64;
                    // `downloaded` can only approach the top of `u64` with an
                    // absurdly long source, but wrapping in release builds would
                    // emit a backwards span and corrupt the progress accounting.
                    // Overflow means this chunk cannot be placed in the offset
                    // space: end the session as aborted instead of advancing.
                    let Some(end) = self.downloaded.checked_add(len) else {
                        self.control.abort();
                        return Outcome::Done;
                    };
                    let span = self.downloaded..end;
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
                    self.downloaded = end;
                }
                Ok(None) => {
                    // The stream ended, but an earlier attempt got further: the
                    // sink still holds bytes past `downloaded` that this attempt
                    // never overwrote, so they may not match the source any more.
                    // Treat it as a restart without progress instead of
                    // reporting a corrupt file as complete.
                    return match self.policy.stream_ended(self.downloaded) {
                        PullDecision::Finished => {
                            // Reported unconditionally: `Finished` marks the
                            // worker's exit, not a complete range, so a cancel
                            // that lands between the last chunk and this point
                            // (an `abort`, a shrink, the stall timer) must not
                            // change which events the worker sent. The caller
                            // reads `is_aborted()` after draining the events to
                            // tell a completed download from an interrupted one.
                            let _ = self.tx.send(Event::Finished(SEQUENTIAL_ID));
                            Outcome::Done
                        }
                        PullDecision::GiveUp => {
                            self.control.abort();
                            Outcome::Done
                        }
                        PullDecision::Backoff { gap, rebuild } => {
                            // Pace the restart like the error paths: a source
                            // that keeps ending its stream early would otherwise
                            // be re-requested at round-trip speed, and with
                            // `max_unproductive_attempts == 0` (retry forever)
                            // that loop is bounded only by the stall timer,
                            // which every delivered prefix keeps at bay.
                            Outcome::Backoff { gap, rebuild }
                        }
                        PullDecision::Continue { .. } => {
                            unreachable!("stream_ended yields Finished, GiveUp or Backoff")
                        }
                    };
                }
                Err((e, retry_gap)) => {
                    let is_irrecoverable = e.is_irrecoverable();
                    let _ = self.tx.send(Event::PullError(SEQUENTIAL_ID, e));
                    match self
                        .policy
                        .stream_error(self.downloaded, is_irrecoverable, retry_gap)
                    {
                        PullDecision::GiveUp => {
                            // Nothing was gained by restarting, so the next
                            // attempt would repeat the same prefix again. The
                            // policy decided before any sleep, so a long
                            // `Retry-After` cannot delay the end or let the
                            // stall timer fire first. Abort the session; the
                            // caller sees `is_aborted()` and the API reports
                            // the download as incomplete.
                            self.control.abort();
                            return Outcome::Done;
                        }
                        PullDecision::Backoff { gap, rebuild } => {
                            // An irrecoverable error leaves this stream
                            // unusable, so the attempt is abandoned: the driver
                            // loop waits out `gap` with its rebuild flag and
                            // replaces the puller (fresh client, next local
                            // source IP).
                            return Outcome::Backoff { gap, rebuild };
                        }
                        PullDecision::Continue { gap } => {
                            // A recoverable error leaves the stream usable:
                            // pace the next read instead of requesting the
                            // source again.
                            sleep_or_yield(gap).await;
                        }
                        PullDecision::Finished => {
                            unreachable!("stream_error never yields Finished")
                        }
                    }
                }
            }
        }
    }

    fn rebuild(&mut self) {
        let puller = R::clone(&self.puller);
        self.puller = CatchUnwindDrop::with_cancel(puller, self.control.clone());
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
    /// aborts the session before the senders below drop.
    pub puller: SessionGuard<R, R::Error, WE>,
    /// The prefetched response, taken by the worker whose task starts at byte 0.
    /// Every worker shares it; once taken no other pull can consume it. If no
    /// task starts at 0 the session drops it before spawning anyone, and a value
    /// kept for a task is released when the write driver exits. Wrapped like
    /// `puller`.
    pub prefetched: SessionGuard<PrefetchedSlot<R>, R::Error, WE>,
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
    /// Worker-local shutdown signal.
    pub shutdown: ShutdownFlag,
    /// Session end-state control, shared by the user-field drop guards and
    /// abort signals.
    pub control: Arc<SessionControl<R::Error, WE>>,
    /// Maximum time to wait for the request and for each next chunk.
    pub pull_timeout: Duration,
    /// Backoff and rebuild policy for this worker.
    pub policy: SharedPullPolicy,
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
            if self.shutdown.is_triggered() || self.control.is_cancelled() {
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
                        // `steal` is not atomic with the shutdown check at the top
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
            () = self.shutdown.notified() => return Outcome::Done,
            () = self.control.shutdown().notified() => return Outcome::Done,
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
                    worker_shutdown: &self.shutdown,
                    session_shutdown: self.control.shutdown(),
                    pull_timeout: self.pull_timeout,
                    policy: &self.policy,
                };
                match run_stream(stream, current.start, &ctx).await {
                    StreamExit::Cancelled => Outcome::Done,
                    StreamExit::Claim { rebuild } => Outcome::Claim { rebuild },
                }
            }
            Some(Err((e, retry_gap))) => {
                let _ = self.tx.send(Event::PullError(self.id, e));
                let backoff = self.policy.request_failed(retry_gap);
                Outcome::Backoff {
                    gap: backoff.gap,
                    rebuild: backoff.rebuild,
                }
            }
            None => {
                let _ = self.tx.send(Event::PullTimeout(self.id));
                // The stall already consumed `pull_timeout`; waiting again
                // would only double the gap.
                let backoff = SharedPullPolicy::request_timed_out();
                Outcome::Backoff {
                    gap: backoff.gap,
                    rebuild: backoff.rebuild,
                }
            }
        }
    }

    fn rebuild(&mut self) {
        let puller = R::clone(&self.puller);
        self.puller = CatchUnwindDrop::with_cancel(puller, self.control.clone());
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
    /// Worker-local shutdown signal.
    worker_shutdown: &'a ShutdownFlag,
    /// Session-wide shutdown signal.
    session_shutdown: &'a ShutdownFlag,
    /// Maximum time to wait for the next chunk.
    pull_timeout: Duration,
    /// Backoff and rebuild policy shared by the worker's stream phases.
    policy: &'a SharedPullPolicy,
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
    let mut ready_chunks: u32 = 0;
    loop {
        let t = tokio::select! {
            () = ctx.worker_shutdown.notified() => return StreamExit::Cancelled,
            () = ctx.session_shutdown.notified() => return StreamExit::Cancelled,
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
                    // Cancellation arrives through `worker_shutdown` at the
                    // `select!` above (a supervisor aborts this task, which
                    // triggers shutdown); this yield is only what lets the
                    // runtime — or a single-core one — run that canceller, the
                    // stall timer and the other workers.
                    tokio::task::yield_now().await;
                    continue;
                }
                ready_chunks = ready_chunks.wrapping_add(1);
                if ready_chunks.is_multiple_of(STREAM_YIELD_INTERVAL) {
                    // An always-ready non-empty stream with room in the push
                    // queue never suspends on the `tx_push.send` below, so
                    // periodically yield to let the runtime schedule other
                    // workers, the supervisor and its cancellation wakeups.
                    tokio::task::yield_now().await;
                }
                let len = chunk.len() as u64;
                let Some(guard) = ctx.task_queue.claim_guarded(ctx.task, start, len) else {
                    // Nothing is claimable. In the states this loop can
                    // reach, the claim refuses for one of two
                    // reasons, and they mean opposite things:
                    //
                    // * The range itself is empty (`cursor.start >=
                    //   cursor.end`): a twin drained it to the end, or a
                    //   steal split the rest away. The claim cannot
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
                    // non-empty range the only reachable refusal is the
                    // overtaken-cursor case, which must keep reading.
                    let cursor = ctx.task.get();
                    if cursor.start >= cursor.end {
                        return StreamExit::Claim { rebuild: false };
                    }
                    // An overtaken cursor is normally far below the top of
                    // `u64` (`start + len <= cursor.start <= cursor.end`),
                    // but guard the advance anyway: wrapping `start` in
                    // release would make later claims skip bytes silently.
                    // Overflow means this stream cannot be aligned with the
                    // cursor, so end the attempt cleanly instead of wrapping.
                    let Some(next_start) = start.checked_add(len) else {
                        return StreamExit::Claim { rebuild: false };
                    };
                    start = next_start;
                    continue;
                };
                let span = guard.span();
                let last = guard.is_last();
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
                    // any more. Every driver exit path cancels the session
                    // first, so a closed queue means the session is over; stop
                    // this worker instead of reading on into a queue nobody
                    // drains. The uncommitted guard re-queues the span on drop,
                    // which is harmless once the session's queue is torn down.
                    return StreamExit::Cancelled;
                }
                // The span reached the write queue: commit so the guard's drop
                // does not re-queue it. A future dropped at the await above
                // instead drops the guard uncommitted, re-queuing the span.
                guard.commit();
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
                // timer — and cancellation — no chance to run on a
                // single-threaded runtime.
                drop(stream);
                let StreamDecision::ClaimAfter { gap, rebuild } = ctx.policy.stream_ended() else {
                    unreachable!("a clean end always claims again");
                };
                if wait_cancellable_any(ctx.worker_shutdown, ctx.session_shutdown, gap).await {
                    return StreamExit::Cancelled;
                }
                // A *clean* end is not a failure of the client, so the puller is
                // kept by the policy (`rebuild == false`): `pull` issues a fresh
                // request anyway. Rebuilding here would cost a new
                // TLS/connection pool per empty body and rotate the local source
                // address for a non-failure. Only the error paths rebuild.
                return StreamExit::Claim { rebuild };
            }
            Err((e, retry_gap)) => {
                let is_irrecoverable = e.is_irrecoverable();
                let _ = ctx.tx.send(Event::PullError(ctx.id, e));
                match ctx.policy.stream_failed(is_irrecoverable, retry_gap) {
                    StreamDecision::ContinueAfter { gap } => {
                        // A recoverable error leaves the stream usable: keep
                        // reading it after the cancellable wait instead of
                        // requesting the range again.
                        if wait_cancellable_any(ctx.worker_shutdown, ctx.session_shutdown, gap)
                            .await
                        {
                            return StreamExit::Cancelled;
                        }
                    }
                    StreamDecision::ClaimAfter { gap, rebuild } => {
                        if wait_cancellable_any(ctx.worker_shutdown, ctx.session_shutdown, gap)
                            .await
                        {
                            return StreamExit::Cancelled;
                        }
                        // Nothing left in this stream: the attempt is abandoned
                        // and (for an irrecoverable error) the puller is rebuilt
                        // so the retry leaves the current client and source IP
                        // behind. This only re-requests the range; it does not
                        // end the session.
                        return StreamExit::Claim { rebuild };
                    }
                }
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
        /// Empty chunks, triggering shutdown while polling chunk `cancel_after`.
        Empty {
            shutdown: ShutdownFlag,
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
                    shutdown,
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
                        shutdown.trigger();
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
        shutdown: &ShutdownFlag,
    ) -> (Mode<DirectPuller, ()>, DirectEvents) {
        let (tx, rx) = mpmc::unbounded_async::<Event<Infallible, ()>>();
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown.clone(),
            clock.clone(),
            Duration::ZERO,
        ));
        let mode = Mode::Sequential(Sequential {
            puller: CatchUnwindDrop::with_cancel(DirectPuller { shape, reads }, control.clone()),
            prefetched: CatchUnwindDrop::with_cancel(None, control.clone()),
            tx,
            tx_push,
            clock,
            control,
            policy: PullPolicy::new(0, Duration::ZERO),
            downloaded: 0,
        });
        (mode, rx)
    }

    #[tokio::test]
    async fn an_always_ready_empty_stream_ends_at_its_own_limit() {
        // An empty chunk is not progress, and a source may legally deliver an
        // endless run of them. The sequential loop no longer polls a
        // shutdown signal (cancellation is the supervisor aborting the pull
        // task, which lands at the empty-chunk branch's `yield_now`); the stream
        // itself ends after `limit` chunks, so the loop must stop there rather
        // than hang. That it ignores the signal is deliberate: `abort` is the
        // cancellation mechanism, and the single-engine test of that lives in
        // `engine::single`.
        let reads = Arc::new(AtomicUsize::new(0));
        let shutdown = ShutdownFlag::new();
        let shape = Shape::Empty {
            shutdown: shutdown.clone(),
            cancel_after: 3,
            limit: 200,
        };
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let (mut mode, _events) = drive_sequential(shape, reads.clone(), tx_push, &shutdown);
        tokio::time::timeout(Duration::from_secs(5), mode.drive())
            .await
            .expect("an empty-chunk loop must end at the stream's own bound");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            201,
            "the loop reads every chunk up to the stream's end (shutdown is not polled)"
        );
        assert!(
            shutdown.is_triggered(),
            "the stream triggered shutdown, and the loop simply did not watch it"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_ready_non_empty_stream_yields_to_other_tasks() {
        // An always-ready non-empty stream plus a push queue with free space
        // makes both awaits in the sequential attempt complete without
        // suspending. The loop must still yield periodically or a sibling task,
        // the session supervisor and a pending `abort()` would never run.
        let reads = Arc::new(AtomicUsize::new(0));
        let shutdown = ShutdownFlag::new();
        let chunks = 1024usize;
        let (tx_push, _rx_push) =
            spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(chunks + 1);
        let (mut mode, _events) =
            drive_sequential(Shape::Data(chunks), reads.clone(), tx_push, &shutdown);

        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let observed = reads.clone();
        tokio::spawn(async move {
            let _ = seen_tx.send(observed.load(Ordering::SeqCst));
        });

        tokio::time::timeout(Duration::from_secs(5), mode.drive())
            .await
            .expect("the bounded stream must finish");
        let seen = seen_rx.await.expect("the sibling task must report");
        assert!(
            seen < chunks,
            "the pull loop never yielded to the runtime: sibling saw {seen} of {chunks} chunks"
        );
    }

    #[tokio::test]
    async fn a_closed_push_queue_stops_the_sequential_pull() {
        // The write driver exits (cancel, panic, or a dropped receiver) and the
        // push queue disconnects. Every later `send` fails, so reading on would
        // pull the rest of the source into a queue nobody drains — and the
        // session's event channel could not close while this task lives.
        let reads = Arc::new(AtomicUsize::new(0));
        let shutdown = ShutdownFlag::new();
        let shape = Shape::Data(1_000);
        let (tx_push, rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        // The driver is gone: close the receiving end before the pull starts.
        drop(rx_push);
        let (mut mode, events) = drive_sequential(shape, reads.clone(), tx_push, &shutdown);
        tokio::time::timeout(Duration::from_secs(5), mode.drive())
            .await
            .expect("a disconnected push queue must end the pull");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the first failed send must stop the pull instead of draining the source"
        );
        assert!(
            !shutdown.is_triggered(),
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
    async fn a_sequential_chunk_that_overflows_downloaded_aborts_instead_of_wrapping() {
        // `Shape::Data` delivers two-byte chunks, so a cursor at `u64::MAX - 1`
        // makes `downloaded + len` overflow: the engine must reject the chunk,
        // abort the session, and leave `downloaded` where it was rather than
        // wrapping in release builds and emitting a backwards progress span.
        let reads = Arc::new(AtomicUsize::new(0));
        let shutdown = ShutdownFlag::new();
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let (mut mode, events) =
            drive_sequential(Shape::Data(1), reads.clone(), tx_push, &shutdown);
        let Mode::Sequential(seq) = &mut mode else {
            unreachable!("drive_sequential builds a sequential mode");
        };
        seq.downloaded = u64::MAX - 1;

        let outcome = tokio::time::timeout(Duration::from_secs(5), mode.attempt())
            .await
            .expect("a rejected overflowing chunk must return promptly");
        assert!(matches!(outcome, Outcome::Done));
        let Mode::Sequential(seq) = &mode else {
            unreachable!("drive_sequential builds a sequential mode");
        };
        assert_eq!(
            seq.downloaded,
            u64::MAX - 1,
            "the overflowing chunk must not advance or wrap the cursor"
        );
        assert!(
            shutdown.is_triggered(),
            "an overflow means the session cannot continue and must abort"
        );
        let mut progress = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Event::PullProgress(_, span) = event {
                progress.push(span);
            }
        }
        assert!(
            progress.is_empty(),
            "no progress span may be announced for a chunk that cannot be placed"
        );
    }

    #[tokio::test]
    async fn an_irrecoverable_stream_error_at_the_attempt_bound_does_not_sleep_the_gap() {
        // One unproductive attempt is already counted against `max = 1`, so
        // this irrecoverable stream error is the attempt that ends the session.
        // It must cancel and return without sleeping the 60 s retry gap first.
        let shutdown = ShutdownFlag::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<FatalStreamError, ()>>();
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown.clone(),
            clock.clone(),
            Duration::ZERO,
        ));
        let mut policy = PullPolicy::new(1, Duration::from_secs(60));
        assert!(
            matches!(policy.request_failed(0, None), PullDecision::Backoff { .. }),
            "seed one tolerated unproductive attempt"
        );
        let mut mode = Mode::Sequential(Sequential {
            puller: CatchUnwindDrop::with_cancel(FailingStreamPuller, control.clone()),
            prefetched: CatchUnwindDrop::with_cancel(None, control.clone()),
            tx,
            tx_push,
            clock,
            control,
            policy,
            downloaded: 0,
        });
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), mode.drive())
            .await
            .expect("the give-up must not sleep the 60 s retry gap");
        assert!(
            shutdown.is_triggered(),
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
        let shutdown = ShutdownFlag::new();
        let (tx, _rx) = mpmc::unbounded_async::<Event<FatalStreamError, ()>>();
        let (tx_push, _rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(4);
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown.clone(),
            clock.clone(),
            Duration::ZERO,
        ));
        let mut mode = Mode::Sequential(Sequential {
            puller: CatchUnwindDrop::with_cancel(FailingStreamPuller, control.clone()),
            prefetched: CatchUnwindDrop::with_cancel(None, control.clone()),
            tx,
            tx_push,
            clock,
            control,
            policy: PullPolicy::new(1, Duration::from_millis(120)),
            downloaded: 0,
        });
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(2), mode.drive())
            .await
            .expect("the tolerated retry must sleep the gap and then give up at the bound");
        let elapsed = started.elapsed();
        assert!(
            shutdown.is_triggered(),
            "the second unproductive attempt cancels the session"
        );
        assert!(
            elapsed >= Duration::from_millis(80),
            "the tolerated irrecoverable error did not sleep the retry gap: {elapsed:?}"
        );
    }
}
