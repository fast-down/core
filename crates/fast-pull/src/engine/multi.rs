//! Multi-threaded concurrent download with work-stealing.

use crate::engine;
use crate::engine::PrefetchedSlot;
use crate::engine::wait::PUSH_POLL;
use crate::engine::write::Received;
use crate::session::assembly::{self, SessionParts};
use crate::session::clock::ProgressClock;
use crate::session::control::{SessionControl, SessionGuard};
use crate::session::panic::{ArmedFuture, CatchUnwindDrop, CompletionGuard};
use crate::session::shutdown::ShutdownFlag;
use crate::{DownloadResult, Event, ProgressEntry, Puller, Pusher, WorkerId};
use bytes::Bytes;
use core::{
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::Duration,
};
use crossfire::{MAsyncTx, MTx, RecvTimeoutError, WeakTx, mpmc, mpsc};
use fast_steal::{ArmedTask, Executor, Handle, TaskQueue};
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::task::JoinSet;

/// Options for a multi-threaded concurrent download.
///
/// Controls chunk splitting, speculation, pull timeouts, and write queue capacity.
///
/// Like [`single::DownloadOptions`](crate::single::DownloadOptions), this struct
/// is **not** `#[non_exhaustive]`, so adding a field is a breaking change for
/// callers that build it literally.
///
/// The initial ranges are carried as a `Vec` in
/// [`download_chunks`](Self::download_chunks); [`download_multi`] moves that
/// list into the work queue when the session starts.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Initial byte ranges to download, each an independent unit of work.
    ///
    /// The ranges are supplied as a `Vec` and moved into the work queue when
    /// the session starts, so their order is the order pending work is handed
    /// out.
    ///
    /// Every range must satisfy `start <= end`; an inverted range (`start >
    /// end`) panics while the session is being built (see [`download_multi`]).
    /// The ranges must also be disjoint: overlapping ones are fetched and written
    /// twice (two workers may hold the same offsets), so a caller that builds
    /// them from inconsistent bookkeeping wastes a whole transfer.
    pub download_chunks: Vec<ProgressEntry>,
    /// Target number of concurrent workers.
    ///
    /// Each worker is one `tokio` task, not an OS thread, and the pool grows to
    /// this many workers only while there is work to hand them: ranges waiting
    /// in the queue are taken first, then the fattest running range is split in
    /// half, and a split is refused once a half would be smaller than
    /// [`min_chunk_size`](Self::min_chunk_size). The value is clamped to at least
    /// `1`. Neither this crate nor `fast-steal` imposes an upper bound, so a
    /// large value with a small `min_chunk_size` really does spawn that many
    /// tasks — callers taking it from untrusted input must bound it themselves.
    pub concurrent: usize,
    /// Delay before retrying a failed pull or push.
    ///
    /// Also paces re-requesting a range whose pull stream ended before it was
    /// complete: [`download_multi`] re-requests the unfinished range, and
    /// [`download_single`](crate::single::download_single) restarts the stream
    /// from byte 0 when an attempt stopped before the furthest byte an earlier
    /// one had reached.
    ///
    /// [`Duration::ZERO`] disables the backoff: a failed pull or push is retried
    /// immediately, as fast as the loop can spin. Combined with a zero
    /// [`stall_timeout`](Self::stall_timeout), which turns the stall timer off, a
    /// puller that fails permanently leaves the session with no terminating
    /// condition, and the unbounded event channel grows at memory speed for as
    /// long as the caller does not drain it. A sink that rejects push after push
    /// without accepting a byte is bounded separately by
    /// [`max_unproductive_pushes`](Self::max_unproductive_pushes): the write
    /// driver tolerates that many consecutive zero-progress pushes (this type
    /// has no `Default`) and gives up on the next, cancels the session and skips
    /// the flush. Setting
    /// it to `0` removes that bound and leaves only
    /// [`stall_timeout`](Self::stall_timeout) or a caller's abort. The final
    /// flush retries are floored at a millisecond, so a zero gap cannot spin
    /// there.
    ///
    /// A nonzero gap constructs a tokio timer when a retry waits, so the
    /// runtime must have a time driver enabled (`enable_time` or `enable_all`).
    /// [`Duration::ZERO`] uses no timer and works on a runtime without a time
    /// driver.
    pub retry_gap: Duration,
    /// Maximum time for one pull attempt to produce its stream, and for each
    /// subsequent wait for the next chunk.
    ///
    /// The request timer starts when the request is issued and includes DNS
    /// resolution, the TCP connect, the TLS handshake and waiting for the
    /// response headers; it ends only once `pull` has returned a stream. It is
    /// per attempt and does not cover the backoff before the retry.
    ///
    /// It is independent of the HTTP layer's `connect_timeout`. If it is shorter
    /// than `connect_timeout`, a connection that is merely slow is cut by this
    /// timeout first. A timeout is **not** followed by
    /// [`retry_gap`](Self::retry_gap): the wait already consumed this budget, and
    /// waiting again would only double the interval. The worker rebuilds the
    /// puller and re-requests the range straight away (`retry_gap` paces request
    /// failures and stream errors, not this stall). That is a valid way to fail
    /// fast, but against a source whose handshake legitimately takes longer than
    /// this value the retry can be cut at the same point forever and the download
    /// never finishes.
    ///
    /// [`Duration::ZERO`] disables the guard: a request then waits indefinitely,
    /// so a source that accepts the connection but never sends a response head
    /// has no upper bound; only [`stall_timeout`](Self::stall_timeout) or
    /// cancellation ends the session.
    ///
    /// A nonzero timeout constructs a tokio timer for every request and chunk
    /// wait, so the runtime must have a time driver enabled (`enable_time` or
    /// `enable_all`); zero works without one.
    pub pull_timeout: Duration,
    /// Capacity of the bounded pull→push queue, counted in **slots**, not bytes.
    ///
    /// A full queue applies backpressure: the workers wait instead of producing
    /// another chunk. The bytes are not bounded by this value — each slot holds
    /// one chunk handed over by the puller, and a chunk may pin the whole buffer
    /// it was sliced from — so the in-flight memory is about
    /// `push_queue_cap × chunk size` (8 KiB frames are tens of MiB, 0.5 MiB ones
    /// can be GiB). The puller decides the chunk size; this crate does not cap
    /// it.
    ///
    /// `0` is treated as `1`. The value is clamped to `1..=1048576` slots, and
    /// the queue **immediately preallocates every slot** (tens of bytes each, so
    /// the maximum is about 64 MiB): a huge value is an upfront allocation, not a
    /// hint.
    pub push_queue_cap: usize,
    /// Give up once the session has made no progress for this long.
    ///
    /// Progress is a pulled chunk, a completed write, or the prefix a failed
    /// write already persisted (a leaf sink also reports every partial write
    /// through its progress listener); errors and new attempts are not progress
    /// by themselves. The window starts when the session's supervisor starts
    /// watching, after initialization completes, so setup time is not counted;
    /// `stall_timeout` still has to exceed the time to first byte (DNS, connect,
    /// TLS), or the first request of every range is killed before it can deliver
    /// anything.
    ///
    /// The stall timer observes this wall-clock window for the whole session,
    /// including a `push` call that is blocked inside the sink: there is no
    /// cancellation point inside the sink, so the call runs to completion, but a
    /// single `push` that outlives the window is judged stalled — even if it
    /// later returns `Ok`, the driver sees the cancelled session on its next
    /// step and abandons it without flushing. Only the final flush is protected
    /// from the stall timer (entering it claims the session and stops the
    /// stall timer), and its own window is consulted only between attempts: a
    /// `flush` that is already executing is waited out and only its result is
    /// judged.
    ///
    /// Retrying a final flush is bounded by the same window, but the window
    /// starts at the first failure after the last beat rather than at the last
    /// progress itself: every beat restarts it, so a flush whose sink reports
    /// the bytes it persists is never cut off; only a flush that reports nothing
    /// is abandoned after `stall_timeout`, reporting [`Event::Stalled`] exactly
    /// like the stall timer does.
    ///
    /// [`Duration::ZERO`] disables the guard. A sink that keeps rejecting whole
    /// pushes still ends the session: the write driver tolerates
    /// [`max_unproductive_pushes`](Self::max_unproductive_pushes) consecutive
    /// pushes that accept no byte (this type has no `Default`) and gives up on
    /// the next, independently of this window. The same counter also bounds a final flush
    /// that keeps failing without moving anything, so disabling this window does
    /// not leave the flush unbounded unless that option is `0` too.
    ///
    /// A nonzero timeout arms the supervisor's stall timer, so the runtime must
    /// have a time driver enabled (`enable_time` or `enable_all`); zero
    /// constructs no timer and needs none. A timeout so large that adding the
    /// remaining window to the current instant overflows `Instant` (for example
    /// `Duration::MAX`) never fires, like a disabled timer.
    pub stall_timeout: Duration,
    /// Minimum size (bytes) of a range handed to a worker when stealing.
    ///
    /// Clamped to at least `1` (`0` means `1`). A range is only split while
    /// `remain / 2 >= min_chunk_size`, so this bounds how many pieces a range can
    /// be cut into — it is a lower bound on the work per request, not the size of
    /// the chunks the puller returns. The live value (see
    /// [`DownloadResult::set_min_chunk_size`](crate::DownloadResult::set_min_chunk_size))
    /// also paces the splits a later pool growth performs.
    pub min_chunk_size: u64,
    /// Maximum number of workers allowed to speculatively share one range.
    ///
    /// A value of `0` or `1` disables speculative sharing: without it, a worker
    /// that cannot split a range (its remainder is too small for
    /// [`min_chunk_size`](Self::min_chunk_size)) finds nothing to steal there.
    pub max_speculative: usize,
    /// Consecutive pushes that accept no byte before the session is cancelled.
    ///
    /// The write driver tolerates this many consecutive zero-progress pushes and
    /// gives up on the next: the token is cancelled, the sink is left unflushed,
    /// the buffered bytes are discarded and [`is_aborted`] reports the truncated
    /// download. This is the same "tolerate N, end on the next" rule as
    /// [`max_unproductive_attempts`](crate::single::DownloadOptions::max_unproductive_attempts),
    /// applied to pushes and final-flush attempts instead of pull attempts. A
    /// push that persists a prefix counts as progress and resets the count, and
    /// so does a write the sink reports through its progress listener.
    ///
    /// This is a new bound, not a preserved one: before the option
    /// existed this engine did not bound rejected pushes at all, so a sink that
    /// rejected everything was retried until
    /// [`stall_timeout`](Self::stall_timeout) or a caller's abort. A caller that
    /// set `max_unproductive_attempts` to tune the sink side must now set this
    /// option instead; `max_unproductive_attempts` bounds only the sequential
    /// path's pull restarts. (This type has no `Default`, so the value has no
    /// default of its own.)
    ///
    /// `0` disables the bound: only [`stall_timeout`](Self::stall_timeout) or a
    /// caller's abort can end a session whose sink rejects everything. The two
    /// are independent — `stall_timeout` measures time since the last progress,
    /// while this counts consecutive rejected pushes regardless of elapsed time.
    ///
    /// [`is_aborted`]: crate::DownloadResult::is_aborted
    pub max_unproductive_pushes: u32,
}

/// Releases the session's prefetched response when the write driver ends, on the
/// panic path too.
///
/// The value is taken out of the slot under the lock and dropped after that lock
/// is released: a user `Drop` (closing a connection) can be slow, and the slot's
/// mutex is shared with workers still taking the value. The driver declares this
/// guard before its own event sender, so on the paths where that sender is the
/// last strong one (a normal end, and a flush panic — both only run after every
/// worker has exited) the channel closes first and a blocking `Drop` cannot hold
/// up a caller's drain. When other senders are still alive the release happens at
/// the same point, but the channel stays open until they exit.
///
/// A user `Drop` that panics is handled by [`CatchUnwindDrop`]: it claims the
/// session's end state through [`SessionControl::abort`](crate::SessionControl::abort)
/// — which moves a `running`/`flushing` session to `aborted` but leaves a session
/// already `stalled` or `completed` in that state — and cancels the root token
/// before the panic is re-raised on a normal path (it escapes this guard and the
/// `spawn_blocking` boundary catches it), while a panic during an existing
/// unwind is swallowed so it cannot abort the process.
struct ReleasePrefetched<T, RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    slot: Arc<Mutex<Option<T>>>,
    control: Arc<SessionControl<RE, WE>>,
}

impl<T, RE, WE> ReleasePrefetched<T, RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    const fn new(slot: Arc<Mutex<Option<T>>>, control: Arc<SessionControl<RE, WE>>) -> Self {
        Self { slot, control }
    }
}

impl<T, RE, WE> Drop for ReleasePrefetched<T, RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn drop(&mut self) {
        // The temporary lock guard is released at the end of this statement;
        // `value` then drops below, outside the lock.
        let value = self.slot.lock().take();
        let Some(value) = value else {
            return;
        };
        // `CatchUnwindDrop` owns the panicking-destructor rules: on a normal
        // panic it calls `SessionControl::abort`, which claims `aborted` only
        // from `running`/`flushing` (a `stalled`/`completed` session keeps its
        // state) and always cancels the root token before the panic is
        // re-raised; a second panic while the thread is already unwinding is
        // swallowed. `abort` is reached through `CancelOnIncompleteDrop`.
        drop(CatchUnwindDrop::with_cancel(value, self.control.clone()));
    }
}

