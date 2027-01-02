//! The cheaply cloneable session handle and the shared state it points at.

use crate::Event;
use crate::session::control::{SessionControl, SessionState};
use crate::session::shutdown::ShutdownFlag;
use crate::utils::ForceSend;
use crossfire::{MAsyncRx, mpmc};
use fast_steal::{Executor, TaskQueue};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Shared state of an active download session.
///
/// Owned inside an `Arc` by [`DownloadResult`]. Because all clones of a
/// `DownloadResult` share the **same** `Arc<DownloadResultInner>`, the `Drop`
/// impl below runs exactly once — when the last clone is dropped. That is where
/// the session's owned tasks are torn down: the `JoinSet` of worker futures
/// (inside `task_queue`'s executor) and the supervisor `JoinHandle` drop and
/// abort their futures directly, giving `DownloadResult` `Arc`-style "last
/// owner gone → release" semantics without any cancellation signal object.
///
/// `E::Handle: Send` is required, not incidental: the queue's worker handles
/// live in the shared `TaskQueue`, so without it this type would not be
/// `Send + Sync` and the handle could not honestly be shared across threads
/// (`set_threads` is documented as callable from any of them).
struct DownloadResultInner<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    event_chain: MAsyncRx<mpmc::List<Event<RE, WE>>>,
    /// The work-stealing queue of a multi-threaded session together with the
    /// executor that spawns its workers, or `None` for a single-threaded one.
    ///
    /// The executor is kept for the entire lifetime of the handle so
    /// [`set_threads`](Self::set_threads) can spawn additional workers while the
    /// download is running. It reaches the session's channels through a weak
    /// reference, so retaining it here never keeps a finished session open.
    task_queue: Option<(E, TaskQueue<E::Handle>)>,
    /// The supervisor future, owned here so dropping this inner value aborts
    /// it directly (which in turn aborts the pull task and unparks the blocking
    /// write driver). `None` for a test handle that spawns no tasks.
    _supervisor: Option<tokio::task::JoinHandle<()>>,
    /// Live lower bound on how finely a worker may split a range when it steals,
    /// shared with the session's executor. `None` for a single-threaded session,
    /// which has no work-stealing and so no granularity to change.
    min_chunk_size: Option<Arc<AtomicU64>>,
    /// Private shutdown notification used only to stop the `spawn_blocking`
    /// write driver and to record the session's terminal state. There is no
    /// public token: workers are aborted by dropping their `JoinSet`, not by
    /// observing this flag. Shutdown is terminal: once triggered it never
    /// clears, so `is_aborted` stays `true` for the rest of the session.
    shutdown: ShutdownFlag,
    /// The session's end-state control shared with the write driver and the
    /// supervisor. [`abort`](Self::abort) claims it before triggering shutdown,
    /// so a flush or stall check that is about to report `Stalled` loses the
    /// claim instead of attributing the end to the engine. `None` for a handle
    /// built by the test-only [`DownloadResult::new_for_tests`], which spawns
    /// no tasks.
    control: Option<Arc<SessionControl<RE, WE>>>,
}

impl<E, RE, WE> fmt::Debug for DownloadResultInner<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadResultInner")
            .field("event_chain", &self.event_chain)
            .field("is_aborted", &self.shutdown.is_triggered())
            .finish_non_exhaustive()
    }
}

