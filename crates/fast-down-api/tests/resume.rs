//! End-to-end integration tests for the resume (断点续传) feature of
//! `fast_down_api`.
//!
//! These tests stand up a minimal ranged HTTP server (built on `hyper`) and drive
//! the public entry points — `State::build` followed by `Ready::start` — through
//! real, resumable scenarios: a successful resume after a mid-download cancel, a
//! remote file change (both the `StartMode::Auto` silent-fallback and
//! `StartMode::Resume` error-reporting branches), a missing `.fd` state file, a
//! server that does not support range requests, and the core "cancel keeps
//! `.part`/`.fd` so it can be resumed" contract.
#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::similar_names
)]

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fast_down_api::{
    Ctx, Event, PartialConfig, Record, ResumeOutcome, Rx, StartMode, State, StateError,
    TerminationReason, Tx, WriteMethod, create_channel,
};
use futures::StreamExt;
use futures::stream::unfold;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED, LOCATION, RANGE,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use url::Url;

/// Total size of the served file (5 MiB). Large enough that a throttled download
/// cannot finish before our cancel fires, so the partial state is always real.
const FILE_SIZE: usize = 5 * 1024 * 1024;
/// Bytes served per throttled chunk, with a small sleep between chunks, so the
/// download is slow enough for the cancel to land in the middle.
const THROTTLE_CHUNK: usize = 64 * 1024;
/// Delay between throttled chunks. A full 5 MiB transfer still stays fast
/// (about 1.6s), while the larger margin keeps a cancelled-download test's
/// event loop from falling behind the engine under a loaded CI runner: the
/// cancel has to land before the last bytes are written and renamed, not just
/// before the test thread catches up with the already-queued progress events.
const THROTTLE_MS: u64 = 20;

type RespBody = BoxBody<Bytes, Infallible>;

/// In-memory file served by [`TestServer`].
struct FileData {
    body: Vec<u8>,
    etag: String,
    last_modified: String,
    supports_range: bool,
    /// Delay between the throttled chunks a response body is streamed in. `None`
    /// serves the body as fast as the socket allows; the throttled default keeps
    /// an in-flight window open long enough for a cancel to land.
    throttle: Option<Duration>,
}

#[derive(Clone)]
struct TestServer {
    data: Arc<RwLock<FileData>>,
}

impl TestServer {
    /// Bind to a random loopback port and start serving. Returns the base URL.
    async fn serve(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind server socket");
        let addr = listener.local_addr().expect("resolve local addr");
        let server = self.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept connection");
                let conn_server = server.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let s = conn_server.clone();
                        handle(s, req)
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// Swap the served content (and identity headers), e.g. to simulate the
    /// remote file having changed between an interrupted and a resumed download.
    async fn set_content(&self, body: Vec<u8>, etag: &str, last_modified: &str) {
        let mut data = self.data.write().await;
        data.body = body;
        data.etag = etag.to_string();
        data.last_modified = last_modified.to_string();
    }

    /// Turn throttling on/off (or retune the gap) after the server is running.
    async fn set_throttle(&self, throttle: Option<Duration>) {
        self.data.write().await.throttle = throttle;
    }
}

/// The hyper request handler: serves the current [`FileData`], honouring range
/// requests (with throttling) when `supports_range` is set, and always answering
/// with `ETag`/`Last-Modified` so the prefetch can build a `FileId`.
async fn handle(
    server: TestServer,
    req: Request<Incoming>,
) -> Result<Response<RespBody>, Infallible> {
    // A redirect endpoint modelling the signed/CDN pattern: the caller's URL
    // 302-redirects to a transient final URL. Used by the rotated-URL resume test
    // to prove the `.fd` stores the initial URL and the download targets the final
    // one.
    if req.uri().path() == "/redirect" {
        return Ok(Response::builder()
            .status(StatusCode::FOUND)
            .header(LOCATION, "/real")
            .body(BoxBody::new(Empty::<Bytes>::new()))
            .expect("build 302 response"));
    }
    let data = server.data.read().await;
    let total = data.body.len();
    let supports_range = data.supports_range;
    let etag = data.etag.clone();
    let last_modified = data.last_modified.clone();
    let body = data.body.clone();
    let throttle = data.throttle;
    drop(data);

    let range = req
        .headers()
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if supports_range
        && let Some(header) = range
        && let Some((start, end)) = parse_range(&header, total)
    {
        let chunk = body[start..end].to_vec();
        let end_inclusive = end - 1;
        let content_range = format!("bytes {start}-{end_inclusive}/{total}");
        return Ok(Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(CONTENT_RANGE, content_range)
            .header(ACCEPT_RANGES, "bytes")
            .header(CONTENT_LENGTH, chunk.len().to_string())
            .header(ETAG, etag.as_str())
            .header(LAST_MODIFIED, last_modified.as_str())
            .body(body_of(chunk, throttle))
            .expect("build 206 response"));
    }

    // Fallback: full body, no `Accept-Ranges`, so a `Range` probe (used by the
    // prefetch to detect resumability) will not see a `Content-Range` header.
    // Throttled the same way as the ranged branch so a fresh (non-resumed)
    // download is still slow enough for a mid-flight cancel to land.
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_LENGTH, body.len().to_string())
        .header(ETAG, etag.as_str())
        .header(LAST_MODIFIED, last_modified.as_str())
        .body(body_of(body, throttle))
        .expect("build 200 response"))
}

/// Parse a `bytes=START-END` (or `bytes=START-`) header into an exclusive
/// `[start, end)` range against `total` bytes.
fn parse_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let (start_s, end_s) = spec.split_once('-')?;
    let start = if start_s.is_empty() {
        0
    } else {
        start_s.trim().parse().ok()?
    };
    let end = if end_s.is_empty() {
        total
    } else {
        end_s.trim().parse::<usize>().ok()?.saturating_add(1)
    };
    let end = end.min(total);
    if start >= end {
        return None;
    }
    Some((start, end))
}

/// Build a response body for `data`: streamed in [`THROTTLE_CHUNK`] slices with
/// the given inter-chunk `delay`, or served in one shot when `delay` is `None`.
/// The throttle keeps the connection open long enough for a cancel to arrive
/// mid-transfer; `None` is for tests that only need the bytes to land quickly.
fn body_of(data: Vec<u8>, delay: Option<Duration>) -> RespBody {
    let Some(delay) = delay else {
        return http_body_util::Full::new(Bytes::from(data)).boxed();
    };
    let stream = unfold((0usize, data), move |(pos, data)| async move {
        if pos >= data.len() {
            return None;
        }
        tokio::time::sleep(delay).await;
        let end = (pos + THROTTLE_CHUNK).min(data.len());
        Some((
            Ok::<_, Infallible>(Bytes::copy_from_slice(&data[pos..end])),
            (end, data),
        ))
    });
    let framed = stream.map(|result| result.map(Frame::data));
    BodyExt::boxed(StreamBody::new(framed))
}

/// Start a ranged server serving `body` under the given identity headers,
/// throttled at [`THROTTLE_MS`] per chunk so a cancel can land mid-transfer.
async fn start_server(
    body: Vec<u8>,
    etag: &str,
    last_modified: &str,
    supports_range: bool,
) -> (TestServer, String) {
    start_server_throttled(body, etag, last_modified, supports_range, Some(THROTTLE_MS)).await
}

/// Like [`start_server`] but with an explicit inter-chunk delay (`None` serves
/// the body as fast as the socket allows), for tests that do not need a
/// cancellation window and should not pay for the throttle.
async fn start_server_throttled(
    body: Vec<u8>,
    etag: &str,
    last_modified: &str,
    supports_range: bool,
    throttle_ms: Option<u64>,
) -> (TestServer, String) {
    let server = TestServer {
        data: Arc::new(RwLock::new(FileData {
            body,
            etag: etag.to_string(),
            last_modified: last_modified.to_string(),
            supports_range,
            throttle: throttle_ms.map(Duration::from_millis),
        })),
    };
    let url = server.serve().await;
    (server, url)
}

/// A fresh, unique, empty temp directory per test (runs in parallel safe).
fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fast_down_api_resume_{name}_{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Build a config that targets `<dir>/out.bin` and drives the genuinely
/// concurrent path (several `download_multi` workers racing on different
/// offsets). The server is throttled, so a cancel still lands predictably
/// mid-flight; with many workers the partial run leaves fragmented
/// (multi-range) progress, exercising the resume path on real concurrency
/// rather than the single-worker one.
fn make_config(save_dir: &Path) -> PartialConfig {
    make_config_with(save_dir, 32, 1024 * 1024)
}

/// Like [`make_config`] but with an explicit worker count and chunk size, so a
/// test can pin a specific layout (e.g. exactly 8 workers for a controlled
/// fragmented progress) rather than the default 32-worker run.
fn make_config_with(save_dir: &Path, threads: usize, min_chunk_size: u64) -> PartialConfig {
    PartialConfig {
        save_dir: Some(save_dir.to_path_buf()),
        filename: Some("out.bin".to_string()),
        parse_filename: Some(false),
        overwrite: Some(true),
        write_method: Some(WriteMethod::Mmap),
        min_chunk_size: Some(min_chunk_size),
        threads: Some(threads),
        // A server without range support turns off the mmap pusher and falls
        // back to the cached file pusher, whose default watermarks (16 MiB)
        // are larger than `FILE_SIZE`. Nothing would reach the leaf sink until
        // the final flush, and since only the leaf emits `PushProgress`, a test
        // watching that event could not cancel before the whole file was
        // already written. Writing through on every chunk keeps a mid-download
        // cancel observable. The mmap pusher ignores these three fields, so
        // range-capable tests are unaffected.
        cache_high_watermark: Some(1),
        cache_low_watermark: Some(0),
        write_buffer_size: Some(1),
        ..Default::default()
    }
}

/// Budget for draining a run's event channel to closure. Generous — the slowest
/// scenario here is a throttled 5 MiB transfer — but finite, so a run that never
/// closes its channel fails the test that started it instead of hanging CI until
/// the job-wide timeout hits with no test name attached.
const DRAIN_BUDGET: Duration = Duration::from_secs(60);

/// Collect every event from `rx` until the channel closes, handing each one to
/// `on_event` first. Unbounded on its own: [`drain_with`] is the entry point that
/// bounds it.
async fn collect_events(rx: Rx, mut on_event: impl FnMut(&Event)) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(e) = rx.recv().await {
        on_event(&e);
        events.push(e);
    }
    events
}

/// Drain all events from `rx` until the task ends (channel closed), failing the
/// test instead of hanging when the run never closes it.
///
/// Also enforces the channel contract `Ready::start` promises: exactly one
/// `Event::Terminated`, and it is the last event. Every test that drains a run to
/// its end gets that check for free.
///
/// # Panics
///
/// Panics when [`DRAIN_BUDGET`] elapses with the channel still open, naming the
/// hang: a leaked `Tx` clone, or a task that never terminates.
async fn drain_with(rx: Rx, on_event: impl FnMut(&Event)) -> Vec<Event> {
    let events = timeout(DRAIN_BUDGET, collect_events(rx, on_event))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the run never closed its event channel within {}s, so draining it \
                 would hang forever (a leaked `Tx` clone, or a task that never \
                 terminated)",
                DRAIN_BUDGET.as_secs()
            )
        });
    let terminals = events
        .iter()
        .filter(|event| matches!(event, Event::Terminated(_)))
        .count();
    assert_eq!(
        terminals, 1,
        "a run must emit exactly one Event::Terminated, got {events:?}"
    );
    assert!(
        matches!(events.last(), Some(Event::Terminated(_))),
        "Event::Terminated must be the last event on the channel, got {:?}",
        events.last()
    );
    events
}

