//! Top-level download orchestration: session handle plus single- and
//! multi-threaded entry points.
//!
//! [`download_single`] runs a sequential pull, while
//! [`download_multi`](crate::multi::download_multi) splits the work across
//! concurrent workers with work-stealing. Both return a [`DownloadResult`], a
//! cheaply cloneable handle that keeps the session alive until the last clone is
//! dropped (or [`DownloadResult::abort`] is called).
//!
//! This module is the single-threaded, sequential entry point: one pull task
//! feeds the write driver in order.

use crate::engine;
use crate::engine::wait::PUSH_POLL;
use crate::engine::write::Received;
use crate::session::assembly::{self, SessionParts};
use crate::session::panic::{ArmedFuture, CatchUnwindDrop, CompletionGuard};
use crate::{DownloadResult, ProgressEntry, Puller, Pusher, multi::TokioExecutor};
use bytes::Bytes;
use core::time::Duration;
use crossfire::{RecvTimeoutError, spsc};

/// Options for a single-threaded download.
///
/// Not `#[non_exhaustive]`: adding a field is a breaking change for callers that
/// build it literally.
#[derive(Debug, Clone, Copy)]
pub struct DownloadOptions {
    /// Delay before retrying a failed pull or push.
    ///
    /// [`Duration::ZERO`] disables the backoff: a failed pull or push is retried
    /// immediately, as fast as the loop can spin. Combined with a zero
    /// [`stall_timeout`](Self::stall_timeout), which turns the stall timer off,
    /// and a zero [`max_unproductive_attempts`](Self::max_unproductive_attempts),
    /// a puller that fails permanently leaves the session with no terminating
    /// condition, and the unbounded event channel grows at memory speed for as
    /// long as the caller does not drain it. `max_unproductive_attempts` counts
    /// only attempts that *end* (an irrecoverable stream error, a failed request,
    /// or an early clean end); a stream that keeps returning a **recoverable**
    /// error is retried on the same stream after this gap and is never counted,
    /// so a zero gap spins there until the stall timer or the caller stops it. A
    /// sink that rejects push after push without accepting a byte is bounded by
    /// [`max_unproductive_pushes`](Self::max_unproductive_pushes) instead;
    /// setting that to `0` too leaves a permanently failing sink unbounded as
    /// well. The final flush retries are floored at a millisecond, which caps
    /// their rate but not their total: with both bounds disabled they continue
    /// until the caller aborts.
    ///
    /// A nonzero gap constructs a tokio timer when a retry waits, so the
    /// runtime must have a time driver enabled (`enable_time` or `enable_all`).
    /// [`Duration::ZERO`] uses no timer and works on a runtime without a time
    /// driver.
    pub retry_gap: Duration,
    /// Capacity of the bounded pull→push queue, counted in **slots**, not bytes.
    ///
    /// A full queue applies backpressure: the pull task waits instead of
    /// producing another chunk. The bytes are not bounded by this value — each
    /// slot holds one chunk handed over by the puller, and a chunk may pin the
    /// whole buffer it was sliced from — so the in-flight memory is about
    /// `push_queue_cap × chunk size`. The puller decides the chunk size; this
    /// crate does not cap it.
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
    /// TLS), or the first request is killed before it can deliver anything.
    ///
    /// The supervisor's stall timer observes this wall-clock window for the
    /// whole session, including a `push` call that is blocked inside the sink:
    /// there is no cancellation point inside the sink, so the call runs to
    /// completion, but a single `push` that outlives the window is judged
    /// stalled — even if it later returns `Ok`, the driver sees the cancelled
    /// session on its next step and abandons it without flushing. Only the final
    /// flush is protected from the stall timer (entering it claims the session
    /// and clears the timer), and its own window is consulted only between
    /// attempts: a `flush` that is already executing is waited out and only its
    /// result is judged.
    ///
    /// Retrying a final flush is bounded by the same window, but the window
    /// starts at the first failure after the last beat rather than at the last
    /// progress itself: every beat restarts it, so a flush whose sink reports
    /// the bytes it persists is never cut off; only a flush that reports nothing
    /// is abandoned after `stall_timeout`, reporting [`crate::Event::Stalled`] exactly
    /// like the stall timer does. When this window is disabled, a flush that
    /// keeps failing without moving anything is still bounded by
    /// [`max_unproductive_pushes`](Self::max_unproductive_pushes); with both
    /// disabled it retries until the caller aborts.
    ///
    /// [`Duration::ZERO`] disables the guard. A nonzero timeout arms the
    /// supervisor's stall timer, so the runtime must have a time driver enabled
    /// (`enable_time` or `enable_all`); a zero timeout never constructs a timer
    /// and needs none. A timeout so large that adding the remaining window to
    /// the current instant overflows `Instant` (for example `Duration::MAX`)
    /// never fires, like a disabled timer.
    pub stall_timeout: Duration,
    /// How many consecutive unproductive restarts are tolerated before the
    /// session is cancelled.
    ///
    /// A pull error that leaves the stream unusable abandons the attempt and
    /// restarts it from byte 0, because a server without range support has no
    /// cursor to resume from. Every attempt that ends without getting past the
    /// furthest byte reached so far counts as unproductive, whichever way it
    /// ended: an irrecoverable stream error, a failed `pull` request, or a
    /// stream that simply ends early. Every delivered chunk still counts as
    /// progress for [`stall_timeout`](Self::stall_timeout), so a source that
    /// keeps sending the same prefix and failing would otherwise restart
    /// forever. After `max` consecutive unproductive restarts, the session
    /// stays alive for one more attempt; when *that* one also makes no progress
    /// the session is cancelled and `is_aborted()` reports the truncated
    /// download. `1` therefore means "one retry". (This type has no `Default`,
    /// so the value has no default of its own.)
    ///
    /// `0` disables this bound: the restarts are then limited only by
    /// [`stall_timeout`](Self::stall_timeout), which a source that delivers
    /// anything keeps at bay.
    ///
    /// This counter only covers pull restarts. A rejected push has its own
    /// bound, [`max_unproductive_pushes`](Self::max_unproductive_pushes).
    pub max_unproductive_attempts: u32,
    /// Consecutive pushes that accept no byte before the session is cancelled.
    ///
    /// The write driver tolerates this many consecutive zero-progress pushes and
    /// gives up on the next: the token is cancelled, the sink is left unflushed,
    /// the buffered bytes are discarded and [`is_aborted`] reports the truncated
    /// download. A push that persists a prefix (or succeeds) counts as progress
    /// and resets the count, and so does a write the sink reports through its
    /// progress listener. The same counter also bounds a final flush that keeps
    /// failing without a listener report. This is the same "tolerate N, end on
    /// the next" rule as [`max_unproductive_attempts`](Self::max_unproductive_attempts),
    /// applied to pushes and flush attempts instead of pull restarts.
    ///
    /// This is a new bound, not a preserved one: before the option existed this
    /// engine did not bound rejected pushes at all, so a sink that rejected
    /// everything was retried until [`stall_timeout`](Self::stall_timeout) or a
    /// caller's abort. A caller that set `max_unproductive_attempts` to tune the
    /// sink side must now set this option instead; `max_unproductive_attempts`
    /// bounds only pull restarts. (This type has no `Default`, so the value has
    /// no default of its own.)
    ///
    /// `0` disables this bound only: the sequential restarts are still bounded
    /// by [`max_unproductive_attempts`](Self::max_unproductive_attempts), and a
    /// permanently failing sink or flush is then limited only by
    /// [`stall_timeout`](Self::stall_timeout) or a caller's abort.
    ///
    /// [`is_aborted`]: crate::DownloadResult::is_aborted
    pub max_unproductive_pushes: u32,
}