/// Start a multi-threaded concurrent download with work-stealing.
///
/// `prefetched` is a response opened ahead of time. Only a task whose range
/// starts at byte 0 and covers at least one byte can consume it; every other
/// task issues its own request. An unused value is released as soon as the
/// engine can tell no task will consume it — at construction when the list has no
/// `0..` range, otherwise when the session's write driver exits, after every
/// worker has dropped its sender on a normal run, as soon as a cancelled
/// session's driver returns, or while a panicking driver unwinds — instead of
/// pinning its body and connection until the caller drops the last
/// [`DownloadResult`](crate::DownloadResult) handle.
///
/// On a normal end and on a flush panic (the two paths the driver reaches only
/// after every worker has exited) the driver drops its event sender *before* the
/// value, so the channel is already closed — and a caller's drain has been woken
/// — when the value's `Drop` runs. A blocking `Drop` therefore delays only the
/// blocking driver thread, not the drain. When the driver exits with workers
/// still alive (an abort or a push panic), their senders keep the channel open
/// past the release, so the drain ends when the last worker exits rather than
/// when the value is dropped.
///
/// A sink that rejects more than
/// [`max_unproductive_pushes`](DownloadOptions::max_unproductive_pushes)
/// consecutive pushes without accepting a byte ends the driver the same way: the
/// session is cancelled, no flush runs, and the download is reported as
/// incomplete. [`max_unproductive_pushes`](DownloadOptions::max_unproductive_pushes)
/// is what bounds a sink that never recovers when
/// [`retry_gap`](DownloadOptions::retry_gap) and
/// [`stall_timeout`](DownloadOptions::stall_timeout) are both zero; setting the
/// option to `0` removes this bound.
///
/// # Completion
///
/// The session ends when every worker has exited: a worker is done with its
/// range once the cursor reaches the range end, it steals fresh work when the
/// queue still has some, and otherwise leaves. Each worker drops its `tx_push`
/// sender on the way out, so the push driver sees the channel disconnect, breaks
/// out of its receive loop and flushes; the `event_chain` sender lives inside
/// that driver, so draining the receiver is how completion is awaited.
///
/// An ended pull stream (`Ok(None)`) does **not** finish the download — it only
/// ends that pull attempt. The worker waits out
/// [`retry_gap`](DownloadOptions::retry_gap) and re-requests the same range with
/// the cursor where it stopped (re-reading the cursor, since a speculative twin
/// may have advanced it). If the server keeps answering with an empty body, that
/// loop has no attempt limit: no chunk is accepted, so the progress clock never
/// beats and only
/// [`stall_timeout`](DownloadOptions::stall_timeout) can end the session; the
/// backoff merely paces the requests. With [`Duration::ZERO`] there the stall
/// timer is disabled, so the worker re-requests the range forever. A
/// non-empty prefix is different: it advances the shared cursor, so the next
/// request starts after those bytes and the range still completes. This differs
/// from [`download_single`](crate::single::download_single), where `Ok(None)`
/// may end the download and an early end is counted against
/// [`max_unproductive_attempts`](crate::single::DownloadOptions::max_unproductive_attempts).
///
/// A panic in a worker or in the blocking push driver cancels the session
/// instead of letting a truncated download look like a clean one: a dead worker
/// would otherwise just stop advancing its cursor, and the push driver would
/// flush and finish. The same guard covers a worker future that is **dropped
/// without unwinding** (a runtime shutdown drops spawned tasks): the completion
/// guard is armed before the spawn and moved into the future, so it cancels the
/// session when the future is dropped — including before its first poll —
/// unless the worker reached its normal exit. The panicking worker does not
/// hand its unclaimed interval on itself; `fast-steal`'s liveness sweep
/// (`sweep_dead`, run at the top of `steal`/`add`/`set_threads`) reclaims it
/// into `waiting`. Because the
/// panic already cancelled the session, however, no survivor claims it: the
/// reclaim keeps the queue consistent, not the download running. Normal
/// cancellation via `abort()` makes every worker leave its range and the push
/// driver return without flushing, so buffered bytes are discarded and the file
/// is left incomplete. Either ending is observed by
/// draining `event_chain`, because the senders are dropped when the last side
/// exits.
///
/// # Panics
///
/// Must be called from within a tokio runtime: the worker pool, the supervisor
/// and the push driver (`spawn_blocking`) are spawned, and all of those panic
/// outside a runtime. The runtime handle is captured here, so workers a later
/// [`DownloadResult::set_threads`](crate::DownloadResult::set_threads) spawns do
/// not need the calling thread to be inside a runtime.
///
/// A reversed range (`start > end`) in
/// [`download_chunks`](DownloadOptions::download_chunks) panics while the work
/// queue is built, before the sink is touched or any task starts. Zero-width
/// ranges are accepted and simply carry no work.
///
/// Any nonzero timeout or backoff ([`retry_gap`](DownloadOptions::retry_gap),
/// [`pull_timeout`](DownloadOptions::pull_timeout),
/// [`stall_timeout`](DownloadOptions::stall_timeout)) uses `tokio::time`
/// timers when it is used, which require the runtime to have a time driver
/// enabled (`enable_time` or `enable_all`); without one the timer panics (in a
/// worker or the supervisor), and the task's guard aborts the session. Zero
/// values never construct a timer, so the all-zero configuration runs on a
/// runtime without a time driver.
#[allow(clippy::too_many_lines)]
pub fn download_multi<R: Puller, W: Pusher>(
    puller: R,
    prefetched: Option<R::Prefetched>,
    pusher: W,
    options: DownloadOptions,
) -> DownloadResult<TokioExecutor<R, W::Error>, R::Error, W::Error> {
    // Guard the user values through every fallible initialization step before
    // they have a shared session control: a panic would otherwise drop them
    // while unwinding, and a panicking destructor would abort the process.
    let puller = CatchUnwindDrop::new(puller);
    let prefetched = CatchUnwindDrop::new(prefetched);
    let mut pusher = CatchUnwindDrop::new(pusher);
    // Move the ranges out and build the work queue before touching the sink or
    // spawning any task: `TaskQueue::new` asserts every range is not inverted
    // (`start > end`). A panic here must not leave a spawned write driver that
    // would call the user's sink (and, with both bounds disabled, could retry
    // its flush forever while the runtime waits for it on drop).
    let tasks = options.download_chunks;
    // A prefetched response is rooted at byte 0, so only a task starting there
    // with at least one byte to fetch can consume it. Scan the whole list rather
    // than its first entry: ranges are routinely listed out of order, so a later
    // `0..end` may be the one that can use the response. Inspecting must not
    // consume a range; the list is one entry per range, so the extra memory is
    // O(ranges), not O(bytes). Build the work queue first so its reversed-range
    // validation runs before an unusable response is dropped.
    let has_zero_task = tasks
        .iter()
        .any(|range| range.start == 0 && range.start < range.end);
    let task_queue = TaskQueue::new(tasks.into_iter());
    let slot: PrefetchedSlot<R> = Arc::new(Mutex::new(None));
    if has_zero_task {
        *slot.lock() = prefetched.disarm();
    } else {
        // Drop an unusable response now that the ranges are validated, still
        // through the guard so a panic is re-raised on a normal drop and
        // swallowed while another panic is already unwinding.
        drop(prefetched);
    }
    let prefetched = CatchUnwindDrop::new(slot);

    let SessionParts {
        control,
        event_chain,
        shutdown,
        tx,
        clock,
    } = assembly::session_parts::<R::Error, W::Error, W>(&mut pusher, options.stall_timeout);
    // The channel asserts `1 <= capacity <= u32::MAX` (and normalises 0 to 1),
    // but its upper bound is not a sensible option bound: every slot is
    // preallocated here, and `u32::MAX` slots would be about 256 GiB. Clamp to
    // the crate's own limit instead; see `MAX_PUSH_QUEUE_SLOTS`.
    let push_queue_cap = engine::push_queue_slots(options.push_queue_cap);
    let (tx_push, rx_push) =
        mpsc::bounded_async_blocking::<(WorkerId, ProgressEntry, Bytes)>(push_queue_cap);
    let executor_tx = tx.downgrade();
    let puller = CatchUnwindDrop::with_cancel(puller.disarm(), control.clone());
    let prefetched = CatchUnwindDrop::with_cancel(prefetched.disarm(), control.clone());
    let pusher = CatchUnwindDrop::with_cancel(pusher.disarm(), control.clone());
    // Claim `aborted` and cancel the session if a later setup step panics.
    // Declared after `tx_push` so it drops (cancelling) before the queue sender
    // disconnects and could let the write driver enter its flush.
    let mut setup_guard = CompletionGuard::new(control.clone());
    let prefetched_for_driver = Arc::clone(&prefetched);
    let (push_handle, push_thread) = assembly::spawn_write_driver(
        control.clone(),
        tx,
        pusher.disarm(),
        move || match rx_push.recv_timeout(PUSH_POLL) {
            Ok((id, spin, data)) => Received::Item((id, spin, data)),
            Err(RecvTimeoutError::Timeout) => Received::Timeout,
            Err(RecvTimeoutError::Disconnected) => Received::Closed,
        },
        options.retry_gap,
        options.max_unproductive_pushes,
        move |driver_control: &Arc<SessionControl<R::Error, W::Error>>| {
            // Release an unused prefetched response even if the driver panics:
            // the normal return drops this guard at the end. An
            // already-consumed value left the slot, so the take is a no-op
            // then. Built inside the blocking task so an earlier panic (no
            // runtime, a panicking listener) still drops the guarded slot
            // through `CatchUnwindDrop` only.
            ReleasePrefetched::new(prefetched_for_driver, driver_control.clone())
        },
    );

    let min_chunk_size = Arc::new(AtomicU64::new(options.min_chunk_size.max(1)));
    let rt = tokio::runtime::Handle::current();
    let mut workers = JoinSet::new();
    let executor: TokioExecutor<R, W::Error> = TokioExecutor {
        control: control.clone(),
        tx: executor_tx,
        tx_push: tx_push.downgrade(),
        puller,
        prefetched,
        id: AtomicUsize::new(0),
        retry_gap: options.retry_gap,
        pull_timeout: options.pull_timeout,
        clock,
        min_chunk_size: min_chunk_size.clone(),
        max_speculative: options.max_speculative,
        rt,
        workers: Arc::new(parking_lot::Mutex::new({
            // Park the push driver thread on behalf of the supervisor: when
            // `JoinSet` is dropped, `UnparkDriver` wakes the blocking driver
            // even if the supervisor future was already aborted.
            let _ = &mut workers;
            workers
        })),
    };
    let _ = task_queue.set_threads(options.concurrent, options.min_chunk_size, Some(&executor));
    let supervisor = assembly::spawn_supervisor(control.clone(), None, push_handle, push_thread);
    // `workers` is held by both the executor (for `set_threads` growth) and the
    // returned handle. Dropping the last `DownloadResult` clone drops the final
    // `JoinSet`, which aborts every worker future directly — no signal object in
    // the loop. The supervisor is kept alive by the same handle.
    let result = DownloadResult::with_control(
        event_chain,
        Some((executor, task_queue)),
        Some(supervisor),
        shutdown,
        Some(min_chunk_size),
        control,
    );
    setup_guard.complete();
    result
}

/// A [`Handle`] implementation whose cooperative shutdown is a worker-local
/// private [`ShutdownFlag`].
///
/// It carries no worker id: the queue identifies a worker by the `ArmedTask` it
/// owns, and the event `WorkerId` lives on the shared worker state instead.
#[derive(Debug, Clone)]
pub struct TokioHandle {
    shutdown: ShutdownFlag,
}
impl Handle for TokioHandle {
    /// Triggers this worker's private shutdown flag; the worker observes it at
    /// its next `select!`.
    ///
    /// **This stays cooperative, and that is still the preferred path.**
    /// `fast-steal` calls `abort` on a worker that may already have claimed a
    /// span and not yet published it — `run_stream` reaches the end of a shared
    /// range and calls `TaskQueue::cancel_task` *before* it pushes its own last
    /// span, and a shrink can abort a worker in the middle of any span.
    ///
    /// The claim→publish window is now covered by a `ClaimGuard`: `run_stream`
    /// claims through `TaskQueue::claim_guarded` and commits the guard only
    /// after the span reaches the push queue. A hard abort (`JoinSet` drop,
    /// `JoinHandle::abort`, dropping the future) inside that window drops the
    /// guard uncommitted, and its `Drop` re-queues the span, so the bytes are no
    /// longer lost to a permanent hole — another worker claims them again.
    ///
    /// Cooperative cancellation is still preferable: a hard abort also discards
    /// network bytes the worker had pulled but not yet claimed, wasting bandwidth
    /// on a re-download, and it interrupts the worker mid-unit rather than at a
    /// clean boundary. Triggering the private shutdown flag lets the worker
    /// finish publishing the span it holds and stop at the next `select!`.
    fn abort(&mut self) {
        self.shutdown.trigger();
    }
}

/// A built-in [`Executor`] implementation based on tokio tasks.
///
/// Each worker is a `tokio::spawn`-ed task that pulls chunks from the puller,
/// sends them to the write queue, and steals new work via [`TaskQueue`].
///
/// The executor outlives the workers — [`DownloadResult::set_threads`] uses it
/// to grow the pool mid-session — so it must not own anything that keeps a
/// finished session alive. It therefore reaches the session's channels through
/// a [`WeakTx`]: once every worker is gone the upgrade fails
/// and no further worker can be spawned.
pub struct TokioExecutor<R, WE>
where
    R: Puller,
    WE: Send + Unpin + 'static,
{
    tx: WeakTx<mpmc::List<Event<R::Error, WE>>>,
    tx_push: WeakTx<mpsc::Array<(WorkerId, ProgressEntry, Bytes)>>,
    /// Session end-state control, shared with the push driver, supervisor and
    /// [`DownloadResult::abort`]. Its private shutdown signal stops the
    /// blocking write driver, and every worker is additionally owned by
    /// `workers`.
    control: Arc<SessionControl<R::Error, WE>>,
    puller: SessionGuard<R, R::Error, WE>,
    /// The prefetched response, shared with every worker: only the task whose
    /// range starts at byte 0 takes it, and an unused one is released when the
    /// session's write driver exits (see [`download_multi`]).
    prefetched: SessionGuard<PrefetchedSlot<R>, R::Error, WE>,
    retry_gap: Duration,
    pull_timeout: Duration,
    /// Fed by every worker when a chunk is accepted; read by the session's
    /// stall timer through the shared [`SessionControl`].
    clock: Arc<ProgressClock>,
    id: AtomicUsize,
    /// Live lower bound on how finely a worker may split a range when it steals.
    /// Shared with the owning [`DownloadResult`], so
    /// [`set_min_chunk_size`](crate::DownloadResult::set_min_chunk_size) takes
    /// effect on the very next steal instead of only on the next pool growth.
    min_chunk_size: Arc<AtomicU64>,
    max_speculative: usize,
    /// Runtime the session was created on, captured at construction so a worker
    /// spawned later by [`DownloadResult::set_threads`](crate::DownloadResult::set_threads)
    /// does not need the calling thread to be inside a runtime context.
    rt: tokio::runtime::Handle,
    /// The worker futures. Dropping the last `DownloadResult` handle drops the
    /// `Arc<JoinSet>` (the executor itself lives inside that handle), which
    /// aborts every worker future in place.
    workers: Arc<parking_lot::Mutex<JoinSet<()>>>,
}