/// Drain all events from `rx` until the task ends (channel closed).
async fn drain(rx: Rx) -> Vec<Event> {
    drain_with(rx, |_| {}).await
}

// ---- shims mapping the old entry points onto the new `State`/`Ready` API ----
//
// The public API collapsed `download`/`resume`/`download_from_fd` into a single
// resolve-then-run flow. These helpers reproduce the old observable behavior on
// top of it so the scenarios below read the same. `start` emits exactly one
// `Event::Terminated` and closes the channel when it returns, matching the old
// detached-task contract that `drain` relies on.

/// Old `download(url, cfg, tx, token)` semantics: silent fallback to a full
/// download when the recorded state cannot be resumed (`StartMode::Auto`).
fn download(url: Url, cfg: PartialConfig, tx: Tx, token: CancellationToken) {
    tokio::spawn(async move {
        match State::new(url, cfg).build(&tx).await {
            Ok(ready) => {
                let _handle = ready.start(StartMode::Auto, tx, &Ctx::with_token(token));
            }
            Err(e) => {
                e.emit(&tx);
                let _ = tx.send(Event::Terminated(TerminationReason::Failed));
            }
        }
    });
}

/// Old `resume(tmp_path, url, cfg, tx, token)` semantics: continue exactly the
/// state paired with `tmp_path`, refusing (via `Event::ResumeError`) when it
/// cannot (`StartMode::Resume`).
///
/// `url` is accepted for source-compatibility but ignored: the new API always
/// resolves from the `.fd`'s recorded URL, which is what the old `resume(..,
/// None, ..)` used and what the caller-supplied URL ultimately resolved to.
fn resume(
    tmp_path: impl AsRef<Path>,
    url: Option<Url>,
    mut cfg: PartialConfig,
    tx: Tx,
    token: CancellationToken,
) {
    let tmp_path = tmp_path.as_ref().to_path_buf();
    // `resume` means "continue this state", so the probe is always on. Unlike
    // the old entry point, it no longer forces `overwrite` — that follows the
    // caller's config.
    cfg.resume = Some(true);
    tokio::spawn(async move {
        // The `.fd` is derived from the `.part`, so a path that does not end in
        // `.part` cannot identify a pair — the same contract the old `resume`
        // enforced up front.
        if tmp_path.extension() != Some(std::ffi::OsStr::new("part")) {
            let err = StateError::Open(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "tmp_path must end with .part extension",
            ));
            let _ = tx.send(Event::ResumeError(err));
            let _ = tx.send(Event::Terminated(TerminationReason::Failed));
            return;
        }

        // With no `.part` to continue, a supplied URL turns this into a plain
        // download at the same path (old `plan_resume` behavior); without one
        // there is nothing to resolve.
        if !tmp_path.exists() {
            let Some(url) = url else {
                let _ = tx.send(Event::ResumeError(StateError::NotFound(tmp_path)));
                let _ = tx.send(Event::Terminated(TerminationReason::Failed));
                return;
            };
            cfg.resume = Some(false);
            let state = State::new(url, cfg.clone());
            resolve_and_run(state, cfg, StartMode::Resume, tx, token).await;
            return;
        }

        let fd_path = tmp_path.with_extension("fd");
        // `resume` means "continue this exact state", so a missing state file is
        // an error rather than a silent full download (which is what `build`
        // alone would do: a pinned-but-absent `.fd` is a `Fresh` outcome).
        if !fd_path.exists() {
            let _ = tx.send(Event::ResumeError(StateError::NotFound(fd_path)));
            let _ = tx.send(Event::Terminated(TerminationReason::Failed));
            return;
        }
        // The old `resume(.., None, ..)` recovered the URL from the `.fd`; keep
        // that by peeking when the caller supplied none. With a URL in hand we
        // pin the path and let `build` do the single authoritative read.
        let url = match url {
            Some(url) => url,
            None => match Record::load(&fd_path).await {
                Ok(record) => record.url,
                Err(e) => {
                    let _ = tx.send(Event::ResumeError(e));
                    let _ = tx.send(Event::Terminated(TerminationReason::Failed));
                    return;
                }
            },
        };
        resolve_and_run(
            State::at_path(url, fd_path, cfg.clone()),
            cfg,
            StartMode::Resume,
            tx,
            token,
        )
        .await;
    });
}

/// Old `download_from_fd(fd_path, url, cfg, tx, token)` semantics: reuse the
/// resolved `.fd` as a manifest, resuming when the `.part` is still usable and
/// otherwise downloading fresh into the same pair (`StartMode::Auto` — the
/// pinned `.fd` from `State::at_path` carries the "reuse this pair" behavior).
fn download_from_fd(
    fd_path: impl AsRef<Path>,
    _url: Option<Url>,
    cfg: PartialConfig,
    tx: Tx,
    token: CancellationToken,
) {
    let fd_path = fd_path.as_ref().to_path_buf();
    tokio::spawn(async move {
        // Manifest semantics: the `.fd` is the source of truth and must exist,
        // so peek it for the URL (the old shim ignored the passed-in one) and to
        // surface a missing/unreadable state as a `ResumeError`.
        let url = match Record::load(&fd_path).await {
            Ok(record) => record.url,
            Err(e) => {
                let _ = tx.send(Event::ResumeError(e));
                let _ = tx.send(Event::Terminated(TerminationReason::Failed));
                return;
            }
        };
        resolve_and_run(
            State::at_path(url, fd_path, cfg.clone()),
            cfg,
            StartMode::Auto,
            tx,
            token,
        )
        .await;
    });
}

/// Shared tail for the shims: build the resolved plan (overriding the loaded
/// config with the caller's, so a `resume=false` override can still be forced
/// by `StartMode::Resume`), then run it.
async fn resolve_and_run(
    state: State,
    cfg: PartialConfig,
    mode: StartMode,
    tx: Tx,
    token: CancellationToken,
) {
    // Layer the caller's overrides over the persisted config (caller wins on
    // set fields) while keeping the recorded progress, mirroring the old
    // `inherit_persisted_config` + caller-merge order.
    let mut state = state;
    state.record.merge_config(&cfg);
    match state.build(&tx).await {
        Ok(ready) => {
            let _handle = ready.start(mode, tx, &Ctx::with_token(token));
        }
        Err(e) => {
            e.emit(&tx);
            let _ = tx.send(Event::Terminated(TerminationReason::Failed));
        }
    }
}

/// Bytes that must actually reach the sink before a partial download is
/// cancelled. Cancelling on `Event::Start` instead would land before any write,
/// leaving `downloaded_chunk` absent from the `.fd` — the subsequent `resume()`
/// would then silently re-download everything and exercise none of the resume
/// path. Two throttle chunks is a small fraction of `FILE_SIZE`, so the download
/// is still far from finishing when the cancel fires.
const CANCEL_AFTER_BYTES: u64 = (THROTTLE_CHUNK * 2) as u64;

/// Offset a `PushProgress` range must reach before a concurrent run is
/// cancelled. With the test's worker layout a worker starts at `2.5 MiB`, so a
/// range beginning here sits well past the leading block, which biases the
/// cancelled run toward leaving *fragmented* (multi-range) progress. It is only
/// a bias, not a guarantee — the download can still fill every gap before the
/// cancel is observed — so callers must not assert on the persisted shape from
/// it alone.
const MULTI_RANGE_GAP: u64 = 2 * 1024 * 1024;

/// Byte the seeded `.part` holds in the ranges the state claims are already
/// downloaded. Deliberately different from the served payload (`0xAA`), so the
/// resume test can prove those ranges were left untouched rather than refetched.
const RECORDED_SENTINEL: u8 = 0x55;

/// Start a normal `download()` and cancel it once at least [`CANCEL_AFTER_BYTES`]
/// have been written, leaving a real partial `.part`/`.fd` on disk with non-empty
/// resume progress. Returns the collected events.
async fn partial_download_via_cancel(
    url: &str,
    save_dir: &Path,
    cancel: CancellationToken,
) -> Vec<Event> {
    partial_download_via_cancel_with(url, make_config(save_dir), cancel, CANCEL_AFTER_BYTES).await
}

/// [`partial_download_via_cancel`] with an explicit config and cancel threshold,
/// so a test can interrupt a concurrent run after enough workers have written to
/// leave real resume progress behind.
///
/// # Panics
///
/// Panics if the run never closes its event channel; the wait is bounded by
/// [`DRAIN_BUDGET`] via [`drain_with`].
async fn partial_download_via_cancel_with(
    url: &str,
    cfg: PartialConfig,
    cancel: CancellationToken,
    cancel_after: u64,
) -> Vec<Event> {
    let (tx, rx) = create_channel();
    download(Url::parse(url).expect("valid url"), cfg, tx, cancel.clone());

    let mut started = false;
    let mut written = 0u64;
    let mut cancelled_at = None;
    // A `PushProgress` whose `start` reaches past `MULTI_RANGE_GAP` can only come
    // from a worker other than the leading one; waiting for it biases the cancel
    // toward a genuinely concurrent layout instead of landing once only the
    // leading worker's writes had been flushed.
    let mut seen_far = false;
    let events = drain_with(rx, |e| {
        if matches!(e, Event::Start { .. }) {
            started = true;
        }
        if let Event::PushProgress(p) = e {
            written += p.end - p.start;
            if p.start >= MULTI_RANGE_GAP {
                seen_far = true;
            }
            if cancelled_at.is_none() && written >= cancel_after && seen_far {
                cancelled_at = Some(written);
                cancel.cancel();
            }
        }
    })
    .await;
    assert!(started, "expected Event::Start during the partial download");
    let Some(cancelled_at) = cancelled_at else {
        panic!("expected at least {cancel_after} bytes written before cancelling (got {written})")
    };
    // Without this the test degrades silently rather than failing: if the sink
    // buffers the whole file, the first and only `PushProgress` arrives from the
    // final flush, the cancel fires after the download already finished, and
    // every assertion below still passes while testing nothing.
    assert!(
        cancelled_at < FILE_SIZE as u64,
        "cancel must land mid-download, but all {cancelled_at} of {FILE_SIZE} bytes \
         had already reached the sink when it fired"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "a cancelled download must not rename the .part file"
    );
    events
}

fn original_bytes() -> Vec<u8> {
    vec![0xAA; FILE_SIZE]
}

fn new_bytes() -> Vec<u8> {
    vec![0xBB; FILE_SIZE]
}

