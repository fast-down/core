//! Single-threaded sequential download.

use crate::core::{PUSH_POLL, PanicGuard, ProgressClock, flush_sink, spawn_stall_watch};
use crate::{
    DownloadResult, Event, ProgressEntry, Puller, PullerError, Pusher, multi::TokioExecutor,
};
use bytes::Bytes;
use core::time::Duration;
use crossfire::{RecvTimeoutError, mpmc, spsc};
use futures::TryStreamExt;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
    /// [`stall_timeout`](Self::stall_timeout), which turns the watchdog off, a
    /// sink or puller that fails permanently leaves the session with no
    /// terminating condition, and the unbounded event channel grows at memory
    /// speed for as long as the caller does not drain it. The final flush retries
    /// are floored at a millisecond, so a zero gap cannot spin there.
    pub retry_gap: Duration,
    /// Capacity of the bounded pull→push queue; backpressure when full.
    ///
    /// `0` is treated as `1`. The value is clamped to `1..=u32::MAX`, the
    /// largest bound the underlying channel accepts, and the queue
    /// **immediately preallocates that many slots**: a huge value is a huge
    /// upfront allocation, not a hint.
    pub push_queue_cap: usize,
    /// Give up once the session has made no progress for this long.
    ///
    /// Progress is a pulled chunk or a completed write; errors and new attempts
    /// are not progress by themselves. The window starts when the session starts,
    /// so `stall_timeout` has to exceed the time to first byte (DNS, connect,
    /// TLS), or the first request is killed before it can deliver anything. The
    /// same window bounds retrying a final flush from its first failure.
    /// [`Duration::ZERO`] disables the guard.
    pub stall_timeout: Duration,
    /// How many consecutive restarts may fail to beat the furthest byte reached
    /// before the session is cancelled.
    ///
    /// A pull error that leaves the stream unusable abandons the attempt and
    /// restarts it from byte 0, because a server without range support has no
    /// cursor to resume from. Every attempt that ends without getting past the
    /// furthest byte reached so far counts as unproductive, whichever way it
    /// ended: an irrecoverable stream error, a failed `pull` request, or a
    /// stream that simply ends early. Every delivered chunk still counts as
    /// progress for [`stall_timeout`](Self::stall_timeout), so a source that
    /// keeps sending the same prefix and failing would otherwise restart
    /// forever. Once this many consecutive restarts do not get past the
    /// furthest attempt, the session is cancelled and `is_aborted()` reports the
    /// truncated download.
    ///
    /// `0` disables the bound: the restarts are then limited only by
    /// [`stall_timeout`](Self::stall_timeout), which a source that delivers
    /// anything keeps at bay.
    pub max_unproductive_attempts: u32,
}

/// Record a finished pull attempt and report whether the session must give up.
///
/// An attempt is productive only when it reaches past the furthest byte any
/// earlier attempt reached; everything else counts against
/// `max_unproductive_attempts`, whichever way the attempt ended: a failed
/// `pull` request, an irrecoverable stream error, or a stream that ended early
/// after a previous attempt had written further. Cancels `token` when the bound
/// is hit, so the caller only has to return.
fn note_unproductive_attempt(
    downloaded: u64,
    furthest: &mut u64,
    unproductive: &mut u32,
    max_unproductive: u32,
    token: &CancellationToken,
) -> bool {
    if downloaded > *furthest {
        *furthest = downloaded;
        *unproductive = 0;
        return false;
    }
    *unproductive = (*unproductive).saturating_add(1);
    if max_unproductive != 0 && *unproductive >= max_unproductive {
        token.cancel();
        return true;
    }
    false
}

/// Sleep for `delay`, or stop as soon as the pull is cancelled.
///
/// Returns `false` when the token fired. A bare `sleep` here would make the
/// cancellation wait for the whole retry gap, which the server can drive (a
/// `Retry-After` may name minutes) even though the token is already cancelled.
async fn sleep_or_cancel(token: &CancellationToken, delay: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(delay) => true,
        () = token.cancelled() => false,
    }
}