/// Start a single-threaded sequential download.
///
/// The puller fetches the entire file sequentially, chunk by chunk.
/// Supports retries and progress events via [`DownloadResult`].
///
/// `prefetched` is a response opened ahead of time; the first attempt (which
/// always starts at byte 0) consumes it, and later retries get `None`.
///
/// # Completion
///
/// The end of the pull stream — `Ok(None)` from `try_next` — normally ends the
/// download: the pull task stops claiming and the push driver flushes whatever
/// it was given, so an empty source is a completed download.
///
/// A [`PullStream`](crate::PullStream) carries no total length, so when the
/// source does not declare one there is nothing to compare an end against: the
/// end of the stream *is* the completion signal, and a body truncated by the
/// server is indistinguishable from a genuinely short file. Completeness is the
/// caller's check — an HTTP layer verifies `Content-Length`/`Range` against the
/// bytes received. This crate cannot detect the difference, and it never
/// reports a stream as incomplete just because it stopped.
///
/// The one exception is a stream that ends *before* the furthest byte an earlier
/// attempt reached: the sink then still holds stale bytes past the end, which the
/// new attempt did not overwrite. Reporting success would rename a corrupt file,
/// so such an attempt is counted as unproductive (like a failed one) and the
/// download restarts from byte 0 instead, after
/// [`retry_gap`](DownloadOptions::retry_gap) like every other restart. The
/// puller is rebuilt for that restart, exactly as for an error: the ended stream
/// is treated as a failed attempt, so the next one gets a fresh client.
///
/// This differs from [`download_multi`](crate::multi::download_multi), where an
/// ended stream only ends the pull attempt and the same range is requested again
/// on the kept puller.
///
/// An irrecoverable pull error abandons the attempt and restarts it from byte 0
/// (there is no cursor to resume from on a server without Range support). Once
/// more than
/// [`max_unproductive_attempts`](DownloadOptions::max_unproductive_attempts)
/// consecutive restarts fail to get past the furthest attempt so far, the
/// session is cancelled instead of retrying forever; `is_aborted()` then reports
/// the truncated download. The sink's zero-progress bound is separate: after
/// more than
/// [`max_unproductive_pushes`](DownloadOptions::max_unproductive_pushes)
/// consecutive pushes (or final-flush attempts) that move no byte the session is
/// cancelled too, and the flush is skipped, so even the bytes a decorator holds
/// are discarded.
///
/// The session is finished once the push driver has drained `rx_push` and
/// flushed; the `event_chain` sender lives inside that driver, so it is dropped
/// when the driver returns and the receiver disconnects. Draining
/// `event_chain` is therefore the way to await completion. A panic in the pull
/// task or in the blocking push driver cancels the session instead of letting a
/// truncated download look like a clean one; the senders are dropped as both
/// sides exit, so the same drain observes it. Normal cancellation (via
/// `abort()`) is observed: the pull task is force-aborted and the push driver
/// returns without flushing, so any buffered bytes are discarded and the file
/// is left incomplete. Completion is still detected by draining `event_chain`,
/// because the senders are dropped when both sides exit.
///
/// # Panics
///
/// Must be called from within a tokio runtime: the pull task, the supervisor
/// and the push driver (`spawn_blocking`) are spawned, and all of those panic
/// outside a runtime.
///
/// Any nonzero timeout or backoff ([`retry_gap`](DownloadOptions::retry_gap),
/// [`stall_timeout`](DownloadOptions::stall_timeout)) uses `tokio::time`
/// timers when it is used, which require the runtime to have a time driver
/// enabled (`enable_time` or `enable_all`); without one the timer panics inside
/// the task (the supervisor here), and its guard aborts the session. Zero
/// values never construct a timer, so the all-zero configuration runs on a
/// runtime without a time driver.
#[allow(clippy::too_many_lines)]
pub fn download_single<R: Puller, W: Pusher>(
    puller: R,
    prefetched: Option<R::Prefetched>,
    pusher: W,
    options: DownloadOptions,
) -> DownloadResult<TokioExecutor<R, W::Error>, R::Error, W::Error> {
    const ID: usize = 0;
    // Guard the user values through every fallible initialization step before
    // the session control exists. A panic during setup would otherwise drop
    // them while unwinding, and a panicking destructor would abort the process.
    let puller = CatchUnwindDrop::new(puller);
    let prefetched = CatchUnwindDrop::new(prefetched);
    let mut pusher = CatchUnwindDrop::new(pusher);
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
    let (tx_push, rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(push_queue_cap);
    let puller = CatchUnwindDrop::with_cancel(puller.disarm(), control.clone());
    let prefetched = CatchUnwindDrop::with_cancel(prefetched.disarm(), control.clone());
    let pusher = CatchUnwindDrop::with_cancel(pusher.disarm(), control.clone());
    // Claim `aborted` and cancel the session if a later setup step panics.
    // Declared after `tx_push` so it drops (cancelling) before the queue sender
    // disconnects and could let the write driver enter its flush.
    let mut setup_guard = CompletionGuard::new(control.clone());
    let (push_handle, push_thread) = assembly::spawn_write_driver(
        control.clone(),
        tx.clone(),
        pusher.disarm(),
        move || match rx_push.recv_timeout(PUSH_POLL) {
            Ok((spin, data)) => Received::Item((ID, spin, data)),
            Err(RecvTimeoutError::Timeout) => Received::Timeout,
            Err(RecvTimeoutError::Disconnected) => Received::Closed,
        },
        options.retry_gap,
        options.max_unproductive_pushes,
        |_| (),
    );

    // The outer guard is armed before the spawn and owned by `ArmedFuture`,
    // whose field order drops it **before** the future: a pull future dropped
    // **before its first poll** (a runtime shut down right after
    // `download_single` returns) then claims `aborted` and cancels the token
    // before its captured senders go away, without relying on the compiler's
    // capture drop order. The user values are already wrapped in
    // `CatchUnwindDrop` before they are captured, so their destructors stay
    // guarded even when the body never runs.
    let pull_guard = CompletionGuard::new(control.clone());
    let pull_control = control.clone();
    let pull_handle = tokio::spawn(ArmedFuture::new(pull_guard, async move {
        // An attempt that fails irrecoverably restarts from byte 0, so a
        // puller that always delivers the same prefix and then fails would
        // repeat forever: every delivered chunk beats the stall clock, which
        // therefore never fires. The pull policy counts the attempts that fail
        // to get further than the best one so far and ends the session once
        // they pile up; `max_unproductive_attempts` of `0` keeps the old
        // retry-forever behaviour and leaves the stall timer as the only bound.
        let mut mode = engine::Mode::Sequential(engine::Sequential {
            puller,
            prefetched,
            tx,
            tx_push,
            clock,
            control: pull_control.clone(),
            policy: engine::PullPolicy::new(options.max_unproductive_attempts, options.retry_gap),
            downloaded: 0,
        });
        // A body-local guard declared after `mode` claims `aborted` and cancels
        // before the mode drops its senders on a panic/unwind after polling;
        // the outer `ArmedFuture` guard covers drops before the first poll and
        // while pending. On a normal exit `complete` makes both drops no-ops.
        let mut completion_guard = CompletionGuard::new(pull_control);
        mode.drive().await;
        completion_guard.complete();
    }));

    let supervisor =
        assembly::spawn_supervisor(control.clone(), Some(pull_handle), push_handle, push_thread);
    let result =
        DownloadResult::with_control(event_chain, None, Some(supervisor), shutdown, None, control);
    setup_guard.complete();
    result
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_possible_truncation)]
    use super::*;
    use crate::BufWriterPusher;
    use crate::Event;
    use crate::utils::testkit::{FailingSink, FlushPanickingSink};
    use crate::{
        MemPusher, Merge, ProgressEntry,
        mock::{MockPuller, build_mock_data},
    };
    use futures::StreamExt;
    use futures::stream;
    use std::sync::OnceLock;
    use std::vec;
    use tokio::sync::watch;
    use tokio::time::{sleep, timeout};
    use vec::Vec;

    #[tokio::test]
    async fn test_sequential_download() {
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
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );

        let mut pull_progress: Vec<ProgressEntry> = Vec::new();
        let mut push_progress: Vec<ProgressEntry> = Vec::new();
        while let Ok(e) = result.event_chain().recv().await {
            match e {
                Event::PullProgress(_, p) => pull_progress.merge_progress(p),
                Event::PushProgress(p) => push_progress.merge_progress(p),
                _ => {}
            }
        }
        assert_eq!(pull_progress, download_chunks);
        assert_eq!(push_progress, download_chunks);

        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn test_sequential_download_abort_discards() {
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        // Keep the data handle for the post-abort length assertion; the whole
        // `pusher` (whose listener holds a clone of the `event_chain` sender) is
        // moved into the download.
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );

        // Abort immediately, before the pull/push machinery has a chance to
        // finish. The push driver must observe the shared flag, break out
        // WITHOUT flushing, and let `join()` return promptly.
        result.abort();
        assert!(result.is_aborted());

        // The event loop must end promptly and never hang.
        tokio::time::timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("event loop hung after abort");

        // The pusher layer is unchanged; for `MemPusher` each `push` is committed
        // immediately, so abort simply stops further writes. The received bytes
        // are a (possibly empty) prefix of the source and never exceed it — i.e.
        // the download was cut short rather than completed.
        let written = receive.lock().len();
        assert!(
            written <= mock_data.len(),
            "abort must not write beyond the source"
        );
    }

    // -------------------------------------------------------------------------
    // Strengthened abort coverage.
    //
    // `BufWriterPusher` only forwards buffered bytes to its inner sink on
    // `flush()` (or overflow). Wrapping `MemPusher` with capacity > source lets
    // us prove that, on abort, the *un-flushed* buffer is discarded and nothing
    // reaches the inner sink — an invariant the bare `MemPusher` test above
    // cannot establish (for `MemPusher` every `push` is already committed).
    // -------------------------------------------------------------------------

    /// A source whose stream is always ready and always empty, forever.
    ///
    /// This is a legal [`PullStream`]: the trait puts no lower bound on a
    /// chunk. `try_next` never returns `Pending`, so without an explicit yield
    /// in the empty-chunk branch the pull task would stay inside one poll and
    /// never observe `abort()`.
    #[derive(Debug, Clone)]
    struct EmptyForeverPuller;

    struct EmptyForeverStream;

    impl futures::Stream for EmptyForeverStream {
        type Item = crate::PullResult<Bytes, std::convert::Infallible>;

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(Some(Ok(Bytes::new())))
        }
    }

    impl crate::Puller for EmptyForeverPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            std::future::ready(Ok(EmptyForeverStream))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_sequential_abort_ends_an_always_ready_empty_stream() {
        // Regression: the empty-chunk branch used to `continue` without any
        // await, so the pull task never left a single poll. Cancellation is
        // cooperative (`JoinHandle::abort` only lands at a suspension point), so
        // `abort()` could not end the session and the event channel never
        // closed — the caller's drain hung forever.
        let result = download_single(
            EmptyForeverPuller,
            None,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                // Nothing beats the clock, so only the abort can end the session
                // within the test's timeout.
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 0,
                max_unproductive_pushes: 3,
            },
        );

        // Give the pull task time to enter its loop; an always-ready empty
        // stream then keeps it there.
        sleep(Duration::from_millis(50)).await;
        result.abort();
        assert!(result.is_aborted());

        // The session must end promptly: the pull task is the last holder of
        // the event sender.
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("an always-ready empty stream must end on abort");
    }

    /// A [`Puller`] that stalls for `delay` before yielding any data, so a test
    /// can deterministically abort *mid-flight* — after the push driver has
    /// buffered bytes but before `pusher.flush()` would run.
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
            type PullItem = crate::PullResult<Bytes, std::convert::Infallible>;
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
    async fn test_sequential_download_abort_discards_buffered() {
        // 64 KiB source. The slow puller stalls before yielding any data so the
        // test can abort mid-flight (buffer filled, flush skipped).
        let mock_data = build_mock_data(64 * 1024);
        let puller = SlowMockPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(50),
        };
        // BufWriterPusher coalesces the contiguous single-stream writes; with
        // capacity > source nothing reaches `MemPusher` until `flush()`.
        let inner = MemPusher::with_capacity(mock_data.len());
        let receive = inner.receive.clone();
        let pusher = BufWriterPusher::new(inner, mock_data.len() + 1);
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );

        // Abort as soon as the push driver starts processing (first `Pushing`
        // event). This lands reliably before completion because the puller is
        // slow.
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

        // The event loop must end promptly and never hang.
        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("event loop hung after abort");

        // The buffered (un-flushed) bytes must have been discarded: the inner
        // sink received nothing. This is the stronger invariant the bare
        // `MemPusher` test could not prove.
        let written = receive.lock().len();
        assert_eq!(
            written, 0,
            "abort must discard buffered bytes, not write them to the sink"
        );
    }

    #[cfg(feature = "file")]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_sequential_download_abort_discards_file() {
        use std::io::Read;
        // 64 KiB source; real file sink pre-sized by `StdFilePusher::new`, then
        // wrapped in a buffer. Abort must leave the file untouched (all zeros):
        // the buffered bytes are discarded and never written to disk.
        let mock_data = build_mock_data(64 * 1024);
        let puller = SlowMockPuller {
            data: Arc::from(mock_data.as_slice()),
            delay: Duration::from_millis(50),
        };
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        let file = tokio::fs::File::from(tmp.reopen().unwrap());
        let inner = crate::StdFilePusher::new(file, mock_data.len() as u64, false)
            .await
            .unwrap();
        let pusher = BufWriterPusher::new(inner, mock_data.len() + 1);
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );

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

        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("event loop hung after abort");

        // No actual bytes were written: the file is still the zero-filled
        // pre-sized region. This proves the buffered data was discarded rather
        // than flushed to disk.
        let mut f = std::fs::File::open(&path).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len(), mock_data.len(), "file should remain pre-sized");
        assert!(
            buf.iter().all(|&b| b == 0),
            "abort must not write buffered bytes to the file"
        );
    }

    // -------------------------------------------------------------------------
    // Coverage for the push/flush retry paths, the pull and stream error paths,
    // and the `SlowMockPuller` `Some` branch.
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

    /// In-memory sink that can be told to fail the next `push` or
    /// `flush`, or every `flush`.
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

    /// Like [`StreamErrOncePuller`] but every attempt delivers the same prefix
    /// and then fails irrecoverably — the shape that used to restart from byte 0
    /// forever. `attempts` counts how many `pull` calls were made.
    #[derive(Debug, Clone)]
    struct AlwaysTruncatedPuller {
        data: Arc<[u8]>,
        prefix: usize,
        attempts: Arc<AtomicUsize>,
    }
    impl crate::Puller for AlwaysTruncatedPuller {
        type Error = FatalErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let delivered = &self.data[..self.prefix];
            let items: Vec<crate::PullResult<Bytes, FatalErr>> = delivered
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .chain(std::iter::once(Err((FatalErr, Some(Duration::ZERO)))))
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
            // The first `pull` yields one recoverable stream error *followed by* the
            // real data in the same stream. In `single` a recoverable stream error
            // falls through and then keeps reading the same stream, so the
            // download still completes successfully.
            let first = !self.failed.swap(true, Ordering::SeqCst);
            let data = match range {
                Some(r) => &self.data[r.start as usize..r.end as usize],
                None => &self.data,
            };
            let mut items: Vec<crate::PullResult<Bytes, RecoverableErr>> = data
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            if first {
                let mut with_err = vec![Err((RecoverableErr, Some(Duration::ZERO)))];
                with_err.append(&mut items);
                return std::future::ready(Ok(stream::iter(with_err)));
            }
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn test_single_push_error_retries() {
        // A failing inner push is retried after `Waiter::park`.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_push.store(true, Ordering::SeqCst);
        let receive = sink.receive.clone();
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn test_single_a_dead_sink_ends_the_session() {
        // A sink that rejects every chunk must not be retried forever. With a
        // zero retry gap and the stall timer off, the unproductive-push bound
        // is the only thing that can end the session; it must end it as an
        // aborted download, with a bounded number of events and no flush.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_single(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 2,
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
        .expect("a sink that accepts nothing must not keep the session alive");
        assert_eq!(
            push_errors, 3,
            "`2` tolerates two zero-progress pushes and gives up on the third"
        );
        assert!(
            result.is_aborted(),
            "giving up on the sink must end as an aborted download"
        );
        assert!(
            !finished,
            "the pull side must not report a clean finish for a truncated download"
        );
    }

    #[tokio::test]
    async fn test_single_push_bound_one_ends_on_the_second_rejection() {
        // The push bound is independent of the source-restart counter: `1`
        // tolerates one zero-progress push and ends on the second, whatever
        // `max_unproductive_attempts` says.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_single(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 1,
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
        .expect("`1` must end the session after the second rejection");
        assert_eq!(push_errors, 2);
        assert!(result.is_aborted());
    }

    #[tokio::test]
    async fn test_single_push_bound_zero_does_not_stop_a_dead_sink() {
        // `0` disables only the sink bound. A retry gap lets the test observe
        // more pushes than the configured bound would allow, then abort.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_single(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                retry_gap: Duration::from_millis(1),
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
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
        .expect("with the push bound off only the test's abort ends the session");
        assert!(
            aborted_by_test && push_errors >= 5,
            "`0` must not impose any bound, saw {push_errors} pushes"
        );
        assert!(result.is_aborted());
    }

    #[tokio::test]
    async fn test_single_source_bound_does_not_limit_pushes() {
        // Regression for the split: `max_unproductive_attempts` must no longer
        // stop a dead sink. With no source bound and a push bound of one, the
        // session still ends after exactly two `PushError`s.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let result = download_single(
            puller,
            None,
            FailingSink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 0,
                max_unproductive_pushes: 1,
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
        .expect("the push bound must still end the session");
        assert_eq!(
            push_errors, 2,
            "the source counter must not be used for pushes"
        );
        assert!(result.is_aborted());
    }

    #[tokio::test]
    async fn test_single_empty_remainder_is_treated_as_written() {
        // A sink may report the whole chunk as accepted with an empty remainder
        // while keeping it for its next flush. The engine counts that chunk as
        // written and must not call the sink again with a zero-width range.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let sink = crate::utils::testkit::EmptyRemainderSink::new();
        let ranges = sink.ranges.clone();
        let receive = sink.data.clone();
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 64,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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

    #[tokio::test]
    async fn test_single_flush_error_retries() {
        // A failing inner flush is retried after `Waiter::park`.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_flush.store(true, Ordering::SeqCst);
        let receive = sink.receive.clone();
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn test_single_zero_push_queue_cap_is_clamped() {
        // `0` must not panic the session. Note this cannot prove *our* clamp:
        // `crossfire` normalises a zero capacity to 1 itself, so the channel
        // would survive a zero even without the clamp in `download_single`. All
        // this pins is that the session runs to completion with a zero capacity.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 0,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a zero queue capacity must not panic");
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn test_single_zero_retry_gap_does_not_flood_flush_errors() {
        // `retry_gap = ZERO` must not turn the final flush into a busy loop: the
        // retries are floored at a millisecond, so collecting a fixed number of
        // them takes measurable time. Measuring the floor directly keeps the
        // test independent of when the stall timer happens to fire. The
        // zero-progress bound is disabled here so the retries are not cut off
        // before the sample is collected.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let mut sink = FlakySink::new();
        sink.always_fail_flush = true;
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                // Only the floor keeps this from flooding, so the window must
                // not end the session before enough retries are observed.
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 0,
            },
        );
        let started = std::time::Instant::now();
        let mut flush_errors = 0;
        let mut flushings = 0;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                match event {
                    Event::Flushing => flushings += 1,
                    Event::FlushError(_) => {
                        flush_errors += 1;
                        if flush_errors == 20 {
                            result.abort();
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the flush must retry and the session must end on abort");
        let elapsed = started.elapsed();
        assert!(
            flush_errors >= 20,
            "the failure must still be reported, saw {flush_errors}"
        );
        // Every attempt announces itself, including the retries.
        assert!(
            flushings >= 20,
            "every flush attempt must report `Flushing`, saw {flushings}"
        );
        // 20 retries at a 1 ms floor cannot finish in under 19 ms; a busy loop
        // emits them in well under a millisecond.
        assert!(
            elapsed >= Duration::from_millis(19),
            "a zero retry gap must not flood `FlushError`: 20 retries took {elapsed:?}"
        );
        assert!(result.is_aborted(), "abort must end the session");
    }

    #[tokio::test]
    async fn test_single_failing_flush_gives_up() {
        // A flush that keeps failing must end the session after the stall
        // window instead of retrying forever. The zero-progress bound is
        // disabled here so this covers the window, not the other bound. The
        // window is a full second so a loaded machine cannot trip the stall timer
        // before the flush starts (the assertion below is about the flush being
        // reported, not about timing).
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let mut sink = FlakySink::new();
        sink.always_fail_flush = true;
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::from_millis(10),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(1),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 0,
            },
        );
        let mut flush_errors = 0;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::FlushError(_)) {
                    flush_errors += 1;
                }
            }
        })
        .await
        .expect("a failing flush must end after the stall window");
        assert!(flush_errors > 0, "the failure must be reported");
        assert!(result.is_aborted(), "the engine must abort the session");
    }

    #[tokio::test]
    async fn test_single_failing_flush_is_bounded_with_the_stall_timer_disabled() {
        // Regression: with `stall_timeout == 0` a non-permanent flush error used
        // to retry every millisecond forever, so the write thread never returned
        // and the event channel never closed. The zero-progress bound must end
        // it: three tolerated failures, the fourth ends the session.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let mut sink = FlakySink::new();
        sink.always_fail_flush = true;
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let mut flush_errors = 0;
        let mut stalled = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                match event {
                    Event::FlushError(_) => flush_errors += 1,
                    Event::Stalled(_) => stalled = true,
                    _ => {}
                }
            }
        })
        .await
        .expect("a failing flush must end even with the stall timer disabled");
        assert_eq!(
            flush_errors, 4,
            "three failures are tolerated and the fourth ends the session"
        );
        assert!(result.is_aborted(), "the engine must abort the session");
        assert!(
            !stalled,
            "the zero-progress bound ends the flush without `Stalled`"
        );
    }

    #[tokio::test]
    async fn test_single_flush_gives_up_within_the_stall_window() {
        // `retry_gap` (10 s) is far longer than `stall_timeout` (100 ms): the
        // give-up check must happen when the window expires, not after the next
        // whole retry gap, or a failing flush would outlive its own bound by
        // `retry_gap`.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let mut sink = FlakySink::new();
        sink.always_fail_flush = true;
        let started = std::time::Instant::now();
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::from_secs(10),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(100),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a failing flush must end within its stall window");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the flush gave up after {:?}, i.e. on the retry gap instead of the stall window",
            started.elapsed()
        );
        assert!(result.is_aborted());
    }

    #[tokio::test]
    async fn test_single_pull_error_retries() {
        // a `pull` error (recoverable) is retried.
        let mock_data = build_mock_data(3 * 1024);
        let puller = PullErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    /// Records whether each `pull` call received the prefetched value, and
    /// fails the first request so the session has to retry.
    #[derive(Clone)]
    struct PrefetchRecordingPuller {
        data: Arc<[u8]>,
        seen: Arc<Mutex<Vec<bool>>>,
        fail_first: Arc<AtomicBool>,
    }

    impl Puller for PrefetchRecordingPuller {
        type Error = FatalErr;
        type Prefetched = &'static str;

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.seen.lock().push(prefetched.is_some());
            let first = self.fail_first.swap(false, Ordering::SeqCst);
            let data = self.data.clone();
            let items: Vec<crate::PullResult<Bytes, FatalErr>> = if first {
                Vec::new()
            } else {
                vec![Ok(Bytes::copy_from_slice(&data))]
            };
            std::future::ready(if first {
                Err((FatalErr, Some(Duration::ZERO)))
            } else {
                Ok(stream::iter(items))
            })
        }
    }

    #[tokio::test]
    async fn the_prefetched_response_is_consumed_by_the_first_attempt_only() {
        // The first attempt starts at byte 0 and consumes the prefetched
        // response; the retry after a failed request must get `None` instead of
        // reusing a response that was already handed out.
        let mock_data = build_mock_data(1024);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let puller = PrefetchRecordingPuller {
            data: Arc::from(mock_data.as_slice()),
            seen: seen.clone(),
            fail_first: Arc::new(AtomicBool::new(true)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            Some("prefetched"),
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(
            *seen.lock(),
            vec![true, false],
            "only the first attempt may receive the prefetched response"
        );
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abort_wakes_a_driver_parked_in_the_retry_gap() {
        // The write driver waits out a failed push with `Waiter::park`, which
        // re-checks the token at least every `PUSH_POLL` and otherwise keeps the
        // full deadline. A huge gap must not delay `abort()`: the supervisor
        // unparks the driver, which then observes the token without waiting for
        // the current poll slice; the sub-`PUSH_POLL` bound below is what checks
        // that wake-up (polling alone would only notice the cancel up to
        // `PUSH_POLL` late).
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_push.store(true, Ordering::SeqCst);
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::from_secs(60),
                push_queue_cap: 1,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        // The `PushError` event is emitted right before the driver enters
        // `Waiter::park` for the 60 s retry gap. Let it settle into the park so
        // the abort below lands on a parked driver rather than racing the
        // short path to `park`; the poll slice is 500 ms, so 50 ms is enough
        // to enter the wait while leaving most of the slice ahead.
        let mut aborted = false;
        let mut abort_started = None;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::PushError(..)) && !aborted {
                    sleep(Duration::from_millis(50)).await;
                    aborted = true;
                    abort_started = Some(Instant::now());
                    result.abort();
                }
            }
        })
        .await
        .expect("abort must wake a driver parked in the retry gap");
        let closed_at = Instant::now();
        assert!(aborted, "the sink's first push must have failed");
        assert!(result.is_aborted());
        let wake_budget = Duration::from_millis(250);
        assert!(
            wake_budget < PUSH_POLL,
            "the wake budget must stay below the poll slice"
        );
        let wake_latency = closed_at
            .saturating_duration_since(abort_started.expect("abort must have been recorded"));
        assert!(
            wake_latency < wake_budget,
            "the parked driver must wake on abort without waiting for a poll slice, \
             took {wake_latency:?} (abort to event stream close)"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn abort_wakes_a_driver_parked_in_the_flush_retry_gap() {
        // The flush loop parks for `retry_gap` between attempts with
        // `Waiter::park`, exactly like the push loop: it re-checks the token at
        // least every `PUSH_POLL` and keeps the deadline otherwise. With a 60 s
        // gap, no stall window and no zero-progress bound, the supervisor's
        // unpark wakes the driver as soon as `abort()` cancels the token instead
        // of waiting out a poll slice; the sub-`PUSH_POLL` bound below checks
        // that unpark.
        let mock_data = build_mock_data(64);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink {
            always_fail_flush: true,
            ..FlakySink::new()
        };
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::from_secs(60),
                push_queue_cap: 16,
                // Disable both bounds: only the abort can end this flush.
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 0,
            },
        );
        // The `FlushError` event is emitted right before the flush driver
        // enters `Waiter::park` for the 60 s retry gap. Let it settle into the
        // park so the abort lands after the driver has actually parked; 50 ms
        // is well inside the 500 ms poll slice.
        let mut aborted = false;
        let mut abort_started = None;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::FlushError(_)) && !aborted {
                    sleep(Duration::from_millis(50)).await;
                    aborted = true;
                    abort_started = Some(Instant::now());
                    result.abort();
                }
            }
        })
        .await
        .expect("abort must wake a driver parked in the flush retry gap");
        let closed_at = Instant::now();
        assert!(aborted, "the sink's first flush must have failed");
        assert!(result.is_aborted());
        let wake_budget = Duration::from_millis(250);
        assert!(
            wake_budget < PUSH_POLL,
            "the wake budget must stay below the poll slice"
        );
        let wake_latency = closed_at
            .saturating_duration_since(abort_started.expect("abort must have been recorded"));
        assert!(
            wake_latency < wake_budget,
            "the parked flush driver must wake on abort without waiting for a poll slice, \
             took {wake_latency:?} (abort to event stream close)"
        );
    }

    #[tokio::test]
    async fn test_single_repeated_truncated_attempts_abort_the_session() {
        // Every attempt delivers the same 1 KiB prefix and then fails
        // irrecoverably. Each delivered chunk beats the stall timer, so the
        // session used to restart from byte 0 forever; the unproductive-attempt
        // guard must end it instead.
        let mock_data = build_mock_data(4 * 1024);
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = AlwaysTruncatedPuller {
            data: Arc::from(mock_data.as_slice()),
            prefix: 1024,
            attempts: attempts.clone(),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                // Long enough that only the retry guard can end the session.
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let mut finished = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Finished(_)) {
                    finished = true;
                }
            }
        })
        .await
        .expect("a puller that restarts from byte 0 forever must not hang the session");
        assert!(
            result.is_aborted(),
            "repeated attempts without progress must cancel the session"
        );
        assert!(
            !finished,
            "giving up on an unproductive restart is not an end-of-work exit, so no \
             `Finished` may be reported (the session is aborted instead)"
        );
        // The first attempt makes progress; the next four do not, and the fourth
        // unproductive one takes the count past `max = 3`, so it ends the
        // session (attempts 1 + 4).
        assert_eq!(attempts.load(Ordering::SeqCst), 5);
    }

    /// A puller whose attempts are scripted: each call serves a prefix of one of
    /// two payloads and either ends with an irrecoverable error or cleanly.
    /// Attempts past the end of the script repeat its last entry.
    #[derive(Debug, Clone)]
    struct ScriptedPuller {
        good: Arc<[u8]>,
        bad: Arc<[u8]>,
        /// `(use_bad, len, ends_with_error)` per attempt.
        script: Arc<[(bool, usize, bool)]>,
        attempts: Arc<AtomicUsize>,
    }

    impl ScriptedPuller {
        fn new(
            good: &[u8],
            bad: &[u8],
            script: &[(bool, usize, bool)],
            attempts: &Arc<AtomicUsize>,
        ) -> Self {
            Self {
                good: Arc::from(good),
                bad: Arc::from(bad),
                script: Arc::from(script),
                attempts: attempts.clone(),
            }
        }
    }

    impl crate::Puller for ScriptedPuller {
        type Error = FatalErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            let (use_bad, len, ends_with_error) = self.script[attempt.min(self.script.len() - 1)];
            let source: &[u8] = if use_bad { &self.bad } else { &self.good };
            let delivered = source[..len.min(source.len())].to_vec();
            let items: Vec<crate::PullResult<Bytes, FatalErr>> = delivered
                .chunks(64)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .chain(if ends_with_error {
                    Some(Err((FatalErr, Some(Duration::ZERO))))
                } else {
                    None
                })
                .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn test_single_stream_ending_early_after_a_longer_attempt_restarts() {
        // Attempt 1 writes 1000 good bytes and fails. Attempt 2 ends cleanly
        // after 500 bytes that do *not* match the source: breaking out there
        // would keep the stale 500..1000 tail from attempt 1 and report success.
        // The attempt must be restarted instead, and only the full attempt 3 may
        // finish the download.
        let good = build_mock_data(4096);
        let mut bad = good.clone();
        for b in &mut bad[..500] {
            *b ^= 0xFF;
        }
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = ScriptedPuller::new(
            &good,
            &bad,
            &[
                (false, 1000, true),
                (true, 500, false),
                (false, 4096, false),
            ],
            &attempts,
        );
        let pusher = MemPusher::with_capacity(good.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let mut finished = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Finished(_)) {
                    finished = true;
                }
            }
        })
        .await
        .expect("the session must end");
        assert!(finished, "the third attempt completes the download");
        assert!(!result.is_aborted());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(
            &**receive.lock(),
            good,
            "the early-ending attempt must not leave its stale tail behind"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_single_early_end_backs_off_before_restarting() {
        // An attempt that ends early after a longer one restarts from byte 0.
        // That restart must not be issued at round-trip speed: it is paced by
        // `retry_gap` like the error paths, so a source that always truncates
        // gets a handful of requests per backoff window instead of thousands.
        let good = build_mock_data(4096);
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = ScriptedPuller::new(
            &good,
            &good,
            &[(false, 1024, true), (false, 512, false)],
            &attempts,
        );
        let pusher = MemPusher::with_capacity(good.len());
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_millis(20),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 1000,
                max_unproductive_pushes: 3,
            },
        );
        let started = Instant::now();
        sleep(Duration::from_millis(120)).await;
        let elapsed = started.elapsed();
        let pulls = attempts.load(Ordering::SeqCst);
        result.abort();
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("abort must end the session");
        let ceiling = 2 + elapsed.as_millis() as usize / 20 + 2;
        assert!(
            (2..=ceiling).contains(&pulls),
            "an early-ended stream must be restarted after the backoff, not at once \
             ({pulls} attempts in {elapsed:?})"
        );
    }

    #[tokio::test]
    async fn test_single_repeated_early_end_aborts_the_session() {
        // An early end after a longer attempt is unproductive, so repeats of it
        // must hit the same bound an irrecoverable error does instead of being
        // accepted (or retried) forever.
        let good = build_mock_data(4096);
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = ScriptedPuller::new(
            &good,
            &good,
            &[(false, 1024, true), (false, 512, false)],
            &attempts,
        );
        let pusher = MemPusher::with_capacity(good.len());
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 2,
                max_unproductive_pushes: 3,
            },
        );
        let mut finished = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Finished(_)) {
                    finished = true;
                }
            }
        })
        .await
        .expect("repeated early-ending attempts must not hang the session");
        assert!(result.is_aborted(), "the bound must cancel the session");
        assert!(
            !finished,
            "an early end that gives up is not an end-of-work exit, so no `Finished` \
             may be reported (the session is aborted instead)"
        );
        // Attempt 1 is productive; attempts 2 and 3 are the two unproductive
        // restarts `max = 2` tolerates, and attempt 4's third unproductive one
        // ends the session.
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
    }

    /// The stream type a failed request can name without producing any chunks.
    type EmptyStream = futures::stream::Empty<crate::PullResult<Bytes, RecoverableErr>>;

    /// A puller whose every `pull` request fails, without ever producing a
    /// stream.
    #[derive(Debug, Clone)]
    struct PullErrAlwaysPuller {
        attempts: Arc<AtomicUsize>,
    }

    impl crate::Puller for PullErrAlwaysPuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Err::<EmptyStream, _>((
                RecoverableErr,
                Some(Duration::ZERO),
            )))
        }
    }

    #[tokio::test]
    async fn test_single_failed_pull_requests_count_towards_the_bound() {
        // A request that never yields a stream used to be retried forever, so
        // with the stall timer disabled the session could never end. It must
        // count as an unproductive attempt like any other.
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = PullErrAlwaysPuller {
            attempts: attempts.clone(),
        };
        let result = download_single(
            puller,
            None,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("failed pull requests must not keep the session alive");
        assert!(result.is_aborted());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            4,
            "three unproductive restarts are tolerated, and the fourth ends the session"
        );
    }

    /// A pull request that always fails with a long server-driven retry gap.
    #[derive(Clone)]
    struct SlowRetryPuller;

    impl crate::Puller for SlowRetryPuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            type EmptyStream = stream::Empty<crate::PullResult<Bytes, RecoverableErr>>;
            std::future::ready(Err::<EmptyStream, _>((
                RecoverableErr,
                Some(Duration::from_secs(30)),
            )))
        }
    }

    #[tokio::test]
    async fn abort_does_not_wait_out_a_server_retry_gap() {
        // The gap comes from the server (`Retry-After`). The sequential pull
        // loop's own `sleep` does not poll the token, so the end here comes from
        // the supervisor force-aborting the pull task (`pull_handle.abort()`),
        // not from a cancellation point inside the sleep. Do not remove that
        // abort on the assumption that the token already covers this path.
        let result = download_single(
            SlowRetryPuller,
            None,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        // Let the first pull fail and enter the 30 s gap.
        tokio::time::sleep(Duration::from_millis(50)).await;
        result.abort();
        timeout(Duration::from_secs(2), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("abort must end the session instead of waiting out the retry gap");
        assert!(result.is_aborted());
    }

    /// The cancel hook the end-of-stream poll calls. Installed by the test after
    /// the session exists, because it needs a handle on the `DownloadResult`.
    type CancelHook = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

    /// A puller that hands its whole source over, then ends its stream *after*
    /// cancelling the session from inside that last poll, so the sequential
    /// engine reaches its end-of-stream branch with the token already cancelled.
    ///
    /// `armed` makes the ordering independent of scheduling: the final poll
    /// cannot run the hook before the test installed it.
    #[derive(Clone)]
    struct CancelAtEndPuller {
        data: Arc<[u8]>,
        cancel: CancelHook,
        armed: watch::Receiver<bool>,
    }

    impl Puller for CancelAtEndPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let data = self.data.clone();
            let cancel = self.cancel.clone();
            let armed = self.armed.clone();
            async move {
                Ok(stream::unfold(
                    (false, data, cancel, armed),
                    |(sent, data, cancel, mut armed)| async move {
                        if !sent {
                            let chunk = Ok::<_, (Self::Error, Option<Duration>)>(
                                Bytes::copy_from_slice(&data),
                            );
                            return Some((chunk, (true, data, cancel, armed)));
                        }
                        // First hand the test a chance to install the hook, then
                        // cancel and end the stream in the *same* poll: the
                        // engine's end-of-stream branch runs before the cancelled
                        // session can tear the pull task down.
                        let ready = *armed.borrow();
                        if !ready {
                            let _ = armed.changed().await;
                        }
                        (cancel.get().expect("the test installed the cancel hook"))();
                        None
                    },
                )
                .boxed())
            }
        }
    }

    #[tokio::test]
    async fn a_cancel_before_the_end_of_stream_still_reports_finished() {
        // `Finished` marks the worker's exit, not a completed range, so it is
        // reported unconditionally: a cancel that lands after the last chunk but
        // before the end-of-stream branch must not change the event history.
        // `is_aborted()` — not the absence of this event — is the verdict.
        //
        // The cancel comes from inside the stream's last poll, so it is ordered
        // before `Ok(None)` by construction rather than by a sleep.
        let mock_data = build_mock_data(1024);
        let cancel: CancelHook = Arc::new(OnceLock::new());
        let (armed_tx, armed_rx) = watch::channel(false);
        let puller = CancelAtEndPuller {
            data: Arc::from(mock_data.as_slice()),
            cancel: cancel.clone(),
            armed: armed_rx,
        };
        let result = download_single(
            puller,
            None,
            MemPusher::with_capacity(mock_data.len()),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let hook = {
            let result = result.clone();
            Box::new(move || result.abort()) as Box<dyn Fn() + Send + Sync>
        };
        assert!(cancel.set(hook).is_ok(), "the hook is installed once");
        let _ = armed_tx.send(true);

        let mut finished = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Finished(_)) {
                    finished = true;
                }
            }
        })
        .await
        .expect("a cancelled session must not hang");
        assert!(result.is_aborted(), "the session must be cancelled");
        assert!(
            finished,
            "a cancel that races the end of the stream must not suppress `Finished`"
        );
    }

    #[tokio::test]
    async fn test_single_unproductive_attempts_zero_disables_the_bound() {
        // `0` keeps retrying: the guard never cancels, so the session is still
        // restarting after more attempts than the configured bound allows.
        let mock_data = build_mock_data(4 * 1024);
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = AlwaysTruncatedPuller {
            data: Arc::from(mock_data.as_slice()),
            prefix: 1024,
            attempts: attempts.clone(),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 0,
                max_unproductive_pushes: 3,
            },
        );
        let probe = attempts.clone();
        timeout(Duration::from_secs(5), async {
            while probe.load(Ordering::SeqCst) < 6 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("with the bound disabled the pull must keep restarting");
        result.abort();
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("abort must end the session");
        assert!(result.is_aborted());
        assert!(
            attempts.load(Ordering::SeqCst) >= 6,
            "the guard must not cancel when its bound is 0"
        );
    }

    #[tokio::test]
    async fn test_single_stream_error_irrecoverable_retries() {
        // A stream error whose `is_irrecoverable` is true abandons the attempt
        // and re-pulls after the configured `retry_gap` (the server's
        // `Retry-After: 0` must not shorten it); the second attempt succeeds.
        let mock_data = build_mock_data(3 * 1024);
        let puller = StreamErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let started = Instant::now();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_millis(120),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        let elapsed = started.elapsed();
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), mock_data);
        assert!(
            elapsed >= Duration::from_millis(80),
            "the tolerated irrecoverable error did not wait the configured retry_gap: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn test_single_stream_error_recoverable_retries() {
        // a stream error whose `is_irrecoverable` is false does NOT
        // `continue 'redownload`; instead it falls through and retries the
        // pull, which then succeeds.
        let mock_data = build_mock_data(3 * 1024);
        let puller = RecoverableStreamErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn puller_and_error_coverage() {
        // Exercise `Display` for the test error types and
        // both arms of each test puller's `match range`.
        assert_eq!(format!("{FatalErr}"), "fatal");
        assert_eq!(format!("{RecoverableErr}"), "recoverable");

        let mut pull_err = PullErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = pull_err.pull(Some(&(0..2u64)), None).await; // first call errors, sets `failed`
        let _ = pull_err.pull(Some(&(0..2u64)), None).await; // success path, `Some` arm
        let _ = pull_err.pull(None, None).await; // success path, `None` arm

        let mut stream_err = StreamErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = stream_err.pull(Some(&(0..2u64)), None).await;
        let _ = stream_err.pull(Some(&(0..2u64)), None).await; // success path, `Some` arm
        let _ = stream_err.pull(None, None).await; // success path, `None` arm

        let mut rec_stream_err = RecoverableStreamErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = rec_stream_err.pull(Some(&(0..2u64)), None).await; // first: `Some` arm + error branch
        let _ = rec_stream_err.pull(Some(&(0..2u64)), None).await; // not-first: `Some` arm
        let _ = rec_stream_err.pull(None, None).await; // `None` arm
    }

    #[test]
    fn flaky_sink_noncontiguous_write_rebuffers() {
        // a write whose start is not flush against the current end of
        // the sink takes the `else` branch (resize + scatter copy) instead of `extend`.
        let mut sink = FlakySink::new();
        sink.push(&(5..8u64), Bytes::from_static(b"xyz")).unwrap();
        assert_eq!(&**sink.receive.lock(), b"\0\0\0\0\0xyz");
    }

    #[tokio::test]
    async fn test_slow_mock_puller_some_range() {
        // the `Some` branch of `SlowMockPuller::pull` (the sequential
        // download always passes `None`, so this branch is otherwise uncovered).
        let mut p = SlowMockPuller {
            data: Arc::from(b"hello world".as_slice()),
            delay: Duration::ZERO,
        };
        assert!(p.pull(Some(&(0..5)), None).await.is_ok());
    }

    #[tokio::test]
    async fn test_sequential_download_empty_file() {
        // 0-byte source: the pull stream yields `Ok(None)` immediately, the
        // `downloaded` counter stays 0, and the push worker must still flush and
        // exit without hanging or writing anything.
        let mock_data: Vec<u8> = Vec::new();
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(0);
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        // Drain events so `event_chain` does not pin the task open; the timeout
        // guards against a hang.
        timeout(Duration::from_secs(10), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("event loop hung on empty file");
        assert_eq!(receive.lock().len(), 0);
    }

    /// Like `PullErrOncePuller` but the first `pull` fails with `None` as the retry
    /// gap, exercising the `resolve_retry_gap` fallback to `options.retry_gap`.
    #[derive(Debug, Clone)]
    struct PullErrNoGapPuller {
        data: Arc<[u8]>,
        failed: Arc<AtomicBool>,
    }
    impl crate::Puller for PullErrNoGapPuller {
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
                return std::future::ready(Err((RecoverableErr, None)));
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

    #[tokio::test]
    async fn test_single_pull_error_without_retry_gap_uses_options_default() {
        // A `pull` error carrying `None` as the retry gap must fall back to
        // `options.retry_gap` and actually wait it out, rather than panicking,
        // stalling, or treating a missing server hint as zero.
        let mock_data = build_mock_data(3 * 1024);
        let puller = PullErrNoGapPuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let started = Instant::now();
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_millis(120),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        let elapsed = started.elapsed();
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), mock_data);
        assert!(
            elapsed >= Duration::from_millis(80),
            "the `None` gap did not fall back to the configured options gap: {elapsed:?}"
        );
    }

    // -------------------------------------------------------------------------
    // The stall timeout (FluxDown-style #545).
    // -------------------------------------------------------------------------

    use crate::{PullResult, PullStream};
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// A stream whose `next` never resolves — models a server that answers
    /// the request (headers) but never delivers the body (a "stall"/"slowloris"
    /// server). `TryStream` is satisfied automatically because `Item` is a
    /// `Result`, so we only need to implement the underlying `Stream`.
    struct PendingStream;
    impl futures::Stream for PendingStream {
        type Item = Result<Bytes, (std::convert::Infallible, Option<Duration>)>;
        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }
    impl Unpin for PendingStream {}

    /// A puller that returns a never-resolving stream (see [`PendingStream`]).
    #[derive(Clone)]
    struct StallPuller;
    impl Puller for StallPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            std::future::ready(Ok(PendingStream))
        }
    }

    #[tokio::test]
    async fn test_single_stalled_body_gives_up_after_stall_timeout() {
        // A server that answers with headers and then never sends a body must
        // end the session once the stall window expires, instead of waiting
        // forever. The event stream must carry `Stalled` so the caller can tell
        // this apart from a clean end.
        let puller = StallPuller;
        let pusher = MemPusher::with_capacity(0);
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(100),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let mut stalled = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                if matches!(event, Event::Stalled(_)) {
                    stalled = true;
                }
            }
        })
        .await
        .expect("a stalled body must end after the stall timeout");
        assert!(stalled, "the session must report Event::Stalled");
    }

    /// A puller that hands the whole payload over immediately in large chunks, so
    /// the pull side is done long before a slow sink has drained the queue.
    #[derive(Clone)]
    struct BigChunkPuller {
        data: Arc<[u8]>,
        chunk: usize,
    }

    impl Puller for BigChunkPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            type PullItem = crate::PullResult<Bytes, std::convert::Infallible>;
            let data = self.data.clone();
            let chunk = self.chunk;
            async move {
                let items: Vec<PullItem> = data
                    .chunks(chunk)
                    .map(|c| Ok(Bytes::copy_from_slice(c)))
                    .collect();
                Ok(stream::iter(items))
            }
        }
    }

    /// A sink that leaves `set_listener` at its default no-op and writes slowly.
    struct SlowListenerlessSink {
        written: Arc<parking_lot::Mutex<Vec<u8>>>,
        delay: Duration,
        flushed: Arc<AtomicBool>,
    }

    impl Pusher for SlowListenerlessSink {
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
    async fn test_single_slow_listenerless_sink_is_not_stalled() {
        // The stall timer must not depend on the sink forwarding `set_listener`:
        // this sink keeps the default no-op. Every single write finishes well
        // inside the stall window, but draining the whole queue takes several
        // windows, so only the write side's own progress keeps the session alive.
        let mock_data = build_mock_data(12_800);
        let puller = BigChunkPuller {
            data: Arc::from(mock_data.as_slice()),
            chunk: 128,
        };
        let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let pusher = SlowListenerlessSink {
            written: written.clone(),
            delay: Duration::from_millis(10),
            flushed: Arc::new(AtomicBool::new(false)),
        };
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(500),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let mut stalled = false;
        while let Ok(event) = result.event_chain().recv().await {
            if matches!(event, Event::Stalled(_)) {
                stalled = true;
            }
        }
        assert!(
            !stalled,
            "a sink that does not forward `set_listener` must not be judged stalled \
             while its writes still land"
        );
        assert!(!result.is_aborted(), "the session must finish normally");
        assert_eq!(&**written.lock(), mock_data);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_single_push_that_outlives_the_window_is_stalled() {
        // The stall timer watches the wall clock for the whole session, including
        // the time a blocking `push` spends inside the sink. A single push that
        // outlives the window is judged stalled; when it later returns `Ok` the
        // driver sees the cancelled token on its next step and abandons the
        // session without flushing.
        let mock_data = build_mock_data(16);
        let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let flushed = Arc::new(AtomicBool::new(false));
        let stall_timeout = Duration::from_millis(50);
        let result = download_single(
            MockPuller::new(&mock_data),
            None,
            SlowListenerlessSink {
                written: written.clone(),
                delay: Duration::from_millis(250),
                flushed: flushed.clone(),
            },
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout,
                max_unproductive_attempts: 3,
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

    #[tokio::test(flavor = "multi_thread")]
    async fn push_driver_panic_does_not_leave_the_pull_task_attached() {
        // The push driver dies on its first write while the pull task is blocked
        // in `try_next`. The supervisor must abort the pull task so the event
        // stream closes; the old code only aborted inside the cancel arm, so this
        // hung until the test timeout.
        let result = download_single(
            OneChunkThenStallPuller,
            None,
            PanickingSink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a panicking push driver must not keep the session alive");
        assert!(
            result.is_aborted(),
            "a dead writer must report the session as aborted, not merely unfinished"
        );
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

    /// Yields one chunk, then a stream that never resolves: the pull task stays
    /// blocked in `try_next` after the push driver dies.
    #[derive(Clone)]
    struct OneChunkThenStallPuller;

    impl Puller for OneChunkThenStallPuller {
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

    // A finished session must not be marked aborted just because the caller
    // keeps its handle alive past the stall window: the final flush claims the
    // session and marks it complete, so the supervisor's stall timer no longer
    // applies.
    //
    // Time is paused so that waiting out the window cannot depend on how busy
    // the machine is. The supervisor's stall sleep is a tokio timer, which
    // paused time freezes until this test advances the clock, while its idle
    // measurement uses `std::time::Instant`, so real time alone is still needed
    // to cross the window. Paused time also keeps the timer from firing during
    // the download: on a current-thread runtime tokio inhibits auto-advance
    // while a `spawn_blocking` task (the push driver) is alive, so the clock
    // can only move when this test moves it.
    #[tokio::test(start_paused = true)]
    async fn test_single_completed_session_is_not_stalled() {
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let result = download_single(
            puller,
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(50),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        // The window is measured with `std::time::Instant` from the last
        // accepted chunk, so real time, not virtual time, has to cover it; a
        // sleep longer than the window is a lower bound, never a race. Keeping
        // the idle check real is what makes the advance below meaningful: a
        // stall check that woke while still inside the window would not decide
        // a stall anyway.
        std::thread::sleep(Duration::from_millis(100));
        // Complete the supervisor's stall sleep on the virtual clock, then let
        // it run: a finished session must not come back aborted.
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(
            !result.is_aborted(),
            "a completed session must stay complete"
        );
    }

    /// A puller whose request panics instead of returning a stream.
    #[derive(Clone)]
    struct PanickingPuller;

    impl Puller for PanickingPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        async fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> PullResult<impl PullStream<Self::Error>, Self::Error> {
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

    #[tokio::test(flavor = "multi_thread")]
    async fn pull_panic_aborts_the_session() {
        // The push driver sees the pull task's queue sender drop, so it would
        // flush and report a clean end; the supervisor must treat the panic as a
        // failed download instead.
        //
        // The assertions below pin the observable contract of a panicking pull:
        // the session is aborted, no `Finished` is reported, and the sink is not
        // flushed. They do **not** prove the drop order on their own: the window
        // between the senders dropping and cancellation is a few instructions,
        // so the cancel wins in practice even when the guard is declared first
        // (verified by restoring the old order). The order is therefore fixed by
        // construction in `download_single` — the body-local `CompletionGuard`
        // is declared after `Mode`, with the outer `ArmedFuture` guard covering
        // drops before the first poll — and `Flushing` only catches a grosser
        // regression, such as a guard that stops cancelling altogether.
        let result = download_single(
            PanickingPuller,
            None,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                // Only the panic detection can end this session.
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let mut pulled = false;
        let mut finished = false;
        let mut flushed = false;
        timeout(Duration::from_secs(5), async {
            while let Ok(event) = result.event_chain().recv().await {
                match event {
                    Event::Pulling(_) => pulled = true,
                    Event::Finished(_) => finished = true,
                    Event::Flushing => flushed = true,
                    _ => {}
                }
            }
        })
        .await
        .expect("a panicking puller must not keep the session alive");
        assert!(pulled, "the pull task never reached its request");
        assert!(
            result.is_aborted(),
            "a panicking pull task must abort the session"
        );
        assert!(!finished, "a panicked pull task must not report `Finished`");
        assert!(
            !flushed,
            "a panicked pull task must not let the sink flush a truncated download"
        );
    }

    // A panic in the final flush must abort the session before the event channel
    // closes. At flush time the pull task is already gone, so the driver's `tx`
    // is one of the last two strong senders and the channel closes *during* the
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
        let result = download_single(
            puller,
            None,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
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

    #[test]
    fn a_dropped_pull_future_cancels_the_session() {
        // A runtime shutdown drops spawned tasks without unwinding. The pull
        // task's completion guard must cancel the session *before* its queue
        // sender goes away, or the push driver sees a clean disconnect, flushes,
        // and reports a truncated download as complete. The stall puller keeps
        // the pull task inside its attempt until the shutdown drops it.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let result = rt.block_on(async {
                let result = download_single(
                    StallPuller,
                    None,
                    MemPusher::with_capacity(0),
                    DownloadOptions {
                        retry_gap: Duration::from_secs(1),
                        push_queue_cap: 16,
                        // Long enough that only the shutdown can end the session
                        // within the test's timeout.
                        stall_timeout: Duration::from_secs(60),
                        max_unproductive_attempts: 3,
                        max_unproductive_pushes: 3,
                    },
                );
                // Wait until the pull task is inside its never-ending attempt,
                // so the shutdown drops a live future rather than an unpolled
                // one.
                tokio::time::timeout(Duration::from_secs(5), async {
                    while let Ok(event) = result.event_chain().recv().await {
                        if matches!(event, Event::Pulling(_)) {
                            return;
                        }
                    }
                })
                .await
                .expect("the pull task must announce its first attempt");
                result
            });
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
            "a pull task dropped without finishing must cancel the session"
        );
    }

    #[test]
    fn dropping_the_runtime_wakes_a_driver_parked_in_the_push_retry_gap() {
        // The supervisor is dropped with the runtime, so nothing will unpark a
        // driver waiting out a 60 s push retry gap. The wait is capped at
        // `PUSH_POLL` and the supervisor's completion guard cancels the session
        // on shutdown, so dropping the runtime returns promptly.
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
                download_single(
                    MockPuller::new(&mock_data),
                    None,
                    sink,
                    DownloadOptions {
                        retry_gap: Duration::from_secs(60),
                        push_queue_cap: 1,
                        // No bound can end this driver; only cancellation can.
                        stall_timeout: Duration::ZERO,
                        max_unproductive_attempts: 3,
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
            // Give the driver time to enter `Waiter::park` after reporting the
            // failed push.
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
    fn dropping_the_runtime_cancels_a_driver_stuck_in_the_final_flush() {
        // The pull task finished normally (its completion guard completed), so
        // only the supervisor's completion guard can cancel the session when the
        // runtime is dropped. Both flush bounds are disabled: without the
        // supervisor guard and the capped park wait, `drop(rt)` would hang
        // forever waiting for the blocking flush retry loop.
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
                download_single(
                    MockPuller::new(&mock_data),
                    None,
                    sink,
                    DownloadOptions {
                        retry_gap: Duration::from_secs(60),
                        push_queue_cap: 16,
                        // Disable both bounds: only cancellation can end it.
                        stall_timeout: Duration::ZERO,
                        max_unproductive_attempts: 3,
                        max_unproductive_pushes: 0,
                    },
                )
            });
            let mut pull_finished = false;
            rt.block_on(async {
                timeout(Duration::from_secs(5), async {
                    while let Ok(event) = result.event_chain().recv().await {
                        match event {
                            Event::Finished(_) => pull_finished = true,
                            Event::FlushError(_) => return,
                            _ => {}
                        }
                    }
                })
                .await
                .expect("the final flush must fail at least once");
            });
            assert!(
                pull_finished,
                "the pull side must have finished before the final flush"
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
    fn a_pull_future_dropped_before_its_first_poll_cancels_before_the_channel_closes() {
        // `block_on` returns the handle without yielding, so the current-thread
        // runtime never polls the pull task; dropping the runtime drops an
        // unpolled future. The wrapper guard must cancel the token before the
        // future's senders go away, so a concurrent drain observes
        // `is_aborted() == true` at the exact moment the event channel closes.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let result = rt.block_on(async {
                download_single(
                    StallPuller,
                    None,
                    MemPusher::with_capacity(0),
                    DownloadOptions {
                        retry_gap: Duration::from_secs(1),
                        push_queue_cap: 16,
                        stall_timeout: Duration::ZERO,
                        max_unproductive_attempts: 3,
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
            // Let the drain park on the event receiver before the channel closes.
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

    /// Returns one failed request carrying a server `Retry-After: 0`
    /// (`Some(Duration::ZERO)`), then serves the payload. Records when each
    /// request was issued.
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
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            self.calls.lock().push(Instant::now());
            if !self.failed.swap(true, Ordering::SeqCst) {
                return std::future::ready(Err((RecoverableErr, Some(Duration::ZERO))));
            }
            let data = self.data.clone();
            let items: Vec<crate::PullResult<Bytes, RecoverableErr>> = data
                .chunks(2)
                .map(|c| Ok(Bytes::copy_from_slice(c)))
                .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn a_zero_retry_after_still_waits_the_configured_request_gap() {
        let mock_data = build_mock_data(64);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let puller = ZeroRetryAfterOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
            calls: calls.clone(),
        };
        let result = download_single(
            puller,
            None,
            MemPusher::with_capacity(mock_data.len()),
            DownloadOptions {
                retry_gap: Duration::from_millis(120),
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("the retried request must complete the download");
        assert!(!result.is_aborted());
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
    /// payload in the same stream.
    #[derive(Clone)]
    struct ZeroRetryAfterStreamErrPuller {
        data: Arc<[u8]>,
    }

    impl crate::Puller for ZeroRetryAfterStreamErrPuller {
        type Error = RecoverableErr;
        type Prefetched = ();
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
            _prefetched: Option<Self::Prefetched>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            let data = self.data.clone();
            let items: Vec<crate::PullResult<Bytes, RecoverableErr>> =
                std::iter::once(Err((RecoverableErr, Some(Duration::ZERO))))
                    .chain(data.chunks(2).map(|c| Ok(Bytes::copy_from_slice(c))))
                    .collect();
            std::future::ready(Ok(stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn a_zero_retry_after_still_waits_the_configured_stream_gap() {
        let mock_data = build_mock_data(64);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            ZeroRetryAfterStreamErrPuller {
                data: Arc::from(mock_data.as_slice()),
            },
            None,
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_millis(120),
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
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
    fn a_completed_single_session_stays_complete_after_dropping_the_runtime() {
        // Public completion contract: draining the event channel until it
        // disconnects is the completed download. On a current-thread runtime
        // the supervisor has not necessarily been polled with its finished join
        // handles by then, so dropping the runtime must not cancel the finished
        // session through the supervisor's completion guard.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a test runtime");
            let data = build_mock_data(1024);
            let pusher = MemPusher::with_capacity(data.len());
            let receive = pusher.receive.clone();
            let result = rt.block_on(async move {
                let result = download_single(
                    MockPuller::new(&data),
                    None,
                    pusher,
                    DownloadOptions {
                        retry_gap: Duration::ZERO,
                        push_queue_cap: 16,
                        stall_timeout: Duration::ZERO,
                        max_unproductive_attempts: 3,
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
            .expect("the completed single session must finish");
        assert!(!before, "the completed download must not be aborted");
        assert!(
            !after,
            "dropping the runtime must not mark the completed download aborted"
        );
        assert_eq!(written.len(), 1024);
    }

    #[test]
    fn zero_timeouts_need_no_time_driver_on_a_current_thread_runtime() {
        // A runtime built without `enable_time` must run the all-zero
        // configuration: no timer may be constructed for a zero timeout or gap.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        let data = build_mock_data(256);
        let expected = data.clone();
        let pusher = MemPusher::with_capacity(data.len());
        let receive = pusher.receive.clone();
        let result = rt.block_on(async move {
            let result = download_single(
                MockPuller::new(&data),
                None,
                pusher,
                DownloadOptions {
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    stall_timeout: Duration::ZERO,
                    max_unproductive_attempts: 3,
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
        // The pull-error backoff with a zero resolved gap must yield instead of
        // constructing `sleep(ZERO)`, which would ask for a missing time driver.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        let data = build_mock_data(64);
        let expected = data.clone();
        let pusher = MemPusher::with_capacity(data.len());
        let receive = pusher.receive.clone();
        let result = rt.block_on(async move {
            let puller = PullErrOncePuller {
                data: Arc::from(data.as_slice()),
                failed: Arc::new(AtomicBool::new(false)),
            };
            let result = download_single(
                puller,
                None,
                pusher,
                DownloadOptions {
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    stall_timeout: Duration::ZERO,
                    max_unproductive_attempts: 3,
                    max_unproductive_pushes: 3,
                },
            );
            while result.event_chain().recv().await.is_ok() {}
            result
        });
        assert!(!result.is_aborted());
        assert_eq!(&**receive.lock(), expected);
    }

    #[derive(Clone)]
    struct NeverPuller;

    impl Puller for NeverPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
            _prefetched: Option<()>,
        ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            std::future::ready(Ok(stream::pending::<
                PullResult<Bytes, std::convert::Infallible>,
            >()))
        }
    }

    #[test]
    fn a_nonzero_stall_timeout_without_a_time_driver_aborts_instead_of_hanging() {
        // A nonzero stall timer constructs a tokio timer in the supervisor, so
        // a runtime without `enable_time` panics inside that task. The
        // supervisor's completion guard must still abort the session and let
        // the event channel close instead of leaving a pending pull alive.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime without a time driver");
        let result = rt.block_on(async {
            let result = download_single(
                NeverPuller,
                None,
                MemPusher::with_capacity(0),
                DownloadOptions {
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    stall_timeout: Duration::from_secs(60),
                    max_unproductive_attempts: 3,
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
    fn a_panicking_prefetched_drop_during_single_initialization_does_not_abort() {
        // Run in a child process: a double panic aborts the process, which a
        // parent test cannot catch with `catch_unwind`. The child calls
        // `download_single` outside a runtime (`spawn_blocking` panics) with a
        // prefetched value whose `Drop` also panics; the initialization guard
        // must swallow the second panic and let the runtime panic unwind.
        struct PanickingDrop;
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                panic!("prefetched drop panic");
            }
        }

        #[derive(Clone)]
        struct PanickingPrefetchPuller;

        impl Puller for PanickingPrefetchPuller {
            type Error = std::convert::Infallible;
            type Prefetched = PanickingDrop;

            fn pull(
                &mut self,
                _range: Option<&ProgressEntry>,
                _prefetched: Option<Self::Prefetched>,
            ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
            {
                std::future::ready(Ok(stream::empty::<
                    PullResult<Bytes, std::convert::Infallible>,
                >()))
            }
        }

        const CHILD_ENV: &str = "FAST_PULL_SINGLE_INIT_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg(
                    "engine::single::tests::\
                     a_panicking_prefetched_drop_during_single_initialization_does_not_abort",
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

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = download_single(
                PanickingPrefetchPuller,
                Some(PanickingDrop),
                MemPusher::with_capacity(3),
                DownloadOptions {
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    stall_timeout: Duration::ZERO,
                    max_unproductive_attempts: 3,
                    max_unproductive_pushes: 3,
                },
            );
        }))
        .is_err();
        assert!(panicked, "calling outside a runtime must still panic");
    }

    #[test]
    fn panicking_puller_and_pusher_drops_during_single_initialization_do_not_abort() {
        // Run in a child process: a second panic while unwinding aborts the
        // process, which the parent cannot catch. Calling `download_single`
        // outside a runtime panics in `spawn_blocking` after the user values
        // were wrapped; both user destructors panic during the unwind and must
        // be contained by the setup guards.
        #[derive(Clone)]
        struct DropPanicPuller;
        impl Puller for DropPanicPuller {
            type Error = std::convert::Infallible;
            type Prefetched = ();
            fn pull(
                &mut self,
                _range: Option<&ProgressEntry>,
                _prefetched: Option<()>,
            ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
            {
                std::future::ready(Ok(stream::empty::<
                    PullResult<Bytes, std::convert::Infallible>,
                >()))
            }
        }
        impl Drop for DropPanicPuller {
            fn drop(&mut self) {
                panic!("puller drop panic");
            }
        }

        struct DropPanicPusher;
        impl Pusher for DropPanicPusher {
            type Error = std::io::Error;
            fn set_listener(&mut self, _: crate::ProgressListener) {}
            fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
                Ok(())
            }
            fn flush(&mut self) -> Result<(), Self::Error> {
                Ok(())
            }
        }
        impl Drop for DropPanicPusher {
            fn drop(&mut self) {
                panic!("pusher drop panic");
            }
        }

        const CHILD_ENV: &str = "FAST_PULL_SINGLE_SETUP_DROP_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let exe = std::env::current_exe().expect("test executable");
            let output = std::process::Command::new(exe)
                .arg("--exact")
                .arg(
                    "engine::single::tests::\
                     panicking_puller_and_pusher_drops_during_single_initialization_do_not_abort",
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

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = download_single(
                DropPanicPuller,
                None,
                DropPanicPusher,
                DownloadOptions {
                    retry_gap: Duration::ZERO,
                    push_queue_cap: 16,
                    stall_timeout: Duration::ZERO,
                    max_unproductive_attempts: 3,
                    max_unproductive_pushes: 3,
                },
            );
        }))
        .is_err();
        assert!(panicked, "calling outside a runtime must still panic");
    }

    #[derive(Clone)]
    struct DropPanickingPuller {
        inner: MockPuller,
    }

    impl Puller for DropPanickingPuller {
        type Error = std::convert::Infallible;
        type Prefetched = ();

        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            prefetched: Option<Self::Prefetched>,
        ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send
        {
            self.inner.pull(range, prefetched)
        }
    }

    impl Drop for DropPanickingPuller {
        fn drop(&mut self) {
            panic!("puller drop panic");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_puller_drop_panic_on_completion_cancels_before_the_channel_closes() {
        // The pull task completed normally, then dropping `Mode` drops the
        // user puller. Its panicking destructor must cancel the session before
        // the mode's event/queue senders drop, so a driver that wakes on the
        // disconnect cannot flush and report a clean download.
        let mock_data = build_mock_data(256);
        let result = download_single(
            DropPanickingPuller {
                inner: MockPuller::new(&mock_data),
            },
            None,
            MemPusher::with_capacity(mock_data.len()),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );
        let aborted_at_close = timeout(Duration::from_secs(5), async {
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