/// Case 1 (+ Case 5 emphasis): cancel mid-download, then `resume()` finishes it.
#[tokio::test]
async fn test_resume_success() {
    let dir = temp_dir("resume_success");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(part.exists(), ".part must exist after cancel");
    assert!(fd.exists(), ".fd must exist after cancel");
    assert!(
        !final_path.exists(),
        "final file must NOT exist after a cancelled download"
    );

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = drain(rx).await;

    let (_, size) = events
        .iter()
        .find_map(|e| match e {
            Event::Resumed { progress, size, .. } => Some((progress, *size)),
            _ => None,
        })
        .expect("expected Event::Resumed");
    assert_eq!(
        size, FILE_SIZE as u64,
        "Event::Resumed.size must equal file size"
    );

    let renamed = events
        .iter()
        .find_map(|e| match e {
            Event::Renamed(p) => Some(p.clone()),
            _ => None,
        })
        .expect("expected Event::Renamed");
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "resume() must not emit a ResumeError on a valid state"
    );

    let got = tokio::fs::read(&renamed).await.expect("read final file");
    assert_eq!(got, original_bytes(), "resumed file content mismatch");
    assert!(
        !fd.exists(),
        ".fd must be removed after a successful resume (contract §1)"
    );
}

/// Case 2 (download branch): a stale `.fd` (remote file changed) makes
/// `download()` silently fall back to a full re-download of the NEW content.
#[tokio::test]
async fn test_file_changed_download_falls_back() {
    let dir = temp_dir("file_changed_download");
    let (server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;
    // The `.fd` now records the ORIGINAL etag/size.

    server.set_content(new_bytes(), "new", "LM-B").await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let dl_cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, dl_cancel);
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete (Renamed) after a silent fallback"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download() must NOT emit a ResumeError"
    );

    let final_path = dir.join("out.bin");
    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist");
    assert_eq!(got, new_bytes(), "final file must be the NEW content");
    let fd = final_path.with_added_extension("fd");
    assert!(
        !fd.exists(),
        ".fd must be removed after a successful download (contract §1)"
    );
}

/// Case 2 (resume branch): a stale `.fd` (remote file changed) makes `resume()`
/// report `StateError::FileChanged` and keep the partial files untouched.
#[tokio::test]
async fn test_file_changed_resume_reports_error() {
    let dir = temp_dir("file_changed_resume");
    let (server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;
    server.set_content(new_bytes(), "new", "LM-B").await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = drain(rx).await;

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError");
    assert!(
        matches!(err, StateError::FileChanged { .. }),
        "expected Event::ResumeError(StateError::FileChanged), got {err:?}"
    );

    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must NOT rename on FileChanged"
    );

    assert!(part.exists(), ".part must be kept on resume error");
    assert!(fd.exists(), ".fd must be kept on resume error");
    assert!(
        !final_path.exists(),
        "final file must not exist on resume error"
    );
}

/// The remote **shrank** between the interrupted run and the resume. The
/// recorded ranges describe bytes that no longer exist, and the `.part` is still
/// longer than the new file, so `download()` must fall back to a whole-file
/// download of the shorter content instead of splicing the two files together.
#[tokio::test]
async fn test_file_shrunk_download_falls_back() {
    let dir = temp_dir("file_shrunk_download");
    let (server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let shrunk = vec![0xBB; FILE_SIZE / 2];
    server.set_content(shrunk.clone(), "new", "LM-B").await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let dl_cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, dl_cancel);
    let events = drain(rx).await;

    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "a changed size must not resume, got {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download() must fall back silently, got {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete after the fallback, got {events:?}"
    );

    let final_path = dir.join("out.bin");
    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist");
    assert_eq!(
        got, shrunk,
        "the output must be the new, shorter content, not a splice of both files"
    );
}

/// The remote **grew** between the interrupted run and the resume. The recorded
/// ranges still address the prefix of the new file, so a resume would look
/// plausible and leave the old bytes in place: `download()` must refetch the
/// whole file instead.
#[tokio::test]
async fn test_file_grown_download_falls_back() {
    let dir = temp_dir("file_grown_download");
    let (server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let grown = vec![0xBB; FILE_SIZE + FILE_SIZE / 2];
    server.set_content(grown.clone(), "new", "LM-B").await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let dl_cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, dl_cancel);
    let events = drain(rx).await;

    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "a changed size must not resume, got {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete after the fallback, got {events:?}"
    );

    let final_path = dir.join("out.bin");
    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist");
    assert_eq!(
        got, grown,
        "the output must be the new content, not the recorded bytes plus the rest"
    );
}

/// A `Forced` start continues across an identity change only while the size still
/// matches. A shrunk remote is not force-safe: continuing would splice the old
/// bytes into a shorter file, so the run refuses and leaves both partial files
/// exactly as they were.
#[tokio::test]
async fn a_forced_resume_refuses_a_shrunk_remote() {
    let dir = temp_dir("file_shrunk_forced");
    let (server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    let part = final_path.with_added_extension("part");
    let fd_before = tokio::fs::read(&fd).await.expect("read seeded .fd");
    let part_before = tokio::fs::read(&part).await.expect("read seeded .part");

    server
        .set_content(vec![0xBB; FILE_SIZE / 2], "new", "LM-B")
        .await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(
        Url::parse(&url).expect("valid url"),
        fd.clone(),
        make_config(&dir),
    )
    .build(&tx)
    .await
    .expect("build");
    assert!(
        matches!(
            ready.outcome,
            fast_down_api::ResumeOutcome::Mismatch(StateError::FileChanged { .. })
        ),
        "precondition: a changed size is a mismatch, got {:?}",
        ready.outcome
    );

    let handle = ready.start(StartMode::Forced, tx, &ctx);
    let events = drain(rx).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ResumeError(StateError::FileChanged { .. }))),
        "a forced resume of a shrunk remote must refuse, got {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "nothing may be announced as resumed, got {events:?}"
    );
    assert_eq!(handle.await, TerminationReason::Failed);
    assert_eq!(
        tokio::fs::read(&fd).await.expect("read .fd"),
        fd_before,
        "a refused forced resume must not rewrite the .fd"
    );
    assert_eq!(
        tokio::fs::read(&part).await.expect("read .part"),
        part_before,
        "a refused forced resume must not touch the .part"
    );
}

/// Case 3: `resume()` with no `.fd` state file reports `StateError::Open`.
#[tokio::test]
async fn test_resume_no_state_file() {
    let dir = temp_dir("resume_no_state_file");
    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    // `tmp_path` (.part) exists but the `.fd` state file is missing → `resume`
    // must report `NoStateFile` (the resume contract), not silently fall back.
    let _ = tokio::fs::remove_file(&fd).await;
    let _ = std::fs::File::create(&part).expect("create .part");

    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel,
    );
    let events = drain(rx).await;

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError");
    assert!(
        matches!(err, StateError::NotFound(_)),
        "expected Event::ResumeError(StateError::NotFound) for missing .fd, got {err:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must NOT rename when there is no .fd"
    );
}

/// Case 4: `resume()` against a server that does not support range requests
/// reports `StateError::NotResumable`.
#[tokio::test]
async fn test_resume_not_resumable() {
    let dir = temp_dir("resume_not_resumable");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", false).await;
    // A cancelled download leaves a valid `.fd` + `.part` for the non-range
    // server; `resume()` must then report `NotResumable` (server can't range).
    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel,
    );
    let events = drain(rx).await;

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError");
    assert!(
        matches!(err, StateError::NotResumable),
        "expected Event::ResumeError(StateError::NotResumable), got {err:?}"
    );
}

/// Case 5 (explicit): the previous round's fix — a cancel must preserve `.part`
/// and `.fd` (not delete them), and a subsequent `resume()` must finish cleanly.
#[tokio::test]
async fn test_cancel_keeps_part_and_fd_then_resume() {
    let dir = temp_dir("cancel_keeps_state");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "cancel must preserve both .part and .fd"
    );
    assert!(
        !final_path.exists(),
        "cancel must NOT create the final file"
    );

    // The cancelled run must have persisted real progress, otherwise the
    // `resume()` below would just re-download the whole file and assert nothing
    // about the resume path.
    let fd_text = std::fs::read_to_string(&fd).expect("read .fd");
    assert!(
        fd_text.contains("downloaded_chunk"),
        "cancelled .fd must carry resume progress, got:\n{fd_text}"
    );

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must complete with Renamed after a cancel"
    );
    // The resume must continue from the persisted progress rather than restart.
    let resumed_from = events.iter().find_map(|e| match e {
        Event::Resumed { progress, .. } => Some(progress.clone()),
        _ => None,
    });
    let resumed_from = resumed_from.expect("resume() must emit Event::Resumed");
    let resumed_bytes: u64 = resumed_from.iter().map(|r| r.end - r.start).sum();
    assert!(
        resumed_bytes >= CANCEL_AFTER_BYTES,
        "resume must inherit the cancelled run's progress, got {resumed_bytes} bytes \
         from {resumed_from:?}"
    );
    assert!(
        !fd.exists(),
        ".fd must be removed after the resume completes"
    );
    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist after resume");
    assert_eq!(
        got,
        original_bytes(),
        "final content must match after resume"
    );
}

/// Several concurrent workers write ranges out of order, so an interrupted run
/// persists a *fragmented* `downloaded_chunk` holding more than one range — the
/// single-worker path can only ever leave one leading range, so this is the only
/// test that exercises multi-range state against a real socket and a real file.
/// Resuming from it must request exactly the gaps and reassemble the file byte
/// for byte.
///
/// The fragmented state is **seeded** rather than produced by racing a cancel:
/// progress merges monotonically, so on a loaded runner the workers can flush
/// every gap before the cancel is observed and coalesce the ranges into one,
/// which made a cancel-based version of this test flaky. Seeding pins the
/// multi-range layout exactly.
///
/// The assertion is deliberately discriminating rather than a plain byte-equality
/// against the served file (which a full re-download would also satisfy): the
/// seeded `.part` holds a **sentinel** byte in the ranges the state claims are
/// already downloaded, while the server serves a different byte everywhere. A
/// correct resume therefore leaves the sentinel intact in the recorded ranges and
/// fills the gaps with the server's byte; a full re-download would overwrite the
/// sentinel, and a resume that ignored the recorded ranges would leave the gaps
/// zeroed. Both mistakes fail the final comparison.
#[tokio::test(flavor = "multi_thread")]
async fn test_concurrent_resume_with_fragmented_progress() {
    let dir = temp_dir("concurrent_fragmented");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;
    let url = Url::parse(&url).expect("valid url");

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    let cfg = make_config_with(&dir, 8, 64 * 1024);

    // Resolve the remote identity so the seeded `.fd` validates against it on
    // the resume that follows.
    let (tx, _rx) = create_channel();
    let info = State::new(url.clone(), cfg.clone())
        .build(&tx)
        .await
        .expect("resolve remote")
        .info;

    // Two non-adjacent ranges, each several chunks wide, separated by a gap far
    // larger than `chunk_window`, so the merge keeps them distinct.
    let size = FILE_SIZE as u64;
    let recorded = vec![size / 8..size / 4, size / 2..3 * size / 4];

    let mut record = Record::new(url.clone(), cfg.clone());
    record.size = info.size;
    record.etag = info.file_id.etag.clone();
    record.last_modified = info.file_id.last_modified.clone();
    record.set_progress(recorded.clone());
    record.store(&fd).await.expect("seed .fd");

    // Seed the `.part`: the sentinel in the ranges the state claims are done,
    // zeros in the gaps. The server serves `0xAA` everywhere, so the expected
    // post-resume image is server bytes in the gaps and the sentinel preserved
    // in the recorded ranges.
    let mut seed = vec![0u8; FILE_SIZE];
    for range in &recorded {
        seed[range.start as usize..range.end as usize].fill(RECORDED_SENTINEL);
    }
    tokio::fs::write(&part, &seed).await.expect("seed .part");
    let expected = {
        let mut e = original_bytes();
        for range in &recorded {
            e[range.start as usize..range.end as usize].fill(RECORDED_SENTINEL);
        }
        e
    };

    // Precondition: the seeded state really is fragmented (multi-range).
    let fd_text = std::fs::read_to_string(&fd).expect("read .fd");
    let chunk_line = fd_text
        .lines()
        .find(|l| l.trim_start().starts_with("downloaded_chunk"))
        .unwrap_or_else(|| panic!("seeded .fd must carry progress, got:\n{fd_text}"));
    assert!(
        chunk_line.contains(','),
        "precondition: seeded progress must hold multiple ranges, got: {chunk_line}"
    );

    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(part.clone(), Some(url), cfg, tx, resume_cancel);
    let events = drain(rx).await;

    // The multi-range progress must be *adopted*, not silently dropped.
    let resumed = events
        .iter()
        .find_map(|e| match e {
            Event::Resumed { progress, .. } => Some(progress.clone()),
            _ => None,
        })
        .expect("resume() must emit Event::Resumed");
    assert_eq!(
        resumed, recorded,
        "the resume must adopt the recorded multi-range progress"
    );

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must complete with Renamed"
    );
    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist after resume");
    assert_eq!(
        got, expected,
        "resuming fragmented progress must fetch exactly the gaps and leave the \
         recorded ranges untouched"
    );
}