/// Start a single-threaded sequential download.
///
/// The puller fetches the entire file sequentially, chunk by chunk.
/// Supports retries and progress events via [`DownloadResult`].
///
/// # Completion
///
/// The end of the pull stream — `Ok(None)` from `try_next` — normally ends the
/// download: the pull task breaks out of its redownload loop and the push driver
/// flushes whatever it was given, so an empty source is a completed download.
/// The one exception is a stream that ends *before* the furthest byte an earlier
/// attempt reached: the sink then still holds stale bytes past the end, which the
/// new attempt did not overwrite. Reporting success would rename a corrupt file,
/// so such an attempt is counted as unproductive (like a failed one) and the
/// download restarts from byte 0 instead, after
/// [`retry_gap`](DownloadOptions::retry_gap) like every other restart.
///
/// This differs from [`download_multi`](crate::multi::download_multi), where an
/// ended stream only ends the pull attempt and the same range is requested again.
///
/// An irrecoverable pull error abandons the attempt and restarts it from byte 0
/// (there is no cursor to resume from on a server without Range support). After
/// [`max_unproductive_attempts`](DownloadOptions::max_unproductive_attempts)
/// consecutive restarts that do not get past the furthest attempt so far, the
/// session is cancelled instead of retrying forever; `is_aborted()` then reports
/// the truncated download.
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
/// and (unless [`stall_timeout`](DownloadOptions::stall_timeout) is
/// [`Duration::ZERO`]) the stall watchdog are `tokio::spawn`ed, and the push
/// driver runs on `spawn_blocking`. All of those panic outside a runtime.
#[allow(clippy::too_many_lines)]
pub fn download_single<R: Puller, W: Pusher>(
    mut puller: R,
    mut pusher: W,
    options: DownloadOptions,
) -> DownloadResult<TokioExecutor<R, W::Error>, R::Error, W::Error> {
    const ID: usize = 0;
    let token = CancellationToken::new();
    let (tx, event_chain) = mpmc::unbounded_async();
    let clock = Arc::new(ProgressClock::new());
    let watch_stop = CancellationToken::new();
    pusher.set_listener({
        let tx = tx.clone();
        let clock = clock.clone();
        Box::new(move |p| {
            let _ = tx.send(Event::PushProgress(p));
            // A slow-but-moving sink must not trip the stall guard.
            clock.beat();
        })
    });

    // The channel asserts `1 <= capacity <= u32::MAX` (and normalises 0 to 1),
    // so clamp to that bound here instead of panicking inside `crossfire`. The
    // queue preallocates the capacity immediately, so this is a real allocation
    // bound rather than a throughput hint.
    let push_queue_cap = options
        .push_queue_cap
        .clamp(1, usize::try_from(u32::MAX).unwrap_or(usize::MAX));
    let (tx_push, rx_push) = spsc::bounded_async_blocking::<(ProgressEntry, Bytes)>(push_queue_cap);
    let push_thread = Arc::new(std::sync::OnceLock::new());
    let push_handle = tokio::task::spawn_blocking({
        let push_thread = push_thread.clone();
        let token = token.clone();
        let watch_stop = watch_stop.clone();
        let tx = tx.clone();
        let clock = clock.clone();
        move || {
            let _ = push_thread.set(std::thread::current());
            loop {
                // Wake periodically instead of blocking in `recv()` forever:
                // cancellation must not depend on the pull side dropping its
                // sender before `recv` can observe the token.
                if token.is_cancelled() {
                    return;
                }
                let (mut spin, mut data) = match rx_push.recv_timeout(PUSH_POLL) {
                    Ok(item) => item,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                loop {
                    if token.is_cancelled() {
                        return;
                    }
                    let _ = tx.send(Event::Pushing(ID, spin.clone()));
                    let len_before_push = data.len();
                    match pusher.push(&spin, data) {
                        Ok(()) => {
                            // A completed write is direct evidence that the
                            // session is moving, and unlike the listener it is
                            // available from every sink: `set_listener` may be
                            // the default no-op.
                            clock.beat();
                            break;
                        }
                        Err((err, bytes)) => {
                            let _ = tx.send(Event::PushError(ID, spin.clone(), err));
                            let written = len_before_push.saturating_sub(bytes.len());
                            data = bytes;
                            spin.start += written as u64;
                            // An empty remainder means the sink took the whole
                            // chunk (a decorator may be holding it for its next
                            // flush), which the contract counts as written. The
                            // chunk is done: re-pushing nothing would only report
                            // a zero-width `Pushing` and call `push` with an empty
                            // buffer, which a sink is not required to accept.
                            if data.is_empty() {
                                clock.beat();
                                break;
                            }
                        }
                    }
                    std::thread::park_timeout(options.retry_gap);
                }
            }
            // Every pulled chunk has been handled; only the flush is left.
            flush_sink(
                &mut pusher,
                &tx,
                &token,
                &watch_stop,
                options.retry_gap,
                options.stall_timeout,
            );
        }
    });

    let pull_clock = clock.clone();
    let watch_tx = tx.clone();
    let pull_token = token.clone();
    let pull_handle = tokio::spawn(async move {
        let _panic_guard = PanicGuard(pull_token.clone());
        // An attempt that fails irrecoverably restarts from byte 0, so a puller
        // that always delivers the same prefix and then fails would repeat
        // forever: every delivered chunk beats the stall watchdog, which
        // therefore never fires. Count the attempts that fail to get further
        // than the best one so far and end the session once they pile up.
        // `max_unproductive_attempts` of `0` keeps the old retry-forever
        // behaviour and leaves the stall watchdog as the only bound.
        let max_unproductive = options.max_unproductive_attempts;
        let mut furthest: u64 = 0;
        let mut unproductive: u32 = 0;
        'redownload: loop {
            let _ = tx.send(Event::Pulling(ID));
            let mut downloaded: u64 = 0;
            let mut stream = 'attempt: {
                // The `select!`-free equivalent of the concurrent worker: the pull
                // result may borrow `puller` through the stream it returns, so it is
                // consumed in its own scope and the rebinding below still compiles.
                let gap = match puller.pull(None).await {
                    Ok(t) => break 'attempt t,
                    Err((e, retry_gap)) => {
                        let _ = tx.send(Event::PullError(ID, e));
                        // A request that never produced a stream is a restart
                        // that made no progress; without counting it here a
                        // puller that always fails would only be stopped by the
                        // stall watchdog (and never with `stall_timeout` off).
                        if note_unproductive_attempt(
                            downloaded,
                            &mut furthest,
                            &mut unproductive,
                            max_unproductive,
                            &pull_token,
                        ) {
                            return;
                        }
                        retry_gap.unwrap_or(options.retry_gap)
                    }
                };
                if !sleep_or_cancel(&pull_token, gap).await {
                    return;
                }
                // Rebuild the puller so the next attempt leaves the failed client and
                // source IP behind, then restart the download on it. This path exists
                // for servers without Range support, so there is no cursor to resume
                // from: every attempt starts at byte 0.
                puller = puller.clone();
                continue 'redownload;
            };
            loop {
                match stream.try_next().await {
                    Ok(Some(chunk)) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        let len = chunk.len() as u64;
                        let span = downloaded..(downloaded + len);
                        let _ = tx.send(Event::PullProgress(ID, span.clone()));
                        pull_clock.beat();
                        let _ = tx_push.send((span, chunk)).await;
                        downloaded += len;
                    }
                    Ok(None) => {
                        // The stream ended, but an earlier attempt got further:
                        // the sink still holds bytes past `downloaded` that this
                        // attempt never overwrote, so they may not match the
                        // source any more. Treat it as a restart without progress
                        // instead of reporting a corrupt file as complete.
                        if downloaded < furthest {
                            if note_unproductive_attempt(
                                downloaded,
                                &mut furthest,
                                &mut unproductive,
                                max_unproductive,
                                &pull_token,
                            ) {
                                return;
                            }
                            drop(stream);
                            // Pace the restart like the error paths: a source that
                            // keeps ending its stream early would otherwise be
                            // re-requested at round-trip speed, and with
                            // `max_unproductive_attempts == 0` (retry forever) that
                            // loop is bounded only by the stall watchdog, which
                            // every delivered prefix keeps at bay.
                            if !sleep_or_cancel(&pull_token, options.retry_gap).await {
                                return;
                            }
                            puller = puller.clone();
                            continue 'redownload;
                        }
                        break 'redownload;
                    }
                    Err((e, retry_gap)) => {
                        let is_irrecoverable = e.is_irrecoverable();
                        let _ = tx.send(Event::PullError(ID, e));
                        if !sleep_or_cancel(&pull_token, retry_gap.unwrap_or(options.retry_gap))
                            .await
                        {
                            return;
                        }
                        if is_irrecoverable {
                            // The error left this stream unusable, so the attempt
                            // is abandoned: drop it and restart on a rebuilt puller
                            // (fresh client, next local source IP) instead of
                            // reusing the one that just failed. Like a recoverable
                            // error this only re-requests the range after the
                            // backoff; it does not end the session unless the
                            // restarts stop making progress (above).
                            if note_unproductive_attempt(
                                downloaded,
                                &mut furthest,
                                &mut unproductive,
                                max_unproductive,
                                &pull_token,
                            ) {
                                // Nothing was gained by restarting, so the next
                                // attempt would repeat the same prefix again.
                                // Cancel the session instead; the caller sees
                                // `is_aborted()` and the API reports the
                                // download as incomplete.
                                return;
                            }
                            drop(stream);
                            puller = puller.clone();
                            continue 'redownload;
                        }
                    }
                }
            }
        }
        let _ = tx.send(Event::Finished(ID));
    });

    tokio::spawn({
        let token = token.clone();
        async move {
            let mut pull_handle = pull_handle;
            let mut push_handle = push_handle;
            let mut pull_done = false;
            let mut push_done = false;
            // Watch both sides. The push driver is the only sink for pulled
            // bytes, and a panicking pull task drops its queue sender on the way
            // out: the driver would then flush and report a clean end for a
            // download that never finished. Either death must cancel the session
            // instead, which `is_aborted()` exposes to the caller. The loop keeps
            // waiting for the push side after a clean pull so a later push panic
            // is still caught; `biased` reports a simultaneous pull panic before
            // the driver's clean return can mask it.
            let failed = loop {
                tokio::select! {
                    biased;
                    res = &mut pull_handle, if !pull_done => {
                        pull_done = true;
                        if res.is_err() {
                            break true;
                        }
                    }
                    res = &mut push_handle, if !push_done => {
                        push_done = true;
                        if res.is_err() {
                            break true;
                        }
                    }
                    () = token.cancelled() => break false,
                }
                if pull_done && push_done {
                    break false;
                }
            };
            if failed {
                token.cancel();
            }
            // Always drop the pull task. The push driver may win the race above
            // by returning as soon as it sees the cancelled token, and the pull
            // task owns the event sender: leaving it detached would keep the
            // stream open and hang the caller's drain loop. Aborting an already
            // finished task is a no-op.
            pull_handle.abort();
            if let Some(t) = push_thread.get() {
                t.unpark();
            }
        }
    });
    spawn_stall_watch(
        &watch_tx,
        token.clone(),
        watch_stop,
        clock,
        options.stall_timeout,
    );
    DownloadResult::new(event_chain, None, token, None)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::cast_possible_truncation)]
    use super::*;
    use crate::BufWriterPusher;
    use crate::{
        MemPusher, Merge, ProgressEntry,
        mock::{MockPuller, build_mock_data},
    };
    use futures::StreamExt;
    use futures::stream;
    use std::vec;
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
        #[allow(clippy::cast_possible_truncation)]
        fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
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
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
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
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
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
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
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
        // a failing inner push is retried after `park_timeout`.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_push.store(true, Ordering::SeqCst);
        let receive = sink.receive.clone();
        let result = download_single(
            puller,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn test_single_empty_remainder_is_treated_as_written() {
        // A sink may report the whole chunk as accepted with an empty remainder
        // while keeping it for its next flush. The engine counts that chunk as
        // written and must not call the sink again with a zero-width range.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let sink = crate::testkit::EmptyRemainderSink::new();
        let ranges = sink.ranges.clone();
        let receive = sink.data.clone();
        let result = download_single(
            puller,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 64,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
        // a failing inner flush is retried after `park_timeout`.
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let sink = FlakySink::new();
        sink.fail_flush.store(true, Ordering::SeqCst);
        let receive = sink.receive.clone();
        let result = download_single(
            puller,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 0,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
        // test independent of when the stall watchdog happens to fire.
        let mock_data = build_mock_data(1024);
        let puller = MockPuller::new(&mock_data);
        let mut sink = FlakySink::new();
        sink.always_fail_flush = true;
        let result = download_single(
            puller,
            sink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                // Only the floor keeps this from flooding, so the window must
                // not end the session before enough retries are observed.
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
        // window instead of retrying forever. The window is a full second so a
        // loaded machine cannot trip the watchdog before the flush starts (the
        // assertion below is about the flush being reported, not about timing).
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let mut sink = FlakySink::new();
        sink.always_fail_flush = true;
        let result = download_single(
            puller,
            sink,
            DownloadOptions {
                retry_gap: Duration::from_millis(10),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(1),
                max_unproductive_attempts: 3,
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
            sink,
            DownloadOptions {
                retry_gap: Duration::from_secs(10),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(100),
                max_unproductive_attempts: 3,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    #[tokio::test]
    async fn test_single_repeated_truncated_attempts_abort_the_session() {
        // Every attempt delivers the same 1 KiB prefix and then fails
        // irrecoverably. Each delivered chunk beats the stall watchdog, so the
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                // Long enough that only the retry guard can end the session.
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
            "a truncated download must not be reported as finished"
        );
        // The first attempt makes progress; the next three do not, so the fourth
        // one ends the session.
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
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
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_millis(20),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 1000,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 2,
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
        assert!(!finished, "a truncated download must not be finished");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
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
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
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
        // with the stall watchdog disabled the session could never end. It must
        // count as an unproductive attempt like any other.
        let attempts = Arc::new(AtomicUsize::new(0));
        let puller = PullErrAlwaysPuller {
            attempts: attempts.clone(),
        };
        let result = download_single(
            puller,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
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
            3,
            "the bound must end the session at the configured number of attempts"
        );
    }

    /// A pull request that always fails with a long server-driven retry gap.
    #[derive(Clone)]
    struct SlowRetryPuller;

    impl crate::Puller for SlowRetryPuller {
        type Error = RecoverableErr;
        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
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
        // The gap comes from the server (`Retry-After`), so a cancelled session
        // must not sit it out: the sleep has to race the pull token.
        let result = download_single(
            SlowRetryPuller,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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

    #[tokio::test]
    async fn test_single_unproductive_attempts_zero_disables_the_bound() {
        // `0` keeps retrying: the guard never cancels, so the session is still
        // restarting after more attempts than the default bound allows.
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 0,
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
        // a stream error whose `is_irrecoverable` is true triggers a
        // `continue 'redownload` and a re-pull, which then succeeds.
        let mock_data = build_mock_data(3 * 1024);
        let puller = StreamErrOncePuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
        let _ = pull_err.pull(Some(&(0..2u64))).await; // first call errors, sets `failed`
        let _ = pull_err.pull(Some(&(0..2u64))).await; // success path, `Some` arm
        let _ = pull_err.pull(None).await; // success path, `None` arm

        let mut stream_err = StreamErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = stream_err.pull(Some(&(0..2u64))).await;
        let _ = stream_err.pull(Some(&(0..2u64))).await; // success path, `Some` arm
        let _ = stream_err.pull(None).await; // success path, `None` arm

        let mut rec_stream_err = RecoverableStreamErrOncePuller {
            data: Arc::from(b"abcdef".as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let _ = rec_stream_err.pull(Some(&(0..2u64))).await; // first: `Some` arm + error branch
        let _ = rec_stream_err.pull(Some(&(0..2u64))).await; // not-first: `Some` arm
        let _ = rec_stream_err.pull(None).await; // `None` arm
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
        assert!(p.pull(Some(&(0..5))).await.is_ok());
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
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
    /// gap, exercising the `retry_gap.unwrap_or(options.retry_gap)` fallback.
    #[derive(Debug, Clone)]
    struct PullErrNoGapPuller {
        data: Arc<[u8]>,
        failed: Arc<AtomicBool>,
    }
    impl crate::Puller for PullErrNoGapPuller {
        type Error = RecoverableErr;
        fn pull(
            &mut self,
            range: Option<&crate::ProgressEntry>,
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
        // a `pull` error carrying `None` as the retry gap must fall
        // back to `options.retry_gap` rather than panicking or stalling.
        let mock_data = build_mock_data(3 * 1024);
        let puller = PullErrNoGapPuller {
            data: Arc::from(mock_data.as_slice()),
            failed: Arc::new(AtomicBool::new(false)),
        };
        let pusher = MemPusher::with_capacity(mock_data.len());
        let receive = pusher.receive.clone();
        let result = download_single(
            puller,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        assert_eq!(&**receive.lock(), mock_data);
    }

    // -------------------------------------------------------------------------
    // The stall watchdog (FluxDown-style #545).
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
        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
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
            pusher,
            DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(100),
                max_unproductive_attempts: 3,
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

        fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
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
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_single_slow_listenerless_sink_is_not_stalled() {
        // The watchdog must not depend on the sink forwarding `set_listener`:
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
        };
        let result = download_single(
            puller,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(500),
                max_unproductive_attempts: 3,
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
    async fn push_driver_panic_does_not_leave_the_pull_task_attached() {
        // The push driver dies on its first write while the pull task is blocked
        // in `try_next`. The supervisor must abort the pull task so the event
        // stream closes; the old code only aborted inside the cancel arm, so this
        // hung until the test timeout.
        let result = download_single(
            OneChunkThenStallPuller,
            PanickingSink,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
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

        fn pull(
            &mut self,
            _range: Option<&crate::ProgressEntry>,
        ) -> impl Future<
            Output = crate::PullResult<impl crate::PullStream<Self::Error>, Self::Error>,
        > + Send {
            type Item = crate::PullResult<Bytes, std::convert::Infallible>;
            let items: Vec<Item> = vec![Ok(Bytes::from_static(b"x"))];
            std::future::ready(Ok(stream::iter(items).chain(stream::pending::<Item>())))
        }
    }

    // A finished session must not be marked aborted just because the caller
    // keeps its handle alive past the stall window: the push driver cancels the
    // watch when it reaches the flush phase.
    //
    // Time is paused so that waiting out the window cannot depend on how busy
    // the machine is. The watchdog has two inputs, and both are handled here:
    // its tick is a tokio timer, which paused time freezes until this test
    // advances the clock, while its idle measurement uses `std::time::Instant`,
    // so real time alone would still be needed to cross the window. Paused time
    // also keeps the tick from firing during the download: on a current-thread
    // runtime tokio inhibits auto-advance while a `spawn_blocking` task (the
    // push driver) is alive, so the clock can only move when this test moves it.
    #[tokio::test(start_paused = true)]
    async fn test_single_completed_session_is_not_stalled() {
        let mock_data = build_mock_data(3 * 1024);
        let puller = MockPuller::new(&mock_data);
        let pusher = MemPusher::with_capacity(mock_data.len());
        let result = download_single(
            puller,
            pusher,
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 1024,
                stall_timeout: Duration::from_millis(50),
                max_unproductive_attempts: 3,
            },
        );
        while result.event_chain().recv().await.is_ok() {}
        // The window is measured with `std::time::Instant` from the last
        // accepted chunk, so real time, not virtual time, has to cover it; a
        // sleep longer than the window is a lower bound, never a race. Keeping
        // the idle check real is what makes the advance below meaningful: a
        // watchdog that woke while still inside the window would return without
        // consulting `stop` at all, and the assertion would hold however the
        // watch is wired.
        std::thread::sleep(Duration::from_millis(100));
        // Complete the watchdog's sleep on the virtual clock, then let it run:
        // a finished session must not come back aborted.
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

        async fn pull(
            &mut self,
            _range: Option<&ProgressEntry>,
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
        let result = download_single(
            PanickingPuller,
            MemPusher::with_capacity(0),
            DownloadOptions {
                retry_gap: Duration::ZERO,
                push_queue_cap: 16,
                // Only the panic detection can end this session.
                stall_timeout: Duration::ZERO,
                max_unproductive_attempts: 3,
            },
        );
        timeout(Duration::from_secs(5), async {
            while result.event_chain().recv().await.is_ok() {}
        })
        .await
        .expect("a panicking puller must not keep the session alive");
        assert!(
            result.is_aborted(),
            "a panicking pull task must abort the session"
        );
    }
}