impl<E, RE, WE> DownloadResultInner<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    /// Cancel the session.
    ///
    /// Claims the end-state control as `aborted` and triggers the private
    /// shutdown signal, which wakes the `spawn_blocking` write driver. The
    /// worker `JoinSet` is **not** touched here — the last handle's `Drop`
    /// aborts it; until then explicit `abort()` lets workers wind down through
    /// their own cooperative shutdown point and finish publishing an in-flight
    /// span. This call does not wait for any task and cannot interrupt a `push`
    /// or `flush` already in progress.
    ///
    /// The end-state control is claimed first, so a flush or stall check that
    /// is about to report [`Event::Stalled`] sees the caller's abort and stays
    /// silent: the engine did not decide this end.
    pub fn abort(&self) {
        if let Some(control) = &self.control {
            control.abort();
        } else {
            self.shutdown.trigger();
        }
    }

    pub fn set_threads(&self, threads: usize) -> Option<()> {
        if let Some(control) = &self.control
            && (control.state() != SessionState::RUNNING || control.is_cancelled())
        {
            // The session is ending or over: its worker channels are closed or
            // closing, so a spawn could not start a worker. Do not let the
            // queue claim waiting ranges for dead registrations that no later
            // sweep would run.
            return None;
        }
        let (executor, task_queue) = self.task_queue.as_ref()?;
        let min = self
            .min_chunk_size
            .as_ref()
            .map_or(1, |live| live.load(Ordering::Relaxed));
        task_queue.set_threads(threads, min, Some(executor))
    }

    /// Set the live minimum chunk size used when a worker next steals work.
    ///
    /// Stored clamped to at least `1`, so `0` means `1`. A no-op for
    /// single-threaded sessions, which have no worker pool.
    pub fn set_min_chunk_size(&self, min_chunk_size: u64) {
        if let Some(live) = &self.min_chunk_size {
            live.store(min_chunk_size.max(1), Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.shutdown.is_triggered()
    }
}

impl<E, RE, WE> Drop for DownloadResultInner<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn drop(&mut self) {
        // Claim the end state and wake the blocking write driver before the
        // owned futures go away, so a flush or stall check cannot report this
        // drop as an engine stall.
        self.abort();
        // Field order: `supervisor` then `task_queue` (holding the executor and
        // its `JoinSet`) drop here, aborting their futures directly. No token
        // is involved in stopping them.
    }
}

/// Handle to an active download session.
///
/// Cheaply cloneable shared handle. The underlying download keeps running as
/// long as **any** clone is alive, and is cancelled only once the last clone is
/// dropped. An explicit [`abort`](Self::abort) signals every task to stop at its
/// next cancellation point without waiting for them.
///
/// `DownloadResult` wraps `Arc<DownloadResultInner>` and exposes the session
/// methods (`abort`, `set_threads`, `set_min_chunk_size`, `is_aborted`) and
/// [`event_chain`](Self::event_chain) directly; each delegates to the inner
/// value. There is intentionally **no** `Deref` impl — `DownloadResultInner`
/// is private, so callers reach session state only through these methods.
///
/// The inner value is held in a `ForceSend`, a deliberately isolated
/// workaround so the handle is `Send` even when it is built inside an `async`
/// block (see that type's module docs).
///
/// Completion is observed by draining the event stream: once the last sender is
/// dropped (the download finished or was aborted) the receiver disconnects, so
/// `while result.recv().await.is_ok() {}` awaits the session end. [`recv`](Self::recv)
/// is the `Send`-safe form of that call; prefer it over
/// `result.event_chain().recv()` in a `tokio::spawn`ed driver.
#[must_use = "dropping the last handle cancels the download"]
pub struct DownloadResult<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    inner: ForceSend<Arc<DownloadResultInner<E, RE, WE>>>,
}

impl<E, RE, WE> fmt::Debug for DownloadResult<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadResult")
            .field("inner", &*self.inner)
            .finish()
    }
}