/// F1' (rotated/expired URL): the `.fd` must persist the **initial** URL, while
/// the download part targets the freshly-resolved `info.final_url`. We drive the
/// whole flow through a URL that 302-redirects (the initial URL) to the real file
/// (the final URL) — the realistic signed/CDN pattern where the redirect target
/// is a transient link that expires. After a mid-resume cancel we assert the
/// persisted `.fd` still records the *initial* URL, not the final URL; a second
/// resume then completes the file, proving the range requests were issued against
/// `info.final_url` (not the stored initial URL, which would need a redirect per
/// range request).
#[tokio::test]
async fn test_resume_with_rotated_url_succeeds() {
    let dir = temp_dir("resume_rotated_url");
    let (_server, base) = start_server(original_bytes(), "orig", "LM-A", true).await;

    // Initial URL 302-redirects to the real (final) URL.
    let initial_url = format!("{base}/redirect");
    let final_url = format!("{base}/real");

    // Seed a real, interrupted concurrent download against the *initial* URL.
    // `DownloadState::new` records `state.url = initial_url`, so the `.fd` holds
    // the durable initial URL, never the resolved final URL.
    let cancel = CancellationToken::new();
    partial_download_via_cancel_with(
        &initial_url,
        make_config(&dir),
        cancel,
        (THROTTLE_CHUNK * 6) as u64,
    )
    .await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "cancel must leave .part and .fd"
    );

    // Precondition: the seed `.fd` records the INITIAL url, not the final url.
    let fd_text = std::fs::read_to_string(&fd).expect("read .fd");
    let seed_url_line = fd_text
        .lines()
        .find(|l| l.trim_start().starts_with("url = "))
        .expect("precondition: .fd must record a url");
    assert!(
        seed_url_line.contains("/redirect"),
        "seed .fd must store the initial URL, got: {seed_url_line}"
    );
    assert!(
        !seed_url_line.contains(final_url.as_str()),
        "seed .fd must NOT contain the final URL, got: {seed_url_line}"
    );

    // Resume, but cancel right after it starts so the `.fd` remains on disk. The
    // initial `state.store()` inside `overwrite` already persisted `url =
    // initial_url` (refresh_identity does not touch the URL), so the file reflects
    // the design invariant.
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&initial_url).expect("valid url")),
        cfg,
        tx,
        resume_cancel.clone(),
    );
    let mut started = false;
    timeout(DRAIN_BUDGET, async {
        while let Ok(e) = rx.recv().await {
            if matches!(e, Event::Start { .. }) {
                started = true;
                resume_cancel.cancel();
            }
            if matches!(e, Event::Renamed(_) | Event::ResumeError(_)) {
                break;
            }
        }
    })
    .await
    .expect(
        "the mid-resume cancel run never reached a terminal event within the drain budget, \
         so this test would hang forever",
    );
    assert!(started, "resume must emit Event::Start");
    assert!(
        part.exists() && fd.exists(),
        ".part/.fd must survive a mid-resume cancel"
    );

    // The persisted `.fd` must still carry the INITIAL URL — proving the download
    // part uses `info.final_url` and the `.fd` stores the durable initial URL.
    let fd_text = std::fs::read_to_string(&fd).expect("read .fd after cancel");
    let resume_url_line = fd_text
        .lines()
        .find(|l| l.trim_start().starts_with("url = "))
        .expect("post-resume .fd must record a url");
    assert!(
        resume_url_line.contains("/redirect"),
        "after resume the .fd must STILL record the initial URL, got: {resume_url_line}"
    );
    assert!(
        !resume_url_line.contains(final_url.as_str()),
        "after resume the .fd must NOT have been rewritten to the final URL, got: {resume_url_line}"
    );

    // A second resume completes the file using `info.final_url` for the remaining
    // ranges — proving the download part targeted the final URL (the initial URL
    // only redirects and would otherwise cost a redirect round-trip per range).
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&initial_url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must complete with Renamed against a rotated URL"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "a rotated URL must NOT be a resume error (content identity still matches)"
    );
    let renamed = events
        .iter()
        .find_map(|e| match e {
            Event::Renamed(p) => Some(p.clone()),
            _ => None,
        })
        .expect("resume() must complete with Renamed");
    let got = tokio::fs::read(&renamed)
        .await
        .expect("final file should exist after resume");
    assert_eq!(
        got,
        original_bytes(),
        "resuming against a rotated URL must reassemble the file exactly"
    );
}

/// Case 5b (explicit new behavior): when the provided `tmp_path` does **not**
/// exist, `resume()` must fall back to a fresh full download (`force_resume =
/// false`) at that path — it must complete (Renamed), produce the correct
/// content, and never emit a `ResumeError`.
#[tokio::test]
async fn test_resume_missing_tmp_path_falls_back_to_download() {
    let dir = temp_dir("resume_missing_tmp");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    assert!(
        !part.exists(),
        "tmp_path must not exist before resume (the point of this test)"
    );

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel,
    );
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "missing tmp_path must fall back to a full download (Renamed)"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "missing tmp_path must NOT emit a ResumeError"
    );

    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist after the fallback download");
    assert_eq!(
        got,
        original_bytes(),
        "fallback download must produce correct content"
    );
    assert!(
        !part.exists(),
        ".part must be renamed away after a successful fallback download"
    );
}

/// Case 6 (fresh download, sanity guard): a brand-new `download()` with no
/// cancel and no resume must write the COMPLETE and CORRECT file. This is the
/// direct regression guard for BUG-1 — an empty `downloaded_chunk` (before the
/// fix) made `run_download` request zero chunks and produce a 0-byte file.
#[tokio::test]
async fn test_fresh_download_writes_full_file() {
    let dir = temp_dir("fresh_download");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "a fresh download must complete with Renamed"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "a fresh download must NOT emit a ResumeError"
    );

    let final_path = dir.join("out.bin");
    assert!(
        final_path.exists(),
        "final file must exist after a fresh download"
    );

    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got.len(),
        FILE_SIZE,
        "fresh download must write the full file (BUG-1 regression guard)"
    );
    assert_eq!(
        got,
        original_bytes(),
        "fresh download content must match source exactly"
    );

    let fd = final_path.with_added_extension("fd");
    assert!(
        !fd.exists(),
        ".fd must be removed after a successful fresh download"
    );
}

/// Verify the `Event::Progress` aggregator: it is emitted on the configured
/// cadence (not merely once), carries the full progress snapshot + a transfer
/// rate, reports the correct total size, and reaches 100% coverage on a complete
/// download. Regression guard for the dedicated, independent progress reporter.
#[tokio::test]
async fn test_progress_event_emitted() {
    let dir = temp_dir("progress_event");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let mut cfg = make_config(&dir);
    // Emit Progress frequently so the cadence is observable.
    cfg.progress_emit_gap = Some(Duration::from_millis(30));

    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = drain(rx).await;

    // At least one Progress event, and it must fire on its own timer (not just
    // the terminal one) — this is the whole point of the dedicated reporter.
    let progresses: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Progress(s) => Some((
                s.progress.clone(),
                s.push.bps,
                s.push.avg_bps,
                s.push.downloaded,
                s.push.percent,
                s.total,
                s.elapsed,
                s.push.eta,
            )),
            _ => None,
        })
        .collect();
    assert!(
        !progresses.is_empty(),
        "expected at least one Event::Progress"
    );
    assert!(
        progresses.len() >= 2,
        "Event::Progress must fire on its own cadence, not only once (got {})",
        progresses.len()
    );

    // Every Progress reports the correct total size.
    assert!(
        progresses
            .iter()
            .all(|(_, _, _, _, _, total, _, _)| *total == FILE_SIZE as u64),
        "Event::Progress.total must equal the file size"
    );

    // Structural invariants for the new aggregate fields.
    for (p, _, avg_bps, downloaded, percent, _, elapsed, _) in &progresses {
        let sum: u64 = p.iter().map(|r| r.end - r.start).sum();
        assert_eq!(
            sum, *downloaded,
            "Event::Progress.downloaded must equal sum(progress ranges)"
        );
        assert!(
            (*percent >= 0.0) && (*percent <= 100.0),
            "percent out of range: {percent}"
        );
        // avg_bps is session-wide bytes/sec; it can never exceed
        // downloaded * 1000 (the rate if the whole file arrived in 1ms).
        assert!(
            *avg_bps <= (*downloaded).saturating_mul(1000).max(1),
            "avg_bps implausibly high: {avg_bps}"
        );
        assert!(
            *elapsed >= Duration::ZERO,
            "elapsed must be non-negative: {elapsed:?}"
        );
    }

    // `elapsed` (cumulative active time) must be non-decreasing across frames.
    let mut prev_elapsed = Duration::ZERO;
    for (_, _, _, _, _, _, el, _) in &progresses {
        assert!(
            *el >= prev_elapsed,
            "Event::Progress.elapsed must be non-decreasing: {el:?} < {prev_elapsed:?}"
        );
        prev_elapsed = *el;
    }

    // `eta` (estimated remaining time) invariants:
    // - At least one intermediate frame must carry a positive `eta`, proving ETA
    //   is actually computed mid-download (the run is not instant).
    // - `eta == (total - downloaded) / rate` with millisecond rounding, so we
    //   check it within a 1ms tolerance against the effective rate.
    assert!(
        progresses
            .iter()
            .any(|(_, _, _, d, _, t, _, eta)| *d < *t && eta.is_some_and(|e| e > Duration::ZERO)),
        "expected at least one intermediate Progress with eta > 0"
    );
    for (_, bps, avg_bps, downloaded, _, total, _, eta) in &progresses {
        let remaining = total.saturating_sub(*downloaded);
        // Mirrors the production formula: prefer the smoothed recent `bps`,
        // fall back to the session-wide `avg_bps` while the EMA warms up.
        let rate = if *bps > 0 { *bps } else { *avg_bps };
        if remaining == 0 {
            // Fully written: eta must be ZERO (absent only if rate is still 0).
            assert!(
                eta.map_or(rate == 0, |e| e == Duration::ZERO),
                "eta must be ZERO once fully downloaded, got {eta:?}"
            );
        } else if rate > 0 {
            let Some(d) = eta else {
                panic!("eta must be Some while downloading with a measurable rate");
            };
            let expected_ms = u128::from(
                remaining
                    .checked_mul(1000)
                    .and_then(|x| x.checked_div(rate))
                    .expect("rate > 0"),
            );
            let got_ms = d.as_millis();
            let diff = got_ms.abs_diff(expected_ms);
            assert!(
                diff <= 1,
                "eta {got_ms}ms disagrees with computed {expected_ms}ms"
            );
        } else {
            assert!(eta.is_none(), "eta must be None with no measurable rate");
        }
    }

    // The download actually progressed: at some point the full size was reported.
    let max_downloaded: u64 = progresses
        .iter()
        .map(|(_, _, _, d, _, _, _, _)| *d)
        .max()
        .unwrap_or(0);
    assert_eq!(
        max_downloaded, FILE_SIZE as u64,
        "downloaded must reach the full file size"
    );

    // At least one intermediate frame reported a positive instantaneous rate.
    assert!(
        progresses.iter().any(|(_, bps, _, _, _, _, _, _)| *bps > 0),
        "expected at least one Event::Progress with bps > 0"
    );

    // The terminal Progress reflects 100% coverage of the whole file.
    let last = progresses.last().expect("last Progress");
    assert_eq!(
        last.0,
        vec![0u64..FILE_SIZE as u64],
        "final Event::Progress must cover the whole file"
    );
    assert_eq!(last.5, FILE_SIZE as u64);
    assert!(
        (last.4 - 100.0).abs() < f64::EPSILON,
        "final Event::Progress.percent must be 100.0, got {}",
        last.4
    );
}