impl<R, WE> Executor for TokioExecutor<R, WE>
where
    R: Puller,
    WE: Send + Unpin + 'static,
{
    type Handle = TokioHandle;
    fn execute(&self, task: ArmedTask, task_queue: TaskQueue<Self::Handle>) -> Self::Handle {
        let id = self.id.fetch_add(1, Ordering::SeqCst);
        // Worker-local cooperative shutdown, triggered by shrink or a
        // speculative-twin cancel through `TokioHandle::abort`. The session's
        // own shutdown (stall, caller abort, panicking side) is observed in
        // addition to this flag inside the worker loop.
        let shutdown = ShutdownFlag::new();

        let tx: Option<MTx<_>> = self.tx.upgrade();
        let tx_push: Option<MAsyncTx<_>> = self.tx_push.upgrade();
        let (Some(tx), Some(tx_push)) = (tx, tx_push) else {
            // The session's channels are closed (it ended, or was aborted and
            // its workers exited): no worker can be started. Dropping `task`
            // marks this registration dead; the queue can sweep its range back
            // into `waiting`, but no worker remains to claim it. The finished
            // session guard in `DownloadResult::set_threads` keeps growth from
            // claiming ranges into this dead registration in the first place.
            return TokioHandle { shutdown };
        };

        let min_chunk_size = self.min_chunk_size.clone();
        let pull_timeout = self.pull_timeout;
        let retry_gap = self.retry_gap;
        let max_speculative = self.max_speculative;
        let clock = self.clock.clone();
        let worker_shutdown = shutdown.clone();
        // A worker that dies without finishing would otherwise look like one
        // that finished: its cursor stops moving and it drops its queue sender,
        // after which the push driver flushes and can end the session as if the
        // missing range had been downloaded. This covers both an unwind and a
        // future dropped without one (a shutdown runtime).
        //
        // The outer guard is armed before the spawn and owned by `ArmedFuture`,
        // whose field order drops it **before** the future: a worker future
        // dropped **before its first poll** then claims `aborted` and cancels
        // the token before its captured senders go away, without relying on the
        // compiler's capture drop order.
        let completion_guard = CompletionGuard::new(self.control.clone());
        let worker_guard_control = self.control.clone();
        let session_control = self.control.clone();
        let puller = CatchUnwindDrop::with_cancel(R::clone(&self.puller), self.control.clone());
        let prefetched =
            CatchUnwindDrop::with_cancel(Arc::clone(&self.prefetched), self.control.clone());
        // Spawn on the session's runtime handle rather than through the
        // thread-local context: `set_threads` calls this while the caller may be
        // a plain OS thread (a GUI thread, for example), where `tokio::spawn`
        // would panic *after* the queue already took the range out of `waiting`.
        self.workers.lock().spawn_on(
            ArmedFuture::new(completion_guard, async move {
                let mut mode = engine::Mode::Shared(engine::Shared {
                    puller,
                    prefetched,
                    task,
                    task_queue,
                    id,
                    tx,
                    tx_push,
                    clock,
                    shutdown: worker_shutdown,
                    control: session_control,
                    pull_timeout,
                    policy: engine::SharedPullPolicy::new(retry_gap),
                    min_chunk_size,
                    max_speculative,
                    current: 0..0,
                });
                // A body-local guard declared after `mode` claims aborted and
                // triggers shutdown before the mode drops its senders on a
                // panic/unwind after polling; the outer `ArmedFuture` guard
                // covers drops before the first poll and while pending. On a
                // normal exit `complete` makes both drops no-ops.
                let mut completion_guard = CompletionGuard::new(worker_guard_control);
                mode.drive().await;
                completion_guard.complete();
            }),
            &self.rt,
        );
        TokioHandle { shutdown }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_possible_truncation)]
    #![allow(clippy::single_range_in_vec_init)]
    use vec::Vec;

    use super::*;
    use crate::utils::testkit::{FailingSink, FlushPanickingSink, PushPanickingSink};
    use crate::{BufWriterPusher, CacheSeqPusher, PullResult};
    use crate::{
        MemPusher, Merge, ProgressEntry,
        mock::{MockPuller, build_mock_data},
    };
    use futures::{StreamExt, stream};
    use std::vec;
    use tokio::sync::watch;
    use tokio::time::{sleep, timeout};

    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_download() {
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        // Keep only the data handle for the final assertion; the whole `pusher`
        // (whose listener holds a clone of the `event_chain` sender) is moved into
        // the download, so `event_chain` closes once the push thread finishes,
        // terminating the single drain loop below.
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        let mut pull_progress: Vec<ProgressEntry> = Vec::new();
        let mut pull_spans: Vec<ProgressEntry> = Vec::new();
        let mut push_progress: Vec<ProgressEntry> = Vec::new();
        let mut pull_ids = [false; 32];
        while let Ok(e) = result.event_chain().recv().await {
            match e {
                Event::PullProgress(id, p) => {
                    pull_ids[id] = true;
                    pull_spans.push(p.clone());
                    pull_progress.merge_progress(p);
                }
                Event::PushProgress(p) => push_progress.merge_progress(p),
                _ => {}
            }
        }
        assert_eq!(pull_progress, download_chunks);
        // `merge_progress` coalesces overlapping spans, so it cannot show that
        // two workers claimed the same bytes. Check the raw spans instead.
        pull_spans.sort_by_key(|r| (r.start, r.end));
        for pair in pull_spans.windows(2) {
            assert!(
                pair[0].end <= pair[1].start,
                "two workers claimed overlapping spans: {pair:?}"
            );
        }
        assert_eq!(push_progress, download_chunks);
        assert!(pull_ids.iter().any(|x| *x));

        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_zero_concurrent_option_keeps_one_worker() {
        // `concurrent` is clamped to at least one worker; `0` must not mean
        // "spawn nothing" and leave the session waiting forever.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 0,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("concurrent = 0 must still run a worker");
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_download_abort_discards() {
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        // Abort immediately. The push driver must observe the shared flag and break
        // out WITHOUT flushing, letting the event loop end promptly.
        result.abort();
        assert!(result.is_aborted());

        tokio::time::timeout(Duration::from_secs(10), drain(&result))
            .await
            .expect("event loop hung after abort");

        let written = receive.lock().len();
        assert!(
            written <= mock_data.len(),
            "abort must not write beyond the source"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_worker_still_reports_aborted() {
        // `Finished` reports that the worker left its pull loop, not that its
        // range is complete, so it is allowed to appear in a cancelled session
        // (see `Event::Finished`). The invariant a caller relies on is
        // `is_aborted()` after the events are drained: it separates a truncated
        // download from a finished one. Asserting the event's absence instead
        // would only pin which side of the cancel/exit race this test happens to
        // hit. The gate stays closed so the worker parks inside `pull`, where
        // only the cancellation exit can take it out.
        let (gate_tx, gate_rx) = watch::channel(false);
        let data = build_mock_data(128);
        let puller = GatedPuller {
            data: Arc::from(data.as_slice()),
            gate: gate_rx,
            hold: watch::channel(false).1,
        };
        let result = download_multi(
            puller,
            None,
            MemPusher::with_capacity(data.len()),
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 16,
                download_chunks: vec![0..data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );

        let mut puller_started = false;
        // Collected only for the failure message: a `Finished` is allowed here.
        let mut finished = Vec::new();
        timeout(Duration::from_secs(10), async {
            while let Ok(event) = result.event_chain().recv().await {
                match event {
                    Event::Pulling(_) if !puller_started => {
                        puller_started = true;
                        result.abort();
                    }
                    Event::Finished(id) => finished.push(id),
                    _ => {}
                }
            }
        })
        .await
        .expect("the session must end after the abort");
        drop(gate_tx);
        assert!(puller_started, "the worker never reached a pull");
        assert!(
            result.is_aborted(),
            "a cancelled worker must leave the session aborted (finished: {finished:?})"
        );
    }

    // -------------------------------------------------------------------------
    // Strengthened abort coverage.
    //
    // `BufWriterPusher` only forwards buffered bytes to its inner sink on
    // `flush()` (or overflow). This concurrent test wraps `MemPusher` with
    // `CacheSeqPusher<BufWriterPusher<_>>` — the same layering `CacheFilePusher`
    // uses in production — so out-of-order chunks are reordered into a
    // contiguous stream *before* `BufWriterPusher` coalesces them. On abort the
    // un-flushed buffer (CacheSeqPusher's BTreeMap + BufWriterPusher's BytesMut)
    // is discarded, so the inner sink deterministically receives zero bytes (the
    // bare `MemPusher` test's `written <= source` would also pass if a little
    // data leaked out). Layering also removes the old flakiness: without
    // `CacheSeqPusher` the interleaved concurrent writes were all non-contiguous
    // and every piece was flushed straight through, so a slow abort could drain
    // the whole source.
    // -------------------------------------------------------------------------

    /// A [`Puller`] that stalls for `delay` before yielding any data, so a test
    /// can deterministically abort *mid-flight*.
    #[derive(Debug, Clone)]
    struct SlowMockPuller {
        data: Arc<[u8]>,
        delay: Duration,
    }
    impl Puller for SlowMockPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        #[allow(clippy::cast_possible_truncation)]
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            type PullItem = PullResult<Bytes, std::convert::Infallible>;
            let owned: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            let delay = self.delay;
            async move {
                sleep(delay).await;
                let items: Vec<PullItem> = owned
                    .chunks(2)
                    .map(|c| Ok(Bytes::from(c.to_vec())))
                    .collect();
                Ok(stream::iter(items))
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_download_abort_discards_buffered() {
        // 64 KiB source; the slow puller stalls so the test can abort mid-flight.
        let mock_data = build_mock_data(64 * 1024);
        let puller = SlowMockPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(50),
        };
        // Restore the production reordering layer (CacheFilePusher = CacheSeqPusher<BufWriterPusher<...>>):
        // concurrent out-of-order chunks are first reordered into contiguous runs inside CacheSeqPusher's BTreeMap,
        // then fed contiguously to BufWriterPusher (which only coalesces contiguous writes). On abort, the
        // un-flushed buffer (CacheSeqPusher's BTreeMap + BufWriterPusher's BytesMut) is discarded as a whole,
        // so the inner MemPusher receives zero bytes -> written is deterministically == 0.
        // high_watermark is set to source+1 so CacheSeqPusher never proactively evicts and holds everything.
        let inner = MemPusher::with_capacity(mock_data.len());
        let receive = inner.receive.clone();
        let buf = BufWriterPusher::new(inner, mock_data.len() + 1);
        let pusher = CacheSeqPusher::new(buf, mock_data.len() + 1, 0);
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        // Abort as soon as the push driver starts processing (first `Pushing`).
        let mut aborted = false;
        while let Ok(e) = result.event_chain().recv().await {
            if matches!(e, Event::Pushing(_, _)) {
                result.abort();
                assert!(result.is_aborted());
                aborted = true;
                break;
            }
        }
        assert!(aborted, "expected a Pushing event before aborting");

        timeout(Duration::from_secs(10), drain(&result))
            .await
            .expect("event loop hung after abort");

        // Abort on the first `Pushing`, before the driver flushes. Both
        // reordering layers hold every byte un-flushed (high_watermark is
        // source+1, so `CacheSeqPusher` never evicts and `BufWriterPusher`
        // never flushes), so an abort discards them all and the inner sink
        // deterministically receives zero bytes.
        let written = receive.lock().len();
        assert_eq!(
            written,
            0,
            "abort before any flush must discard the buffered bytes (got {written} of {})",
            mock_data.len()
        );
    }

    // -------------------------------------------------------------------------
    // Coverage for the push/flush error-retry paths, the pull and stream error
    // paths, the empty-chunk skip, and the `SlowMockPuller` `None` branch.
    // -------------------------------------------------------------------------

    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    #[derive(Debug)]
    struct FatalErr;
    impl std::fmt::Display for FatalErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("fatal")
        }
    }
    impl std::error::Error for FatalErr {}
    impl crate::PullerError for FatalErr {
        fn is_irrecoverable(&self) -> bool {
            true
        }
    }

    #[derive(Debug)]
    struct RecoverableErr;
    impl std::fmt::Display for RecoverableErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("recoverable")
        }
    }
    impl std::error::Error for RecoverableErr {}
    impl crate::PullerError for RecoverableErr {
        fn is_irrecoverable(&self) -> bool {
            false
        }
    }

    /// In-memory sink that can be told to fail the next `push` or `flush`, or
    /// every `flush`.
    struct FlakySink {
        fail_push: Arc<AtomicBool>,
        fail_flush: Arc<AtomicBool>,
        /// When set, every `flush` fails instead of only the next one.
        always_fail_flush: bool,
        receive: Arc<Mutex<Vec<u8>>>,
        listener: Option<crate::ProgressListener>,
    }
    impl FlakySink {
        fn new() -> Self {
            Self {
                fail_push: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(false)),
                always_fail_flush: false,
                receive: Arc::new(Mutex::new(Vec::new())),
                listener: None,
            }
        }
    }
    impl crate::Pusher for FlakySink {
        type Error = std::io::Error;
        fn set_listener(&mut self, cb: crate::ProgressListener) {
            self.listener = Some(cb);
        }
        fn push(
            &mut self,
            range: &crate::ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            if self.fail_push.swap(false, Ordering::SeqCst) {
                return Err((std::io::Error::other("push"), bytes));
            }
            let mut g = self.receive.lock();
            if range.start as usize == g.len() {
                g.extend_from_slice(&bytes);
            } else {
                if g.len() < range.end as usize {
                    g.resize(range.end as usize, 0);
                }
                g[range.start as usize..range.end as usize].copy_from_slice(&bytes);
            }
            drop(g);
            if let Some(l) = &mut self.listener {
                l(range.clone());
            }
            Ok(())
        }
        fn flush(&mut self) -> Result<(), Self::Error> {
            if self.always_fail_flush || self.fail_flush.swap(false, Ordering::SeqCst) {
                Err(std::io::Error::other("flush"))
            } else {
                Ok(())
            }
        }
    }

    #[derive(Debug, Clone)]
    struct EmptyChunkPuller {
        data: Arc<[u8]>,
    }
    impl crate::Puller for EmptyChunkPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let data = match range {
                Some(r) => &self.data[r.start as usize..r.end as usize],
                None => &self.data,
            };
            let mut items: Vec<crate::PullResult<Bytes, std::convert::Infallible>> =
                vec![Ok(Bytes::new())];
            items.extend(data.chunks(2).map(|c| Ok(Bytes::copy_from_slice(c))));
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    /// A [`Puller`] that ends its first stream cleanly and serves the whole
    /// request on the next attempt, counting how often the engine clones it.
    #[derive(Debug)]
    struct EmptyThenFullPuller {
        data: Arc<[u8]>,
        empty_once: Arc<AtomicBool>,
        clones: Arc<AtomicUsize>,
    }
    impl Clone for EmptyThenFullPuller {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::SeqCst);
            Self {
                data: self.data.clone(),
                empty_once: self.empty_once.clone(),
                clones: self.clones.clone(),
            }
        }
    }
    impl crate::Puller for EmptyThenFullPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let data = match range {
                Some(r) => &self.data[r.start as usize..r.end as usize],
                None => &self.data,
            };
            let items: Vec<crate::PullResult<Bytes, std::convert::Infallible>> =
                if self.empty_once.swap(true, Ordering::SeqCst) {
                    data.chunks(64)
                        .map(|c| Ok(Bytes::copy_from_slice(c)))
                        .collect()
                } else {
                    Vec::new()
                };
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    /// A [`Puller`] whose stream ends immediately without yielding a chunk, the
    /// "server answers every range request with an empty body" shape.
    #[derive(Debug, Clone)]
    struct EmptyStreamPuller;
    impl crate::Puller for EmptyStreamPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            std::future::ready(Ok(stream::empty::<
                crate::PullResult<Bytes, std::convert::Infallible>,
            >()))
        }
    }

    #[derive(Debug, Clone)]
    struct PullErrOncePuller {
        data: Arc<[u8]>,
        failed: Arc<AtomicBool>,
    }
    impl crate::Puller for PullErrOncePuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            if !self.failed.swap(true, Ordering::SeqCst) {
                return std::future::ready(Err((RecoverableErr, Some(Duration::ZERO))));
            }
            let data = match range {
                Some(r) => &self.data[r.start as usize..r.end as usize],
                None => &self.data,
            };
            let items: Vec<crate::PullResult<Bytes, RecoverableErr>> = data
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[derive(Debug, Clone)]
    struct StreamErrOncePuller {
        data: Arc<[u8]>,
        failed: Arc<AtomicBool>,
    }
    impl crate::Puller for StreamErrOncePuller {
        type Error = FatalErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            if !self.failed.swap(true, Ordering::SeqCst) {
                let items: Vec<crate::PullResult<Bytes, FatalErr>> =
                    vec![Err((FatalErr, Some(Duration::ZERO)))];
                return std::future::ready(Ok(stream::iter(items)));
            }
            let data = match range {
                Some(r) => &self.data[r.start as usize..r.end as usize],
                None => &self.data,
            };
            let items: Vec<crate::PullResult<Bytes, FatalErr>> = data
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    /// Like [`StreamErrOncePuller`] but yields a *recoverable* stream error first,
    /// so the `is_irrecoverable == false` fall-through is exercised.
    #[derive(Debug, Clone)]
    struct RecoverableStreamErrOncePuller {
        data: Arc<[u8]>,
        failed: Arc<AtomicBool>,
    }
    impl crate::Puller for RecoverableStreamErrOncePuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            if !self.failed.swap(true, Ordering::SeqCst) {
                let items: Vec<crate::PullResult<Bytes, RecoverableErr>> =
                    vec![Err((RecoverableErr, Some(Duration::ZERO)))];
                return std::future::ready(Ok(stream::iter(items)));
            }
            let data = match range {
                Some(r) => &self.data[r.start as usize..r.end as usize],
                None => &self.data,
            };
            let items: Vec<crate::PullResult<Bytes, RecoverableErr>> = data
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    async fn drain<R, WE>(result: &DownloadResult<TokioExecutor<R, WE>, R::Error, WE>)
    where
        R: crate::Puller,
        WE: Send + Unpin + 'static,
    {
        while result.event_chain().recv().await.is_ok() {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_push_error_retries() {
        // A failing inner push is retried after `Waiter::park`.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_push.store(true, Ordering::SeqCst);
        let receive = sink.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            sink,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_a_dead_sink_ends_the_session() {
        // A sink that rejects every chunk is ended by the write driver's
        // configured zero-progress bound. With a zero retry gap and the stall
        // stall timer off it is the only terminating condition, and the session
        // must end aborted after a bounded number of `PushError`s, without a
        // flush.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_multi(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let mut push_errors = 0usize;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::PushError(..)) {
                    push_errors += 1;
                }
            }
        })
        .await
        .expect("a sink that accepts nothing must not keep the session alive");
        assert_eq!(
            push_errors, 4,
            "the configured bound tolerates three zero-progress pushes and gives up on the fourth"
        );
        assert!(
            result.is_aborted(),
            "giving up on the sink must end as an aborted download"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_max_unproductive_pushes_of_one_ends_on_the_second_rejection() {
        // `N` tolerates N zero-progress pushes and ends on the N+1-th: `1` must
        // therefore produce exactly two `PushError`s and no `Finished`.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_multi(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 1,
            },
        );
        let mut push_errors = 0usize;
        let mut finished = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                match event {
                    Event::PushError(..) => push_errors += 1,
                    Event::Finished(_) => finished = true,
                    _ => {}
                }
            }
        })
        .await
        .expect("`1` must end the session after the second rejection");
        assert_eq!(
            push_errors, 2,
            "`1` tolerates one zero-progress push and gives up on the second"
        );
        assert!(!finished, "the pull side must not report a clean finish");
        assert!(result.is_aborted(), "the aborted session is observable");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_max_unproductive_pushes_of_zero_does_not_end_a_dead_sink() {
        // `0` disables the bound. With a non-zero retry gap the test aborts the
        // session after observing more pushes than the configured bound would
        // allow, so a regression that treated `0` as three could never reach it.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_multi(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::from_millis(1),
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 0,
            },
        );
        let mut push_errors = 0usize;
        let mut aborted_by_test = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::PushError(..)) {
                    push_errors += 1;
                    if push_errors >= 5 && !aborted_by_test {
                        aborted_by_test = true;
                        result.abort();
                    }
                }
            }
        })
        .await
        .expect("with the bound off only the test's abort ends the session");
        assert!(
            aborted_by_test && push_errors >= 5,
            "`0` must not impose any bound, saw {push_errors} pushes"
        );
        assert!(result.is_aborted(), "the test's abort ended the session");
    }

    /// Rejects every push with an `InvalidInput` that it declares permanent.
    struct PermanentFailSink;

    impl crate::Pusher for PermanentFailSink {
        type Error = std::io::Error;

        fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Err((
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "range the sink can never accept",
                ),
                bytes,
            ))
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            panic!("a permanent push error must end the session without a flush");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_permanent_error_ends_multi_despite_a_large_bound() {
        // The zero-progress bound is a fallback for unclassified errors; a sink
        // that says the error is permanent must end the session on the first
        // failure even when `max_unproductive_pushes` is large.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_multi(
            puller,
            None,
            PermanentFailSink,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 1_000,
            },
        );
        let mut push_errors = 0usize;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::PushError(..)) {
                    push_errors += 1;
                }
            }
        })
        .await
        .expect("a permanent error must end the session promptly");
        assert_eq!(push_errors, 1, "the permanent error must not be retried");
        assert!(result.is_aborted());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_empty_remainder_is_treated_as_written() {
        // A sink may report the whole chunk as accepted with an empty remainder
        // while keeping it for its next flush. The engine counts that chunk as
        // written and must not call the sink again with a zero-width range.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = crate::utils::testkit::EmptyRemainderSink::new();
        let ranges = sink.ranges.clone();
        let receive = sink.data.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            sink,
            DownloadOptions {
                concurrent: 4,
                retry_gap: Duration::ZERO,
                push_queue_cap: 64,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let mut push_errors = 0;
        timeout(Duration::from_secs(10), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::PushError(..)) {
                    push_errors += 1;
                }
            }
        })
        .await
        .expect("the session must end");
        assert_eq!(push_errors, 1, "only the first push reports the failure");
        let ranges = ranges.lock().unwrap();
        assert!(
            ranges.iter().all(|r| r.start < r.end),
            "a zero-width retry must not reach the sink: {ranges:?}"
        );
        drop(ranges);
        assert_eq!(&**receive.lock().unwrap(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_flush_error_retries() {
        // A failing inner flush is retried after `Waiter::park`.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_flush.store(true, Ordering::SeqCst);
        let receive = sink.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            sink,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_pull_error_retries() {
        // a `pull` error (recoverable) is retried.
        let mock_data = build_mock_data(3 * 1024);
        let puller = PullErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_empty_chunk_is_skipped() {
        // an empty chunk yielded by the stream is skipped without error.
        let mock_data = build_mock_data(3 * 1024);
        let puller = EmptyChunkPuller {
            data: Arc::from(mock_data.as_slice()),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_empty_stream_backs_off_before_retrying() {
        // An empty body must not turn into a request loop at round-trip speed:
        // with a 20 ms gap and a 100 ms stall window the worker gets a handful of
        // attempts rather than thousands, and the stall timer still ends the
        // session because no chunk is ever accepted.
        let pusher = MemPusher::with_capacity(0);
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..1024u64];
        let result = download_multi(
            EmptyStreamPuller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_millis(20),
                push_queue_cap: 16,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_millis(100),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let mut pulls = 0usize;
        let started = std::time::Instant::now();
        timeout(Duration::from_secs(10), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Pulling(_)) {
                    pulls += 1;
                }
            }
        })
        .await
        .expect("the stall timer must end a session that never accepts a chunk");
        let elapsed = started.elapsed();
        assert!(
            result.is_aborted(),
            "a session that never made progress must end as aborted"
        );
        // Bound the count by the wall time the session actually lasted rather
        // than by the nominal 100 ms window: a scheduler hiccup makes the
        // stall timer notice late and lets a correct backoff fit more attempts in.
        // Without any backoff the loop runs at request round-trip speed, which
        // is orders of magnitude above one attempt per `retry_gap`.
        let ceiling = 2 + elapsed.as_millis() as usize / 20 + 2;
        assert!(
            pulls >= 1 && pulls <= ceiling,
            "an ended stream must be re-requested after the backoff, not at once \
             ({pulls} attempts in {elapsed:?})"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_stream_error_irrecoverable_retries() {
        // a stream error whose `is_irrecoverable` is true triggers a
        // `continue 'task` and a re-pull, which then succeeds.
        let mock_data = build_mock_data(3 * 1024);
        let puller = StreamErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_stream_error_recoverable_retries() {
        // a stream error whose `is_irrecoverable` is false does NOT
        // `continue 'task`; instead it falls through and retries the pull,
        // which then succeeds.
        let mock_data = build_mock_data(3 * 1024);
        let puller = RecoverableStreamErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn puller_and_error_coverage() {
        // Exercise `Display` for the test error types and the `None` arm of each
        // test puller's `match range`.
        assert_eq!(format!("{FatalErr}"), "fatal");
        assert_eq!(format!("{RecoverableErr}"), "recoverable");

        let mut empty = EmptyChunkPuller {
            data: Arc::from(b"abcdef".as_slice()),
        };
        let _ = empty.pull(Some(&(0..2u64)), None).await;
        let _ = empty.pull(None, None).await;

        let mut pull_err = PullErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = pull_err.pull(Some(&(0..2u64)), None).await; // first call errors, sets `failed`
        let _ = pull_err.pull(None, None).await; // success path, `None` arm

        let mut stream_err = StreamErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = stream_err.pull(Some(&(0..2u64)), None).await;
        let _ = stream_err.pull(None, None).await;

        let mut rec_stream_err = RecoverableStreamErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = rec_stream_err.pull(Some(&(0..2u64)), None).await; // first: `Some` arm + error
        let _ = rec_stream_err.pull(Some(&(0..2u64)), None).await; // not-first: `Some` arm
        let _ = rec_stream_err.pull(None, None).await; // `None` arm
    }

    #[tokio::test]
    async fn test_slow_mock_puller_none_range() {
        // the `None` branch of `SlowMockPuller::pull` (only the `Some`
        // branch is exercised by the concurrent download path).
        let mut p = SlowMockPuller {
            data: Arc::from(b"hello world".as_slice()),
            delay: Duration::ZERO,
        };
        assert!(p.pull(None, None).await.is_ok());
        let mut p2 = SlowMockPuller {
            data: Arc::from(b"hello world".as_slice()),
            delay: Duration::ZERO,
        };
        assert!(p2.pull(Some(&(0..5)), None).await.is_ok());
    }

    /// A [`Puller`] that yields one chunk on its *first* pull, then a stream that
    /// never completes — forcing the worker's `pull_timeout` branch
    /// to fire. The *second* pull returns the remaining range, so the download
    /// recovers by re-pulling instead of hanging.
    #[derive(Debug, Clone)]
    struct TimeoutOncePuller {
        data: Arc<[u8]>,
        first: Arc<AtomicBool>,
    }
    impl crate::Puller for TimeoutOncePuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let is_first = !self.first.swap(true, Ordering::SeqCst);
            let data: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            async move {
                if is_first {
                    // Yield one chunk, then a stream that never completes, so the
                    // worker's `pull_timeout` branch fires and the
                    // worker re-pulls the remaining range.
                    let head = data.get(..2).unwrap_or(&data);
                    let items = vec![Ok(Bytes::copy_from_slice(head))];
                    let pending =
                        stream::pending::<crate::PullResult<Bytes, std::convert::Infallible>>();
                    Ok(stream::iter(items).chain(pending))
                } else {
                    // Subsequent pulls return the full remaining range; the trailing
                    // `pending` is never polled because the worker exits the read
                    // loop on `start >= end` before reaching it.
                    let items: Vec<crate::PullResult<Bytes, std::convert::Infallible>> = data
                        .chunks(2)
                        .map(|c| Ok(Bytes::copy_from_slice(c)))
                        .collect();
                    let pending =
                        stream::pending::<crate::PullResult<Bytes, std::convert::Infallible>>();
                    Ok(stream::iter(items).chain(pending))
                }
            }
        }
    }

    /// A [`Puller`] whose first `pull` never resolves, modelling a server that
    /// accepts the connection but never sends a response head. Later pulls serve
    /// the data, so the worker recovers instead of parking forever.
    #[derive(Debug, Clone)]
    struct HeadStallOncePuller {
        data: Arc<[u8]>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl crate::Puller for HeadStallOncePuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let data: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            async move {
                type Item = crate::PullResult<Bytes, std::convert::Infallible>;
                if call == 0 {
                    std::future::pending::<crate::PullResult<_, std::convert::Infallible>>().await
                } else {
                    let items: Vec<Item> = data
                        .chunks(2)
                        .map(|c| Ok(Bytes::copy_from_slice(c)))
                        .collect();
                    Ok(Box::pin(stream::iter(items))
                        as std::pin::Pin<
                            Box<dyn futures::Stream<Item = Item> + Send>,
                        >)
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_pull_timeout_covers_the_request() {
        // A `pull` that never resolves (the response head never arrives) must be
        // abandoned after `pull_timeout` and retried; a single worker leaves nothing
        // else able to make progress.
        let mock_data = build_mock_data(2 * 1024);
        let puller = HeadStallOncePuller {
            data: Arc::from(mock_data.as_slice()),
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_millis(50),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(10), drain(&result))
            .await
            .expect("download must not hang when the response head never arrives");
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_pull_error_also_rebuilds_the_puller() {
        // A failed pull is retried like a stalled one: the puller is rebuilt, not
        // reused. The failure flag is shared, so only the first attempt errors and
        // every clone serves the data. Reaching the full payload therefore proves the
        // retry ran on a rebuilt puller.
        #[derive(Debug)]
        struct CloneCountingPuller {
            data: Arc<[u8]>,
            failed: Arc<AtomicBool>,
            clones: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Clone for CloneCountingPuller {
            fn clone(&self) -> Self {
                self.clones.fetch_add(1, Ordering::SeqCst);
                Self {
                    data: self.data.clone(),
                    failed: self.failed.clone(),
                    clones: self.clones.clone(),
                }
            }
        }
        impl crate::Puller for CloneCountingPuller {
            type Error = RecoverableErr;
            type Prefetched = ();
            fn pull(
                &mut self,
                range: Option<&crate::ProgressEntry>,
                _prefetched: Option<Self::Prefetched>,
            ) -> impl Future<
                Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
            > + Send {
                if !self.failed.swap(true, Ordering::SeqCst) {
                    return std::future::ready(Err((RecoverableErr, Some(Duration::ZERO))));
                }
                let data: Vec<u8> = match range {
                    Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                    None => self.data.to_vec(),
                };
                let items: Vec<crate::PullResult<Bytes, RecoverableErr>> = data
                    .chunks(2)
                    .map(|c| Ok(Bytes::copy_from_slice(c)))
                    .collect();
                std::future::ready(Ok(stream::iter(items)))
            }
        }

        let mock_data = build_mock_data(2 * 1024);
        let clones = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let puller = CloneCountingPuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
            clones: clones.clone(),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
        // `execute` clones the puller once for its own worker, so a single retry
        // raises the count to 2. Asserting on that offset keeps the test from
        // passing on the initial clone alone.
        assert!(
            clones.load(Ordering::SeqCst) >= 2,
            "retrying a failed pull must rebuild the puller instead of reusing it \
             (one clone belongs to `execute`, the second to the retry)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_clean_end_keeps_the_puller_instead_of_rebuilding_it() {
        // A clean end is not a client failure, and `pull` issues a fresh request
        // anyway. Rebuilding the puller here would create a new HTTP client (TLS,
        // connection pool, local source address) per empty response, so only the
        // error paths may clone it.
        let mock_data = build_mock_data(1024);
        let clones = Arc::new(AtomicUsize::new(0));
        let puller = EmptyThenFullPuller {
            data: Arc::from(mock_data.as_slice()),
            empty_once: Arc::new(AtomicBool::new(false)),
            clones: clones.clone(),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_millis(1),
                push_queue_cap: 16,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
        assert_eq!(
            clones.load(Ordering::SeqCst),
            1,
            "one clone is the worker's own copy; a clean end must not add a rebuild"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_pull_timeout_recovers_by_repulling() {
        // a stalled stream (first pull yields one chunk then hangs)
        // must trigger `PullTimeout`, drop the stream, and re-pull the remaining
        // range — the download still completes with the full payload.
        let mock_data = build_mock_data(3 * 1024);
        let puller = TimeoutOncePuller {
            data: Arc::from(mock_data.as_slice()),
            first: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_millis(50),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        drain(&result).await;
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_multi_zero_pull_timeout_disables_the_timeout() {
        // `pull_timeout = ZERO` must disable the guard rather than arming an
        // always-ready `sleep(ZERO)`. The stream here is not ready on the first
        // poll, so an armed zero timeout wins the `select!` and re-requests the
        // same range instead of waiting for it.
        let mock_data = build_mock_data(3 * 1024);
        let puller = SlowStreamPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(2),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 4,
                retry_gap: Duration::from_millis(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::ZERO,
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1024,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let mut timeouts = 0;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::PullTimeout(_)) {
                    timeouts += 1;
                }
            }
        })
        .await
        .expect("a disabled pull timeout must not stall the session");
        assert_eq!(timeouts, 0, "a disabled timeout must not fire");
        assert_eq!(&**receive.lock(), mock_data);
    }

    /// A [`Puller`] whose chunks arrive only after `delay`, so an armed zero
    /// `pull_timeout` would always win the worker's `select!`.
    #[derive(Debug, Clone)]
    struct SlowStreamPuller {
        data: Arc<[u8]>,
        delay: Duration,
    }
    impl crate::Puller for SlowStreamPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            type Item = crate::PullResult<Bytes, std::convert::Infallible>;
            #[allow(clippy::cast_possible_truncation)]
            let data: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            let delay = self.delay;
            async move {
                let chunks: Vec<Bytes> = data.chunks(1024).map(Bytes::copy_from_slice).collect();
                let stream = stream::iter(chunks).then(move |chunk| async move {
                    sleep(delay).await;
                    Ok::<_, (std::convert::Infallible, Option<Duration>)>(chunk)
                });
                Ok(Box::pin(stream)
                    as std::pin::Pin<
                        Box<dyn futures::Stream<Item = Item> + Send>,
                    >)
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_concurrent_download_empty_chunks() {
        // Degenerate input: an empty `download_chunks` list must not hang or panic.
        // With no work queued, `set_threads` spawns zero workers and the event loop
        // ends once the push worker sees the closed channel.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: Vec::new(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(10), drain(&result))
            .await
            .expect("event loop hung on empty chunks");
        assert_eq!(receive.lock().len(), 0);
    }

    /// A [`Puller`] that holds every `pull` until the test opens the gate, then
    /// parks the one originally-second chunk (`64..128`) until released. With a
    /// two-chunk pool this keeps that chunk's worker in flight while the first
    /// chunk's worker finishes and steals, and any extra worker a buggy steal
    /// spawns for a *sub-range* runs to completion instead of dead-locking.
    #[derive(Clone)]
    struct GatedPuller {
        data: Arc<[u8]>,
        /// Closed until the test has set the live granularity.
        gate: watch::Receiver<bool>,
        /// Closed until the first worker's steal outcome is fixed.
        hold: watch::Receiver<bool>,
    }

    impl crate::Puller for GatedPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let bytes: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            // Only the originally-second chunk is held; a stolen sub-range of it
            // proceeds, so a buggy split is observable rather than dead-locking.
            let slow = range.is_some_and(|r| *r == (64..128u64));
            let mut gate = self.gate.clone();
            let mut hold = self.hold.clone();
            async move {
                loop {
                    if *gate.borrow_and_update() {
                        break;
                    }
                    if gate.changed().await.is_err() {
                        break;
                    }
                }
                if slow {
                    loop {
                        if *hold.borrow_and_update() {
                            break;
                        }
                        if hold.changed().await.is_err() {
                            break;
                        }
                    }
                }
                let items: Vec<crate::PullResult<Bytes, std::convert::Infallible>> =
                    vec![Ok(Bytes::from(bytes))];
                Ok(stream::iter(items))
            }
        }
    }

    /// Drive the two-chunk steal probe with the live granularity set to `v`
    /// *before* the workers are released, and return the pull spans observed,
    /// sorted by start. Asserts the reassembled bytes are intact.
    ///
    /// Worker 0 owns `0..64` and finishes first; worker 1 owns `64..128` and is
    /// held until worker 0 exits, so the only question is whether worker 0's
    /// steal halves worker 1's 64-byte remainder (needs `remain >= 2 * v`).
    /// `v = 0` is clamped to `1`.
    async fn steal_granularity_probe(v: u64) -> Vec<ProgressEntry> {
        let mock_data = build_mock_data(128);
        let data: Arc<[u8]> = Arc::from(mock_data.as_slice());
        let (gate_tx, gate_rx) = watch::channel(false);
        let (hold_tx, hold_rx) = watch::channel(false);
        let puller = GatedPuller {
            data,
            gate: gate_rx,
            hold: hold_rx,
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = [0..64u64, 64..128u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: download_chunks.to_vec(),
                pull_timeout: Duration::from_secs(10),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );

        // Both workers are parked on the gate; the live granularity must be set
        // before they run, so the steal sees `v` rather than the build value.
        result.set_min_chunk_size(v);
        gate_tx.send(true).expect("open gate");

        let mut ranges: Vec<ProgressEntry> = Vec::new();
        let mut released = false;
        let drained = timeout(Duration::from_secs(10), async {
            while let Ok(event) = result.event_chain().recv().await {
                if let Event::PullProgress(_, range) = &event {
                    ranges.push(range.clone());
                }
                // The steal outcome is fixed once worker 0 exits.
                if matches!(event, Event::Finished(0)) && !released {
                    released = true;
                    let _ = hold_tx.send(true);
                }
            }
        })
        .await;
        assert!(drained.is_ok(), "the download hung for v={v}");
        assert_eq!(&**receive.lock(), mock_data, "bytes corrupted for v={v}");
        ranges.sort_by_key(|r| r.start);
        ranges
    }

    /// `2 * 32 == 64`, so the finishing worker may halve the peer's 64-byte
    /// remainder exactly once; the peer's remainder is then below the threshold,
    /// so it cannot be halved again. Pins the boundary deterministically.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_min_chunk_size_at_half_allows_one_split() {
        assert_eq!(
            steal_granularity_probe(32).await,
            vec![0..64u64, 64..96, 96..128]
        );
    }

    /// One byte above half blocks the split (`2 * 33 > 64`), so the remainder is
    /// pulled whole. Distinguishes the live value from the build value (1).
    #[tokio::test(flavor = "multi_thread")]
    async fn set_min_chunk_size_just_above_half_blocks_split() {
        assert_eq!(steal_granularity_probe(33).await, vec![0..64u64, 64..128]);
    }

    /// A granularity larger than the remainder blocks any split.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_min_chunk_size_above_remainder_blocks_split() {
        assert_eq!(steal_granularity_probe(65).await, vec![0..64u64, 64..128]);
    }

    /// `set_min_chunk_size(0)` is clamped internally: the download must complete
    /// with intact bytes (the probe asserts that) and every pull span must be
    /// non-empty, rather than the clamp being skipped and a zero-width split
    /// being handed out.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_min_chunk_size_zero_is_clamped() {
        let spans = steal_granularity_probe(0).await;
        assert!(
            spans.iter().all(|r| r.start < r.end),
            "a zero minimum must not yield empty ranges: {spans:?}"
        );
        assert_eq!(spans.first().map(|r| r.start), Some(0));
        assert_eq!(spans.last().map(|r| r.end), Some(128));
    }

    /// A puller that answers every request with a body that never yields, so no
    /// `PullProgress` can ever arrive.
    #[derive(Debug, Clone)]
    struct AlwaysStallPuller;
    impl crate::Puller for AlwaysStallPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            std::future::ready(Ok(
                stream::pending::<crate::PullResult<Bytes, Self::Error>>(),
            ))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stall_timeout_ends_a_session_that_never_produces_bytes() {
        // Retries alone never end a dead source: every attempt times out and is
        // retried. The stall timer must cancel the session and report it.
        let result = download_multi(
            AlwaysStallPuller,
            None,
            MemPusher::with_capacity(0),
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: vec![0..1024u64],
                pull_timeout: Duration::from_millis(50),
                stall_timeout: Duration::from_millis(100),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let mut stalled = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Stalled(_)) {
                    stalled = true;
                }
            }
        })
        .await
        .expect("a source that never yields must end after the stall timeout");
        assert!(stalled, "the session must report Event::Stalled");
    }

    /// A sink that panics on its first write, killing the push thread.
    struct PanickingSink;

    impl Pusher for PanickingSink {
        type Error = std::convert::Infallible;

        fn push(
            &mut self,
            _range: &crate::ProgressEntry,
            _bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            panic!("sink panic");
        }
    }

    /// Yields one chunk, then a stream that never resolves: the workers stay
    /// blocked in `try_next` after the push driver dies.
    #[derive(Clone)]
    struct OneChunkThenStallPuller;

    impl crate::Puller for OneChunkThenStallPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            type Item = crate::PullResult<Bytes, std::convert::Infallible>;
            let items: Vec<Item> = vec![Ok(Bytes::from_static(b"x"))];
            std::future::ready(Ok(stream::iter(items).chain(stream::pending::<Item>())))
        }
    }

    /// The push driver is the only writer, so its death must end the session.
    /// Without cancelling, the workers keep pulling into a closed channel and
    /// drop every chunk: the whole file is transferred for nothing and the
    /// session keeps "running" until the last byte arrives.
    #[tokio::test(flavor = "multi_thread")]
    async fn push_driver_panic_stops_the_workers() {
        let result = download_multi(
            OneChunkThenStallPuller,
            None,
            PanickingSink,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..1024u64],
                pull_timeout: Duration::from_secs(60),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a panicking push driver must not keep the workers alive");
        assert!(
            result.is_aborted(),
            "a dead writer must report the session as aborted, not merely unfinished"
        );
    }

    /// A puller whose request panics instead of returning a stream.
    #[derive(Clone)]
    struct PanickingPuller;

    impl crate::Puller for PanickingPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        async fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error> {
            // A real `.await` makes this a genuine `async fn`; the pull itself
            // panics on its first poll, which is what the test is about.
            std::future::ready(()).await;
            panic!("pull panic");
            // Unreachable: it only pins the opaque stream type.
            #[allow(unreachable_code)]
            {
                Ok::<_, (Self::Error, Option<Duration>)>(stream::empty())
            }
        }
    }

    /// A panicking worker must abort the session: otherwise its cursor simply
    /// stops advancing, the worker drops its queue sender, and the run can end as
    /// if the missing range had been downloaded.
    #[tokio::test(flavor = "multi_thread")]
    async fn worker_panic_aborts_the_session() {
        let result = download_multi(
            PanickingPuller,
            None,
            MemPusher::with_capacity(1024),
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..1024u64],
                // Neither a pull timeout nor the stall timer may be what ends
                // the session; only the panic detection can.
                pull_timeout: Duration::ZERO,
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a panicking worker must not keep the session alive");
        assert!(
            result.is_aborted(),
            "a panicking pull must report the session as aborted, not completed"
        );
    }

    /// A puller that records whether a pull received the prefetched value, and a
    /// prefetched value that records when the engine (or the pull) drops it.
    #[derive(Clone)]
    struct PrefetchProbe {
        inner: MockPuller,
        received: Arc<AtomicBool>,
    }

    struct ProbePrefetch(Arc<AtomicBool>);

    impl Drop for ProbePrefetch {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl crate::Puller for PrefetchProbe {
        type Error = std::convert::Infallible;
        type Prefetched = ProbePrefetch;
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            prefetched: Option<Self::Prefetched>,
        ) -> impl std::future::Future<
            Output = PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            if prefetched.is_some() {
                self.received.store(true, Ordering::SeqCst);
            }
            drop(prefetched);
            self.inner.pull(range, None)
        }
    }

    /// Run a session over `chunks`, returning `(received, dropped)`: whether a
    /// pull got the prefetched value and whether it was eventually dropped.
    async fn run_prefetch_probe(
        chunks: &[ProgressEntry],
        len: usize,
        check_early: bool,
    ) -> (bool, bool) {
        let data = build_mock_data(len);
        let received = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let puller = PrefetchProbe {
            inner: MockPuller::new(&data),
            received: received.clone(),
        };
        let pusher = MemPusher::with_capacity(len);
        let result = download_multi(
            puller,
            Some(ProbePrefetch(dropped.clone())),
            pusher,
            DownloadOptions {
                concurrent: 2,
                retry_gap: Duration::ZERO,
                push_queue_cap: 64,
                download_chunks: chunks.to_vec(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        if check_early {
            assert!(
                dropped.load(Ordering::SeqCst),
                "the unusable prefetch must be released before any worker starts"
            );
        }
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("the session must end");
        // The driver releases an unconsumed value when the session ends, so
        // read the flag before dropping the handle: the release no longer
        // waits for the last `DownloadResult` clone.
        let dropped = dropped.load(Ordering::SeqCst);
        drop(result);
        (received.load(Ordering::SeqCst), dropped)
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn a_task_list_starting_later_drops_the_prefetched_response() {
        // No task starts at 0, so no pull can consume the prefetched response;
        // the engine must drop it at the end instead of keeping it in a slot.
        let (received, dropped) = run_prefetch_probe(&[100..200], 256, false).await;
        assert!(!received, "no 0-start task may receive the response");
        assert!(dropped, "the unused response must be dropped");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn a_task_list_starting_at_zero_consumes_the_prefetched_response() {
        let (received, dropped) = run_prefetch_probe(&[0..200], 256, false).await;
        assert!(received, "the 0-start task must receive the response");
        assert!(dropped, "the consumed response must be dropped after use");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn a_later_starting_task_list_drops_the_prefetch_up_front() {
        // No task starts at 0, so no pull can consume the response. The engine
        // sees that before spawning anyone and releases it then, instead of
        // pinning its unread body and connection until the session ends.
        let (received, dropped) = run_prefetch_probe(&[100..200], 256, true).await;
        assert!(!received, "no 0-start task may receive the response");
        assert!(dropped, "the unused response must be dropped");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn an_out_of_order_task_list_keeps_the_prefetched_response() {
        // The first task starts at 100, but the second one starts at 0 and can
        // consume the response. Deciding from the first entry alone (the old
        // behaviour) dropped the response before any worker could use it.
        let (received, dropped) = run_prefetch_probe(&[100..200, 0..100], 200, false).await;
        assert!(
            received,
            "the later 0-start task must receive the prefetched response"
        );
        assert!(dropped, "the consumed response must be dropped after use");
    }

    /// An unconsumed prefetch must be released when the session ends, not when
    /// the caller drops the handle: the executor remains alive inside every
    /// `DownloadResult` clone for as long as one exists. The release is the
    /// write driver's final act — its event sender drops first — so the test
    /// waits for it after the channel closes.
    #[tokio::test]
    async fn an_unconsumed_prefetch_is_released_at_session_end() {
        // A current-thread runtime on purpose: nothing polls a worker between
        // building the session and the abort below, so the value stays in its
        // slot and only the write driver's exit can release it.
        let data = build_mock_data(256);
        let received = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let puller = PrefetchProbe {
            inner: MockPuller::new(&data),
            received: received.clone(),
        };
        let result = download_multi(
            puller,
            Some(ProbePrefetch(dropped.clone())),
            MemPusher::with_capacity(data.len()),
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        result.abort();
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("an aborted session must still end");
        assert!(
            !received.load(Ordering::SeqCst),
            "the aborted session must not have pulled"
        );
        // The release is the write driver's *final* act, not part of closing the
        // channel: `driver_tx` is declared after `_prefetch`, so it drops first
        // and the drain can observe the close before the release runs — more so
        // under coverage instrumentation, which changes the timing. Wait for it
        // rather than asserting on the instant the channel closes.
        timeout(Duration::from_secs(5), async {
            while !dropped.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the write driver must release an unconsumed prefetch at session end");
        // Deliberately still alive: the release must not wait for this handle.
        drop(result);
    }

    fn release_control() -> (ShutdownFlag, Arc<SessionControl<(), ()>>) {
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), ()>>();
        let shutdown = ShutdownFlag::new();
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown.clone(),
            clock,
            Duration::ZERO,
        ));
        (shutdown, control)
    }

    /// The guard the write driver installs must release an unconsumed prefetch
    /// while it unwinds, and must drop the value *after* the slot's lock is
    /// released: a slow user `Drop` may not hold the mutex a worker takes the
    /// response under, nor delay the event channel closing.
    #[test]
    fn the_prefetch_guard_releases_on_unwind_and_outside_the_lock() {
        struct Probe {
            slot: Arc<Mutex<Option<Self>>>,
            dropped: Arc<AtomicBool>,
            unlocked_on_drop: Arc<AtomicBool>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                self.unlocked_on_drop
                    .store(self.slot.try_lock().is_some(), Ordering::SeqCst);
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let slot: Arc<Mutex<Option<Probe>>> = Arc::new(Mutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));
        let unlocked_on_drop = Arc::new(AtomicBool::new(false));
        *slot.lock() = Some(Probe {
            slot: slot.clone(),
            dropped: dropped.clone(),
            unlocked_on_drop: unlocked_on_drop.clone(),
        });
        let (shutdown, control) = release_control();
        let guard = ReleasePrefetched::new(slot.clone(), control);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("write driver panic");
        }));

        assert!(unwound.is_err(), "the test must unwind through the guard");
        assert!(
            dropped.load(Ordering::SeqCst),
            "an unconsumed prefetch must be released while the driver unwinds"
        );
        assert!(
            unlocked_on_drop.load(Ordering::SeqCst),
            "the value must be dropped after the slot's lock is released"
        );
        assert!(slot.lock().is_none(), "the slot must be empty afterwards");
        assert!(
            shutdown.is_triggered(),
            "the enclosing unwind must cancel even though the value drop returns normally"
        );

        let (normal_shutdown, normal_control) = release_control();
        *slot.lock() = Some(Probe {
            slot: slot.clone(),
            dropped,
            unlocked_on_drop,
        });
        drop(ReleasePrefetched::new(slot.clone(), normal_control));
        assert!(slot.lock().is_none(), "a normal drop must release too");
        assert!(
            !normal_shutdown.is_triggered(),
            "a Drop outside an unwind must not cancel the session"
        );
    }

    // A panic in the final flush must abort the session before the event channel
    // closes. At flush time every worker is already gone, so the driver's `tx` is
    // one of the last two strong senders and the channel closes *during* the
    // unwind; the supervisor only observes the `JoinHandle` error after the
    // blocking task completes, which is strictly later. Without the driver's own
    // unwind guard, `is_aborted()` would therefore still read `false` exactly
    // when a caller's drain sees the close, and a session whose sink failed to
    // flush would look like a clean download.
    #[tokio::test(flavor = "multi_thread")]
    async fn flush_panic_aborts_the_session() {
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlushPanickingSink::default();
        let flushed = sink.flushed.clone();
        let result = download_multi(
            puller,
            None,
            sink,
            DownloadOptions {
                concurrent: 4,
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );

        let (finished, aborted_at_close) = timeout(Duration::from_secs(5), async {
            let mut finished = false;
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Finished(_)) {
                    finished = true;
                }
            }
            // Read it at the exact moment the drain observes the close: this is
            // the observation the guard is about, not a later, more forgiving
            // one.
            (finished, result.is_aborted())
        })
        .await
        .expect("a panicking flush must not keep the session alive");

        assert!(
            flushed.load(Ordering::SeqCst),
            "the sink never reached its flush"
        );
        // The pull side really did finish before the flush, so `Finished` is
        // expected; what must not happen is a clean end, which `is_aborted()`
        // reports.
        assert!(
            finished,
            "the pull side must have completed before the flush panicked"
        );
        assert!(
            aborted_at_close,
            "the session must already be aborted when the event channel closes"
        );
        assert!(result.is_aborted());
    }

    /// An [`Executor`] that keeps the armed task instead of spawning a worker, so
    /// a test can shrink that task's range and then drive
    /// [`crate::engine::run_stream`] against it directly.
    struct RetainedTaskExecutor {
        task: Mutex<Option<ArmedTask>>,
    }

    impl Executor for RetainedTaskExecutor {
        type Handle = TokioHandle;
        fn execute(&self, task: ArmedTask, _: TaskQueue<Self::Handle>) -> Self::Handle {
            *self.task.lock() = Some(task);
            TokioHandle {
                shutdown: ShutdownFlag::new(),
            }
        }
    }

    /// A body may keep arriving after a steal has split the rest of the range
    /// away. Once the victim's cursor reaches the shared end, every further byte
    /// is outside its range — the split owns it or a twin already delivered it —
    /// so the attempt must end there instead of downloading the tail a second
    /// time and only then reporting `Ok(None)`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_range_split_down_to_the_cursor_stops_reading_the_tail() {
        use std::convert::Infallible;

        let queue = TaskQueue::new(std::iter::once(0..100u64));
        let executor = RetainedTaskExecutor {
            task: Mutex::new(None),
        };
        let _ = queue.set_threads(1, 1, Some(&executor));
        let task = executor
            .task
            .lock()
            .take()
            .expect("the queue must hand the worker its task");

        // The worker has delivered 0..40, then growth splits the rest at the
        // midpoint: `40..70` stays here and `70..100` becomes another worker's
        // range. A twin sharing this cursor then claims `40..70`, leaving the
        // shared range empty while the victim's local cursor is still at 40.
        let guard = queue
            .claim_guarded(&task, 0, 40)
            .expect("0..40 is claimable");
        assert_eq!(guard.span(), 0..40);
        assert!(!guard.is_last());
        guard.commit();
        let _ = queue.set_threads(2, 1, Some(&executor));
        assert_eq!(task.get(), 40..70);
        let guard = queue
            .claim_guarded(&task, 40, 30)
            .expect("40..70 is claimable");
        assert_eq!(guard.span(), 40..70);
        assert!(guard.is_last());
        guard.commit();
        assert_eq!(task.get(), 70..70);

        let (tx, _events) = mpmc::unbounded_async::<Event<Infallible, Infallible>>();
        let (tx_push, _rx_push) =
            mpsc::bounded_async_blocking::<(WorkerId, ProgressEntry, Bytes)>(8);
        let clock = Arc::new(ProgressClock::new());
        let shutdown = ShutdownFlag::new();
        let policy = crate::engine::SharedPullPolicy::new(Duration::ZERO);
        let ctx = crate::engine::StreamCtx {
            task: &task,
            task_queue: &queue,
            id: 0,
            tx: &tx,
            tx_push: &tx_push,
            clock: &clock,
            worker_shutdown: &shutdown,
            session_shutdown: &shutdown,
            pull_timeout: Duration::ZERO,
            policy: &policy,
        };

        // What the victim's body still holds: chunks covering 40..100. The
        // range was emptied by the twin, so the very first chunk already proves
        // that nothing it holds is claimable; the rest of the body — including
        // the tail that belongs to the split — must stay unread. Reading until
        // the local cursor caught up (the old behaviour: four chunks) would
        // download bytes a second time.
        let read = Arc::new(AtomicUsize::new(0));
        let counter = read.clone();
        let stream =
            stream::iter((0..6).map(|_| {
                Ok::<_, (Infallible, Option<Duration>)>(Bytes::from_static(b"0123456789"))
            }))
            .inspect(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            });

        let exit = crate::engine::run_stream(stream, 40, &ctx).await;
        assert!(
            matches!(exit, crate::engine::StreamExit::Claim { rebuild: false }),
            "a range emptied by a twin and a steal is a clean end, not a failed client"
        );
        assert_eq!(
            read.load(Ordering::SeqCst),
            1,
            "the victim must stop at the emptied range instead of reading the stolen tail"
        );
    }

    /// An always-ready non-empty stream with free queue slots makes every await
    /// in the worker streaming loop complete without suspending. The loop must
    /// still yield periodically so other runtime tasks can run.
    #[tokio::test(flavor = "current_thread")]
    async fn a_ready_non_empty_stream_yields_from_the_worker_loop() {
        use std::convert::Infallible;

        let chunks = 1024u64;
        let queue = TaskQueue::new(std::iter::once(0..chunks));
        let executor = RetainedTaskExecutor {
            task: Mutex::new(None),
        };
        let _ = queue.set_threads(1, 1, Some(&executor));
        let task = executor
            .task
            .lock()
            .take()
            .expect("the queue must hand the worker its task");

        let (tx, _events) = mpmc::unbounded_async::<Event<Infallible, Infallible>>();
        let (tx_push, _rx_push) =
            mpsc::bounded_async_blocking::<(WorkerId, ProgressEntry, Bytes)>((chunks as usize) + 1);
        let clock = Arc::new(ProgressClock::new());
        let shutdown = ShutdownFlag::new();
        let policy = crate::engine::SharedPullPolicy::new(Duration::ZERO);
        let ctx = crate::engine::StreamCtx {
            task: &task,
            task_queue: &queue,
            id: 0,
            tx: &tx,
            tx_push: &tx_push,
            clock: &clock,
            worker_shutdown: &shutdown,
            session_shutdown: &shutdown,
            pull_timeout: Duration::ZERO,
            policy: &policy,
        };

        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let stream = stream::iter(
            (0..chunks).map(|_| Ok::<_, (Infallible, Option<Duration>)>(Bytes::from_static(b"ab"))),
        )
        .inspect(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let observed = reads.clone();
        tokio::spawn(async move {
            let _ = seen_tx.send(observed.load(Ordering::SeqCst));
        });

        let exit = crate::engine::run_stream(stream, 0, &ctx).await;
        assert!(matches!(
            exit,
            crate::engine::StreamExit::Claim { rebuild: false }
        ));
        let seen = seen_rx.await.expect("the sibling task must report");
        assert!(
            seen < chunks as usize,
            "the worker loop never yielded to the runtime: sibling saw {seen} of {chunks} chunks"
        );
    }

    /// A twin can be ahead of the local cursor: the shared cursor then starts
    /// past the bytes the body is about to deliver. That is not an end — once
    /// the local cursor catches up, later chunks can still claim the remaining
    /// spans — so the attempt must keep reading. Ending at the first
    /// `Exhausted` would abandon a body that still holds claimable bytes and
    /// force a second request for them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_twin_ahead_of_the_local_cursor_keeps_the_attempt_reading() {
        use std::convert::Infallible;

        let queue = TaskQueue::new(std::iter::once(0..100u64));
        let executor = RetainedTaskExecutor {
            task: Mutex::new(None),
        };
        let _ = queue.set_threads(1, 1, Some(&executor));
        let task = executor
            .task
            .lock()
            .take()
            .expect("the queue must hand the worker its task");

        // A twin claimed `0..50` through the shared cursor before this worker
        // delivered anything, so the shared range is `50..100` while the local
        // cursor is still 0.
        let guard = queue
            .claim_guarded(&task, 0, 50)
            .expect("0..50 is claimable");
        assert_eq!(guard.span(), 0..50);
        guard.commit();
        assert_eq!(task.get(), 50..100);

        let (tx, events) = mpmc::unbounded_async::<Event<Infallible, Infallible>>();
        let (tx_push, _rx_push) =
            mpsc::bounded_async_blocking::<(WorkerId, ProgressEntry, Bytes)>(8);
        let clock = Arc::new(ProgressClock::new());
        let shutdown = ShutdownFlag::new();
        let policy = crate::engine::SharedPullPolicy::new(Duration::ZERO);
        let ctx = crate::engine::StreamCtx {
            task: &task,
            task_queue: &queue,
            id: 0,
            tx: &tx,
            tx_push: &tx_push,
            clock: &clock,
            worker_shutdown: &shutdown,
            session_shutdown: &shutdown,
            pull_timeout: Duration::ZERO,
            policy: &policy,
        };

        // The body covers 0..100 in ten 10-byte chunks. Its first five chunks
        // (0..50) were claimed by the twin; only from chunk six on can this
        // worker claim anything, and it must read that far instead of returning
        // at the first sign that it is behind.
        let read = Arc::new(AtomicUsize::new(0));
        let counter = read.clone();
        let stream =
            stream::iter((0..10).map(|_| {
                Ok::<_, (Infallible, Option<Duration>)>(Bytes::from_static(b"0123456789"))
            }))
            .inspect(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            });

        let exit = crate::engine::run_stream(stream, 0, &ctx).await;
        assert!(
            matches!(exit, crate::engine::StreamExit::Claim { rebuild: false }),
            "being behind a twin is a clean end once the span is delivered"
        );
        assert_eq!(
            read.load(Ordering::SeqCst),
            10,
            "the attempt must read through the overtaken prefix, not stop at the first `Exhausted`"
        );

        // The delivered spans start at the shared cursor; the skipped prefix was
        // never announced as progress.
        let mut spans = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Event::PullProgress(0, span) = event {
                spans.push(span);
            }
        }
        assert_eq!(
            spans,
            vec![50..60, 60..70, 70..80, 80..90, 90..100],
            "only the bytes past the twin's claim may be delivered"
        );
    }

    /// Advancing the local cursor past an overtaken chunk must not overflow in
    /// release builds: when `start + len` does not fit in `u64` the attempt
    /// ends cleanly instead of wrapping `start` backwards and silently skipping
    /// bytes on later claims.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_overtaken_cursor_advance_that_overflows_ends_the_attempt() {
        use std::convert::Infallible;

        let queue = TaskQueue::new(std::iter::once(0..100u64));
        let executor = RetainedTaskExecutor {
            task: Mutex::new(None),
        };
        let _ = queue.set_threads(1, 1, Some(&executor));
        let task = executor
            .task
            .lock()
            .take()
            .expect("the queue must hand the worker its task");

        let (tx, events) = mpmc::unbounded_async::<Event<Infallible, Infallible>>();
        let (tx_push, _rx_push) =
            mpsc::bounded_async_blocking::<(WorkerId, ProgressEntry, Bytes)>(8);
        let clock = Arc::new(ProgressClock::new());
        let shutdown = ShutdownFlag::new();
        let policy = crate::engine::SharedPullPolicy::new(Duration::ZERO);
        let ctx = crate::engine::StreamCtx {
            task: &task,
            task_queue: &queue,
            id: 0,
            tx: &tx,
            tx_push: &tx_push,
            clock: &clock,
            worker_shutdown: &shutdown,
            session_shutdown: &shutdown,
            pull_timeout: Duration::ZERO,
            policy: &policy,
        };

        // A local start ahead of the real cursor plus a one-byte chunk makes
        // `start.checked_add(len)` overflow while the shared range is still
        // non-empty (so `run_stream` reaches the overtaken-advance branch).
        let stream = stream::iter(std::iter::once(Ok::<_, (Infallible, Option<Duration>)>(
            Bytes::from_static(b"a"),
        )));
        let exit = crate::engine::run_stream(stream, u64::MAX, &ctx).await;
        assert!(
            matches!(exit, crate::engine::StreamExit::Claim { rebuild: false }),
            "an overflowing cursor advance must end the attempt, not wrap"
        );
        assert!(
            !shutdown.is_triggered(),
            "ending one attempt is not a session cancellation"
        );
        assert!(
            events.try_recv().is_err(),
            "no progress may be announced for a rejected advance"
        );
    }

    /// Aborting a worker future while it is suspended on the push-queue send
    /// must not lose the span it already claimed: the uncommitted `ClaimGuard`
    /// re-queues the span on drop, so another worker can claim it again and the
    /// bytes are not a permanent hole.
    #[tokio::test(flavor = "current_thread")]
    async fn aborting_a_worker_at_the_push_send_requeues_the_claimed_span() {
        use std::convert::Infallible;

        let queue = TaskQueue::new(std::iter::once(0..100u64));
        let executor = RetainedTaskExecutor {
            task: Mutex::new(None),
        };
        let _ = queue.set_threads(1, 1, Some(&executor));
        let task = executor
            .task
            .lock()
            .take()
            .expect("the queue must hand the worker its task");

        let (tx, _events) = mpmc::unbounded_async::<Event<Infallible, Infallible>>();
        // Capacity 1, pre-filled: the worker's first send suspends because the
        // queue is full and nobody drains it.
        let (tx_push, _rx_push) =
            mpsc::bounded_async_blocking::<(WorkerId, ProgressEntry, Bytes)>(1);
        tx_push
            .try_send((0, 0..0, Bytes::new()))
            .expect("the empty queue accepts the filler");
        let clock = Arc::new(ProgressClock::new());
        let shutdown = ShutdownFlag::new();
        let policy = crate::engine::SharedPullPolicy::new(Duration::ZERO);
        let ctx = crate::engine::StreamCtx {
            task: &task,
            task_queue: &queue,
            id: 0,
            tx: &tx,
            tx_push: &tx_push,
            clock: &clock,
            worker_shutdown: &shutdown,
            session_shutdown: &shutdown,
            pull_timeout: Duration::ZERO,
            policy: &policy,
        };

        // One 10-byte chunk: the worker claims 0..10, then suspends on the send.
        let stream = stream::iter(std::iter::once(Ok::<_, (Infallible, Option<Duration>)>(
            Bytes::from_static(b"0123456789"),
        )));
        // Drive the worker future by hand so it can be dropped at the exact
        // suspension point. `ctx` borrows locals, so the future is not `'static`
        // and cannot be `tokio::spawn`ed; polling it once runs it to the send
        // await, where it parks because the push queue is full.
        let mut future = Box::pin(crate::engine::run_stream(stream, 0, &ctx));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            future.as_mut().poll(&mut cx).is_pending(),
            "the worker must suspend on the full push queue's send"
        );
        assert_eq!(task.get(), 10..100, "the claim advanced the shared cursor");

        // Hard abort: drop the future while it is parked at the send await. The
        // guard is uncommitted, so its drop re-queues the claimed span.
        drop(future);

        // The abandoned span is back in the queue: growing the pool drains
        // `waiting` first and hands exactly 0..10 to a new worker, so the bytes
        // are recoverable, not a hole. (`steal` authenticates by registration
        // identity, so a fresh unregistered value cannot be used here.)
        let _ = queue.set_threads(2, 1, Some(&executor));
        let worker = executor
            .task
            .lock()
            .take()
            .expect("growth must spawn a worker for the re-queued span");
        assert_eq!(
            worker.get(),
            0..10,
            "the re-queued span is the abandoned one"
        );
        let guard = queue
            .claim_guarded(&worker, 0, 10)
            .expect("the abandoned span is claimable again");
        assert_eq!(guard.span(), 0..10);
        guard.commit();
    }

    /// Records every range a pull is asked for and serves it in one chunk.
    #[derive(Clone)]
    struct RangeRecordingPuller {
        data: Arc<[u8]>,
        ranges: Arc<Mutex<Vec<ProgressEntry>>>,
    }

    impl Puller for RangeRecordingPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = PullResult<impl crate::PullStream<Self::Error>, Self::Error>>
        {
            if let Some(range) = range {
                self.ranges.lock().push(range.clone());
            }
            let owned: Vec<u8> = match range {
                Some(range) => self.data[range.start as usize..range.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            std::future::ready(Ok(stream::iter(std::iter::once(Ok(Bytes::from(owned))))))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overlapping_download_chunks_are_downloaded_twice() {
        // `download_chunks` is documented as taking disjoint ranges: overlapping
        // ones are fetched and written twice, once per cursor. Pin that instead
        // of letting a future dedup silently change the contract: the overlap
        // (50..100) must appear in the bytes pulled, and both ranges must be
        // requested.
        let data = build_mock_data(150);
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let puller = RangeRecordingPuller {
            data: Arc::from(data.as_slice()),
            ranges: ranges.clone(),
        };
        let sink = MemPusher::with_capacity(data.len());
        let receive = sink.receive.clone();
        let result = download_multi(
            puller,
            None,
            sink,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_millis(1),
                push_queue_cap: 16,
                download_chunks: vec![0..100u64, 50..150u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), drain(&result))
            .await
            .expect("the session must end");

        let ranges = ranges.lock();
        assert!(
            ranges.contains(&(0..100)),
            "the first range must be requested: {ranges:?}"
        );
        assert!(
            ranges.contains(&(50..150)),
            "the second range must be requested: {ranges:?}"
        );
        let fetched: u64 = ranges.iter().map(|r| r.end - r.start).sum();
        assert_eq!(
            fetched, 200,
            "the 50-byte overlap must be downloaded twice (150 unique bytes): {ranges:?}"
        );
        drop(ranges);
        assert_eq!(
            &**receive.lock(),
            data,
            "the overlapping writes must still leave the newest bytes in place"
        );
    }

    /// End-to-end: a flush panic must not leak the prefetched response, and the
    /// session must be aborted when the event channel closes.
    ///
    /// The 0-start task consumes the value through `pull`, which drops it; a
    /// task list no range can consume leaves the value to the engine, which
    /// releases it from its own slot. A flush only happens after every worker
    /// has exited, so a value left in the slot here was released before the
    /// flush; the driver's unwinding release with a value still in its slot is
    /// pinned by [`push_panic_releases_an_unconsumed_prefetched_response`].
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn flush_panic_releases_the_prefetched_response() {
        /// Run one flush-panicking session and return `(received, dropped,
        /// aborted_at_close)`.
        async fn run(chunks: &[ProgressEntry], len: usize) -> (bool, bool, bool) {
            let data = build_mock_data(len);
            let received = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let sink = FlushPanickingSink::default();
            let flushed = sink.flushed.clone();
            let puller = PrefetchProbe {
                inner: MockPuller::new(&data),
                received: received.clone(),
            };
            let result = download_multi(
                puller,
                Some(ProbePrefetch(dropped.clone())),
                sink,
                DownloadOptions {
                    concurrent: 2,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 64,
                    download_chunks: chunks.to_vec(),
                    pull_timeout: Duration::from_secs(5),
                    stall_timeout: Duration::ZERO,
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
            let aborted_at_close = timeout(Duration::from_secs(5), async {
                while result.event_chain().recv().await.is_ok() {}
                result.is_aborted()
            })
            .await
            .expect("a panicking flush must not keep the session alive");
            assert!(
                flushed.load(Ordering::SeqCst),
                "the sink never reached its flush"
            );
            let released = dropped.load(Ordering::SeqCst);
            let received = received.load(Ordering::SeqCst);
            // The handle is deliberately still alive here: the release must not
            // wait for the last `DownloadResult` clone.
            drop(result);
            (received, released, aborted_at_close)
        }

        // A 0-start task consumes the value first; the flush panic must still
        // leave the session aborted and the value released.
        let (received, released, aborted) = run(&[0..256u64], 256).await;
        assert!(
            received,
            "the 0-start task must receive the prefetched response"
        );
        assert!(
            released,
            "the consumed prefetched response must be released"
        );
        assert!(aborted, "a flush panic must abort the session");

        // No task starts at 0, so nothing can consume the response: the engine
        // holds it in its slot and must release it even though the flush panics.
        let (received, released, aborted) = run(&[100..200u64], 256).await;
        assert!(!received, "no 0-start task may receive the response");
        assert!(
            released,
            "an unconsumed prefetched response must be released at session end"
        );
        assert!(aborted, "a flush panic must abort the session");
    }

    /// A driver panic *before* every worker has exited must still release the
    /// prefetched response. The first task starts at 100, so the 0-start task —
    /// and the value it would consume — is still waiting when the first push
    /// panics; only the driver's own guard can release it.
    #[tokio::test(flavor = "multi_thread")]
    async fn push_panic_releases_an_unconsumed_prefetched_response() {
        let data = build_mock_data(256);
        let received = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let puller = PrefetchProbe {
            inner: MockPuller::new(&data),
            received: received.clone(),
        };
        let result = download_multi(
            puller,
            Some(ProbePrefetch(dropped.clone())),
            PushPanickingSink,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 4,
                download_chunks: vec![100..200u64, 0..150u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let aborted_at_close = timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
            result.is_aborted()
        })
        .await
        .expect("a panicking push must not keep the session alive");

        assert!(
            !received.load(Ordering::SeqCst),
            "the 0-start task must not have run before the panic"
        );
        assert!(aborted_at_close, "the panic must abort the session");
        // The worker may observe the abort and close the channel a moment before
        // the blocking thread finishes unwinding, so give the guard a few
        // milliseconds to run.
        timeout(Duration::from_secs(2), async {
            while !dropped.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the driver must release the unconsumed prefetch while it unwinds");
    }

    /// A puller whose request never completes, so the worker stays alive until
    /// the runtime is dropped.
    #[derive(Clone, Copy, Debug)]
    struct PendingPuller;

    type PendingPullResult = crate::PullResult<
        futures::stream::Empty<crate::PullResult<Bytes, std::convert::Infallible>>,
        std::convert::Infallible,
    >;

    impl crate::Puller for PendingPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            std::future::pending::<PendingPullResult>()
        }
    }

    /// A puller that always returns one byte and then ends, regardless of the
    /// requested range. The shared cursor should advance on every delivered
    /// byte, so the range completes instead of being re-requested forever.
    #[derive(Clone, Copy, Debug)]
    struct OneByteThenEndPuller;

    impl crate::Puller for OneByteThenEndPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            std::future::ready(Ok(stream::iter(vec![Ok::<
                Bytes,
                (std::convert::Infallible, Option<Duration>),
            >(Bytes::from_static(
                b"x",
            ))])))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_delivers_one_byte_then_ends_still_completes() {
        // Regression against the assumption that a prefix-then-end source has
        // no terminating condition: every delivered byte advances the shared
        // cursor, so the worker requests the next byte and the range completes.
        // Only an *empty* body leaves the cursor where it is.
        let mock_data = build_mock_data(8);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            OneByteThenEndPuller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..8u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                // Keep the one worker on the range; a steal would only add
                // requests without changing the cursor argument.
                min_chunk_size: 8,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a one-byte-then-end source must complete the range");
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), b"xxxxxxxx");
    }

    #[test]
    fn a_dropped_worker_future_cancels_the_session() {
        // A runtime shutdown drops spawned tasks without unwinding. The worker's
        // completion guard must cancel the session, or the push driver would see
        // a clean disconnect and report a truncated download as complete.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let result = rt.block_on(async {
                download_multi(
                    PendingPuller,
                    None,
                    MemPusher::with_capacity(0),
                    DownloadOptions {
                        concurrent: 1,
                        retry_gap: Duration::from_secs(1),
                        push_queue_cap: 16,
                        download_chunks: vec![0..10u64],
                        pull_timeout: Duration::from_secs(60),
                        stall_timeout: Duration::from_secs(60),
                        min_chunk_size: 1,
                        max_speculative: 1,
                        max_unproductive_pushes: 3,
                    },
                )
            });
            // Let the worker enter its pending pull before shutting the runtime
            // down; an unpolled future is dropped by the shutdown too.
            std::thread::sleep(Duration::from_millis(50));
            drop(rt);
            // `drop(rt)` waits for the blocking push driver, which observes the
            // cancel and returns.
            let aborted = result.is_aborted();
            let _ = done_tx.send(aborted);
        });
        let aborted = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("dropping the runtime must not hang the session");
        assert!(
            aborted,
            "a worker dropped without finishing must cancel the session"
        );
    }

    /// A listener-less sink that sleeps inside `push`, recording writes/flushes.
    struct SlowMultiSink {
        written: Arc<Mutex<Vec<u8>>>,
        delay: Duration,
        flushed: Arc<AtomicBool>,
    }

    impl Pusher for SlowMultiSink {
        type Error = std::convert::Infallible;

        fn push(
            &mut self,
            _range: &ProgressEntry,
            content: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            std::thread::sleep(self.delay);
            self.written.lock().extend_from_slice(&content);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.flushed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_multi_push_that_outlives_the_window_is_stalled() {
        // Same contract as the single engine: the stall timer observes the wall
        // clock through a blocking `push`. A push that outlives the window is
        // judged stalled even though it later returns `Ok`, and the driver
        // abandons the session without flushing.
        let mock_data = build_mock_data(16);
        let written = Arc::new(Mutex::new(Vec::new()));
        let flushed = Arc::new(AtomicBool::new(false));
        let stall_timeout = Duration::from_millis(50);
        let result = download_multi(
            MockPuller::new(&mock_data),
            None,
            SlowMultiSink {
                written: written.clone(),
                delay: Duration::from_millis(250),
                flushed: flushed.clone(),
            },
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let mut stalled = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Stalled(t) if t == stall_timeout) {
                    stalled = true;
                }
            }
        })
        .await
        .expect("a push that outlives the stall window must end the session");
        assert!(
            stalled,
            "the stall timer must report `Stalled` for a single push past the window"
        );
        assert!(
            result.is_aborted(),
            "the session must be aborted even though the push eventually returned `Ok`"
        );
        assert!(
            !flushed.load(Ordering::SeqCst),
            "the driver must not flush after the stall timer cancelled the session"
        );
    }

    #[test]
    fn dropping_the_runtime_wakes_a_multi_driver_parked_in_the_push_retry_gap() {
        // The supervisor is dropped with the runtime; the driver waiting out a
        // 60 s retry gap must still wake (capped park wait) and see the token
        // cancelled by the supervisor's completion guard.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let mock_data = build_mock_data(1024);
            let sink = FlakySink::new();
            sink.fail_push.store(true, Ordering::SeqCst);
            let result = rt.block_on(async move {
                download_multi(
                    MockPuller::new(&mock_data),
                    None,
                    sink,
                    DownloadOptions {
                        concurrent: 1,
                        retry_gap: Duration::from_secs(60),
                        push_queue_cap: 1,
                        download_chunks: vec![0..mock_data.len() as u64],
                        pull_timeout: Duration::from_secs(5),
                        // No bound can end this driver; only cancellation can.
                        stall_timeout: Duration::ZERO,
                        min_chunk_size: 1,
                        max_speculative: 1,
                        max_unproductive_pushes: 0,
                    },
                )
            });
            rt.block_on(async {
                timeout(Duration::from_secs(5), async {
                    while let Ok(event) = result.event_chain().recv().await {
                        if matches!(event, Event::PushError(..)) {
                            return;
                        }
                    }
                })
                .await
                .expect("the sink must reject its first push");
            });
            std::thread::sleep(Duration::from_millis(50));
            let started = Instant::now();
            drop(rt);
            let elapsed = started.elapsed();
            let aborted = result.is_aborted();
            let _ = done_tx.send((aborted, elapsed));
        });
        let (aborted, elapsed) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("dropping the runtime must not wait out the 60 s retry gap");
        assert!(aborted, "the shutdown must cancel the session");
        assert!(
            elapsed < Duration::from_secs(5),
            "dropping the runtime waited for the retry gap: {elapsed:?}"
        );
    }

    #[test]
    fn dropping_the_runtime_cancels_a_multi_driver_stuck_in_the_final_flush() {
        // All workers finished normally (their completion guards completed), so
        // only the supervisor's completion guard can cancel the flush retry
        // loop when the runtime is dropped with both bounds disabled.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let mock_data = build_mock_data(64);
            let sink = FlakySink {
                always_fail_flush: true,
                ..FlakySink::new()
            };
            let result = rt.block_on(async move {
                download_multi(
                    MockPuller::new(&mock_data),
                    None,
                    sink,
                    DownloadOptions {
                        concurrent: 1,
                        retry_gap: Duration::from_secs(60),
                        push_queue_cap: 16,
                        download_chunks: vec![0..mock_data.len() as u64],
                        pull_timeout: Duration::from_secs(5),
                        // Disable both bounds: only cancellation can end it.
                        stall_timeout: Duration::ZERO,
                        min_chunk_size: 1,
                        max_speculative: 1,
                        max_unproductive_pushes: 0,
                    },
                )
            });
            let mut worker_finished = false;
            rt.block_on(async {
                timeout(Duration::from_secs(5), async {
                    while let Ok(event) = result.event_chain().recv().await {
                        match event {
                            Event::Finished(_) => worker_finished = true,
                            Event::FlushError(_) => return,
                            _ => {}
                        }
                    }
                })
                .await
                .expect("the final flush must fail at least once");
            });
            assert!(
                worker_finished,
                "every worker must have exited before the final flush"
            );
            let started = Instant::now();
            drop(rt);
            let elapsed = started.elapsed();
            let aborted = result.is_aborted();
            let _ = done_tx.send((aborted, elapsed));
        });
        let (aborted, elapsed) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("dropping the runtime must not hang in the final flush");
        assert!(
            aborted,
            "the supervisor's completion guard must cancel the session"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "dropping the runtime waited in the flush retry loop: {elapsed:?}"
        );
    }

    #[test]
    fn a_worker_future_dropped_before_its_first_poll_cancels_before_the_channel_closes() {
        // A current-thread runtime never polls the spawned worker before
        // `block_on` returns, so the shutdown drops an unpolled future. The
        // wrapper guard must cancel the token before the captured senders drop,
        // making `is_aborted()` already true when a concurrent drain sees the
        // event channel close.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let result = rt.block_on(async {
                download_multi(
                    PendingPuller,
                    None,
                    MemPusher::with_capacity(0),
                    DownloadOptions {
                        concurrent: 1,
                        retry_gap: Duration::from_secs(1),
                        push_queue_cap: 16,
                        download_chunks: vec![0..10u64],
                        pull_timeout: Duration::from_secs(60),
                        stall_timeout: Duration::ZERO,
                        min_chunk_size: 1,
                        max_speculative: 1,
                        max_unproductive_pushes: 3,
                    },
                )
            });
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let drain_result = result.clone();
            let drain = std::thread::spawn(move || {
                let drain_rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a drain runtime");
                drain_rt.block_on(async {
                    started_tx.send(()).expect("the main thread is waiting");
                    while drain_result.event_chain().recv().await.is_ok() {}
                    drain_result.is_aborted()
                })
            });
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the drain thread must start");
            std::thread::sleep(Duration::from_millis(50));
            let started = Instant::now();
            drop(rt);
            let elapsed = started.elapsed();
            let aborted_at_close = drain.join().expect("the drain must not panic");
            let _ = done_tx.send((aborted_at_close, elapsed, result.is_aborted()));
        });
        let (aborted_at_close, elapsed, aborted) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("dropping the runtime must not hang");
        assert!(
            aborted_at_close,
            "the session must already be aborted when the event channel closes"
        );
        assert!(aborted);
        assert!(
            elapsed < Duration::from_secs(5),
            "dropping the runtime waited too long: {elapsed:?}"
        );
    }

    /// A sink that counts every method the engine may call on it.
    struct TrackingSink {
        set_listeners: Arc<AtomicUsize>,
        pushes: Arc<AtomicUsize>,
        flushes: Arc<AtomicUsize>,
        drops: Arc<AtomicUsize>,
    }

    impl Pusher for TrackingSink {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: crate::ProgressListener) {
            self.set_listeners.fetch_add(1, Ordering::SeqCst);
        }

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::other("flush must never be called"))
        }
    }

    impl Drop for TrackingSink {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_reversed_range_panics_before_the_sink_or_runtime_is_touched() {
        let set_listeners = Arc::new(AtomicUsize::new(0));
        let pushes = Arc::new(AtomicUsize::new(0));
        let flushes = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let set_listeners_ref = set_listeners.clone();
        let pushes_ref = pushes.clone();
        let flushes_ref = flushes.clone();
        let drops_ref = drops.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let data = build_mock_data(16);
            let sink = TrackingSink {
                set_listeners: set_listeners_ref,
                pushes: pushes_ref,
                flushes: flushes_ref,
                drops: drops_ref,
            };
            let rt_ref = &rt;
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _ = rt_ref.block_on(async move {
                    download_multi(
                        MockPuller::new(&data),
                        None,
                        sink,
                        DownloadOptions {
                            concurrent: 1,
                            retry_gap: Duration::ZERO,
                            push_queue_cap: 16,
                            download_chunks: vec![ProgressEntry { start: 5, end: 3 }],
                            pull_timeout: Duration::from_secs(1),
                            // The 0/0 combination: a leaked write driver would
                            // retry the failing flush forever and `drop(rt)`
                            // would hang.
                            stall_timeout: Duration::ZERO,
                            min_chunk_size: 1,
                            max_speculative: 1,
                            max_unproductive_pushes: 0,
                        },
                    )
                });
            }))
            .is_err();
            let started = Instant::now();
            drop(rt);
            let elapsed = started.elapsed();
            let _ = done_tx.send((
                panicked,
                elapsed,
                set_listeners.load(Ordering::SeqCst),
                pushes.load(Ordering::SeqCst),
                flushes.load(Ordering::SeqCst),
                drops.load(Ordering::SeqCst),
            ));
        });
        let (panicked, elapsed, set_listeners, pushes, flushes, drops) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("drop(rt) must not hang after the panic");
        assert!(panicked, "a reversed range must panic");
        assert_eq!(
            set_listeners, 0,
            "the work queue must be built before `set_listener` is called"
        );
        assert_eq!(pushes, 0, "the sink must never see a push");
        assert_eq!(
            flushes, 0,
            "no write driver may flush the sink after the panic"
        );
        assert_eq!(drops, 1, "the sink is dropped exactly once on unwind");
        assert!(
            elapsed < Duration::from_secs(5),
            "drop(rt) waited after the panic: {elapsed:?}"
        );
    }

    #[test]
    fn a_panicking_prefetched_drop_on_the_normal_path_cancels_and_propagates() {
        struct PanickingDrop(Arc<AtomicUsize>);
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("prefetched drop panic");
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let slot: Arc<Mutex<Option<PanickingDrop>>> =
            Arc::new(Mutex::new(Some(PanickingDrop(drops.clone()))));
        let (shutdown, control) = release_control();
        let guard = ReleasePrefetched::new(slot.clone(), control.clone());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard)));
        assert!(
            result.is_err(),
            "the panic must be re-raised when the driver was not already unwinding"
        );
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(
            shutdown.is_triggered(),
            "the session must be cancelled before the panic escapes"
        );
        assert_eq!(
            control.state(),
            crate::session::control::SessionState::ABORTED,
            "the session must be claimed aborted before the panic escapes"
        );
        assert!(slot.lock().is_none(), "the slot must be empty afterwards");
    }

    #[test]
    fn a_panicking_prefetched_drop_during_unwind_is_swallowed() {
        // A second panic while unwinding aborts the process; the guard must catch
        // it, cancel the token and let the original unwind continue.
        struct PanickingDrop(Arc<AtomicUsize>);
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
                panic!("prefetched drop panic");
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let slot: Arc<Mutex<Option<PanickingDrop>>> =
            Arc::new(Mutex::new(Some(PanickingDrop(drops.clone()))));
        let (shutdown, control) = release_control();
        let guard = ReleasePrefetched::new(slot.clone(), control.clone());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("write driver panic");
        }));
        assert!(result.is_err(), "the original panic must still unwind");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(
            shutdown.is_triggered(),
            "the drop panic must still cancel the session"
        );
        assert_eq!(
            control.state(),
            crate::session::control::SessionState::ABORTED,
            "a panicking drop during unwind must still claim aborted"
        );
        assert!(slot.lock().is_none(), "the slot must be empty afterwards");
    }

    struct PanickingPrefetch {
        drops: Arc<AtomicUsize>,
    }

    impl Drop for PanickingPrefetch {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
            panic!("prefetched drop panic");
        }
    }

    #[derive(Clone)]
    struct PanickingPrefetchPuller {
        inner: MockPuller,
    }

    impl crate::Puller for PanickingPrefetchPuller {
        type Error = std::convert::Infallible;
        type Prefetched = PanickingPrefetch;
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            prefetched: Option<Self::Prefetched>,
        ) -> impl std::future::Future<
            Output = PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            // These tests abort before any worker is polled, so the value is
            // released by the write driver's guard rather than here.
            drop(prefetched);
            self.inner.pull(range, None)
        }
    }

    #[tokio::test]
    async fn a_panicking_prefetched_drop_on_abort_does_not_abort_the_process() {
        // Current-thread runtime: the abort lands before any worker polls, so the
        // prefetched value is still in the slot when the write driver exits. Its
        // panicking Drop must not abort the process; the session stays aborted
        // and the value is released exactly once.
        let data = build_mock_data(256);
        let drops = Arc::new(AtomicUsize::new(0));
        let result = download_multi(
            PanickingPrefetchPuller {
                inner: MockPuller::new(&data),
            },
            Some(PanickingPrefetch {
                drops: drops.clone(),
            }),
            MemPusher::with_capacity(data.len()),
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        result.abort();
        let aborted_at_close = timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
            result.is_aborted()
        })
        .await
        .expect("the aborted session must still end");
        assert!(aborted_at_close);
        timeout(Duration::from_secs(2), async {
            while drops.load(Ordering::SeqCst) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the driver must release the prefetched value on abort");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panicking_prefetched_drop_during_a_push_panic_does_not_abort() {
        // The sink panics while an unconsumed prefetch is still in the slot: the
        // driver unwinds, and the prefetched value's Drop panics during that
        // unwind. The panic must be swallowed (not abort the process), and the
        // session must end aborted with the value released once.
        //
        // The timeouts below are only hang guards: under a parallel test run on a
        // busy machine, scheduling the worker, driver and supervisor threads can
        // take several seconds even though the work itself is instant. Keep them
        // generous so this is not a latency assertion.
        let data = build_mock_data(256);
        let drops = Arc::new(AtomicUsize::new(0));
        let result = download_multi(
            PanickingPrefetchPuller {
                inner: MockPuller::new(&data),
            },
            Some(PanickingPrefetch {
                drops: drops.clone(),
            }),
            PushPanickingSink,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 4,
                download_chunks: vec![100..200u64, 0..150u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let aborted_at_close = timeout(Duration::from_secs(30), async {
            while result.event_chain().recv().await.is_ok() {}
            result.is_aborted()
        })
        .await
        .expect("a push panic with a panicking prefetched drop must not hang or abort");
        assert!(aborted_at_close);
        timeout(Duration::from_secs(30), async {
            while drops.load(Ordering::SeqCst) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the driver must release the prefetched value while unwinding");
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    fn panicking_prefetch_options(download_chunks: Vec<ProgressEntry>) -> DownloadOptions {
        DownloadOptions {
            concurrent: 1,
            retry_gap: Duration::ZERO,
            push_queue_cap: 16,
            download_chunks,
            pull_timeout: Duration::from_secs(5),
            stall_timeout: Duration::from_secs(60),
            min_chunk_size: 1,
            max_speculative: 1,
            max_unproductive_pushes: 3,
        }
    }

    fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
        payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn an_unused_panicking_prefetch_drop_is_controlled_for_every_unusable_task_list() {
        // No task can consume the response for an empty list, a positive start,
        // or a zero-width `0..0` range. The drop runs at construction, through
        // `CatchUnwindDrop`: its panic is still reported to the caller, but it
        // cannot abort the process or leak into another setup failure.
        let data = build_mock_data(256);
        for chunks in [Vec::new(), vec![0..0], vec![100..200]] {
            let drops = Arc::new(AtomicUsize::new(0));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = download_multi(
                    PanickingPrefetchPuller {
                        inner: MockPuller::new(&data),
                    },
                    Some(PanickingPrefetch {
                        drops: drops.clone(),
                    }),
                    MemPusher::with_capacity(data.len()),
                    panicking_prefetch_options(chunks.clone()),
                );
            }));
            let payload = result.expect_err("the unused prefetch's drop panic must propagate");
            assert_eq!(
                panic_message(payload.as_ref()),
                "prefetched drop panic",
                "the prefetch drop panic must be the one that escapes"
            );
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn a_reversed_range_panic_wins_over_an_unused_panicking_prefetch_drop() {
        // The reversed range has no 0-start task, so the old code dropped the
        // unused prefetch before `TaskQueue::new` validated the ranges and
        // surfaced the prefetch's panic instead of the queue's assertion.
        let data = build_mock_data(256);
        let drops = Arc::new(AtomicUsize::new(0));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = download_multi(
                PanickingPrefetchPuller {
                    inner: MockPuller::new(&data),
                },
                Some(PanickingPrefetch {
                    drops: drops.clone(),
                }),
                MemPusher::with_capacity(data.len()),
                panicking_prefetch_options(vec![ProgressEntry { start: 5, end: 3 }]),
            );
        }));
        let payload = result.expect_err("the reversed range must panic");
        let message = panic_message(payload.as_ref());
        assert!(
            message.contains("range.start <= range.end"),
            "the queue's reversed-range assertion must win, got: {message}"
        );
        // The prefetched value dropped while unwinding from the range panic;
        // its own panic must have been swallowed (otherwise the process aborts).
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    /// Returns one failed request carrying a server `Retry-After: 0`
    /// (`Some(Duration::ZERO)`), then serves the requested range. Records when
    /// each request was issued.
    #[derive(Clone)]
    struct ZeroRetryAfterOncePuller {
        data: Arc<[u8]>,
        failed: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<Instant>>>,
    }

    impl crate::Puller for ZeroRetryAfterOncePuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.calls.lock().push(Instant::now());
            if !self.failed.swap(true, Ordering::SeqCst) {
                return std::future::ready(Err((RecoverableErr, Some(Duration::ZERO))));
            }
            let data: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            let items: Vec<PullResult<Bytes, RecoverableErr>> = data
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_zero_retry_after_still_waits_the_configured_request_gap() {
        let mock_data = build_mock_data(64);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let puller = ZeroRetryAfterOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
            calls: calls.clone(),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_millis(120),
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("the retried request must complete the download");
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), mock_data);
        let calls = calls.lock();
        assert_eq!(calls.len(), 2, "the failed request must be retried once");
        let waited = calls[1].duration_since(calls[0]);
        drop(calls);
        assert!(
            waited >= Duration::from_millis(80),
            "Retry-After: 0 must not shorten the configured retry_gap, waited {waited:?}"
        );
    }

    /// Yields a recoverable stream error carrying `Retry-After: 0` and then the
    /// requested range in the same stream.
    #[derive(Clone)]
    struct ZeroRetryAfterStreamErrPuller {
        data: Arc<[u8]>,
    }

    impl crate::Puller for ZeroRetryAfterStreamErrPuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let data: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            let items: Vec<PullResult<Bytes, RecoverableErr>> =
                std::iter::once(Err((RecoverableErr, Some(Duration::ZERO))))
                    .chain(data.chunks(2).map(|c| Ok(Bytes::copy_from_slice(c))))
                    .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_zero_retry_after_still_waits_the_configured_stream_gap() {
        let mock_data = build_mock_data(64);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            ZeroRetryAfterStreamErrPuller {
                data: Arc::from(mock_data.as_slice()),
            },
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_millis(120),
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let started = Instant::now();
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("the stream error must be retried and the download complete");
        assert!(!result.is_aborted());
        assert!(
            started.elapsed() >= Duration::from_millis(80),
            "Retry-After: 0 must not shorten the configured retry_gap, took {:?}",
            started.elapsed()
        );
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[test]
    fn a_completed_multi_session_stays_complete_after_dropping_the_runtime() {
        // Draining events until the channel disconnects is the public
        // completion signal. A current-thread runtime may still have the
        // supervisor pending when the drain returns, so dropping the runtime
        // must not cancel the already-completed session.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let data = build_mock_data(1024);
            let pusher = MemPusher::with_capacity(data.len());
            let receive = pusher.receive.clone();
            let len = data.len();
            let result = rt.block_on(async move {
                let result = download_multi(
                    MockPuller::new(&data),
                    None,
                    pusher,
                    DownloadOptions {
                        concurrent: 1,
                        retry_gap: Duration::ZERO,
                        push_queue_cap: 16,
                        download_chunks: vec![0..len as u64],
                        pull_timeout: Duration::ZERO,
                        stall_timeout: Duration::ZERO,
                        min_chunk_size: 1,
                        max_speculative: 1,
                        max_unproductive_pushes: 3,
                    },
                );
                while result.event_chain().recv().await.is_ok() {}
                result
            });
            let aborted_before_drop = result.is_aborted();
            let written = receive.lock().to_vec();
            drop(rt);
            let aborted_after_drop = result.is_aborted();
            let _ = done_tx.send((aborted_before_drop, aborted_after_drop, written));
        });
        let (before, after, written) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the completed multi session must finish");
        assert!(!before, "the completed download must not be aborted");
        assert!(
            !after,
            "dropping the runtime must not mark the completed download aborted"
        );
        assert_eq!(written.len(), 1024);
    }

    #[test]
    fn zero_timeouts_need_no_time_driver_on_a_current_thread_runtime() {
        // All-zero timeouts (including `pull_timeout`) must not construct a
        // tokio timer: `select!` evaluates the guarded branch expression, so a
        // bare `sleep(ZERO)` would panic on this runtime without `enable_time`.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        let data = build_mock_data(256);
        let expected = data.clone();
        let len = data.len();
        let pusher = MemPusher::with_capacity(data.len());
        let receive = pusher.receive.clone();
        let result = rt.block_on(async move {
            let result = download_multi(
                MockPuller::new(&data),
                None,
                pusher,
                DownloadOptions {
                    concurrent: 2,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    download_chunks: vec![0..len as u64],
                    pull_timeout: Duration::ZERO,
                    stall_timeout: Duration::ZERO,
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
            while result.event_chain().recv().await.is_ok() {}
            result
        });
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), expected);
    }

    #[test]
    fn zero_retry_gap_error_path_needs_no_time_driver() {
        // An error followed by a zero backoff must yield instead of
        // constructing `sleep(ZERO)`; the worker then retries and completes.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        let data = build_mock_data(64);
        let expected = data.clone();
        let len = data.len();
        let pusher = MemPusher::with_capacity(data.len());
        let receive = pusher.receive.clone();
        let result = rt.block_on(async move {
            let puller = PullErrOncePuller {
                data: Arc::from(data.as_slice()),
                failed: Arc::new(AtomicBool::new(false)),
            };
            let result = download_multi(
                puller,
                None,
                pusher,
                DownloadOptions {
                    concurrent: 1,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    download_chunks: vec![0..len as u64],
                    pull_timeout: Duration::ZERO,
                    stall_timeout: Duration::ZERO,
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
            while result.event_chain().recv().await.is_ok() {}
            result
        });
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), expected);
    }

    #[test]
    fn a_nonzero_stall_timeout_without_a_time_driver_aborts_the_multi_session() {
        // The supervisor's stall timer needs a time driver; on a runtime
        // without one its task panics. The supervisor guard must cancel the
        // session, the worker must leave its pending stream, and the event
        // channel must close instead of hanging the caller's drain.
        #[derive(Clone)]
        struct PendingPuller;
        impl crate::Puller for PendingPuller {
            type Error = std::convert::Infallible;
            type Prefetched = ();
            fn pull(
                &mut self,
                _range: Option<&ProgressEntry>,
                _prefetched: Option<()>,
            ) -> impl Future<
                Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
            > + Send {
                std::future::ready(Ok(stream::pending::<
                    crate::PullResult<Bytes, std::convert::Infallible>,
                >()))
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        let result = rt.block_on(async {
            let result = download_multi(
                PendingPuller,
                None,
                MemPusher::with_capacity(0),
                DownloadOptions {
                    concurrent: 1,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    download_chunks: vec![0..16],
                    pull_timeout: Duration::ZERO,
                    stall_timeout: Duration::from_secs(60),
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
            while result.event_chain().recv().await.is_ok() {}
            result
        });
        assert!(
            result.is_aborted(),
            "the supervisor's timer panic must abort the session"
        );
    }

    #[test]
    fn a_panicking_prefetched_drop_during_multi_initialization_does_not_abort() {
        // Run in a child process: a double panic aborts the process, which a
        // parent test cannot catch with `catch_unwind`. Two initialization
        // panics are covered with a panicking `Prefetched::drop`: an inverted
        // range in `TaskQueue::new` (which validates the ranges before the
        // prefetched slot is built, so the guarded prefetched value is dropped
        // during that panic's unwind) and a panicking `set_listener` (after the
        // queue was built).
        struct ListenerPanickingSink;

        impl Pusher for ListenerPanickingSink {
            type Error = std::io::Error;

            fn set_listener(&mut self, _: crate::ProgressListener) {
                panic!("set_listener panic");
            }

            fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
                Ok(())
            }

            fn flush(&mut self) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        const CHILD_ENV: &str = "FAST_PULL_MULTI_INIT_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg(
                    "engine::multi::tests::\
                     a_panicking_prefetched_drop_during_multi_initialization_does_not_abort",
                )
                .arg("--nocapture")
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn child test process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "child test failed (a double panic would abort it) or did not run: status {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status,
            );
            return;
        }

        let data = build_mock_data(256);
        let drops = Arc::new(AtomicUsize::new(0));

        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = download_multi(
                PanickingPrefetchPuller {
                    inner: MockPuller::new(&data),
                },
                Some(PanickingPrefetch {
                    drops: drops.clone(),
                }),
                MemPusher::with_capacity(data.len()),
                DownloadOptions {
                    concurrent: 1,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    download_chunks: vec![
                        ProgressEntry { start: 0, end: 10 },
                        ProgressEntry { start: 5, end: 3 },
                    ],
                    pull_timeout: Duration::ZERO,
                    stall_timeout: Duration::ZERO,
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
        }))
        .is_err();
        assert!(rejected, "the reversed range must still panic");
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = download_multi(
                PanickingPrefetchPuller {
                    inner: MockPuller::new(&data),
                },
                Some(PanickingPrefetch {
                    drops: drops.clone(),
                }),
                ListenerPanickingSink,
                DownloadOptions {
                    concurrent: 1,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    download_chunks: vec![0..data.len() as u64],
                    pull_timeout: Duration::ZERO,
                    stall_timeout: Duration::ZERO,
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
        }))
        .is_err();
        assert!(rejected, "the panicking listener must still panic");
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[derive(Clone)]
    struct SetupDropPanicPuller(MockPuller);

    impl crate::Puller for SetupDropPanicPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            prefetched: Option<()>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.0.pull(range, prefetched)
        }
    }

    impl Drop for SetupDropPanicPuller {
        fn drop(&mut self) {
            panic!("puller drop panic");
        }
    }

    struct SetupDropPanicPusher;

    impl Pusher for SetupDropPanicPusher {
        type Error = std::io::Error;

        fn set_listener(&mut self, _: crate::ProgressListener) {}

        fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl Drop for SetupDropPanicPusher {
        fn drop(&mut self) {
            panic!("pusher drop panic");
        }
    }

    #[test]
    fn panicking_puller_and_pusher_drops_during_multi_initialization_do_not_abort() {
        // A valid setup that panics in `spawn_blocking` (no runtime) unwinds
        // through the wrapped puller and pusher; their panicking destructors
        // must not turn that unwind into a process abort. Run in a child
        // process because an abort cannot be caught by the parent test.
        const CHILD_ENV: &str = "FAST_PULL_MULTI_SETUP_DROP_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg(
                    "engine::multi::tests::\
                     panicking_puller_and_pusher_drops_during_multi_initialization_do_not_abort",
                )
                .arg("--nocapture")
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn child test process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "child test failed (a double panic would abort it) or did not run: status {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status,
            );
            return;
        }

        let data = build_mock_data(256);
        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = download_multi(
                SetupDropPanicPuller(MockPuller::new(&data)),
                None,
                SetupDropPanicPusher,
                DownloadOptions {
                    concurrent: 1,
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    download_chunks: vec![0..data.len() as u64],
                    pull_timeout: Duration::ZERO,
                    stall_timeout: Duration::ZERO,
                    min_chunk_size: 1,
                    max_speculative: 1,
                    max_unproductive_pushes: 3,
                },
            );
        }))
        .is_err();
        assert!(rejected, "calling outside a runtime must still panic");
    }

    #[derive(Clone)]
    struct DropPanickingPuller {
        inner: MockPuller,
        drop_panics: Arc<AtomicBool>,
    }

    impl Drop for DropPanickingPuller {
        fn drop(&mut self) {
            assert!(
                !self.drop_panics.swap(false, Ordering::SeqCst),
                "puller drop panic"
            );
        }
    }

    impl crate::Puller for DropPanickingPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.inner.pull(range, prefetched)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_puller_drop_panic_on_worker_completion_cancels_before_the_channel_closes() {
        // The worker completed normally, then dropping its `Shared` state drops
        // the user puller. Its panicking destructor must cancel the root session
        // token before the state's senders drop, so the driver sees the cancel
        // and does not flush a completed-looking download.
        //
        // The timeout is a hang guard only, not a latency bound: under parallel
        // test load, scheduling the worker, driver and supervisor threads can
        // take several seconds before the tiny amount of work runs.
        let mock_data = build_mock_data(256);
        let len = mock_data.len();
        let result = download_multi(
            DropPanickingPuller {
                inner: MockPuller::new(&mock_data),
                drop_panics: Arc::new(AtomicBool::new(true)),
            },
            None,
            MemPusher::with_capacity(len),
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                download_chunks: vec![0..len as u64],
                pull_timeout: Duration::ZERO,
                stall_timeout: Duration::ZERO,
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let aborted_at_close = timeout(Duration::from_secs(30), async {
            while result.event_chain().recv().await.is_ok() {}
            result.is_aborted()
        })
        .await
        .expect("a puller drop panic must not keep the session alive");
        assert!(
            aborted_at_close,
            "the session must be aborted before the event channel closes"
        );
    }
}