impl<E, RE, WE> Clone for DownloadResult<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<E, RE, WE> DownloadResult<E, RE, WE>
where
    E: Executor + Send + Sync,
    E::Handle: Send,
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    /// Construct a [`DownloadResult`] from the raw session pieces.
    ///
    /// This is an internal constructor used by
    /// [`download_single`](crate::single::download_single) and
    /// [`download_multi`](crate::multi::download_multi); prefer those entry
    /// points instead of calling this directly.
    ///
    /// `min_chunk_size` is the session's live steal-granularity cell, or `None`
    /// for a single-threaded session (see [`set_min_chunk_size`](Self::set_min_chunk_size)).
    ///
    /// The session gets no shared [`SessionControl`]; the engines use
    /// [`with_control`](Self::with_control) so the write driver and supervisor
    /// share theirs. This method is public only for this crate's own tests
    /// (unit tests and the `tests/` integration tests such as `alloc.rs`): it is
    /// not part of the stable surface and may change or disappear in any
    /// release. Its signature names `crossfire` and `fast-steal` types that this
    /// crate does not re-export, so a downstream caller cannot construct the
    /// arguments anyway; do not depend on it.
    #[doc(hidden)]
    pub fn new_for_tests(
        event_chain: MAsyncRx<mpmc::List<Event<RE, WE>>>,
        task_queue: Option<(E, TaskQueue<E::Handle>)>,
        shutdown: ShutdownFlag,
        min_chunk_size: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            inner: ForceSend::new(Arc::new(DownloadResultInner {
                event_chain,
                task_queue,
                _supervisor: None,
                min_chunk_size,
                shutdown,
                control: None,
            })),
        }
    }

    /// Construct a handle that owns the session's tasks and end-state control.
    pub(crate) fn with_control(
        event_chain: MAsyncRx<mpmc::List<Event<RE, WE>>>,
        task_queue: Option<(E, TaskQueue<E::Handle>)>,
        supervisor: Option<tokio::task::JoinHandle<()>>,
        shutdown: ShutdownFlag,
        min_chunk_size: Option<Arc<AtomicU64>>,
        control: Arc<SessionControl<RE, WE>>,
    ) -> Self {
        Self {
            inner: ForceSend::new(Arc::new(DownloadResultInner {
                event_chain,
                task_queue,
                _supervisor: supervisor,
                min_chunk_size,
                shutdown,
                control: Some(control),
            })),
        }
    }

    /// Access the stream of [`Event`]s emitted during the session.
    ///
    /// The receiver disconnects once every sender is gone: on the normal path
    /// when the download completes (the write driver is the last holder), and
    /// after an abort or panic only once the workers and the driver have wound
    /// down — `abort()` itself only signals, so events already in flight can
    /// still arrive. Draining the receiver is therefore how completion is
    /// awaited. Dropping the last handle cancels the session and drops the
    /// receiver with it.
    ///
    /// The receiver is shared by every clone of the handle: concurrent `recv`
    /// calls on clones split the events between them, each event going to
    /// exactly one caller.
    #[must_use]
    pub fn event_chain(&self) -> &MAsyncRx<mpmc::List<Event<RE, WE>>> {
        &self.inner.event_chain
    }

    /// Await the next event, or `Err` once the session has ended.
    ///
    /// Equivalent to `self.event_chain().recv()`, but returns
    /// `impl Future + Send`, so an enclosing `async` block that awaits it stays
    /// `Send`. Prefer this over `event_chain().recv()` in a `tokio::spawn`ed
    /// driver: the underlying `RecvFuture` is only `Send` through a hand-written
    /// impl that the `async fn` auto-trait leak check does not see through, so
    /// awaiting it inline reintroduces a spurious `higher-ranked lifetime error`.
    /// No allocation when an event is already queued; a call that has to park
    /// registers a waker, which allocates one `Arc` per `recv()` future.
    pub fn recv(
        &self,
    ) -> impl std::future::Future<Output = Result<Event<RE, WE>, crossfire::RecvError>> + Send + '_
    {
        self.inner.event_chain.recv()
    }

    /// Cancel all workers.
    ///
    /// Each worker, the write driver and the pull side stops at its next
    /// cancellation point. This does not wait for them: a `push` or `flush`
    /// already in progress runs to completion (and its listener may still fire),
    /// and the sink is dropped once the driver observes the signal.
    ///
    /// The abort is also recorded in the session's end-state control, so a
    /// flush or stall check that is about to report [`Event::Stalled`] sees
    /// it and stays silent: the engine did not decide this end.
    ///
    /// Safe to call multiple times and safe to call while other clones of the
    /// owning [`DownloadResult`] are still alive. The implicit drop-based
    /// cancellation (on the last clone) becomes a no-op once this has run.
    pub fn abort(&self) {
        self.inner.abort();
    }

    /// Adjust the worker thread count of a running multi-threaded session.
    ///
    /// The minimum chunk size used while growing is the session's live value,
    /// set independently with [`set_min_chunk_size`](Self::set_min_chunk_size)
    /// (or the configured value until then).
    ///
    /// May be called from any thread, including one that is not inside a tokio
    /// runtime: workers are spawned on the handle the session was created on.
    /// (Creating the session itself still requires a runtime.) If that runtime
    /// has already shut down, `spawn` drops the worker without running it — it
    /// does not panic: the queue registers the dropped value as a dead worker,
    /// and a later liveness sweep would return its unclaimed range to the waiting
    /// list. In a shut-down runtime no worker is left to run that sweep (or claim
    /// the range), and a session whose workers are all gone cannot be restarted,
    /// so the range simply stays where it is.
    ///
    /// Growing spawns workers for ranges still waiting in the queue, or splits a
    /// range off the busiest running worker when nothing is waiting. Shrinking
    /// aborts the surplus workers and returns their ranges to the queue for the
    /// survivors to steal. No-op for single-threaded sessions, which have no
    /// task queue.
    ///
    /// A cancelled or finished session cannot be grown: once it has been aborted,
    /// stalled, completed, or is already flushing, `set_threads` returns without
    /// touching the work queue, so no waiting range is claimed for a worker that
    /// could not run. A session ends when its last worker exits, and it cannot be
    /// restarted. Shrinking is clamped to a minimum of one worker by the
    /// scheduler, so `set_threads(0)` keeps a single worker alive rather than
    /// ending the session. The session terminates only when that last (clamped)
    /// worker exits on its own.
    ///
    /// This never touches the [`abort`](Self::abort) token: abort is terminal and
    /// cannot be undone by resizing, so [`is_aborted`](Self::is_aborted) stays
    /// `true` across any later `set_threads` call. A growth that races a
    /// concurrent abort may still spawn a worker while the session is still
    /// running; that worker observes the cancelled token and exits without
    /// pulling, and the aborted session is never resumed.
    pub fn set_threads(&self, threads: usize) {
        self.inner.set_threads(threads);
    }

    /// Set the minimum chunk size used when a worker next steals work.
    ///
    /// Bounds how finely a running worker may split a range to take a share of a
    /// peer's work: a range is only halved when at least `min_chunk_size * 2`
    /// bytes remain. `0` is stored as `1`. The new value takes effect on the next
    /// steal — there is no need to also call [`set_threads`](Self::set_threads) —
    /// and it is also the granularity used to split ranges the next time the pool
    /// grows.
    ///
    /// A no-op for single-threaded sessions, which have no worker pool.
    pub fn set_min_chunk_size(&self, min_chunk_size: u64) {
        self.inner.set_min_chunk_size(min_chunk_size);
    }

    /// Whether the session has been (or is being) cancelled.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.inner.is_aborted()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    #![allow(clippy::cast_possible_truncation)]
    use crate::MemPusher;
    use crate::mock::{MockPuller, build_mock_data};
    use crate::multi::{DownloadOptions, download_multi};
    use crate::{Event, ProgressEntry, PullResult, PullStream, Puller};
    use bytes::Bytes;
    use futures::{StreamExt, stream};
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use tokio::time::{Duration, sleep, timeout};

    /// A [`Puller`] that stalls for `delay` before yielding a range in one piece,
    /// so a test can resize the worker pool while the download is still running.
    #[derive(Debug, Clone)]
    struct SlowPuller {
        data: Arc<[u8]>,
        delay: Duration,
    }
    impl Puller for SlowPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            type PullItem = PullResult<Bytes, std::convert::Infallible>;
            let owned: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            let delay = self.delay;
            async move {
                sleep(delay).await;
                let items: Vec<PullItem> = vec![Ok(Bytes::from(owned))];
                Ok(stream::iter(items))
            }
        }
    }

    /// A [`Puller`] that yields its range in small pieces with a pause between
    /// each, so a shrink that aborts a worker lands *mid-range* instead of on a
    /// clean boundary. That is the shape which exercises cursor hand-off: the
    /// reclaimed range must resume from the advanced cursor, without dropping or
    /// re-delivering the bytes the aborted worker had already pushed.
    #[derive(Debug, Clone)]
    struct ChunkedPuller {
        data: Arc<[u8]>,
        piece: usize,
        delay: Duration,
    }
    impl Puller for ChunkedPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            let owned: Vec<u8> = match range {
                Some(r) => self.data[r.start as usize..r.end as usize].to_vec(),
                None => self.data.to_vec(),
            };
            let piece = self.piece;
            let delay = self.delay;
            async move {
                Ok(
                    stream::unfold(Bytes::from(owned), move |mut buf| async move {
                        if buf.is_empty() {
                            return None;
                        }
                        let next = buf.split_to(piece.min(buf.len()));
                        sleep(delay).await;
                        Some((Ok(next), buf))
                    })
                    .boxed(),
                )
            }
        }
    }

    /// Deterministic xorshift64. A churn schedule driven by a fixed seed keeps a
    /// failure reproducible instead of turning the test into a lottery.
    fn next_rand(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    /// Eight equally sized ranges over `size` bytes, so a one-worker session
    /// leaves seven of them waiting in the queue.
    fn eight_chunks(size: u64) -> Vec<ProgressEntry> {
        let step = size / 8;
        (0..8).map(|i| i * step..(i + 1) * step).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_result_debug_and_set_threads() {
        let mock_data = build_mock_data(1024);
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
                concurrent: 4,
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
        // `Debug` of `DownloadResultInner` is reached through `DownloadResult`'s
        // own `Debug` impl, which forwards to the inner value.
        let _ = format!("{result:?}");
        // Exercises the forwarding and the inner task-queue adjustment.
        result.set_threads(4);
        // Await completion by draining `event_chain`: it disconnects once
        // every sender is gone.
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_result_clone_and_set_threads_no_queue() {
        use crate::single::download_single;
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        // Single-threaded sessions have no task queue, so `set_threads` is a no-op.
        let result = download_single(
            puller,
            None,
            pusher,
            crate::single::DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        // `DownloadResult` is `Clone`.
        let _clone = result.clone();
        result.set_threads(4);
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn a_clone_keeps_the_session_alive_after_the_original_drops() {
        // The session is cancelled only when the **last** handle goes. Dropping
        // the original while a clone is alive must not abort the download.
        let mock_data = build_mock_data(1024);
        let puller = SlowPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(20),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        let clone = result.clone();
        drop(result);
        timeout(Duration::from_secs(10), async {
            while clone.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("the clone must keep the session alive");
        assert!(!clone.is_aborted(), "the download must complete normally");
        assert_eq!(&**receive.lock(), mock_data);
    }

    /// A sink that records its own drop, so a test can observe the write driver
    /// exiting.
    struct DropFlagSink(Arc<std::sync::atomic::AtomicBool>);

    impl crate::Pusher for DropFlagSink {
        type Error = std::io::Error;

        fn push(&mut self, _: &crate::ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl Drop for DropFlagSink {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn dropping_the_last_handle_cancels_the_session() {
        // Dropping the last handle is the implicit `abort()`: the worker stops,
        // the write driver returns and the sink is dropped. A puller that would
        // otherwise run for a minute proves the end came from the drop.
        let mock_data = build_mock_data(1024);
        let puller = SlowPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_secs(60),
        };
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let result = download_multi(
            puller,
            None,
            DropFlagSink(dropped.clone()),
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 16,
                download_chunks: vec![0..mock_data.len() as u64],
                pull_timeout: Duration::from_secs(60),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        // Let the worker enter its pull before the handle goes away.
        sleep(Duration::from_millis(50)).await;
        drop(result);
        timeout(Duration::from_secs(5), async {
            while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropping the last handle must cancel the session");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_zero_keeps_one_worker_alive() {
        // The scheduler clamps a shrink to one worker, so `set_threads(0)` must
        // not end the session; the remaining worker finishes the download.
        let mock_data = build_mock_data(8 * 1024);
        let download_chunks = eight_chunks(mock_data.len() as u64);
        let puller = ChunkedPuller {
            data: Arc::from(mock_data.as_slice()),
            piece: 512,
            delay: Duration::from_millis(1),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 4,
                retry_gap: Duration::from_millis(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );
        result.set_threads(0);
        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("set_threads(0) must keep a worker running");
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), mock_data);
    }

    // Pins the `is_aborted` interaction with `set_threads`: a *live*
    // (never-aborted) session keeps `is_aborted() == false` after `set_threads`,
    // while an *already-aborted* session stays aborted — the flag is a one-way
    // latch, so `is_aborted()` cannot report a false "live" state for a cancelled
    // download.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::single_range_in_vec_init)]
    async fn set_threads_does_not_unabort_an_aborted_session() {
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 4,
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
        // Live session: flag starts false and must stay false after a resize.
        assert!(!result.is_aborted());
        result.set_threads(4);
        assert!(!result.is_aborted());
        // Now abort: flag is true and must *stay* true across a later resize.
        result.abort();
        assert!(result.is_aborted());
        result.set_threads(4);
        assert!(result.is_aborted());
        while result.event_chain().recv().await.is_ok() {}
    }

    // Growing the pool of a *running* session must actually put more workers to
    // work. The session starts with a single worker and seven ranges waiting;
    // if the growth were a no-op, every `Pulling` event would carry worker id 0.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_growth_spawns_additional_workers() {
        let mock_data = build_mock_data(8 * 1024);
        let download_chunks = eight_chunks(mock_data.len() as u64);
        let puller = SlowPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(80),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );

        // Resize while the lone worker is still stalled on its first range.
        let grower = result.clone();
        tokio::spawn(async move {
            sleep(Duration::from_millis(30)).await;
            grower.set_threads(8);
        });

        let mut pulling_ids = BTreeSet::new();
        while let Ok(e) = result.event_chain().recv().await {
            if let Event::Pulling(id) = e {
                pulling_ids.insert(id);
            }
        }
        assert!(
            pulling_ids.len() > 1,
            "growth spawned no additional worker (pulling ids: {pulling_ids:?})"
        );
        assert_eq!(&**receive.lock(), mock_data);
    }

    // `set_threads` may be called from a thread that has no runtime context (a
    // GUI thread, an FFI callback). Workers must be spawned on the session's
    // runtime handle instead of the caller's thread-local context: otherwise the
    // call panics after the queue already took a range out of `waiting`, and
    // that range is never downloaded.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_from_a_thread_outside_the_runtime() {
        let mock_data = build_mock_data(8 * 1024);
        let download_chunks = eight_chunks(mock_data.len() as u64);
        let puller = SlowPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(80),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );

        // A plain OS thread is outside every tokio runtime context, so a
        // thread-local `tokio::spawn` would panic here.
        let grower = result.clone();
        std::thread::spawn(move || grower.set_threads(4))
            .join()
            .expect("set_threads must not panic outside a runtime");

        result.abort();
        while result.event_chain().recv().await.is_ok() {}
    }

    // The mirror image of the test above: a worker spawned by a growth that
    // races an `abort` must observe the abort latch and exit without pulling, so
    // the session still finalizes promptly instead of resuming.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_growth_after_abort_does_not_resume() {
        let mock_data = build_mock_data(8 * 1024);
        let download_chunks = eight_chunks(mock_data.len() as u64);
        let puller = SlowPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(150),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 1,
                max_unproductive_pushes: 3,
            },
        );

        result.abort();
        result.set_threads(8);
        // Await termination by draining `event_chain`; the timeout guards
        // against a hang.
        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("the session hung after abort followed by growth");
        assert!(
            receive.lock().len() < mock_data.len(),
            "an aborted session must not be resumed by a later resize"
        );
    }

    // Repeatedly resizing a *running* pool in both directions must never corrupt
    // the download. Each shrink aborts live workers and reclaims their ranges
    // mid-flight; each growth hands those ranges to fresh workers. A cursor
    // hand-off that is off by even one piece shows up here as missing or
    // duplicated bytes, which a single grow-once test cannot catch. The pieces
    // are small and paced so the churn lands inside a range rather than on a
    // boundary, and the schedule is seeded so any failure reproduces exactly.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_random_churn_preserves_all_bytes() {
        let mock_data = build_mock_data(64 * 1024);
        let download_chunks = eight_chunks(mock_data.len() as u64);
        let puller = ChunkedPuller {
            data: Arc::from(mock_data.as_slice()),
            piece: 512,
            delay: Duration::from_millis(2),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 4,
                retry_gap: Duration::from_millis(10),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        // Never resize to zero: `0` is clamped to one worker by the scheduler,
        // but the churn schedule is meant to span real pool sizes, so it stays
        // in 1..=8 rather than spending turns on the clamp.
        let churner = result.clone();
        let probe = receive.clone();
        let total = mock_data.len();
        let churn = tokio::spawn(async move {
            let mut state = 0x2545_F491_4F6C_DD1D_u64;
            let mut seen = BTreeSet::new();
            // Resizes landing after the last byte is written prove nothing, so
            // count the ones that actually hit a still-running download.
            let mut inflight = 0usize;
            for _ in 0..40 {
                let threads = (next_rand(&mut state) % 8 + 1) as usize;
                seen.insert(threads);
                if probe.lock().len() < total {
                    inflight += 1;
                }
                churner.set_threads(threads);
                sleep(Duration::from_millis(3)).await;
            }
            // Leave a healthy pool behind so the remaining ranges drain.
            churner.set_threads(8);
            (seen, inflight)
        });

        let chunk_count = download_chunks.len();
        let mut pulling_total = 0usize;
        while let Ok(e) = result.event_chain().recv().await {
            if matches!(e, Event::Pulling(_)) {
                pulling_total += 1;
            }
        }
        let (seen, inflight) = churn.await.unwrap();
        assert!(
            seen.len() > 2,
            "churn never varied the pool size, so nothing was exercised: {seen:?}"
        );
        // Without this the test could silently degrade into a no-op: a download
        // that outran the churn loop would take every resize on a dead session.
        assert!(
            inflight > 0,
            "every resize landed after the download finished, so no running pool was churned"
        );
        // Reclaimed ranges are handed out again, so a pool that really churned
        // pulls far more often than once per chunk.
        assert!(
            pulling_total > chunk_count,
            "ranges were never redistributed ({pulling_total} pulls for {chunk_count} chunks)"
        );
        assert_eq!(
            &**receive.lock(),
            mock_data,
            "repeated resizing corrupted the downloaded bytes"
        );
    }

    /// A high-frequency churn of *both* live setters at once (pool size and
    /// granularity) must leave the download intact. Unlike the threads-only
    /// churn, this stresses the granularity cell being written concurrently with
    /// every worker's steal. The schedule is seeded and the granularity is
    /// varied across the `split_two` boundary (`>= 2 * piece`) and beyond, and
    /// reset small at the end so the remaining ranges can drain.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_and_min_chunk_size_churn_preserves_all_bytes() {
        let mock_data = build_mock_data(64 * 1024);
        let download_chunks = eight_chunks(mock_data.len() as u64);
        let puller = ChunkedPuller {
            data: Arc::from(mock_data.as_slice()),
            piece: 512,
            delay: Duration::from_millis(2),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_multi(
            puller,
            None,
            pusher,
            DownloadOptions {
                concurrent: 4,
                retry_gap: Duration::from_millis(10),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        let churner = result.clone();
        let probe = receive.clone();
        let total = mock_data.len();
        let churn = tokio::spawn(async move {
            let mut state = 0x9E37_79B9_7F4A_7C15_u64;
            let mut threads_seen = BTreeSet::new();
            let mut mins_seen = BTreeSet::new();
            let mut inflight = 0usize;
            for _ in 0..40 {
                let threads = (next_rand(&mut state) % 8 + 1) as usize;
                // Straddle the split boundary (`2 * piece == 1024`) and go well
                // past it, so both "can split" and "cannot split" are exercised.
                let min = match next_rand(&mut state) % 4 {
                    0 => 1,
                    1 => 512,
                    2 => 1024,
                    _ => 4096,
                };
                threads_seen.insert(threads);
                mins_seen.insert(min);
                if probe.lock().len() < total {
                    inflight += 1;
                }
                churner.set_threads(threads);
                churner.set_min_chunk_size(min);
                sleep(Duration::from_millis(3)).await;
            }
            // Leave a healthy pool and a permissive granularity behind so the
            // remaining ranges can still be split and drained.
            churner.set_threads(8);
            churner.set_min_chunk_size(1);
            (threads_seen, mins_seen, inflight)
        });

        let mut pulling_total = 0usize;
        while let Ok(e) = result.event_chain().recv().await {
            if matches!(e, Event::Pulling(_)) {
                pulling_total += 1;
            }
        }
        let (threads_seen, mins_seen, inflight) = churn.await.unwrap();
        assert!(
            threads_seen.len() > 2,
            "churn never varied the pool size: {threads_seen:?}"
        );
        assert!(
            mins_seen.len() > 2,
            "churn never varied the granularity: {mins_seen:?}"
        );
        assert!(
            inflight > 0,
            "every churn step landed after the download finished"
        );
        assert!(
            pulling_total >= download_chunks.len(),
            "ranges were never redistributed ({pulling_total} pulls)"
        );
        assert_eq!(
            &**receive.lock(),
            mock_data,
            "churning threads and granularity together corrupted the bytes"
        );
    }

    // Growing a session that has already ended (aborted, stalled, completed, or
    // flushing) must be a no-op: the worker channels are closed or closing, so
    // the queue must not claim waiting ranges for a dead registration whose
    // worker can never run. Before the guard, `TaskQueue::set_threads` called
    // the executor for every waiting range and returned `Some(())`.
    #[test]
    fn set_threads_does_not_claim_ranges_once_the_session_is_over() {
        use super::DownloadResult;
        use crate::session::clock::ProgressClock;
        use crate::session::control::{SessionControl, SessionState};
        use crate::session::shutdown::ShutdownFlag;
        use crossfire::mpmc;
        use fast_steal::{ArmedTask, Executor, Handle, TaskQueue};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingExecutor {
            spawns: Arc<AtomicUsize>,
        }
        struct CountingHandle;
        impl Handle for CountingHandle {
            fn abort(&mut self) {}
        }
        impl Executor for CountingExecutor {
            type Handle = CountingHandle;
            fn execute(
                &self,
                task: ArmedTask,
                _queue: TaskQueue<CountingHandle>,
            ) -> CountingHandle {
                self.spawns.fetch_add(1, Ordering::SeqCst);
                drop(task);
                CountingHandle
            }
        }

        let make = |stall_timeout: Duration| {
            let (tx, rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
            let shutdown = ShutdownFlag::new();
            let clock = Arc::new(ProgressClock::new());
            let control = Arc::new(SessionControl::new(
                &tx,
                shutdown.clone(),
                clock,
                stall_timeout,
            ));
            let spawns = Arc::new(AtomicUsize::new(0));
            let executor = CountingExecutor {
                spawns: spawns.clone(),
            };
            let queue = TaskQueue::new([0..10u64, 10..20].into_iter());
            let result = DownloadResult::with_control(
                rx,
                Some((executor, queue)),
                None,
                shutdown,
                None,
                control.clone(),
            );
            (result, spawns, control)
        };

        let check_noop = |label: &str,
                          result: &DownloadResult<CountingExecutor, (), std::io::Error>,
                          spawns: &Arc<AtomicUsize>| {
            result.set_threads(2);
            assert_eq!(
                spawns.load(Ordering::SeqCst),
                0,
                "{label} must not claim waiting ranges"
            );
        };

        // Sanity check: a live session still grows through the executor.
        let (live, spawns, _control) = make(Duration::ZERO);
        live.set_threads(2);
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            2,
            "a running session must still spawn workers"
        );
        drop(live);

        let (aborted, spawns, _control) = make(Duration::ZERO);
        aborted.abort();
        check_noop("an aborted session", &aborted, &spawns);
        drop(aborted);

        let (completed, spawns, control) = make(Duration::ZERO);
        assert!(control.begin_flush());
        assert!(control.complete());
        check_noop("a completed session", &completed, &spawns);
        drop(completed);

        let (cancelled, spawns, control) = make(Duration::ZERO);
        control.shutdown().trigger();
        check_noop("a directly triggered shutdown", &cancelled, &spawns);
        drop(cancelled);

        let (flushing, spawns, control) = make(Duration::ZERO);
        assert!(control.begin_flush());
        assert_eq!(control.state(), SessionState::FLUSHING);
        check_noop("a flushing session", &flushing, &spawns);
        drop(flushing);

        let timeout = Duration::from_millis(20);
        let (stalled, spawns, control) = make(timeout);
        assert!(
            control
                .on_stall_timeout(std::time::Instant::now() + timeout + Duration::from_millis(1))
        );
        assert_eq!(control.state(), SessionState::STALLED);
        check_noop("a stalled session", &stalled, &spawns);
        drop(stalled);
    }
}