/// `progress_emit_gap = 0` disables periodic `Event::Progress` frames, but the
/// single terminal snapshot at the end of the run is still emitted (with full
/// coverage), so a consumer that only reads `Progress` still learns the final
/// state.
#[tokio::test]
async fn test_progress_disabled_still_emits_terminal() {
    let dir = temp_dir("progress_disabled");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let mut cfg = make_config(&dir);
    cfg.progress_emit_gap = Some(Duration::ZERO);

    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = drain(rx).await;

    let progresses: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Progress(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        progresses.len(),
        1,
        "gap=0 must suppress periodic frames but still send exactly the terminal one"
    );
    let last = progresses.last().expect("terminal Progress");
    assert_eq!(
        last.progress,
        vec![0u64..FILE_SIZE as u64],
        "the terminal Progress must cover the whole file"
    );
    assert!(
        (last.push.percent - 100.0).abs() < f64::EPSILON,
        "terminal Progress must be at 100%, got {}",
        last.push.percent
    );
}

/// Regression guard for persisted `elapsed`: after a mid-download cancel the
/// `.fd` state records the active time spent; a subsequent `resume()` must
/// continue that clock (its first `Progress` reports an `elapsed` at least as
/// large as the cancelled run's last one) instead of resetting to zero, so the
/// session-wide `avg_bps` and `downloaded` span the whole download.
#[tokio::test]
async fn test_progress_elapsed_persisted_across_resume() {
    let dir = temp_dir("progress_elapsed_resume");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    let partial_events = partial_download_via_cancel(&url, &dir, cancel).await;

    let partial_elapsed_max = partial_events
        .iter()
        .filter_map(|e| match e {
            Event::Progress(s) => Some(s.elapsed),
            _ => None,
        })
        .max()
        .expect("partial run must emit at least one Progress with elapsed");

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "cancel must preserve both .part and .fd"
    );

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = drain(rx).await;

    let resume_progress: Vec<(Vec<fast_down::ProgressEntry>, u64, Duration, f64, u64)> = events
        .iter()
        .filter_map(|e| match e {
            Event::Progress(s) => Some((
                s.progress.clone(),
                s.push.downloaded,
                s.elapsed,
                s.push.percent,
                s.total,
            )),
            _ => None,
        })
        .collect();

    assert!(
        !resume_progress.is_empty(),
        "resume must emit Event::Progress"
    );
    // The resume run continues the elapsed clock: its smallest reported elapsed
    // must be at least the cancelled run's largest (no reset to zero).
    let resume_elapsed_min = resume_progress
        .iter()
        .map(|(_, _, el, _, _)| *el)
        .min()
        .expect("resume Progress must carry elapsed");
    assert!(
        resume_elapsed_min >= partial_elapsed_max,
        "resume elapsed ({resume_elapsed_min:?}) must carry over partial elapsed ({partial_elapsed_max:?})"
    );
    // And it finishes correctly, covering the whole file at 100%.
    let last = resume_progress.last().expect("last resume Progress");
    assert_eq!(
        last.0,
        vec![0u64..FILE_SIZE as u64],
        "resume must cover the whole file"
    );
    assert_eq!(last.4, FILE_SIZE as u64);
    assert!(
        (last.3 - 100.0).abs() < f64::EPSILON,
        "resume percent must be 100.0, got {}",
        last.3
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume must complete with Renamed"
    );
}

/// Regression guard for the persisted `elapsed` clock: it must be written on the
/// periodic `.fd` snapshots, not only on the graceful exit path. A run that is
/// killed (here: its task is aborted, so the final flush never runs) must still
/// leave an `elapsed` reflecting the time it was active, otherwise a later
/// resume treats the lost time as free and reports a deflated `avg_bps`.
/// The periodic persist must advance the recorded active time while the run is
/// still in flight: a process that dies loses everything it did not write, so the
/// snapshot is the only thing that survives.
///
/// A kill cannot be simulated here (`RunHandle` has no abort that joins the run,
/// and the run itself is a detached task), so the `.fd` is polled *during* the
/// transfer — that value can only have come from a periodic snapshot — and the
/// run is then cancelled so it does not outlive the test.
#[tokio::test]
async fn test_elapsed_persisted_on_kill() {
    let dir = temp_dir("elapsed_kill");
    // Throttled enough that the 5 MiB transfer is still in flight (and thus
    // partial) when the snapshot below is observed; it only needs to outlast the
    // persist cadence, not to be slow.
    let (_server, url) =
        start_server_throttled(original_bytes(), "orig", "LM-A", true, Some(200)).await;
    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let cancel = ctx.clone();
    let handle = tokio::spawn(async move {
        if let Ok(ready) = State::new(Url::parse(&url).expect("valid url"), make_config(&dir))
            .build(&tx)
            .await
        {
            let _handle = ready.start(StartMode::Auto, tx, &ctx);
        }
    });

    // Wait until a persist tick (PERSIST_GAP = 1s) past the initial immediate
    // one has snapshot a non-zero elapsed. Poll instead of sleeping a fixed
    // interval so concurrent test load cannot make the wait miss the tick.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let snapshot = loop {
        if let Ok(record) = Record::load(&fd).await
            && record.elapsed >= Duration::from_secs(1)
        {
            break record;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the periodic snapshot never recorded an advanced elapsed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // The elapsed clock must be advancing, not stuck at the pre-run value (zero).
    assert!(
        snapshot.elapsed >= Duration::from_secs(1),
        "a killed run must persist its active time on periodic snapshots, got {:?}",
        snapshot.elapsed
    );
    // And the snapshot must have been taken mid-transfer, not by a finished run.
    assert!(
        snapshot.downloaded() < FILE_SIZE as u64,
        "the run should still be in flight when the snapshot is read ({} bytes)",
        snapshot.downloaded()
    );

    // Finish the run instead of leaving it writing to the temp dir.
    cancel.cancel();
    let _ = handle.await;
    let events = drain(rx).await;
    assert!(
        matches!(
            events.last(),
            Some(Event::Terminated(TerminationReason::Cancelled))
        ),
        "the cancelled run must end as Cancelled, got {:?}",
        events.last()
    );
}

/// `download` spawns a detached task that completes once the spawned task
/// finishes: a fresh full download emits `Event::Renamed`, and draining the
/// paired `rx` returns only after the task has fully ended (including the final
/// `overwrite`), proving the detached task did not panic.
#[tokio::test]
async fn test_download_join_resolves() {
    let dir = temp_dir("join");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = drain(rx).await;
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "fresh download must complete with Renamed"
    );
}

/// Like [`make_config`] but with `overwrite = false`, so downloads fall into the
/// unique-path branch and resume from a `.part`/`.fd` via the non-overwrite arm of
/// `download()`.
fn make_config_no_overwrite(save_dir: &Path) -> PartialConfig {
    PartialConfig {
        save_dir: Some(save_dir.to_path_buf()),
        filename: Some("out.bin".to_string()),
        parse_filename: Some(false),
        overwrite: Some(false),
        write_method: Some(WriteMethod::Mmap),
        min_chunk_size: Some(1024 * 1024),
        threads: Some(32),
        ..Default::default()
    }
}

/// `download` completes cleanly for a successful download: draining the paired
/// `rx` returns once the task has finished (including `overwrite`).
#[tokio::test]
async fn test_handle_join_completes() {
    let dir = temp_dir("handle_join");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);

    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download must complete"
    );
}

/// `download()` silently resumes (emitting `Event::Resumed`) when a valid
/// `.fd`/`.part` already exists and `overwrite = true`.
#[tokio::test]
async fn test_download_silent_resume_overwrite() {
    let dir = temp_dir("silent_resume_overwrite");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "cancel must leave .part and .fd"
    );

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel2);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "download() must silently resume (emit Event::Resumed)"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete after a silent resume"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download() must NOT emit a ResumeError"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "resumed content mismatch");
}

/// `download()` with `overwrite = false` resumes via the non-overwrite arm
/// and renames into a unique path.
#[tokio::test]
async fn test_download_resume_without_overwrite() {
    let dir = temp_dir("resume_no_overwrite");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    let cfg1 = make_config_no_overwrite(&dir);
    partial_download_via_cancel_with(&url, cfg1, cancel, CANCEL_AFTER_BYTES).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "cancel must leave .part and .fd"
    );

    let cfg2 = make_config_no_overwrite(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg2, tx, cancel2);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "download() must silently resume (emit Event::Resumed)"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete after resume"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download() must NOT emit a ResumeError"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "resumed content mismatch");
}

/// When `resume()` is pointed at a `.part` that is actually a *directory*, the
/// sink file cannot be opened, so `build_pipeline` fails and `overwrite` returns
/// early, emitting `Event::BuildPusherError` — no rename,
/// and crucially not a `ResumeError` (that path is reserved for state/validation
/// failures, not a plain IO open error).
#[tokio::test]
async fn test_resume_with_directory_part_fails_pipeline() {
    let dir = temp_dir("resume_dir_part");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;
    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(part.exists() && fd.exists());

    // Replace the `.part` FILE with a DIRECTORY of the same name.
    std::fs::remove_file(&part).unwrap();
    std::fs::create_dir(&part).unwrap();

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel2,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::BuildPusherError(_))),
        "opening a directory as the sink must emit Event::BuildPusherError"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "must NOT rename when the pipeline fails to build"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "a file-open failure is not a StateError resume failure"
    );
    // The directory `.part` is left untouched (we don't delete it; the task only
    // removes real `.part` files on a successful rename).
    assert!(part.is_dir(), "the directory .part must remain");
    let _ = std::fs::remove_dir_all(&part);
    let _ = std::fs::remove_file(&fd);
}

/// `prefetch` retries on failure and gives up (returns `None`, so `download`
/// never proceeds) once `retry_times` attempts are exhausted.
#[tokio::test]
async fn test_prefetch_retries_then_gives_up() {
    // Stand up a server that always answers 500 so every prefetch attempt fails.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind server socket");
    let addr = listener.local_addr().expect("resolve local addr");
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("accept connection");
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                let service = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::INTERNAL_SERVER_ERROR)
                            .body(BoxBody::new(http_body_util::Empty::<Bytes>::new()))
                            .expect("build 500 response"),
                    )
                });
                let _ = http1::Builder::new().serve_connection(io, service).await;
            });
        }
    });
    let url = format!("http://{addr}");

    let dir = temp_dir("prefetch_retry");
    let mut cfg = make_config(&dir);
    cfg.retry_times = Some(2);
    cfg.retry_gap = Some(Duration::from_millis(10));

    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(20), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::PrefetchError(_))),
        "expected Event::PrefetchError from the failing server"
    );
    assert!(
        events
            .iter()
            .filter(|e| matches!(e, Event::PrefetchError(_)))
            .count()
            >= 2,
        "prefetch must retry up to retry_times times"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download must not complete against a failing server"
    );
}

/// A zero-byte file reports `total == 0`; `DownloadStats::push.percent` is then
/// forced to `0.0` rather than dividing by zero.
#[tokio::test]
async fn test_progress_zero_total_file() {
    let dir = temp_dir("progress_zero");
    // An empty body, range-capable.
    let (_server, url) = start_server(vec![], "etag0", "LM-0", true).await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(20), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "a 0-byte download must still complete"
    );
    let progresses: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let Event::Progress(s) = e {
                Some(s)
            } else {
                None
            }
        })
        .collect();
    assert!(!progresses.is_empty(), "expected Event::Progress events");
    assert!(
        progresses.iter().all(|s| s.push.percent == 0.0),
        "percent must be exactly 0.0 for a zero-byte file"
    );
    let final_path = dir.join("out.bin");
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert!(got.is_empty(), "0-byte file must produce a 0-byte file");
}

/// A corrupt (non-TOML) `.fd` cannot block `download()`: with `overwrite = true`
/// a failed `DownloadState::load` breaks the silent-resume conjunction, so the
/// task falls back to a fresh download — no `Resumed`, no `ResumeError`, and a
/// correct final file.
#[tokio::test]
async fn test_corrupt_fd_silently_redownloads() {
    let dir = temp_dir("corrupt_fd");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    tokio::fs::write(&fd, "not valid toml {{{")
        .await
        .expect("write corrupt .fd");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "a corrupt .fd must not be resumed"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download() must silently fall back, not report a ResumeError"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete via the silent fallback"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "fallback content mismatch");
}

/// A valid `.fd` alone is not enough for silent resume: the `.part` file must
/// exist too (`fs::try_exists` conjunct). Deleting the `.part` makes
/// `download()` silently start over — fresh state, no `Resumed`, full content.
#[tokio::test]
async fn test_missing_part_with_valid_fd_silently_redownloads() {
    let dir = temp_dir("missing_part");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(fd.exists(), "precondition: .fd must exist");
    tokio::fs::remove_file(&part).await.expect("delete .part");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel2);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "without the .part, silent resume must not kick in"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete via a fresh download"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "fresh download content mismatch");
}

/// `resume = false` disables the silent-resume conjunct (`can_resume`) even when
/// a perfectly valid `.fd`/`.part` pair exists: `download()` starts over from
/// zero without emitting `Resumed`, and never reports a `ResumeError`.
#[tokio::test]
async fn test_resume_disabled_ignores_valid_state() {
    let dir = temp_dir("resume_disabled");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    assert!(fd.exists(), "precondition: valid .fd must exist");

    let mut cfg = make_config(&dir);
    cfg.resume = Some(false);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel2);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "resume=false must never emit Resumed"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "resume=false must not report a ResumeError"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "content mismatch");
}

/// With `resume = false` the run must still reuse the pair the probe found: the
/// location says nothing about whose progress may be trusted, and the run adopts
/// none of it. Claiming a new stem instead would abandon the interrupted
/// `.part` (and every byte in it) for good, and each later run would do the same.
///
/// The bytes already in the `.part` are overwritten with [`RECORDED_SENTINEL`]
/// first: the served payload is uniform, so only a run that actually refetched
/// them can leave the file matching the remote.
#[tokio::test]
async fn test_resume_disabled_reuses_the_probed_pair() {
    let dir = temp_dir("resume_disabled_reuse");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    let part = final_path.with_added_extension("part");
    assert!(
        fd.exists() && part.exists(),
        "precondition: an interrupted pair must be on disk"
    );

    // Poison every byte the interrupted run recorded as downloaded: reusing that
    // progress would keep the sentinel instead of fetching the real bytes.
    let record = Record::load(&fd).await.expect("read the interrupted .fd");
    let mut bytes = tokio::fs::read(&part)
        .await
        .expect("read the interrupted .part");
    for range in record.progress() {
        bytes[range.start as usize..range.end as usize].fill(RECORDED_SENTINEL);
    }
    tokio::fs::write(&part, &bytes)
        .await
        .expect("rewrite the poisoned .part");

    let mut cfg = make_config(&dir);
    cfg.resume = Some(false);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel2);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "resume=false must never emit Resumed"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got,
        original_bytes(),
        "the sentinel bytes must be refetched from the remote, not kept"
    );
    assert!(
        !fd.exists() && !part.exists(),
        "the reused pair is consumed instead of being orphaned"
    );
    let other_stems: Vec<String> = std::fs::read_dir(&dir)
        .expect("list save dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("out ("))
        .collect();
    assert!(
        other_stems.is_empty(),
        "no later stem may be claimed, found {other_stems:?}"
    );
}

/// A stray `.part` without a matching `.fd` names the scratch pair an
/// interrupted run left behind. `build` finds that stem and reuses it: the file
/// holds no recorded progress, so the run starts over there instead of advancing
/// `iter_stem` and orphaning the stray (which would accumulate `out (1)`, `out
/// (2)`, … on every later run).
#[tokio::test]
async fn test_non_overwrite_stray_part_is_reused_not_orphaned() {
    let dir = temp_dir("stray_part");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    let stray = final_path.with_added_extension("part");
    tokio::fs::write(&stray, b"stray")
        .await
        .expect("create stray .part");

    let cfg = make_config_no_overwrite(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::BuildPusherError(_))),
        "the stray .part must be reused, not treated as a build failure"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "a stray .part without .fd has no progress to resume"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download() must complete on the reused stem"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "content mismatch");
    assert!(
        !stray.exists(),
        "the reused .part is renamed into place, not left behind"
    );
    assert!(
        !dir.join("out (1).bin.part").exists(),
        "the run must not advance to another stem"
    );
}

/// A corrupt (non-TOML) `.fd` makes `resume()` report
/// `StateError::Decode` (the `.part` exists, so there is no fallback) and keep
/// both partial files untouched — no rename, no silent re-download.
#[tokio::test]
async fn test_resume_corrupt_fd_reports_decode_error() {
    let dir = temp_dir("resume_corrupt_fd");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    tokio::fs::write(&part, b"partial")
        .await
        .expect("create .part");
    tokio::fs::write(&fd, "not valid toml {{{")
        .await
        .expect("write corrupt .fd");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError");
    assert!(
        matches!(err, StateError::Decode(_)),
        "expected Event::ResumeError(StateError::Decode) for a corrupt .fd, got {err:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must NOT rename on a decode error"
    );
    assert!(part.exists() && fd.exists(), "partial files must be kept");
}

/// `resume` no longer forces `overwrite = false`: the caller's `overwrite`
/// setting decides what happens to an already-existing final file. With the
/// default `overwrite = true` (as `make_config` sets), the completed resume
/// replaces the pre-existing file.
#[tokio::test]
async fn test_resume_respects_overwrite_config() {
    let dir = temp_dir("resume_overwrite_config");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    assert!(part.exists(), "cancel must leave the .part");
    // A pre-existing final file. `overwrite = true` means the resume replaces it.
    tokio::fs::write(&final_path, b"sentinel")
        .await
        .expect("create pre-existing final file");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    let renamed = events
        .iter()
        .find_map(|e| match e {
            Event::Renamed(p) => Some(p.clone()),
            _ => None,
        })
        .expect("resume must complete with Renamed");
    // Compare by file name only: on Windows the rename can return a
    // `\\?\`-prefixed verbatim path, so an exact PathBuf match is fragile.
    assert_eq!(
        renamed.file_name(),
        final_path.file_name(),
        "overwrite = true must replace the pre-existing final file in place"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "final content mismatch");
}

/// `resume()` forces `partial_config.resume = true`, so a user-supplied
/// `resume = false` is overridden: with a valid `.fd`/`.part` pair the task
/// still resumes (emits `Resumed`) instead of refusing.
#[tokio::test]
async fn test_resume_overrides_user_resume_false() {
    let dir = temp_dir("resume_forces_true");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    assert!(part.exists(), "cancel must leave the .part");

    let mut cfg = make_config(&dir);
    cfg.resume = Some(false);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "resume() must override resume=false and resume anyway"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "no ResumeError when the state is valid"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "resumed content mismatch");
}

/// When the final destination is a DIRECTORY and `overwrite = true`, the engine
/// still completes but `fs::rename` fails: `overwrite()` must emit
/// `Event::RenameFailed` (not panic, not `Renamed`) and leave both the `.part`
/// and the `.fd` in place so the download is not lost.
#[tokio::test]
async fn test_rename_failed_when_final_path_is_directory() {
    let dir = temp_dir("rename_dir_dest");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    std::fs::create_dir(&final_path).expect("final path must be a directory");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(60), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::RenameFailed(_))),
        "renaming onto a directory must emit Event::RenameFailed, got: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "must NOT emit Renamed when the rename failed"
    );
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        ".part/.fd must be kept after a failed rename"
    );
    let _ = std::fs::remove_dir_all(&final_path);
}

/// With `overwrite = true` a re-download must replace an already-existing final
/// file (rename-replace semantics): the pre-existing content is overwritten by
/// the fresh download and no unique variant is created.
#[tokio::test]
async fn test_overwrite_true_replaces_existing_final_file() {
    let dir = temp_dir("overwrite_replace");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    tokio::fs::write(&final_path, b"stale content")
        .await
        .expect("create pre-existing final file");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(60), drain(rx))
        .await
        .expect("drain timed out");

    let renamed = events
        .iter()
        .find_map(|e| match e {
            Event::Renamed(p) => Some(p.clone()),
            _ => None,
        })
        .expect("expected Event::Renamed");
    // Compare by file name only: on Windows the rename can return a
    // `\\?\`-prefixed verbatim path, so an exact PathBuf match is fragile.
    assert_eq!(
        renamed.file_name(),
        final_path.file_name(),
        "overwrite=true must rename onto the original file name, not a unique variant"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got,
        original_bytes(),
        "the pre-existing file must be replaced by the fresh download"
    );
}

/// An invalid custom proxy URL makes `FastDownPuller::new` fail inside
/// `build_pipeline`, so the task must end with `Event::BuildClientError` —
/// never `Renamed`, and no hang.
#[tokio::test]
async fn test_invalid_proxy_reports_build_client_error() {
    let dir = temp_dir("bad_proxy");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let mut cfg = make_config(&dir);
    cfg.proxy = Some(fast_down_api::fast_down::Proxy::Custom(
        "not a valid url".to_string(),
    ));
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::BuildClientError(_))),
        "an invalid proxy must emit Event::BuildClientError, got: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download must not complete when the client cannot be built"
    );
}

/// Regression test for F-A01: in the **non-overwrite** path, a fatal I/O error
/// while creating the `.part` file must surface as `Event::BuildPusherError` and
/// end the task — NOT spin forever on the unbounded `iter_stem` iterator. The
/// pre-fix code did `else { continue }` unconditionally, so a full disk / read
/// only target (any `create_new` failure that is not `AlreadyExists`) made the
/// download task hang indefinitely.
///
/// The fatal case is simulated on unix by making `save_dir` read-only
/// (`0o555`): `gen_path` still succeeds (`create_dir_all` is a no-op on an
/// existing dir) but `open_create_new` on any candidate `.part` fails with
/// `PermissionDenied`. The Windows readonly attribute does not block file
/// creation, so this is intentionally unix-only; the fix itself is cross
/// platform (the `io::ErrorKind` branch runs everywhere).
#[cfg(unix)]
#[tokio::test]
async fn test_non_overwrite_create_new_fatal_error_reports_not_hangs() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("fa01_readonly_create_new");
    // Make the save dir read-only so `open_create_new` on any candidate `.part`
    // fails with `PermissionDenied` (a non-`AlreadyExists` error).
    let mut perms = std::fs::metadata(&dir)
        .expect("stat save dir")
        .permissions();
    perms.set_mode(0o555);
    std::fs::set_permissions(&dir, perms).expect("chmod save dir read-only");

    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cfg = PartialConfig {
        save_dir: Some(dir.clone()),
        filename: Some("out.bin".to_string()),
        parse_filename: Some(false),
        overwrite: Some(false),
        resume: Some(false),
        write_method: Some(WriteMethod::Mmap),
        min_chunk_size: Some(1024 * 1024),
        threads: Some(32),
        ..Default::default()
    };
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);

    // Guard against the pre-fix infinite loop: a hung task never closes the
    // channel, so `drain` would block past this timeout and the test would fail
    // with a clear message instead of hanging the whole suite.
    let events = timeout(Duration::from_secs(15), drain(rx))
        .await
        .expect("download task hung on a fatal create_new error (F-A01 regression)");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::BuildPusherError(_))),
        "a fatal .part creation error must emit Event::BuildPusherError, got: {events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download must not complete when the .part cannot be created"
    );

    // Best-effort restore so a later run's cleanup of this temp dir is not
    // blocked by the read-only bit.
    let mut restore = std::fs::metadata(&dir)
        .expect("stat save dir")
        .permissions();
    restore.set_mode(0o755);
    let _ = std::fs::set_permissions(&dir, restore);
}

/// `resume()` with `url = None` must re-use the durable initial URL persisted in
/// the `.fd` state file (recorded by the original `download`) to re-resolve and
/// resume — so a caller can resume purely from the `.part` path. The resumed
/// download still completes correctly.
#[tokio::test]
async fn test_resume_without_url_uses_fd_url() {
    let dir = temp_dir("resume_no_url_fd");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "precondition: partial .part/.fd must exist"
    );

    // Resume with NO url: must auto-use the `.fd`'s stored initial URL.
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(part.clone(), None, cfg, tx, resume_cancel);
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "resume() with no url must still resume (using the .fd's initial URL)"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() with no url must complete (Renamed)"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "resume() with no url must NOT report a ResumeError when the .fd has a URL"
    );
    let got = tokio::fs::read(&final_path)
        .await
        .expect("final file should exist after resume");
    assert_eq!(got, original_bytes(), "resumed content mismatch");
}

/// `resume()` with no `.fd` to read a URL from cannot resolve anything: the new
/// API reports the missing state file directly as `StateError::NotFound` (the
/// old `StateError::NoUrl` no longer exists — a `.fd` always carries the URL).
#[tokio::test]
async fn test_resume_without_url_missing_tmp_path_errors() {
    let dir = temp_dir("resume_no_url_no_tmp");
    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    assert!(!part.exists(), "precondition: tmp_path must not exist");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    resume(part.clone(), None, cfg, tx, cancel);
    let events = drain(rx).await;

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError when there is no .fd to resolve a URL from");
    assert!(
        matches!(err, StateError::NotFound(_)),
        "expected StateError::NotFound, got {err:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume() must NOT rename when it cannot resolve a URL"
    );
}

/// A `.fd` that carries no URL (written by an older build, or hand-trimmed) no
/// longer has a "use the caller's URL" escape hatch: the new API always reads
/// the URL from the state file, so an invalid one is reported as
/// `StateError::Decode` rather than silently proceeding with a blank URL.
#[tokio::test]
async fn test_resume_without_url_and_fd_has_no_url_errors() {
    let dir = temp_dir("resume_no_url_fd_blank");
    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    // A `.fd` with content identity but NO url field, plus a present `.part`.
    tokio::fs::write(&fd, "size = 1024\n")
        .await
        .expect("write .fd without a url");
    tokio::fs::write(&part, b"partial")
        .await
        .expect("create .part");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    resume(part.clone(), None, cfg, tx, cancel);
    let events = drain(rx).await;

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError when the .fd has no url");
    assert!(
        matches!(err, StateError::Decode(_)),
        "expected StateError::Decode for a url-less .fd, got {err:?}"
    );
    assert!(
        part.exists() && fd.exists(),
        "partial files must be kept on a decode error"
    );
}

/// P1 regression test: `resume()` must check that the `.part` file size is consistent with
/// the recorded progress. If the `.part` file is smaller than the recorded progress,
/// it should fall back to a fresh download to avoid data corruption.
#[tokio::test]
async fn test_resume_truncated_part_falls_back_to_fresh_download() {
    let dir = temp_dir("resume_truncated_part");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    // Start a partial download
    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");

    assert!(
        part.exists() && fd.exists(),
        "precondition: .part and .fd must exist"
    );

    // Verify that some progress was recorded
    let fd_content = tokio::fs::read_to_string(&fd).await.expect("read .fd");
    assert!(
        fd_content.contains("downloaded_chunk"),
        "precondition: .fd must contain progress"
    );

    // Truncate the .part file to simulate corruption (smaller than recorded progress)
    {
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&part)
            .await
            .expect("open .part for truncation");
        file.set_len(100).await.expect("truncate .part file"); // Much smaller than recorded progress
    }

    // Now try to resume - this should fall back to a fresh download since the .part file
    // is smaller than the recorded progress
    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let resume_cancel = CancellationToken::new();
    resume(
        part.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        resume_cancel,
    );
    let events = drain(rx).await;

    // Should complete successfully with a fresh download (not a corrupted resume)
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "resume with truncated .part should complete with fresh download"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "should not emit Resumed event when .part is truncated"
    );

    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got,
        original_bytes(),
        "content should match original after fresh download"
    );
}

/// P2 regression test: `resume()` should reject `tmp_path` that doesn't end with `.part` extension.
#[tokio::test]
async fn test_resume_rejects_non_part_extension() {
    let dir = temp_dir("resume_wrong_ext");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    let wrong_ext_path = final_path.with_extension("tmp"); // Wrong extension

    // Create a dummy file with wrong extension
    tokio::fs::write(&wrong_ext_path, b"dummy")
        .await
        .expect("create dummy file");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();

    // This should return an error because tmp_path doesn't end with .part
    resume(
        wrong_ext_path.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel,
    );
    let events = drain(rx).await;

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError for non-.part extension");

    // Check that it's specifically an Open error with the right message
    if let StateError::Open(e) = err {
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            e.to_string()
                .contains("tmp_path must end with .part extension")
        );
    } else {
        panic!("expected StateError::Open, got {err:?}");
    }

    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "should not rename when tmp_path has wrong extension"
    );
}

/// A filename template that expands into a subdirectory of `save_dir` (e.g.
/// `{parent_path}/{file_name}`) must make the download executor create that
/// subdirectory before writing, so the file lands inside it.
///
/// This is the integration-level counterpart of the pure-`gen_path` contract:
/// `gen_path` only computes the path and must not touch the filesystem, while
/// `claim_and_run` creates the parent directory right before opening the file.
#[tokio::test]
async fn download_creates_template_subdir() {
    let dir = temp_dir("template_subdir");
    let (_server, base) = start_server(original_bytes(), "orig", "LM-A", true).await;
    // A multi-segment URL path so `{parent_path}` expands to a non-empty subdir.
    let url = format!("{base}/a/b/data.bin");

    let cfg = PartialConfig {
        save_dir: Some(dir.clone()),
        filename: Some("{parent_path}/{file_name}".to_string()),
        parse_filename: Some(true),
        overwrite: Some(true),
        write_method: Some(WriteMethod::Mmap),
        min_chunk_size: Some(1024 * 1024),
        threads: Some(32),
        cache_high_watermark: Some(1),
        cache_low_watermark: Some(0),
        write_buffer_size: Some(1),
        ..Default::default()
    };
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download(Url::parse(&url).expect("valid url"), cfg, tx, cancel);
    let events = drain(rx).await;

    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "a template-subdir download must complete with Renamed"
    );

    let final_path = dir.join("a").join("b").join("data.bin");
    assert!(
        final_path.exists(),
        "the template subdir must be created and the file must land inside it"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got,
        original_bytes(),
        "downloaded content must match source"
    );
}

// ---- download_from_fd (manifest-driven) tests ----

/// `download_from_fd` resumes when both `.fd` and `.part` are present and
/// describe the remote file: it emits `Event::Resumed` (inheriting the
/// cancelled run's progress) and completes with `Event::Renamed`.
#[tokio::test]
async fn test_download_from_fd_resumes_when_part_present() {
    let dir = temp_dir("from_fd_resume");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(
        part.exists() && fd.exists(),
        "precondition: .part and .fd must exist"
    );

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download_from_fd(
        fd.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel2,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "download_from_fd must resume (emit Event::Resumed) when .part exists"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download_from_fd must complete with Renamed"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download_from_fd must NOT emit a ResumeError on a valid state"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "resumed content mismatch");
}

/// `download_from_fd` reuses the `.fd` manifest but restarts byte progress from
/// zero when the `.part` is missing: it must complete (Renamed) with the correct
/// content and must NOT emit a `ResumeError`.
#[tokio::test]
async fn test_download_from_fd_reuses_fd_when_part_missing() {
    let dir = temp_dir("from_fd_missing_part");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(fd.exists(), "precondition: .fd must exist");
    // The `.part` is gone; only the manifest remains — exactly the case the
    // feature targets.
    tokio::fs::remove_file(&part).await.expect("delete .part");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download_from_fd(
        fd.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel2,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download_from_fd must NOT emit a ResumeError when .part is missing"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "a manifest-only fresh download must not be reported as resumed"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download_from_fd must complete with Renamed even without a .part"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got,
        original_bytes(),
        "fresh download from the manifest must produce correct content"
    );
}

/// `download_from_fd` reuses the `.fd` manifest for a fresh, single-stream
/// download when the server does not support range requests (so byte-resume is
/// impossible) and the `.part` is missing. This exercises the
/// `!info.fast_download` branch of `plan_from_fd` (which always reuses the
/// manifest) together with the explicit manifest-fresh start action.
#[tokio::test]
async fn test_download_from_fd_reuses_fd_when_part_missing_non_range() {
    let dir = temp_dir("from_fd_missing_part_non_range");
    let (server, url) = start_server(original_bytes(), "orig", "LM-A", false).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(fd.exists(), "precondition: .fd must exist");
    tokio::fs::remove_file(&part).await.expect("delete .part");

    // The cancel window is no longer needed: this phase just needs the (full,
    // unavoidable, non-range) re-download to finish, so drop the throttle.
    server.set_throttle(None).await;

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    download_from_fd(
        fd.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel2,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        !events.iter().any(|e| matches!(e, Event::ResumeError(_))),
        "download_from_fd must NOT emit a ResumeError when .part is missing"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download_from_fd must complete with Renamed even without a .part on a non-range server"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(
        got,
        original_bytes(),
        "fresh single-stream download from the manifest must produce correct content"
    );
}

/// `download_from_fd` reports `StateError::Open` when the `.fd` itself is
/// missing — there is no manifest to drive the download from.
#[tokio::test]
async fn test_download_from_fd_missing_fd_reports_error() {
    let dir = temp_dir("from_fd_missing");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    assert!(!fd.exists(), "precondition: .fd must not exist");

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel = CancellationToken::new();
    download_from_fd(
        fd.clone(),
        Some(Url::parse(&url).expect("valid url")),
        cfg,
        tx,
        cancel,
    );
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    let err = events
        .iter()
        .find_map(|e| match e {
            Event::ResumeError(r) => Some(r),
            _ => None,
        })
        .expect("expected Event::ResumeError for a missing .fd");
    assert!(
        matches!(err, StateError::NotFound(_)),
        "expected Event::ResumeError(StateError::NotFound) for a missing .fd, got {err:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download_from_fd must NOT rename when there is no .fd"
    );
}

/// `download_from_fd` with `url = None` reuses the durable initial URL recorded
/// in the `.fd`, so an external program can drive a resume from the `.fd` path
/// alone — the core "hand over a `.fd`" use case.
#[tokio::test]
async fn test_download_from_fd_uses_fd_url_when_none_given() {
    let dir = temp_dir("from_fd_url_none");
    let (_server, url) = start_server(original_bytes(), "orig", "LM-A", true).await;

    let cancel = CancellationToken::new();
    partial_download_via_cancel(&url, &dir, cancel).await;

    let final_path = dir.join("out.bin");
    let part = final_path.with_added_extension("part");
    let fd = final_path.with_added_extension("fd");
    assert!(part.exists() && fd.exists());

    let cfg = make_config(&dir);
    let (tx, rx) = create_channel();
    let cancel2 = CancellationToken::new();
    // No url: the `.fd` must supply the durable initial URL.
    download_from_fd(fd.clone(), None, cfg, tx, cancel2);
    let events = timeout(Duration::from_secs(30), drain(rx))
        .await
        .expect("drain timed out");

    assert!(
        events.iter().any(|e| matches!(e, Event::Resumed { .. })),
        "download_from_fd(None) must resume using the .fd's durable url"
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Renamed(_))),
        "download_from_fd(None) must complete with Renamed"
    );
    let got = tokio::fs::read(&final_path).await.expect("read final file");
    assert_eq!(got, original_bytes(), "resumed content mismatch");
}

/// A forced identity refresh must be persisted only after the `.part` passes
/// revalidation: truncating the part between `build` and `start` makes the
/// forced run fail and leaves the old identity in the `.fd`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::single_range_in_vec_init)]
async fn test_forced_resume_truncated_part_after_build_keeps_old_identity() {
    let body: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(body.clone(), "new-etag", "LM-new", true).await;
    let dir = temp_dir("forced_truncated_after_build");
    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    let part = final_path.with_added_extension("part");

    std::fs::write(&part, vec![0u8; 1024]).unwrap();
    let mut record = Record::new(Url::parse(&url).unwrap(), PartialConfig::default());
    record.size = body.len() as u64;
    record.etag = Some("old-etag".into());
    record.last_modified = Some("LM-old".into());
    record.set_progress(vec![0..1024]);
    record.store(&fd).await.unwrap();

    let mut cfg = make_config_with(&dir, 2, 1024);
    cfg.proxy = Some(fast_down_api::fast_down::Proxy::No);
    let (tx, rx) = create_channel();
    let ready = State::new(Url::parse(&url).unwrap(), cfg)
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(
            ready.outcome,
            ResumeOutcome::Mismatch(StateError::FileChanged { .. })
        ),
        "precondition: the changed identity is a same-size mismatch, got {:?}",
        ready.outcome
    );

    // The `.part` is truncated after planning and before starting.
    std::fs::write(&part, vec![0u8; 16]).unwrap();
    let ctx = Ctx::new();
    let handle = ready.start(StartMode::Forced, tx, &ctx);
    let events = timeout(DRAIN_BUDGET, drain(rx))
        .await
        .expect("the refused forced run must terminate");
    assert_eq!(handle.await, TerminationReason::Failed);
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::ResumeError(StateError::Truncated {
                actual_size: 16,
                recorded_size: 1024
            })
        )),
        "the truncation must be reported, got {events:?}"
    );

    let stored = Record::load(&fd).await.expect("the .fd must survive");
    assert_eq!(
        stored.etag.as_deref(),
        Some("old-etag"),
        "a refused forced start must not persist the new identity"
    );
    assert_eq!(stored.last_modified.as_deref(), Some("LM-old"));
    assert_eq!(stored.progress().to_vec(), vec![0..1024]);
}

/// URL A recorded in the `.fd`, URL B requested: an `Auto` fallback must write
/// URL B into the new `.fd` and scope credentials to B (not to the stale
/// recorded URL A), even when the final redirect target has A's origin.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines, clippy::single_range_in_vec_init)]
async fn test_url_changed_fallback_writes_requested_url_and_scopes_headers_to_it() {
    use hyper::header::AUTHORIZATION;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    let body = vec![0x5Au8; 16 * 1024];
    let seen_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let hits_a = Arc::clone(&seen_auth);
    let served_body = Arc::new(body.clone());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener_a.accept().await.unwrap();
            let hits = Arc::clone(&hits_a);
            let served = Arc::clone(&served_body);
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    let served = Arc::clone(&served);
                    async move {
                        let auth = req
                            .headers()
                            .get(AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        hits.lock().unwrap().push(auth);
                        let total = served.len();
                        if let Some(header) = req
                            .headers()
                            .get(RANGE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string)
                            && let Some((start, end)) = parse_range(&header, total)
                        {
                            let chunk = served[start..end].to_vec();
                            let end_inclusive = end - 1;
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header(
                                        CONTENT_RANGE,
                                        format!("bytes {start}-{end_inclusive}/{total}"),
                                    )
                                    .header(ACCEPT_RANGES, "bytes")
                                    .header(CONTENT_LENGTH, chunk.len().to_string())
                                    .header(ETAG, "v1")
                                    .header(LAST_MODIFIED, "LM-v1")
                                    .body(body_of(chunk, None))
                                    .unwrap(),
                            );
                        }
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_LENGTH, total.to_string())
                            .header(ACCEPT_RANGES, "bytes")
                            .header(ETAG, "v1")
                            .header(LAST_MODIFIED, "LM-v1")
                            .body(body_of((*served).clone(), None))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    let final_url = format!("http://{addr_a}/video.bin");
    let final_url_for_redirect = final_url.clone();
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener_b.accept().await.unwrap();
            let location = final_url_for_redirect.clone();
            tokio::spawn(async move {
                let service = service_fn(move |_req: Request<Incoming>| {
                    let location = location.clone();
                    async move {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::FOUND)
                                .header(LOCATION, location)
                                .body(BoxBody::new(Empty::<Bytes>::new()))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    let requested = Url::parse(&format!("http://{addr_b}/requested.bin")).unwrap();
    let recorded_url = Url::parse(&final_url).unwrap();
    let dir = temp_dir("url_changed_fallback_origin");
    let final_path = dir.join("out.bin");
    let fd = final_path.with_added_extension("fd");
    let part = final_path.with_added_extension("part");
    std::fs::write(&part, vec![0u8; 1024]).unwrap();

    let mut record = Record::new(recorded_url.clone(), PartialConfig::default());
    record.size = body.len() as u64;
    record.etag = Some("v1".into());
    record.last_modified = Some("LM-v1".into());
    record.set_progress(vec![0..1024]);
    record.store(&fd).await.unwrap();

    let headers = fast_down_api::Headers::from(HashMap::from([(
        "Authorization".to_string(),
        "Bearer caller-secret".to_string(),
    )]));
    let config = PartialConfig {
        save_dir: Some(dir.clone()),
        filename: Some("out.bin".into()),
        parse_filename: Some(false),
        overwrite: Some(true),
        proxy: Some(fast_down_api::fast_down::Proxy::No),
        headers: Some(headers),
        ..Default::default()
    };
    let (tx, rx) = create_channel();
    let ready = State::at_path(requested.clone(), fd.clone(), config)
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(
            ready.outcome,
            ResumeOutcome::Mismatch(StateError::UrlChanged { .. })
        ),
        "precondition: URL A vs requested B is UrlChanged, got {:?}",
        ready.outcome
    );
    assert_eq!(ready.record.url, recorded_url);

    let ctx = Ctx::new();
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    let mut fd_url_during_run = None;
    let events = timeout(DRAIN_BUDGET, async {
        let mut events = Vec::new();
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::Start { .. }) {
                fd_url_during_run = Record::load(&fd).await.ok().map(|record| record.url);
            }
            let terminal = matches!(event, Event::Terminated(_));
            events.push(event);
            if terminal {
                break;
            }
        }
        events
    })
    .await
    .expect("the fallback run must terminate");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Renamed(_))),
        "the fallback must complete the download, got {events:?}"
    );
    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(
        fd_url_during_run.as_ref(),
        Some(&requested),
        "the new .fd must record requested URL B, not recorded URL A"
    );
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), body);

    {
        let hits = seen_auth.lock().unwrap();
        assert!(
            !hits.is_empty(),
            "the target server must have served requests"
        );
        assert!(
            hits.iter().all(Option::is_none),
            "Authorization must be stripped based on requested URL B, not recorded URL A: {hits:?}"
        );
        drop(hits);
    }
}
