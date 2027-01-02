//! End-to-end tests driving `State::build` + `Ready::start` against a local
//! ranged HTTP server.
#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::single_range_in_vec_init,
    clippy::items_after_statements
)]

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use fast_down_api::{
    Ctx, Event, PartialConfig, PlanError, Record, ResumeOutcome, Rx, StartMode, State, StateError,
    TerminationReason, WriteMethod, create_channel,
};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, COOKIE, ETAG, LAST_MODIFIED, LOCATION, RANGE,
    SET_COOKIE,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::time::timeout;
use url::Url;

const FILE_SIZE: usize = 1024 * 1024;
/// How much of the file the seeded partial states have "already downloaded".
const PARTIAL: u64 = FILE_SIZE as u64 / 2;
type RespBody = BoxBody<Bytes, Infallible>;

#[allow(clippy::struct_excessive_bools)]
struct FileData {
    body: Vec<u8>,
    etag: String,
    last_modified: String,
    supports_range: bool,
    /// When set, the body is streamed in chunks with this delay between them, so
    /// a slow client-side action (like cancelling) can land mid-transfer.
    throttle: Option<Duration>,
    /// When set, the response sends headers but the body never produces a byte.
    stall: bool,
    /// When set, every response carries `Set-Cookie: session=<value>` and any
    /// request that also asks for a `Range` must send it back or gets a 403.
    /// That splits probe traffic from download traffic the way a real session
    /// does: the probe earns the cookie, the range requests must reuse it.
    session: Option<&'static str>,
    /// When set, every request that asks for a `Range` fails with a `500`: the
    /// range probe can never learn whether ranges are supported.
    fail_ranges: bool,
    /// When set, every request that asks for a `Range` is refused with `416`,
    /// as a zero-byte resource or a server with no range support does.
    reject_ranges_416: bool,
    /// When set, every response is this bodyless success status (`204`/`205`).
    empty_status: Option<u16>,
}

#[derive(Clone)]
struct TestServer {
    data: Arc<RwLock<FileData>>,
    /// How many requests carried a `Range` header, so a test can assert it
    /// actually exercised range traffic instead of the reused probe response.
    ranged_requests: Arc<AtomicU64>,
    /// How many ranged requests were refused with 403 because the session
    /// cookie was missing, proving the client did not send it.
    missing_session_requests: Arc<AtomicU64>,
}

impl TestServer {
    /// How many requests carried a `Range` header so far.
    fn ranged_requests(&self) -> u64 {
        self.ranged_requests.load(Ordering::Relaxed)
    }

    /// How many ranged requests were refused for a missing session cookie.
    fn missing_session_requests(&self) -> u64 {
        self.missing_session_requests.load(Ordering::Relaxed)
    }

    async fn serve(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = self.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.expect("accept");
                let conn = server.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| handle(conn.clone(), req));
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });
        format!("http://{addr}")
    }
}

async fn handle(
    server: TestServer,
    req: Request<Incoming>,
) -> Result<Response<RespBody>, Infallible> {
    let data = server.data.read().await;
    let total = data.body.len();
    let supports_range = data.supports_range;
    let etag = data.etag.clone();
    let last_modified = data.last_modified.clone();
    let body = data.body.clone();
    let throttle = data.throttle;
    let stall = data.stall;
    let session = data.session;
    let fail_ranges = data.fail_ranges;
    let reject_ranges_416 = data.reject_ranges_416;
    let empty_status = data.empty_status;
    drop(data);

    if let Some(status) = empty_status {
        let status = StatusCode::from_u16(status).expect("valid empty status");
        let body = Response::builder()
            .status(status)
            .header(ETAG, etag.as_str())
            .header(LAST_MODIFIED, last_modified.as_str())
            .body(http_body_util::Full::new(Bytes::new()).boxed())
            .expect("empty success");
        return Ok(body);
    }

    let range = req
        .headers()
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if range.is_some() {
        server.ranged_requests.fetch_add(1, Ordering::Relaxed);
    }
    if fail_ranges && range.is_some() {
        return Ok(Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(http_body_util::Full::new(Bytes::new()).boxed())
            .expect("500"));
    }
    if reject_ranges_416 && range.is_some() {
        return Ok(Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(CONTENT_RANGE, format!("bytes */{total}"))
            .header(CONTENT_LENGTH, "0")
            .body(http_body_util::Full::new(Bytes::new()).boxed())
            .expect("416"));
    }

    // Range traffic must present the cookie the probe earned -- except the
    // `0-0` capability probe itself, which is issued concurrently with the
    // first request and therefore cannot have it yet.
    let parsed = range
        .as_deref()
        .and_then(|header| parse_range(header, total));
    if let Some(expected) = session
        && parsed.is_some()
        && parsed != Some((0, 1))
        && !has_session_cookie(&req, expected)
    {
        server
            .missing_session_requests
            .fetch_add(1, Ordering::Relaxed);
        return Ok(Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(http_body_util::Full::new(Bytes::new()).boxed())
            .expect("403"));
    }
    let set_cookie = session.map(|value| format!("session={value}"));

    if supports_range
        && let Some((start, end)) = parsed
        && end <= total
        && start < end
    {
        let chunk = body[start..end].to_vec();
        let end_inclusive = end - 1;
        let mut builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(
                CONTENT_RANGE,
                format!("bytes {start}-{end_inclusive}/{total}"),
            )
            .header(ACCEPT_RANGES, "bytes")
            .header(CONTENT_LENGTH, chunk.len().to_string())
            .header(ETAG, etag.as_str())
            .header(LAST_MODIFIED, last_modified.as_str());
        if let Some(value) = &set_cookie {
            builder = builder.header(SET_COOKIE, value.as_str());
        }
        return Ok(builder.body(body_of(chunk, throttle, stall)).expect("206"));
    }

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_LENGTH, body.len().to_string())
        .header(ETAG, etag.as_str())
        .header(LAST_MODIFIED, last_modified.as_str());
    if let Some(value) = &set_cookie {
        builder = builder.header(SET_COOKIE, value.as_str());
    }
    Ok(builder.body(body_of(body, throttle, stall)).expect("200"))
}

fn has_session_cookie(req: &Request<Incoming>, expected: &str) -> bool {
    let wanted = format!("session={expected}");
    req.headers()
        .get(COOKIE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').any(|part| part.trim() == wanted))
}

/// A response body: the whole `data` at once, or streamed in chunks with a
/// delay when `throttle` is set.
fn body_of(data: Vec<u8>, throttle: Option<Duration>, stall: bool) -> RespBody {
    if stall {
        let stream = futures::stream::pending::<Result<hyper::body::Frame<Bytes>, Infallible>>();
        return BodyExt::boxed(http_body_util::StreamBody::new(stream));
    }
    let Some(delay) = throttle else {
        return http_body_util::Full::new(Bytes::from(data)).boxed();
    };
    const CHUNK: usize = 64 * 1024;
    let stream = futures::stream::unfold((0usize, data), move |(pos, data)| async move {
        if pos >= data.len() {
            return None;
        }
        tokio::time::sleep(delay).await;
        let end = (pos + CHUNK).min(data.len());
        Some((
            Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::copy_from_slice(
                &data[pos..end],
            ))),
            (end, data),
        ))
    });
    BodyExt::boxed(http_body_util::StreamBody::new(stream))
}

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

fn temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("fast_down_api_dl_{name}_{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_config(save_dir: &Path) -> PartialConfig {
    PartialConfig {
        save_dir: Some(save_dir.to_path_buf()),
        filename: Some("out.bin".to_string()),
        parse_filename: Some(false),
        overwrite: Some(true),
        write_method: Some(WriteMethod::Mmap),
        threads: Some(8),
        ..Default::default()
    }
}

async fn start_server(body: Vec<u8>, etag: &str, supports_range: bool) -> (TestServer, String) {
    start_server_throttled(body, etag, supports_range, None).await
}

async fn start_server_throttled(
    body: Vec<u8>,
    etag: &str,
    supports_range: bool,
    throttle: Option<Duration>,
) -> (TestServer, String) {
    start_server_with(body, etag, supports_range, throttle, false).await
}

/// A server that answers with headers and then never sends a body byte.
async fn start_server_stalled(
    body: Vec<u8>,
    etag: &str,
    supports_range: bool,
) -> (TestServer, String) {
    start_server_with(body, etag, supports_range, None, true).await
}

async fn start_server_with(
    body: Vec<u8>,
    etag: &str,
    supports_range: bool,
    throttle: Option<Duration>,
    stall: bool,
) -> (TestServer, String) {
    let server = TestServer {
        data: Arc::new(RwLock::new(FileData {
            body,
            etag: etag.to_string(),
            last_modified: "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            supports_range,
            throttle,
            stall,
            session: None,
            fail_ranges: false,
            reject_ranges_416: false,
            empty_status: None,
        })),
        ranged_requests: Arc::new(AtomicU64::new(0)),
        missing_session_requests: Arc::new(AtomicU64::new(0)),
    };
    let url = server.serve().await;
    (server, url)
}

/// A server whose metadata request succeeds but whose ranged requests are
/// always refused with `416`, as a zero-byte resource or no-range server does.
async fn start_server_rejecting_ranges_416(body: Vec<u8>, etag: &str) -> (TestServer, String) {
    let server = TestServer {
        data: Arc::new(RwLock::new(FileData {
            body,
            etag: etag.to_string(),
            last_modified: "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            supports_range: true,
            throttle: None,
            stall: false,
            session: None,
            fail_ranges: false,
            reject_ranges_416: true,
            empty_status: None,
        })),
        ranged_requests: Arc::new(AtomicU64::new(0)),
        missing_session_requests: Arc::new(AtomicU64::new(0)),
    };
    let url = server.serve().await;
    (server, url)
}

/// A server that answers every request with a terminal bodyless success status
/// (`204 No Content` / `205 Reset Content`).
async fn start_server_empty_status(status: u16) -> (TestServer, String) {
    let server = TestServer {
        data: Arc::new(RwLock::new(FileData {
            body: Vec::new(),
            etag: "empty".to_string(),
            last_modified: "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            supports_range: false,
            throttle: None,
            stall: false,
            session: None,
            fail_ranges: false,
            reject_ranges_416: false,
            empty_status: Some(status),
        })),
        ranged_requests: Arc::new(AtomicU64::new(0)),
        missing_session_requests: Arc::new(AtomicU64::new(0)),
    };
    let url = server.serve().await;
    (server, url)
}

/// A server whose metadata request succeeds but whose ranged requests always
/// fail with a `500`, so the range probe never gets an answer.
async fn start_server_failing_probe(body: Vec<u8>, etag: &str) -> (TestServer, String) {
    let server = TestServer {
        data: Arc::new(RwLock::new(FileData {
            body,
            etag: etag.to_string(),
            last_modified: "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            supports_range: true,
            throttle: None,
            stall: false,
            session: None,
            fail_ranges: true,
            reject_ranges_416: false,
            empty_status: None,
        })),
        ranged_requests: Arc::new(AtomicU64::new(0)),
        missing_session_requests: Arc::new(AtomicU64::new(0)),
    };
    let url = server.serve().await;
    (server, url)
}

/// Resolve once to learn the output path and identity, then discard the plan.
async fn probe(url: &str, dir: &Path) -> (PathBuf, fast_down::UrlInfo) {
    let (tx, _rx) = create_channel();
    let ready = State::new(Url::parse(url).unwrap(), make_config(dir))
        .build(&tx)
        .await
        .expect("probe build");
    (ready.final_path, ready.info)
}

/// Seed a `.fd` + `.part` pair as if a previous run had already fetched the
/// first `progress_end` bytes of `payload`, using `etag` as the recorded
/// identity. The `.part` is written with the *real* payload prefix, so a resume
/// that only fetches the remainder still reconstructs the full file.
async fn seed_partial(
    url: &str,
    dir: &Path,
    final_path: &Path,
    info: &fast_down::UrlInfo,
    etag: &str,
    payload: &[u8],
    progress_end: u64,
) -> PathBuf {
    let fd = final_path.with_added_extension("fd");
    let tmp = fd.with_extension("part");
    let mut record = Record::new(Url::parse(url).unwrap(), make_config(dir));
    record.size = info.size;
    record.last_modified = info.file_id.last_modified.clone();
    record.etag = Some(etag.into());
    record.set_progress(vec![0..progress_end]);
    record.store(&fd).await.expect("seed .fd");
    tokio::fs::write(&tmp, &payload[..progress_end as usize])
        .await
        .expect("seed .part");
    fd
}

/// Budget for one wait on a run's event channel. Generous — a throttled 1 MiB
/// body still lands in well under a second — but finite, so a run that stops
/// emitting without closing its channel fails the test that started it instead
/// of hanging CI until the job-wide timeout hits with no test name attached.
const RECV_BUDGET: Duration = Duration::from_secs(60);

/// Wait for the next event, `None` once the channel is closed, and fail the test
/// instead of hanging when the run goes quiet but never closes the channel.
///
/// # Panics
///
/// Panics when [`RECV_BUDGET`] elapses with the channel still open, naming the
/// hang: a leaked `Tx` clone, or a task that never terminates.
async fn next_event(rx: &Rx) -> Option<Event> {
    let recv = timeout(RECV_BUDGET, rx.recv()).await.unwrap_or_else(|_| {
        panic!(
            "no event for {}s and the channel is still open, so this test would \
             hang forever (a leaked `Tx` clone, or a task that never terminated)",
            RECV_BUDGET.as_secs()
        )
    });
    recv.ok()
}

/// Drive `start` to completion and return the outcome.
///
/// Also enforces the channel contract [`Ready::start`](fast_down_api::Ready::start)
/// promises: exactly one `Event::Terminated`, and nothing after it. Checking it
/// here covers every test that runs a plan to its end.
///
/// # Panics
///
/// Panics if the channel closes without a `Terminated`, if more than one arrives,
/// if any event follows it, or if the run stops producing events while leaving
/// the channel open (see [`next_event`]).
async fn run_to_end(rx: Rx) -> TerminationReason {
    let mut terminal = None;
    while let Some(event) = next_event(&rx).await {
        if let Event::Terminated(reason) = event {
            assert!(
                terminal.is_none(),
                "a run must emit exactly one Event::Terminated"
            );
            terminal = Some(reason);
        } else {
            assert!(
                terminal.is_none(),
                "Event::Terminated must be the last event on the channel, but {event:?} came after it"
            );
        }
    }
    terminal.expect("channel closed without Terminated")
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_download_completes_and_renames() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("fresh");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Fresh));
    let final_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);

    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
    assert!(
        !final_path.with_added_extension("fd").exists(),
        "the .fd is removed once the file lands"
    );
}

/// A zero-byte `200 OK` resource whose `Range: bytes=0-0` probe is answered
/// with `416` must build a zero-byte task and complete, not fail the prefetch.
/// The probe is tried once and the download reuses the metadata response.
#[tokio::test(flavor = "multi_thread")]
async fn zero_byte_200_with_416_probe_completes() {
    let (server, url) = start_server_rejecting_ranges_416(Vec::new(), "v0").await;
    let dir = temp_dir("zero_416");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("a 416 probe must not fail a zero-byte prefetch");
    assert_eq!(ready.info.size, 0);
    assert!(!ready.info.fast_download);
    assert_eq!(ready.info.range_probe, fast_down::RangeProbe::Unsupported);
    let final_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(
        tokio::fs::metadata(&final_path).await.unwrap().len(),
        0,
        "the completed file must be zero bytes"
    );
    assert_eq!(
        server.ranged_requests(),
        1,
        "the refused probe must not be retried"
    );
    assert!(!final_path.with_added_extension("fd").exists());
}

/// `204 No Content` and `205 Reset Content` are terminal empty success
/// responses: they must build a zero-byte task and complete with a 0-byte file.
#[tokio::test(flavor = "multi_thread")]
async fn empty_success_statuses_complete_with_a_zero_byte_file() {
    for status in [204u16, 205] {
        let (_server, url) = start_server_empty_status(status).await;
        let dir = temp_dir(&format!("empty_{status}"));

        let (tx, rx) = create_channel();
        let ctx = Ctx::new();
        let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
            .build(&tx)
            .await
            .unwrap_or_else(|e| panic!("HTTP {status} must build a zero-byte task: {e:?}"));
        assert_eq!(ready.info.size, 0);
        assert!(!ready.info.fast_download);
        assert_eq!(ready.info.range_probe, fast_down::RangeProbe::Unsupported);
        let final_path = ready.final_path.clone();

        let drain = tokio::spawn(run_to_end(rx));
        let _handle = ready.start(StartMode::Auto, tx, &ctx);
        assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
        let got = tokio::fs::read(&final_path).await.expect("read final file");
        assert!(got.is_empty(), "HTTP {status} must produce a 0-byte file");
        assert!(!final_path.with_added_extension("fd").exists());
    }
}

/// A non-empty resource whose server refuses the range probe with `416`
/// falls back to the already-fetched whole-file response (single stream),
/// tries the refused range only once, and downloads the full payload.
#[tokio::test(flavor = "multi_thread")]
async fn refused_416_probe_falls_back_to_single_stream() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 251) as u8).collect();
    let (server, url) = start_server_rejecting_ranges_416(payload.clone(), "v1").await;
    let dir = temp_dir("probe_416");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("a 416 probe must fall back to single stream");
    assert_eq!(ready.info.size, payload.len() as u64);
    assert!(!ready.info.fast_download);
    assert_eq!(ready.info.range_probe, fast_down::RangeProbe::Unsupported);
    let final_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), payload);
    assert_eq!(
        server.ranged_requests(),
        1,
        "the fallback single-stream download must not issue more ranged requests"
    );
    assert!(!final_path.with_added_extension("fd").exists());
}

/// A genuine HTTP error status during metadata prefetch (404) still fails the
/// build instead of being mistaken for an empty resource.
#[tokio::test(flavor = "multi_thread")]
async fn metadata_404_still_fails_the_build() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let io = TokioIo::new(stream);
            let service = service_fn(|_req: Request<Incoming>| async {
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .header(CONTENT_LENGTH, "0")
                        .body(BoxBody::new(Full::new(Bytes::new())))
                        .expect("404"),
                )
            });
            let _ = http1::Builder::new().serve_connection(io, service).await;
        }
    });
    let url = format!("http://{addr}/missing");
    let dir = temp_dir("metadata_404");
    let (tx, _rx) = create_channel();
    let err = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect_err("a 404 metadata response must fail the build");
    assert!(
        matches!(err, PlanError::Prefetch(_)),
        "expected PlanError::Prefetch for 404, got {err:?}"
    );
    assert!(
        err.to_string().contains("404"),
        "the failure must name the 404 status: {err}"
    );
}

/// Progress belongs to the `.fd`, never to the caller: `build` reports a fresh
/// plan with an empty record, and a caller that edits the public `record`
/// before starting must not seed the download with ranges nothing on disk holds.
/// The engine would skip those bytes, the sink would leave zeros there, and the
/// run would still report completion.
#[tokio::test(flavor = "multi_thread")]
async fn progress_added_to_the_plan_cannot_seed_a_fresh_run() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i * 5 % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("injected_progress");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let mut ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Fresh));
    assert!(
        ready.fd_path.is_none(),
        "a new download has no pair picked yet"
    );
    ready.record.set_progress(vec![0..PARTIAL]);
    assert_eq!(
        ready.progress(),
        vec![0..PARTIAL],
        "precondition: the plan now claims progress"
    );

    let out_path = ready.final_path.clone();
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    let got = tokio::fs::read(&out_path).await.expect("read final file");
    assert!(
        got[..PARTIAL as usize] == payload[..PARTIAL as usize],
        "the bytes the plan claimed must be fetched from the remote, not left as zeros"
    );
    assert!(
        got == payload,
        "the whole file must match the served bytes, not a claimed prefix plus the rest"
    );
}

/// Progress belongs to the `.fd`, not to the public `Ready.record`. Here the
/// `.part` is full length with its second half zero-filled, so a caller that
/// raises the plan's progress to the whole file would make the engine skip the
/// zeros and still report completion; `start` must restore the ranges the `.fd`
/// actually holds and fetch the tail again.
#[tokio::test(flavor = "multi_thread")]
async fn progress_edited_into_a_resumable_plan_is_ignored() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i * 7 % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("resumable_injected_progress");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;
    // Grow the `.part` to the full size, zero-filling the tail that the record
    // does not account for.
    let tmp = fd.with_extension("part");
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .await
        .unwrap();
    file.set_len(FILE_SIZE as u64).await.unwrap();
    drop(file);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let mut ready = State::at_path(Url::parse(&url).unwrap(), fd, make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Resumable),
        "precondition: the seeded pair resumes, got {:?}",
        ready.outcome
    );
    assert_eq!(
        ready.progress(),
        [0..PARTIAL],
        "precondition: the plan carries the .fd's own ranges"
    );
    ready.record.set_progress(vec![0..FILE_SIZE as u64]);
    assert_eq!(
        ready.progress(),
        [0..FILE_SIZE as u64],
        "precondition: the plan now claims the whole file"
    );

    let out_path = ready.final_path.clone();
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    let got = std::fs::read(&out_path).unwrap();
    assert_eq!(
        &got[PARTIAL as usize..],
        &payload[PARTIAL as usize..],
        "the zero-filled tail must be fetched from the remote, not reported as done"
    );
    assert_eq!(got, payload, "the resumed file must match the served bytes");
}

/// A `Mismatch` keeps the recorded progress so a `Forced` start can continue
/// from it. A caller that drops `fd_path` (the field's doc invites it) makes
/// `start` claim a free pair instead, and that pair is empty: carrying the old
/// ranges into it would skip exactly the bytes the new `.part` was just
/// zero-filled with, and the run would still report completion.
#[tokio::test(flavor = "multi_thread")]
async fn a_claimed_pair_never_inherits_recorded_progress() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i * 11 % 241) as u8).collect();
    // The remote's identity moved on, so the recorded pair is a `Mismatch`.
    let (_server, url) = start_server(payload.clone(), "v2", true).await;
    let dir = temp_dir("claimed_pair_progress");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let mut ready = State::at_path(Url::parse(&url).unwrap(), fd, make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Mismatch(_)),
        "precondition: the changed identity must be a mismatch, got {:?}",
        ready.outcome
    );
    assert_eq!(
        ready.progress(),
        [0..PARTIAL],
        "a mismatch keeps the progress for a forced resume"
    );
    ready.fd_path = None;

    let drain = tokio::spawn(async move {
        let mut renamed = None;
        let mut reason = None;
        while let Some(event) = next_event(&rx).await {
            match event {
                Event::Renamed(path) => renamed = Some(path),
                Event::Terminated(r) => reason = Some(r),
                _ => {}
            }
        }
        (reason.expect("channel closed without Terminated"), renamed)
    });
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    let (reason, renamed) = drain.await.unwrap();
    assert_eq!(reason, TerminationReason::Completed);
    let out_path = renamed.expect("a completed run reports where it landed");
    assert_eq!(
        std::fs::read(&out_path).unwrap(),
        payload,
        "the claimed pair must be written from byte zero"
    );
}

/// A `.fd` left behind without its `.part` has nothing safe to continue, but it
/// still names the pair. A fresh start must reuse that `.fd` instead of leaving
/// it orphaned under a new `name (1)` stem.
#[tokio::test(flavor = "multi_thread")]
async fn fresh_start_reuses_the_fd_whose_part_is_missing() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 233) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("missing_part");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = final_path.with_added_extension("fd");
    let part = fd.with_extension("part");

    let mut record = Record::new(Url::parse(&url).unwrap(), make_config(&dir));
    record.size = info.size;
    record.last_modified = info.file_id.last_modified.clone();
    record.etag = Some("v1".into());
    record.set_progress(vec![0..PARTIAL]);
    record.store(&fd).await.expect("seed .fd");
    assert!(!part.exists(), "the seed must not leave a `.part`");

    let (tx, rx) = create_channel();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Fresh));
    assert_eq!(
        ready.fd_path.as_deref(),
        Some(fd.as_path()),
        "the known `.fd` keeps its location even without a `.part`"
    );

    let ctx = Ctx::new();
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    let mut started_fd = None;
    let mut outcome = None;
    while let Some(event) = next_event(&rx).await {
        match event {
            Event::Start { fd_path, .. } => started_fd = Some(fd_path),
            Event::Terminated(reason) => {
                outcome = Some(reason);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(outcome, Some(TerminationReason::Completed));
    assert_eq!(
        started_fd.as_deref(),
        Some(fd.as_path()),
        "the run must drive the `.fd` it probed, not a new stem"
    );
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

/// A lone `.part` (a run interrupted before its first `.fd` write) still names
/// the pair it was writing. The next resolve must find that stem and reuse it:
/// no progress is recorded, so the run starts over there instead of claiming yet
/// another stem and orphaning the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_lone_part_is_found_and_reused_as_a_fresh_start() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 219) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("lone_part");
    let (final_path, _info) = probe(&url, &dir).await;
    let fd = final_path.with_added_extension("fd");
    let part = fd.with_extension("part");
    tokio::fs::write(&part, b"unrecorded bytes").await.unwrap();

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Fresh),
        "bytes without recorded progress are not resumable, got {:?}",
        ready.outcome
    );
    assert_eq!(
        ready.fd_path.as_deref(),
        Some(fd.as_path()),
        "the lone `.part` names the pair to reuse"
    );

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
    assert!(
        !fd.exists() && !part.exists(),
        "the reused pair is consumed, not left behind"
    );
}

/// A source that sends headers and then never delivers a body must end the run
/// with [`Event::Stalled`] instead of retrying forever. Since it never records a
/// byte, it must not leave a 0% "resumable" pair behind either.
#[tokio::test(flavor = "multi_thread")]
async fn stalled_source_reports_stalled_and_ends() {
    let payload = vec![0x5Au8; FILE_SIZE];
    let (_server, url) = start_server_stalled(payload, "v1", true).await;
    let dir = temp_dir("stalled");

    let mut config = make_config(&dir);
    config.stall_timeout = Some(Duration::from_millis(200));
    config.pull_timeout = Some(Duration::from_millis(50));
    config.threads = Some(2);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), config)
        .build(&tx)
        .await
        .expect("build");
    let drain = tokio::spawn(async move {
        let mut stalled = false;
        let mut reason = None;
        while let Ok(event) = rx.recv().await {
            match event {
                Event::Stalled(_) => stalled = true,
                Event::Terminated(r) => reason = Some(r),
                _ => {}
            }
        }
        (stalled, reason)
    });
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    let (stalled, reason) = timeout(Duration::from_secs(10), drain)
        .await
        .expect("a stalled source must end")
        .expect("drain task");
    assert!(stalled, "the run must report Event::Stalled");
    assert_eq!(reason, Some(TerminationReason::Incomplete));
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "a run that recorded no byte must not leave a resumable pair, found {leftovers:?}"
    );
}

/// The pipeline reports the actually-chosen writer and, with `pre_alloc` on, the
/// completion of the disk reservation. Guards the two events added on top of
/// `Allocating`.
#[tokio::test(flavor = "multi_thread")]
async fn reports_write_method_and_allocation() {
    let payload: Vec<u8> = vec![0x5A; FILE_SIZE];
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("write_method");

    let mut cfg = make_config(&dir);
    cfg.pre_alloc = Some(true);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), cfg)
        .build(&tx)
        .await
        .expect("build");

    // Collect events while the run proceeds.
    let collect = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(ev) = next_event(&rx).await {
            let done = matches!(ev, Event::Terminated(_));
            seen.push(ev);
            if done {
                break;
            }
        }
        seen
    });
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    let events = collect.await.unwrap();

    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::WriteMethodChosen(WriteMethod::Mmap))),
        "a resumable 64-bit Mmap download must report the Mmap writer"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Allocating(n) if *n == FILE_SIZE as u64)),
        "pre_alloc must announce the reservation"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Allocated(n) if *n == FILE_SIZE as u64)),
        "a successful reservation must report completion"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumes_from_seeded_state() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i * 7 % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("resume");
    let (final_path, info) = probe(&url, &dir).await;
    seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Resumable),
        "a valid .fd + long enough .part must resolve as resumable"
    );

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_remote_is_mismatch_and_resume_mode_refuses() {
    let payload: Vec<u8> = vec![0xAB; FILE_SIZE];
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("mismatch");
    let (final_path, info) = probe(&url, &dir).await;
    // Recorded identity differs from the server's: a stale state.
    seed_partial(&url, &dir, &final_path, &info, "old", &payload, PARTIAL).await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Mismatch(_)),
        "a changed remote must be reported as a mismatch, not silently resumable"
    );

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Resume, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Failed);
    assert!(!final_path.exists(), "a refused resume must not rename");
}

#[tokio::test(flavor = "multi_thread")]
async fn truncated_part_is_mismatch() {
    let payload: Vec<u8> = vec![0xCD; FILE_SIZE];
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("truncated");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;
    // Shrink the `.part` below what the state claims.
    let tmp = fd.with_extension("part");
    tokio::fs::write(&tmp, vec![0u8; 16]).await.unwrap();

    let (tx, _rx) = create_channel();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Mismatch(_)),
        "a truncated .part must not be resumed"
    );
}

/// A forced resume accepts the remote's identity change only because the size
/// still matches, so the recorded ranges still describe the bytes it continues.
/// Once accepted, the `.fd` records the remote identity so a later `Auto` run
/// continues the same accepted file instead of re-downloading it from zero.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_resume_adopts_the_remote_identity() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 241) as u8).collect();
    // Slow enough that the cancel below lands before the transfer completes.
    let (_server, url) =
        start_server_throttled(payload.clone(), "v2", true, Some(Duration::from_millis(50))).await;
    let dir = temp_dir("forced_identity");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;

    // Both identity headers differ from the remote, so keeping them is visible.
    let stale_last_modified = "Tue, 01 Jan 2019 00:00:00 GMT";
    let mut seeded = Record::load(&fd).await.expect("read seeded .fd");
    seeded.last_modified = Some(stale_last_modified.into());
    seeded.store(&fd).await.expect("rewrite seeded .fd");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(
            &ready.outcome,
            ResumeOutcome::Mismatch(StateError::FileChanged { .. })
        ),
        "precondition: same size, different identity, got {:?}",
        ready.outcome
    );

    let handle = ready.start(StartMode::Forced, tx, &ctx);
    // Stop right after the run announces itself, before its bytes arrive.
    loop {
        match rx.recv().await {
            Ok(Event::Start { .. }) => {
                ctx.cancel();
                break;
            }
            Ok(_) => {}
            Err(e) => panic!("the run ended before it started: {e:?}"),
        }
    }
    while rx.recv().await.is_ok() {}
    assert_eq!(handle.await, TerminationReason::Cancelled);

    let record = Record::load(&fd)
        .await
        .expect("an interrupted forced run keeps its .fd");
    assert_eq!(
        record.etag.as_deref(),
        Some("v2"),
        "the forced resume must adopt the remote ETag it accepted"
    );
    assert_eq!(
        record.last_modified.as_deref(),
        info.file_id.last_modified.as_deref(),
        "the forced resume must adopt the remote Last-Modified too"
    );

    // The accepted identity is now on disk, so a later `Auto` run resumes the
    // same file instead of throwing the accepted prefix away.
    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Resumable),
        "a pair left by an accepted forced resume must stay resumable, got {:?}",
        ready.outcome
    );
    let final_path = ready.final_path.clone();
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    while rx.recv().await.is_ok() {}
    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(
        tokio::fs::read(&final_path).await.expect("read final file"),
        payload,
        "the resumed file must match the accepted remote content"
    );
}

/// A `.part` shorter than the recorded progress cannot be continued, even when
/// the recorded identity also changed: `Forced` accepts the latter, and must not
/// turn the former into a resume that pads the missing span with zeros and then
/// reports completion.
#[tokio::test(flavor = "multi_thread")]
async fn forced_resume_refuses_a_truncated_part_when_the_identity_changed() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 241) as u8).collect();
    // Same size, different identity: that alone is exactly the case a forced
    // resume is meant to accept.
    let (_server, url) = start_server(payload.clone(), "v2", true).await;
    let dir = temp_dir("forced_truncated");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;
    let part = fd.with_extension("part");
    let short: Vec<u8> = (0..16u8).map(|b| b.wrapping_mul(17)).collect();
    tokio::fs::write(&part, &short).await.unwrap();

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(
            &ready.outcome,
            ResumeOutcome::Mismatch(StateError::Truncated { .. })
        ),
        "a short .part must be reported as truncated even when the identity \
         changed too, got {:?}",
        ready.outcome
    );

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Forced, tx, &ctx);
    assert_eq!(
        drain.await.unwrap(),
        TerminationReason::Failed,
        "a forced resume must refuse a truncated .part"
    );
    assert_eq!(
        tokio::fs::read(&part).await.unwrap(),
        short,
        "a refused forced resume must not touch the .part"
    );
    assert!(
        !final_path.exists(),
        "a refused forced resume must not rename anything into place"
    );

    // The same state is still a plain truncation for `Auto`, which re-downloads
    // the whole file instead of failing.
    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(
        &ready.outcome,
        ResumeOutcome::Mismatch(StateError::Truncated { .. })
    ));
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(
        tokio::fs::read(&final_path).await.unwrap(),
        payload,
        "Auto must still redownload the whole file"
    );
}

/// A `Forced` resume accepts an identity change because the size still matches,
/// but it cannot splice bytes that are not there: with the `.part` gone there is
/// nothing to continue, so the run downloads the whole file over the same pair
/// instead of failing to open a file it never creates.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_resume_without_a_part_redownloads_the_whole_file() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 239) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v2", true).await;
    let dir = temp_dir("forced_no_part");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;
    let part = fd.with_extension("part");
    tokio::fs::remove_file(&part).await.expect("drop the .part");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Fresh),
        "a `.fd` without its `.part` has nothing to continue, got {:?}",
        ready.outcome
    );

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Forced, tx, &ctx);
    assert_eq!(
        drain.await.unwrap(),
        TerminationReason::Completed,
        "the forced run must download the file again, not fail on the missing .part"
    );
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), payload);
    assert!(
        !fd.exists() && !part.exists(),
        "the reused pair is consumed, not left behind"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_mode_redownloads_and_completes() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 97) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("fresh_mode");
    let (final_path, info) = probe(&url, &dir).await;
    seed_partial(&url, &dir, &final_path, &info, "v1", &payload, PARTIAL).await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Resumable));

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Fresh, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_keeps_state_and_resume_completes() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 251) as u8).collect();
    // Throttled so the run cannot finish before the cancel lands mid-transfer,
    // and single-stream: with the pool split across workers the whole file can
    // land in a few tens of milliseconds, which is the same order as the cancel
    // round trip and made this assertion flaky.
    let (_server, url) = start_server_throttled(
        payload.clone(),
        "v1",
        true,
        Some(Duration::from_millis(100)),
    )
    .await;
    let dir = temp_dir("cancel_resume");
    let (final_path, info) = probe(&url, &dir).await;
    // Seed a *complete* run's worth would finish too fast, so seed nothing and
    // let the throttled full download be interrupted instead.
    let _ = info;
    let mut first_run = make_config(&dir);
    first_run.threads = Some(1);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), first_run)
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Fresh));
    // Cancel once a chunk has actually reached the sink instead of after a fixed
    // delay: a timer races the pipeline build, and a cancel that lands before a
    // byte is recorded drops the empty pair this run created rather than keeping
    // it resumable. The throttle leaves the remaining chunks well over a cancel
    // round trip away.
    let drain = tokio::spawn({
        let cancel = ctx.clone();
        async move {
            let mut pushed = 0u64;
            while let Ok(event) = rx.recv().await {
                if let Event::PushProgress(range) = &event
                    && range.start < range.end
                {
                    pushed = pushed.saturating_add(range.end - range.start);
                    cancel.cancel();
                }
                if let Event::Terminated(reason) = event {
                    return (reason, pushed);
                }
            }
            panic!("the run must report Terminated");
        }
    });
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    let (reason, pushed) = timeout(Duration::from_secs(10), drain)
        .await
        .expect("a chunk must reach the sink")
        .expect("drain task");
    assert_eq!(
        reason,
        TerminationReason::Cancelled,
        "a mid-transfer cancel must report Cancelled"
    );
    // Without this the test degrades silently: a cancel that only lands after the
    // whole file reached the sink still reports `Cancelled`, and the resume below
    // would then re-check a complete pair instead of a partial one.
    assert!(
        pushed < FILE_SIZE as u64,
        "the cancel must land mid-transfer, but {pushed} of {FILE_SIZE} bytes \
         had already reached the sink when it fired"
    );

    // The `.fd` survives so a later run continues and completes the file.
    let fd = final_path.with_added_extension("fd");
    assert!(fd.exists(), "cancel must leave the .fd behind");
    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Resumable));
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

/// A cancel that lands before provisioning must report
/// [`Cancelled`](TerminationReason::Cancelled) and leave no `.fd`/`.part`
/// behind: `drive` returns before it claims a pair.
#[tokio::test(flavor = "multi_thread")]
async fn cancel_before_provisioning_reports_cancelled_without_files() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 211) as u8).collect();
    let (_server, url) = start_server(payload, "v1", true).await;
    let dir = temp_dir("cancel_build");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    // Cancel before the run is spawned: `drive` checks the token before it
    // resolves the `.fd`/`.part` pair, so nothing is created.
    ctx.cancel();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Cancelled);

    let leftovers: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("read save dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("fd" | "part")
            )
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "a cancelled-before-start run must not leave a state pair: {leftovers:?}"
    );
}

/// A `.fd` that records no progress, next to a zero-byte `.part`, is the
/// leftover of a run that stopped before its first byte. There is nothing to
/// continue, so it must resolve as fresh instead of a 0% resumable task.
#[tokio::test(flavor = "multi_thread")]
async fn a_zero_byte_pair_is_not_resumable() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 223) as u8).collect();
    let (_server, url) = start_server(payload, "v1", true).await;
    let dir = temp_dir("zero_pair");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = final_path.with_added_extension("fd");

    let mut record = Record::new(Url::parse(&url).unwrap(), make_config(&dir));
    record.size = info.size;
    record.etag = info.file_id.etag.clone();
    record.last_modified = info.file_id.last_modified.clone();
    record.store(&fd).await.expect("seed .fd");
    std::fs::write(fd.with_extension("part"), b"").expect("seed empty .part");

    let (tx, _rx) = create_channel();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Fresh),
        "an empty pair has nothing to continue, got {:?}",
        ready.outcome
    );
    assert!(
        ready.progress().is_empty(),
        "a fresh start must carry no recorded progress: {:?}",
        ready.progress()
    );
}

/// A pinned `.fd` that does not exist yet is a pair this run creates, so a
/// cancel before the first byte must remove it: the caller pinned a location,
/// not a file it already owned.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_pinned_fresh_start_leaves_no_pair() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 227) as u8).collect();
    // The body never produces a byte, so the cancel cannot lose a race against
    // the transfer's first write.
    let (_server, url) = start_server_stalled(payload, "v1", true).await;
    let dir = temp_dir("pinned_fresh_cancel");
    let fd = dir.join("out.bin").with_added_extension("fd");
    let part = fd.with_extension("part");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Fresh),
        "a pinned but absent .fd starts fresh, got {:?}",
        ready.outcome
    );

    let handle = ready.start(StartMode::Auto, tx, &ctx);
    let mut started = false;
    while let Some(event) = next_event(&rx).await {
        if matches!(event, Event::Start { .. }) {
            started = true;
            break;
        }
    }
    assert!(started, "the run must reach Start");
    ctx.cancel();
    while next_event(&rx).await.is_some() {}
    assert_eq!(handle.await, TerminationReason::Cancelled);

    assert!(!fd.exists(), "the .fd this run created must be removed");
    assert!(!part.exists(), "the .part this run created must be removed");
}

/// A second run pinned to the same `.fd` while the first is still running must be
/// refused instead of interleaving writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_run_on_the_same_fd_is_refused() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 197) as u8).collect();
    // The body never produces a byte, so the first run cannot finish (and thus
    // cannot release the claim) before the second one tries to take it. A
    // throttled body would make this a race against the transfer's remaining
    // time, which a loaded machine can lose.
    let (_server, url) = start_server_stalled(payload, "v1", true).await;
    let dir = temp_dir("claim");
    let fd = dir.join("out.bin").with_added_extension("fd");
    let url = Url::parse(&url).unwrap();

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(url.clone(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect("first build");
    let first = ready.start(StartMode::Auto, tx, &ctx);

    // Wait until the first run owns the pair.
    let mut started = false;
    while let Some(event) = next_event(&rx).await {
        if matches!(event, Event::Start { .. }) {
            started = true;
            break;
        }
    }
    assert!(started, "the first run must reach Start");

    let (tx2, rx2) = create_channel();
    let ctx2 = Ctx::new();
    let ready2 = State::at_path(url, fd, make_config(&dir))
        .build(&tx2)
        .await
        .expect("second build");
    let second = ready2.start(StartMode::Auto, tx2, &ctx2);
    let mut events = Vec::new();
    while let Some(event) = next_event(&rx2).await {
        events.push(event);
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::AlreadyRunning(_))),
        "the second run must report the claim conflict, got {events:?}"
    );
    assert_eq!(second.await, TerminationReason::Failed);

    ctx.cancel();
    drop(first);
}

/// `Ready::start` hands back a `RunHandle` that is `Send + Sync`, so it can be
/// moved into another task and shared for control.
#[test]
fn run_handle_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<fast_down_api::RunHandle>();
    fn check(
        ready: fast_down_api::Ready,
        mode: StartMode,
        tx: fast_down_api::Tx,
        ctx: &fast_down_api::Ctx,
    ) -> fast_down_api::RunHandle {
        ready.start(mode, tx, ctx)
    }
    let _ = check;
}

/// Dropping a [`RunHandle`] aborts the run directly and closes its event
/// stream; the final file is never renamed.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_run_handle_aborts_the_run_and_closes_the_stream() {
    let payload = vec![0xAB; FILE_SIZE];
    let (_server, url) =
        start_server_throttled(payload, "v1", true, Some(Duration::from_millis(50))).await;
    let dir = temp_dir("drop_run_handle");
    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    let final_path = ready.final_path.clone();
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    let mut started = false;
    while let Some(event) = next_event(&rx).await {
        if matches!(event, Event::Start { .. }) {
            started = true;
            break;
        }
    }
    assert!(started, "the run must reach Start before being dropped");
    drop(handle);
    timeout(Duration::from_secs(10), async {
        while rx.recv().await.is_ok() {}
    })
    .await
    .expect("dropping the RunHandle must close the event stream");
    assert!(
        !final_path.exists(),
        "an aborted run must not rename its final file"
    );
}

/// A hand-built [`StartPolicy`] is accepted by `start` exactly like a
/// [`StartMode`] preset, and the per-dimension override takes effect. Here a
/// truncated `.part` is made to `Fail` (instead of the preset's silent
/// re-download), proving the field is honored.
#[tokio::test(flavor = "multi_thread")]
async fn start_policy_per_dimension_override() {
    use fast_down_api::{Recovery, StartPolicy};

    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("policy_override");

    // Seed a valid `.fd`/`.part`, then shrink the `.part` below the recorded
    // progress so the state is a `Mismatch(Truncated)`.
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(
        &url,
        &dir,
        &final_path,
        &info,
        "v1",
        &payload,
        FILE_SIZE as u64 / 2,
    )
    .await;
    let tmp = fd.with_extension("part");
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&tmp)
        .await
        .unwrap();
    file.set_len(16).await.unwrap();
    drop(file);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd, make_config(&dir))
        .build(&tx)
        .await
        .unwrap();
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Mismatch(_)),
        "precondition: the shrunk .part must be a mismatch"
    );

    // Default `Auto` would silently re-download; this policy refuses instead.
    let policy = StartPolicy {
        truncated: Recovery::Fail,
        ..StartPolicy::auto()
    };
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(policy, tx, &ctx);
    assert_eq!(
        drain.await.unwrap(),
        TerminationReason::Failed,
        "truncated: Fail must stop the run"
    );
}

/// A `set_threads` / `set_min_chunk_size` issued *before* the pipeline exists is
/// remembered and applied once it is built, and the download still completes.
#[tokio::test(flavor = "multi_thread")]
async fn ctx_resizes_pool_before_start() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 233) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("ctx_resize");

    let (tx, _rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    let final_path = ready.final_path.clone();

    // Issued before the session exists: both must be remembered and applied.
    ctx.set_min_chunk_size(4096);
    ctx.set_threads(8);
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    // Also exercisable through the handle, which delegates to the same `Ctx`.
    handle.set_threads(4);

    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

/// Changing the minimum chunk size and pool size *while workers are running*
/// must be accepted, reach the live pool, and leave the download intact.
#[tokio::test(flavor = "multi_thread")]
async fn ctx_sets_min_chunk_size_midflight() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 233) as u8).collect();
    // Throttle the body so the transfer is still in flight when we mutate the
    // live granularity and pool size.
    let (_server, url) =
        start_server_throttled(payload.clone(), "v1", true, Some(Duration::from_millis(20))).await;
    let dir = temp_dir("ctx_min_midflight");

    // Small chunks so several workers are actually running when the setters fire.
    let mut cfg = make_config(&dir);
    cfg.min_chunk_size = Some(64 * 1024);
    cfg.threads = Some(4);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), cfg)
        .build(&tx)
        .await
        .expect("build");
    let final_path = ready.final_path.clone();

    let handle = ready.start(StartMode::Auto, tx, &ctx);

    // Wait until the transfer has started, then resize the live pool.
    let mut saw_pull = false;
    while let Some(event) = next_event(&rx).await {
        if matches!(event, Event::PullProgress(..)) {
            saw_pull = true;
            break;
        }
    }
    assert!(
        saw_pull,
        "expected a pull before mutating the live granularity"
    );
    ctx.set_min_chunk_size(4096);
    ctx.set_threads(4);

    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

/// How long the churn tasks below are allowed to keep resizing the pool. The run
/// they drive is much shorter; this only bounds a loop that would otherwise spin
/// past the end of the transfer.
const CHURN_BUDGET: Duration = Duration::from_secs(30);

/// Drive both live setters at high frequency through [`RunHandle`] while a
/// throttled download is in flight, re-pulling whenever a shrink aborts a
/// worker. The download must still finish and land the exact payload.
///
/// The churn loop runs for as long as the transfer is *partial* (it stops once
/// the sink has the whole payload), so every resize lands on a live pool. A
/// fixed step count would silently degrade into resizing an already-finished
/// session once the payload is small enough to outrun the loop.
#[tokio::test(flavor = "multi_thread")]
async fn handle_churns_both_setters_midflight() {
    const SIZE: usize = 2 * 1024 * 1024;
    let payload: Vec<u8> = (0..SIZE).map(|i| (i % 233) as u8).collect();
    let (_server, url) =
        start_server_throttled(payload.clone(), "v1", true, Some(Duration::from_millis(2))).await;
    let dir = temp_dir("ctx_churn");

    let mut cfg = make_config(&dir);
    cfg.min_chunk_size = Some(1024);
    cfg.threads = Some(4);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), cfg)
        .build(&tx)
        .await
        .expect("build");
    let final_path = ready.final_path.clone();

    let handle = Arc::new(ready.start(StartMode::Auto, tx, &ctx));

    // Drain while tracking how many bytes have reached the sink, so the churn
    // loops below can tell whether the pool is still live. `done` closes the
    // same question from the other side: once the run has terminated the loops
    // must stop even if the byte count never reached `SIZE` (a merged or
    // re-reported range would leave them spinning forever).
    let written = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let w = written.clone();
    let d = done.clone();
    let drain = tokio::spawn(async move {
        let reason = loop {
            match next_event(&rx).await {
                Some(Event::PushProgress(p)) => {
                    w.fetch_add(p.end - p.start, Ordering::Relaxed);
                }
                Some(Event::Terminated(reason)) => break reason,
                Some(_) => {}
                None => panic!("channel closed without Terminated"),
            }
        };
        d.store(true, Ordering::Relaxed);
        reason
    });

    // Two detached tasks, one per setter, so the two cell writes race the
    // workers independently instead of being serialized by a single churn loop.
    // The values vary so the granularity crosses the split boundary and re-pulls
    // actually happen. Each task counts the resizes that landed while the
    // transfer was still in flight; the assertions below require at least one.
    let size = SIZE as u64;
    let t_handle = handle.clone();
    let t_written = written.clone();
    let t_done = done.clone();
    let t_churn = tokio::spawn(async move {
        let mut inflight = 0u64;
        let mut i = 0usize;
        let deadline = tokio::time::Instant::now() + CHURN_BUDGET;
        while t_written.load(Ordering::Relaxed) < size
            && !t_done.load(Ordering::Relaxed)
            && tokio::time::Instant::now() < deadline
        {
            t_handle.set_threads(i % 8 + 1);
            if t_written.load(Ordering::Relaxed) < size {
                inflight += 1;
            }
            i += 1;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        inflight
    });
    let m_handle = handle.clone();
    let m_written = written.clone();
    let m_done = done.clone();
    let m_churn = tokio::spawn(async move {
        let mut inflight = 0u64;
        let mut i = 0usize;
        let deadline = tokio::time::Instant::now() + CHURN_BUDGET;
        while m_written.load(Ordering::Relaxed) < size
            && !m_done.load(Ordering::Relaxed)
            && tokio::time::Instant::now() < deadline
        {
            let min = match i % 4 {
                0 => 1,
                1 => 512,
                2 => 4096,
                _ => 64 * 1024,
            };
            m_handle.set_min_chunk_size(min);
            if m_written.load(Ordering::Relaxed) < size {
                inflight += 1;
            }
            i += 1;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        inflight
    });

    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    let threads_inflight = timeout(CHURN_BUDGET, t_churn)
        .await
        .expect("the threads churn loop must observe the run ending")
        .unwrap();
    let min_inflight = timeout(CHURN_BUDGET, m_churn)
        .await
        .expect("the min_chunk_size churn loop must observe the run ending")
        .unwrap();
    assert!(
        threads_inflight > 0 && min_inflight > 0,
        "both setters must land at least one resize while the transfer is live \
         (threads={threads_inflight}, min_chunk_size={min_inflight})"
    );

    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

/// A `.fd` pinned by path is self-contained: resuming with the crate defaults
/// needs no `save_dir`, and the finished file lands next to the state file.
#[tokio::test(flavor = "multi_thread")]
async fn resume_with_the_crate_defaults_lands_next_to_the_fd() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("resume_defaults");
    let fd = dir.join("out.bin").with_added_extension("fd");
    let recorded = PartialConfig {
        save_dir: Some(dir.clone()),
        filename: Some("out.bin".to_string()),
        parse_filename: Some(false),
        ..PartialConfig::default()
    };
    Record::new(Url::parse(&url).unwrap(), recorded)
        .store(&fd)
        .await
        .expect("write the .fd");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(
        Url::parse(&url).unwrap(),
        fd.clone(),
        PartialConfig::default(),
    )
    .build(&tx)
    .await
    .expect("resuming with the crate defaults must resolve a path");
    let canon = |p: &Path| std::fs::canonicalize(p).expect("canonicalize");
    assert_eq!(
        canon(ready.final_path.parent().unwrap()),
        canon(fd.parent().unwrap()),
        "the destination is resolved under the .fd's directory"
    );

    let handle = ready.start(StartMode::Auto, tx, &ctx);
    while rx.recv().await.is_ok() {}
    assert_eq!(handle.await, TerminationReason::Completed);

    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(
        leftovers.len(),
        1,
        "only the finished file remains: {leftovers:?}"
    );
    assert_eq!(
        std::fs::read(dir.join(leftovers[0].clone())).unwrap(),
        payload
    );
}

/// A resumable `.fd` that lacks `ETag`/`Last-Modified` still validates against
/// a response that carries them (a one-sided header counts as matching), so an
/// `Auto` resume must adopt and persist those validators instead of leaving the
/// old `.fd` without them.
#[tokio::test(flavor = "multi_thread")]
async fn an_auto_resume_learns_validators_missing_from_the_fd() {
    let payload: Vec<u8> = (0..FILE_SIZE).map(|i| (i % 239) as u8).collect();
    let (_server, url) = start_server_stalled(payload.clone(), "v1", true).await;
    let dir = temp_dir("learn_validators");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = final_path.with_added_extension("fd");
    let part = fd.with_extension("part");
    assert_eq!(info.file_id.etag.as_deref(), Some("v1"));
    let expected_lm = info.file_id.last_modified.clone();
    assert!(expected_lm.is_some());

    let mut record = Record::new(Url::parse(&url).unwrap(), make_config(&dir));
    record.size = info.size;
    record.etag = None;
    record.last_modified = None;
    record.set_progress(vec![0..PARTIAL]);
    record.store(&fd).await.expect("seed .fd");
    tokio::fs::write(&part, &payload[..PARTIAL as usize])
        .await
        .expect("seed .part");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Resumable),
        "precondition: the old .fd without validators resumes, got {:?}",
        ready.outcome
    );
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    let mut started = false;
    while let Some(event) = next_event(&rx).await {
        if matches!(event, Event::Start { .. }) {
            started = true;
            break;
        }
    }
    assert!(started, "the Auto resume must reach Start");
    ctx.cancel();
    while next_event(&rx).await.is_some() {}
    assert_eq!(handle.await, TerminationReason::Cancelled);

    let stored = Record::load(&fd)
        .await
        .expect("the .fd survives the cancel");
    assert_eq!(
        stored.etag.as_deref(),
        Some("v1"),
        "the Auto resume must persist the validator the old .fd lacked"
    );
    assert_eq!(
        stored.last_modified, expected_lm,
        "the Auto resume must persist the Last-Modified the old .fd lacked"
    );
    assert_eq!(stored.size, info.size);
    assert_eq!(stored.progress().to_vec(), vec![0..PARTIAL]);
}

/// A `.fd` remembers where its download was heading: resuming under the crate
/// defaults must land the file under the recorded `filename`, not under the name
/// the freshly probed URL would suggest.
#[tokio::test(flavor = "multi_thread")]
async fn resume_takes_the_filename_from_the_fd() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("resume_recorded_name");
    let (_, info) = probe(&url, &dir).await;

    // The pair keeps its own `<stem>.fd`/`<stem>.part` names; only the finished
    // file is called `custom.mkv`.
    let fd = dir.join("out.bin").with_added_extension("fd");
    let tmp = fd.with_extension("part");
    let recorded = PartialConfig {
        save_dir: Some(dir.clone()),
        filename: Some("custom.mkv".to_string()),
        parse_filename: Some(false),
        ..PartialConfig::default()
    };
    let mut record = Record::new(Url::parse(&url).unwrap(), recorded);
    record.size = info.size;
    record.etag = info.file_id.etag.clone();
    record.last_modified = info.file_id.last_modified.clone();
    let progress = payload.len() as u64 / 2;
    record.set_progress(vec![0..progress]);
    record.store(&fd).await.expect("seed .fd");
    std::fs::write(&tmp, &payload[..progress as usize]).expect("seed .part");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(
        Url::parse(&url).unwrap(),
        fd.clone(),
        PartialConfig::default(),
    )
    .build(&tx)
    .await
    .expect("resuming with the crate defaults must resolve a path");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Resumable),
        "the seeded identity and progress must be resumable, got {:?}",
        ready.outcome
    );
    assert_eq!(
        ready.final_path.file_name().and_then(|n| n.to_str()),
        Some("custom.mkv"),
        "the recorded filename decides the output name: {:?}",
        ready.final_path
    );

    let handle = ready.start(StartMode::Auto, tx, &ctx);
    while rx.recv().await.is_ok() {}
    assert_eq!(handle.await, TerminationReason::Completed);

    assert_eq!(std::fs::read(dir.join("custom.mkv")).unwrap(), payload);
    assert!(
        !fd.exists(),
        "the .fd must be removed after a completed resume"
    );
}

/// `save_dir` is a new-download setting: a pinned `.fd` keeps its pair where it
/// is instead of relocating the output to whatever the caller configured.
#[tokio::test(flavor = "multi_thread")]
async fn resume_ignores_a_conflicting_save_dir() {
    let payload = vec![0x2Bu8; 2048];
    let (_server, url) = start_server(payload, "v1", true).await;
    let pair_dir = temp_dir("resume_pair");
    let other_dir = temp_dir("resume_other");
    let fd = pair_dir.join("out.bin").with_added_extension("fd");
    let recorded = PartialConfig {
        save_dir: Some(pair_dir.clone()),
        filename: Some("out.bin".to_string()),
        parse_filename: Some(false),
        ..PartialConfig::default()
    };
    Record::new(Url::parse(&url).unwrap(), recorded)
        .store(&fd)
        .await
        .expect("write the .fd");

    let (tx, _rx) = create_channel();
    let ready = State::at_path(
        Url::parse(&url).unwrap(),
        fd.clone(),
        make_config(&other_dir),
    )
    .build(&tx)
    .await
    .expect("build");

    let canon = |p: &Path| std::fs::canonicalize(p).expect("canonicalize");
    assert_eq!(
        canon(ready.final_path.parent().unwrap()),
        canon(fd.parent().unwrap()),
        "the pair decides the directory, not save_dir: {}",
        ready.final_path.display()
    );
    assert!(
        std::fs::read_dir(&other_dir)
            .expect("read dir")
            .next()
            .is_none(),
        "nothing is planned inside the caller's unrelated save_dir"
    );
}

/// A new download has no pair to inherit a directory from, so an empty
/// `save_dir` is reported as such instead of failing to canonicalize "".
#[tokio::test(flavor = "multi_thread")]
async fn a_new_download_without_save_dir_says_so() {
    let (_server, url) = start_server(vec![1u8; 64], "v1", true).await;
    let (tx, _rx) = create_channel();
    let Err(err) = State::new(Url::parse(&url).unwrap(), PartialConfig::default())
        .build(&tx)
        .await
    else {
        panic!("a new download without save_dir must not resolve a path");
    };
    assert!(
        matches!(err, fast_down_api::PlanError::MissingSaveDir),
        "the failure names the missing setting: {err}"
    );
    assert!(
        err.to_string().contains("save_dir"),
        "the message names the missing setting: {err}"
    );
}

/// A policy that refuses a missing state file must say *which* `.fd` it looked
/// for before ending `Failed`: a `Fresh` outcome used to emit no `ResumeError`
/// at all, leaving only `Terminated(Failed)`.
///
/// The `Resume` preset deliberately falls back for `no_state` (see
/// [`StartPolicy::resume`]: "nothing safe to continue" is not a mismatch), so
/// the reachable way to demand a refusal is the per-dimension policy below.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_state_failure_names_the_probed_fd() {
    use fast_down_api::{Recovery, StartPolicy};

    let (_server, url) = start_server(vec![0x42u8; 128], "v1", true).await;
    let dir = temp_dir("resume_no_state");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Fresh));
    // The `.fd` the probe would have continued from, though it is absent.
    let expected = ready.final_path.with_added_extension("fd");
    assert!(!expected.exists(), "precondition: no state file exists");

    let policy = StartPolicy {
        no_state: Recovery::Fail,
        ..StartMode::Resume.into()
    };
    let handle = ready.start(policy, tx, &ctx);

    let mut events = Vec::new();
    while let Some(event) = next_event(&rx).await {
        let done = matches!(event, Event::Terminated(_));
        events.push(event);
        if done {
            break;
        }
    }
    assert_eq!(handle.await, TerminationReason::Failed);

    let error_at = events
        .iter()
        .position(|event| {
            matches!(event, Event::ResumeError(StateError::NotFound(path)) if path == &expected)
        })
        .unwrap_or_else(|| {
            panic!("expected ResumeError(NotFound({expected:?})) before Terminated, got {events:?}")
        });
    let terminated_at = events
        .iter()
        .position(|event| matches!(event, Event::Terminated(TerminationReason::Failed)))
        .expect("the run must end Failed");
    assert!(
        error_at < terminated_at,
        "the refusal must be reported before the terminal event, got {events:?}"
    );
}

/// The `Resume` preset keeps its documented fallback for a missing `.fd`:
/// "nothing safe to continue" is not a mismatch, so it downloads the whole
/// file. Pinned here next to the refusal above so the two behaviors cannot
/// drift into each other.
#[tokio::test(flavor = "multi_thread")]
async fn resume_mode_without_state_falls_back_to_a_full_download() {
    let payload: Vec<u8> = (0..256usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("resume_no_state_fallback");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(matches!(&ready.outcome, ResumeOutcome::Fresh));
    let final_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Resume, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), payload);
}

/// A pinned state file whose name already ends in `.part` derives itself as its
/// own `.part`, so a run would write the download over its own state: `build`
/// must refuse the plan instead of resolving it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fd_path_that_is_its_own_part_is_refused() {
    let (_server, url) = start_server(vec![1u8; 64], "v1", true).await;
    let dir = temp_dir("bad_fd_part");
    let fd = dir.join("out.part");

    let (tx, _rx) = create_channel();
    let err = State::at_path(Url::parse(&url).unwrap(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect_err("a .fd that is also its own .part must not resolve");
    assert!(
        matches!(&err, PlanError::BadStatePath(path) if path == &fd),
        "expected PlanError::BadStatePath({fd:?}), got {err:?}"
    );
    assert!(
        err.to_string().contains("out.part"),
        "the failure must name the colliding path, got: {err}"
    );
}

/// A `filename` equal to the `.fd`'s file name makes the output *be* the state
/// file, so `finalize`'s rename would replace the `.fd` with the finished file:
/// `build` must refuse the plan instead of resolving it.
#[tokio::test(flavor = "multi_thread")]
async fn a_filename_equal_to_the_fd_name_is_refused() {
    let (_server, url) = start_server(vec![1u8; 64], "v1", true).await;
    let dir = temp_dir("bad_fd_output");
    // Canonicalize before deriving anything: `gen_path` canonicalizes the
    // `save_dir` itself, and comparing a plain spelling with its verbatim
    // (`\\?\`) twin is exactly the case the check must see through.
    let canonical = std::fs::canonicalize(&dir).expect("canonicalize temp dir");
    let fd = canonical.join("state.fd");
    let mut cfg = make_config(&dir);
    cfg.filename = Some("state.fd".to_string());
    cfg.parse_filename = Some(false);

    let (tx, _rx) = create_channel();
    let err = State::at_path(Url::parse(&url).unwrap(), fd.clone(), cfg)
        .build(&tx)
        .await
        .expect_err("an output named like the .fd must not resolve");
    assert!(
        matches!(&err, PlanError::BadStatePath(path) if path == &fd),
        "expected PlanError::BadStatePath({fd:?}), got {err:?}"
    );
}

/// A caller `filename` equal to the pinned `.fd`'s name does not by itself make
/// the output the state file: the record's own name wins, so the plan resolves a
/// different output and must not be refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_record_name_overrides_a_colliding_caller_filename() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", true).await;
    let dir = temp_dir("record_name_collision");
    let (_base, info) = probe(&url, &dir).await;
    let progress = payload.len() as u64 / 2;
    // Canonicalize: `gen_path` canonicalizes the save dir, and the collision
    // check must compare like spellings.
    let canonical = std::fs::canonicalize(&dir).expect("canonicalize temp dir");
    let fd = canonical.join("state.fd");
    let part = fd.with_extension("part");

    let mut record = Record::new(
        Url::parse(&url).unwrap(),
        PartialConfig {
            filename: Some("video.mp4".to_string()),
            parse_filename: Some(false),
            ..make_config(&dir)
        },
    );
    record.size = info.size;
    record.last_modified = info.file_id.last_modified.clone();
    record.etag = Some("v1".into());
    record.set_progress(vec![0..progress]);
    record.store(&fd).await.expect("seed .fd");
    tokio::fs::write(&part, &payload[..progress as usize])
        .await
        .expect("seed .part");

    // The caller says "save it as the state file"; the record says otherwise.
    let mut cfg = make_config(&dir);
    cfg.filename = Some("state.fd".to_string());
    cfg.parse_filename = Some(false);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd.clone(), cfg)
        .build(&tx)
        .await
        .expect("the record's name must win over the caller's colliding one");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Resumable),
        "precondition: the seeded pair resumes, got {:?}",
        ready.outcome
    );
    assert!(
        ready.final_path.ends_with("video.mp4"),
        "the record's name decides the output, got {:?}",
        ready.final_path
    );
    let out_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(std::fs::read(&out_path).unwrap(), payload);
}

/// A `filename` equal to the `.part`'s name makes `finalize` rename the partial
/// file onto itself, so the run ends with no output at all. The colliding name
/// is known before the probe, so the refusal must not cost a round trip.
#[tokio::test(flavor = "multi_thread")]
async fn a_filename_equal_to_the_part_name_is_refused_before_the_probe() {
    // Nothing listens on port 1: reaching the network would surface as a
    // prefetch error instead of the path error this must report.
    let url = Url::parse("http://127.0.0.1:1/file.bin").unwrap();
    let dir = temp_dir("bad_part_output");
    let canonical = std::fs::canonicalize(&dir).expect("canonicalize temp dir");
    let fd = canonical.join("out.fd");
    let mut cfg = make_config(&dir);
    cfg.filename = Some("out.part".to_string());
    cfg.parse_filename = Some(false);

    let (tx, _rx) = create_channel();
    let err = State::at_path(url, fd.clone(), cfg)
        .build(&tx)
        .await
        .expect_err("an output named like the .part must not resolve");
    assert!(
        matches!(&err, PlanError::BadStatePath(path) if path == &fd),
        "expected PlanError::BadStatePath({fd:?}), got {err:?}"
    );
}

/// A range probe that never gets an answer says nothing about the server, so the
/// state may still be resumable. Planning reports that as its own mismatch, and
/// the default policy refuses without touching the `.fd`: replacing it on a
/// guess is what the probe's third state exists to prevent.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_range_probe_is_a_mismatch_not_a_fresh_start() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server_failing_probe(payload.clone(), "v1").await;
    let dir = temp_dir("probe_unknown");
    let (final_path, info) = probe(&url, &dir).await;
    assert_eq!(
        info.range_probe,
        fast_down::RangeProbe::Unknown,
        "precondition: every probe attempt failed"
    );
    assert!(
        !info.fast_download,
        "an unknown probe may only plan a single stream"
    );

    let progress = payload.len() as u64 / 2;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, progress).await;
    let before = std::fs::read(&fd).expect("read seeded .fd");

    let (tx, rx) = create_channel();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect("an unanswered probe must still resolve a plan");
    assert!(
        matches!(
            &ready.outcome,
            ResumeOutcome::Mismatch(StateError::RangeProbeUnknown)
        ),
        "an unanswered probe must surface as its own mismatch, got {:?}",
        ready.outcome
    );

    let ctx = Ctx::new();
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(
        drain.await.unwrap(),
        TerminationReason::Failed,
        "the default policy must refuse rather than replace a resumable state"
    );
    assert_eq!(
        std::fs::read(&fd).expect("read .fd after the refused start"),
        before,
        "the .fd must be byte-for-byte unchanged"
    );
}

/// The same unanswered probe, with no `.part` to continue from: there is nothing
/// to protect, so the state falls back to a fresh whole-file download over the
/// same location instead of refusing every start of the same `.fd`.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_probe_without_a_part_still_downloads() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server_failing_probe(payload.clone(), "v1").await;
    let dir = temp_dir("probe_unknown_no_part");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, 1024).await;
    tokio::fs::remove_file(fd.with_extension("part"))
        .await
        .expect("drop the .part");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Fresh),
        "nothing to continue must not be refused for an unanswered probe, got {:?}",
        ready.outcome
    );
    assert_eq!(
        ready.fd_path.as_deref(),
        Some(fd.as_path()),
        "the known `.fd` keeps its location"
    );

    let out_path = ready.final_path.clone();
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(
        tokio::fs::read(&out_path).await.expect("read final file"),
        payload,
        "the whole file must come from the remote"
    );
    assert!(!fd.exists(), "a completed run removes its state");
}

/// The same unanswered probe, with a policy that says "download anyway": the
/// whole file arrives as a single stream and the recorded progress is replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_unknown_policy_can_still_download_single_stream() {
    use fast_down_api::{Recovery, StartPolicy};

    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server_failing_probe(payload.clone(), "v1").await;
    let dir = temp_dir("probe_unknown_fresh");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, 1024).await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    let policy = StartPolicy {
        probe_unknown: Recovery::Fresh,
        ..StartPolicy::auto()
    };
    let out_path = ready.final_path.clone();
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(policy, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(
        tokio::fs::read(&out_path).await.expect("read final file"),
        payload,
        "the whole file must come from the remote"
    );
    assert!(
        !fd.exists(),
        "a completed run must remove the state it replaced"
    );
}

/// `StartMode::Forced` keeps the "try anyway" spirit for a mismatched identity,
/// but an unanswered range probe is not something it can force: the plan stays on
/// the single-stream path, which starts from byte zero. So the preset re-downloads
/// the whole file instead of announcing a resume it cannot perform, and the run
/// completes with the right bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_policy_redownloads_when_the_probe_is_unknown() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server_failing_probe(payload.clone(), "v1").await;
    let dir = temp_dir("probe_unknown_forced");
    let (final_path, info) = probe(&url, &dir).await;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, 1024).await;

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd.clone(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    let out_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Forced, tx, &ctx);
    assert_eq!(
        drain.await.unwrap(),
        TerminationReason::Completed,
        "the forced run must complete, not refuse, when the probe is unanswered"
    );
    assert_eq!(
        tokio::fs::read(&out_path).await.expect("read final file"),
        payload,
        "the fallback must produce the right bytes"
    );
    assert!(!fd.exists(), "a completed run removes its state");
}

/// With no recorded state there is nothing to protect, so an unanswered probe
/// simply keeps the run single-stream.
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_range_probe_still_downloads_without_state() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server_failing_probe(payload.clone(), "v1").await;
    let dir = temp_dir("probe_unknown_nostate");

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), make_config(&dir))
        .build(&tx)
        .await
        .expect("build");
    assert!(
        matches!(&ready.outcome, ResumeOutcome::Fresh),
        "nothing to resume means a fresh plan, got {:?}",
        ready.outcome
    );
    let out_path = ready.final_path.clone();
    let drain = tokio::spawn(run_to_end(rx));
    let _handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(
        tokio::fs::read(&out_path).await.expect("read final file"),
        payload
    );
}

/// A probe answered with an ordinary `200` and no `Content-Range` is the server
/// saying it does not serve ranges. Unlike an unanswered probe, that is a
/// definite answer, so an existing `.fd` is a `NotResumable` mismatch.
#[tokio::test(flavor = "multi_thread")]
async fn a_definite_no_ranges_answer_reports_not_resumable() {
    let payload: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
    let (_server, url) = start_server(payload.clone(), "v1", false).await;
    let dir = temp_dir("probe_unsupported");
    let (final_path, info) = probe(&url, &dir).await;
    assert_eq!(
        info.range_probe,
        fast_down::RangeProbe::Unsupported,
        "precondition: the server answered without Content-Range"
    );

    let progress = payload.len() as u64 / 2;
    let fd = seed_partial(&url, &dir, &final_path, &info, "v1", &payload, progress).await;

    let (tx, _rx) = create_channel();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd, make_config(&dir))
        .build(&tx)
        .await
        .expect("a definite answer must resolve the plan");
    match ready.outcome {
        ResumeOutcome::Mismatch(StateError::NotResumable) => {}
        other => panic!("expected Mismatch(NotResumable), got {other:?}"),
    }
}

/// A server whose responses set a session cookie and whose *ranged* responses
/// require it back, so probe traffic and download traffic are split the way a
/// real session splits them.
async fn start_server_with_session(
    body: Vec<u8>,
    etag: &str,
    session: &'static str,
) -> (TestServer, String) {
    let server = TestServer {
        data: Arc::new(RwLock::new(FileData {
            body,
            etag: etag.to_string(),
            last_modified: "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
            supports_range: true,
            throttle: None,
            stall: false,
            session: Some(session),
            fail_ranges: false,
            reject_ranges_416: false,
            empty_status: None,
        })),
        ranged_requests: Arc::new(AtomicU64::new(0)),
        missing_session_requests: Arc::new(AtomicU64::new(0)),
    };
    let url = server.serve().await;
    (server, url)
}

/// The cookie the probe earns has to reach the range requests the run issues
/// afterwards. They are served by clients built later, in the pipeline, so this
/// only holds when the probe and the run share one store.
#[tokio::test(flavor = "multi_thread")]
async fn a_cookie_set_by_the_probe_reaches_the_range_requests() {
    let size = FILE_SIZE;
    let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let (server, url) = start_server_with_session(payload.clone(), "v1", "s3ss10n").await;
    let dir = temp_dir("cookie_session");
    let half = size / 2;

    // Seed half the file so the run asks for a sub-range. A fresh download would
    // be served entirely from the prefetch response and never issue a range
    // request, which would hide the cookie path altogether.
    let fd = dir.join("out.bin").with_added_extension("fd");
    let mut part = vec![0u8; size];
    part[..half].copy_from_slice(&payload[..half]);
    std::fs::write(dir.join("out.bin").with_added_extension("part"), &part).expect("seed .part");
    let mut record = Record::new(Url::parse(&url).unwrap(), make_config(&dir));
    record.size = size as u64;
    record.etag = Some(std::sync::Arc::from("v1"));
    record.last_modified = Some(std::sync::Arc::from("Wed, 21 Oct 2026 07:28:00 GMT"));
    record.set_progress(vec![0..half as u64]);
    record.store(&fd).await.expect("write the .fd");

    let mut config = make_config(&dir);
    config.cookie_store = Some(true);
    config.min_chunk_size = Some(64 * 1024);
    // Keep the negative case short: without a shared store every range request
    // is a 403 and the run would otherwise sit out the default stall window.
    config.stall_timeout = Some(Duration::from_secs(5));

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd, config)
        .build(&tx)
        .await
        .expect("build");
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    while rx.recv().await.is_ok() {}

    assert!(
        server.ranged_requests() > 1,
        "the run issued {} ranged requests, so it never exercised the cookie",
        server.ranged_requests()
    );
    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(std::fs::read(dir.join("out.bin")).unwrap(), payload);
}

/// A chunked response (no `Content-Length`) with a body delivered in several
/// chunks has `info.size == 0`. When the engine ends on its own after reading the
/// body to EOF, the run is complete and must be finalized/renamed rather than
/// reported as `Incomplete`.
#[tokio::test(flavor = "multi_thread")]
async fn chunked_download_without_content_length_completes() {
    const CHUNK: usize = 16 * 1024;
    let payload: Arc<Vec<u8>> =
        Arc::new((0..CHUNK * 4).map(|i| (i % 251) as u8).collect::<Vec<u8>>());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let served = Arc::clone(&payload);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("accept");
            let payload = Arc::clone(&served);
            tokio::spawn(async move {
                let service = service_fn(move |_req: Request<Incoming>| {
                    let payload = Arc::clone(&payload);
                    async move {
                        let stream = futures::stream::unfold(
                            (0usize, payload),
                            |(pos, payload)| async move {
                                if pos >= payload.len() {
                                    return None;
                                }
                                let end = (pos + CHUNK).min(payload.len());
                                Some((
                                    Ok::<_, Infallible>(hyper::body::Frame::data(
                                        Bytes::copy_from_slice(&payload[pos..end]),
                                    )),
                                    (end, payload),
                                ))
                            },
                        );
                        let body = BodyExt::boxed(http_body_util::StreamBody::new(stream));
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(ETAG, "chunked-etag")
                                .header(LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                                .body(body)
                                .expect("chunked 200"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    let dir = temp_dir("chunked_unknown_size");
    let mut config = make_config(&dir);
    // Flush every chunk so the record accumulates progress before the session
    // ends, which is the case the old unknown-size completeness check misread.
    config.cache_high_watermark = Some(1);
    config.cache_low_watermark = Some(0);
    config.write_buffer_size = Some(1);

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(
        Url::parse(&format!("http://{addr}/chunked")).unwrap(),
        config,
    )
    .build(&tx)
    .await
    .expect("build chunked download");
    assert_eq!(ready.info.size, 0, "no Content-Length is declared");
    assert!(
        !ready.info.fast_download,
        "a server without usable ranges stays on the single-stream path"
    );
    let final_path = ready.final_path.clone();

    let drain = tokio::spawn(run_to_end(rx));
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    assert_eq!(drain.await.unwrap(), TerminationReason::Completed);
    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(std::fs::read(&final_path).unwrap(), *payload);
    assert!(
        !final_path.with_added_extension("fd").exists(),
        "a completed unknown-size download removes its .fd after the rename"
    );
}

/// The unpinned probe runs with the caller's configuration (cookies disabled
/// here), but the existing `.fd` it finds enables `cookie_store`. The prefetch
/// response's `Set-Cookie` must seed the enabled download store so the resumed
/// range requests carry the session cookie.
#[tokio::test(flavor = "multi_thread")]
async fn unpinned_resume_keeps_the_prefetch_session_cookie() {
    let size = FILE_SIZE;
    let half = size / 2;
    let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let (server, url) = start_server_with_session(payload.clone(), "v1", "unpinned").await;
    let dir = temp_dir("cookie_unpinned");

    let fd = dir.join("out.bin").with_added_extension("fd");
    let part = dir.join("out.bin").with_added_extension("part");
    std::fs::write(&part, &payload[..half]).expect("seed .part");
    let mut record = Record::new(
        Url::parse(&url).unwrap(),
        PartialConfig {
            cookie_store: Some(true),
            ..make_config(&dir)
        },
    );
    record.size = size as u64;
    record.etag = Some(std::sync::Arc::from("v1"));
    record.last_modified = Some(std::sync::Arc::from("Wed, 21 Oct 2026 07:28:00 GMT"));
    record.set_progress(vec![0..half as u64]);
    record.store(&fd).await.expect("write the .fd");

    let mut config = make_config(&dir);
    assert_eq!(
        config.cookie_store, None,
        "the caller keeps cookies disabled; only the recorded .fd enables them"
    );
    config.min_chunk_size = Some(64 * 1024);
    config.stall_timeout = Some(Duration::from_secs(5));

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&url).unwrap(), config)
        .build(&tx)
        .await
        .expect("build unpinned resume");
    assert!(
        matches!(ready.outcome, ResumeOutcome::Resumable),
        "the seeded .fd is found and resumed, got {:?}",
        ready.outcome
    );
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    while rx.recv().await.is_ok() {}

    assert_eq!(
        server.missing_session_requests(),
        0,
        "the resumed ranged requests must carry the cookie the prefetch response set"
    );
    assert!(
        server.ranged_requests() > 1,
        "the run issued {} ranged requests, so it never exercised the cookie",
        server.ranged_requests()
    );
    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(std::fs::read(dir.join("out.bin")).unwrap(), payload);
}

/// An old `.fd` with `cookie_store = true` falls back to a fresh download whose
/// final configuration has cookies disabled. The prefetch (run with the
/// recorded cookie setting because the `.fd` is pinned) may have earned a
/// cookie, but the fresh run's client must not send it.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn fresh_start_disables_the_recorded_cookie_store() {
    use std::sync::atomic::AtomicU64 as Counter;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let size = FILE_SIZE;
    let half = size / 2;
    let payload: Arc<Vec<u8>> = Arc::new((0..size).map(|i| (i % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let missing_cookie = Arc::new(Counter::new(0));
    let served = Arc::clone(&payload);
    let missing_for_server = Arc::clone(&missing_cookie);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let payload = Arc::clone(&served);
            let missing = Arc::clone(&missing_for_server);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let mut lines = head.split("\r\n");
                let request_line = lines.next().unwrap_or_default();
                if !request_line.starts_with("GET ") {
                    return;
                }
                let total = payload.len();
                let mut range_header = None;
                let mut has_cookie = false;
                for line in lines {
                    let Some((name, value)) = line.split_once(':') else {
                        continue;
                    };
                    let name = name.trim().to_ascii_lowercase();
                    let value = value.trim();
                    if name == "range" {
                        range_header = Some(value.to_string());
                    } else if name == "cookie"
                        && value
                            .split(';')
                            .any(|part| part.trim() == "session=fallback")
                    {
                        has_cookie = true;
                    }
                }
                if let Some(header) = range_header {
                    let parsed = header
                        .trim()
                        .strip_prefix("bytes=")
                        .and_then(|spec| {
                            let (start, end) = spec.split_once('-')?;
                            let start: usize = start.trim().parse().ok()?;
                            let end: usize = if end.trim().is_empty() {
                                total
                            } else {
                                end.trim().parse::<usize>().ok()?.saturating_add(1)
                            };
                            let end = end.min(total);
                            (start < end).then_some((start, end))
                        })
                        .unwrap_or((0, total));
                    if parsed != (0, 1) && !has_cookie {
                        missing.fetch_add(1, Ordering::Relaxed);
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let (start, end) = parsed;
                    let body = &payload[start..end];
                    let response_head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nETag: v1\r\nLast-Modified: Wed, 21 Oct 2026 07:28:00 GMT\r\nSet-Cookie: session=fallback\r\nConnection: close\r\n\r\n",
                        end - 1,
                        body.len()
                    );
                    let _ = stream.write_all(response_head.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                    return;
                }
                // Metadata: the headers are valid and declare the full size, but
                // the body stops after a prefix. Prefetch only needs the head;
                // the fresh download reuses this response, hits the short body,
                // and retries with a real ranged request.
                let response_head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: v1\r\nLast-Modified: Wed, 21 Oct 2026 07:28:00 GMT\r\nSet-Cookie: session=fallback\r\nConnection: close\r\n\r\n"
                );

                let _ = stream.write_all(response_head.as_bytes()).await;
                let _ = stream.write_all(&payload[..1024]).await;
            });
        }
    });

    let dir = temp_dir("cookie_fresh_fallback");
    let url = format!("http://{addr}/out.bin");
    let fd = dir.join("out.bin").with_added_extension("fd");
    let part = dir.join("out.bin").with_added_extension("part");
    let mut seeded = vec![0u8; size];
    seeded[..half].copy_from_slice(&payload[..half]);
    std::fs::write(&part, &seeded).expect("seed .part");
    let mut record = Record::new(
        Url::parse(&url).unwrap(),
        PartialConfig {
            cookie_store: Some(true),
            ..make_config(&dir)
        },
    );
    record.size = size as u64;
    record.etag = Some(std::sync::Arc::from("v1"));
    record.last_modified = Some(std::sync::Arc::from("Wed, 21 Oct 2026 07:28:00 GMT"));
    record.set_progress(vec![0..half as u64]);
    record.store(&fd).await.expect("write the .fd");

    let mut config = make_config(&dir);
    config.min_chunk_size = Some(64 * 1024);
    config.retry_gap = Some(Duration::from_millis(10));
    config.stall_timeout = Some(Duration::from_secs(2));

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::at_path(Url::parse(&url).unwrap(), fd, config)
        .build(&tx)
        .await
        .expect("build pinned plan");
    assert!(
        matches!(ready.outcome, ResumeOutcome::Resumable),
        "precondition: the seeded pair is resumable, got {:?}",
        ready.outcome
    );
    let handle = ready.start(StartMode::Fresh, tx, &ctx);
    let mut start_cookie_store = None;
    while let Ok(event) = rx.recv().await {
        if let Event::Start { parsed_config, .. } = event {
            start_cookie_store = parsed_config.cookie_store;
        }
    }

    assert!(
        missing_cookie.load(Ordering::Relaxed) > 0,
        "the fresh download client must not send the recorded session cookie"
    );
    assert_ne!(
        start_cookie_store,
        Some(true),
        "Event::Start must agree that cookies are disabled for the fresh run"
    );
    assert_ne!(
        handle.await,
        TerminationReason::Completed,
        "the server refuses the cookie-less ranged requests, so the fresh run cannot complete"
    );
}

/// An unpinned resume whose caller leaves `cookie_store` disabled while the
/// recorded `.fd` enables it: the probe temporarily uses an enabled jar so a
/// cookie set on an intermediate 302 is saved and replayed on the final
/// metadata request, the range probe, and the later range requests. The final
/// merged config keeps that jar, and the download completes.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn unpinned_resume_keeps_cookie_set_by_redirect_for_probe_and_download() {
    let size = FILE_SIZE;
    let half = size / 2;
    let payload: Arc<Vec<u8>> = Arc::new((0..size).map(|i| (i % 251) as u8).collect());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let missing_cookie = Arc::new(AtomicU64::new(0));
    let probe_with_cookie = Arc::new(AtomicU64::new(0));
    let download_with_cookie = Arc::new(AtomicU64::new(0));
    let served = Arc::clone(&payload);
    let missing_for_server = Arc::clone(&missing_cookie);
    let probe_for_server = Arc::clone(&probe_with_cookie);
    let download_for_server = Arc::clone(&download_with_cookie);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("accept");
            let payload = Arc::clone(&served);
            let missing = Arc::clone(&missing_for_server);
            let probe_ok = Arc::clone(&probe_for_server);
            let download_ok = Arc::clone(&download_for_server);
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let payload = Arc::clone(&payload);
                    let missing = Arc::clone(&missing);
                    let probe_ok = Arc::clone(&probe_ok);
                    let download_ok = Arc::clone(&download_ok);
                    async move {
                        let path = req.uri().path().to_string();
                        if path == "/entry" {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::FOUND)
                                    .header(LOCATION, "/file")
                                    .header(SET_COOKIE, "session=redirect; Path=/")
                                    .header(CONTENT_LENGTH, "0")
                                    .body(Full::new(Bytes::new()))
                                    .expect("302"),
                            );
                        }
                        let total = payload.len();
                        let has_cookie = req
                            .headers()
                            .get(COOKIE)
                            .and_then(|value| value.to_str().ok())
                            .is_some_and(|value| {
                                value
                                    .split(';')
                                    .any(|part| part.trim() == "session=redirect")
                            });
                        if let Some(range) = req
                            .headers()
                            .get(RANGE)
                            .and_then(|value| value.to_str().ok())
                        {
                            let parsed = parse_range(range, total).unwrap_or((0, total));
                            if !has_cookie {
                                missing.fetch_add(1, Ordering::Relaxed);
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::FORBIDDEN)
                                        .header(CONTENT_LENGTH, "0")
                                        .body(Full::new(Bytes::new()))
                                        .expect("403"),
                                );
                            }
                            if parsed == (0, 1) {
                                probe_ok.fetch_add(1, Ordering::Relaxed);
                            } else {
                                download_ok.fetch_add(1, Ordering::Relaxed);
                            }
                            let (start, end) = parsed;
                            let body = &payload[start..end];
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header(
                                        CONTENT_RANGE,
                                        format!("bytes {start}-{}/{total}", end - 1),
                                    )
                                    .header(ACCEPT_RANGES, "bytes")
                                    .header(CONTENT_LENGTH, body.len().to_string())
                                    .header(ETAG, "v1")
                                    .header(LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                                    .body(Full::new(Bytes::from(body.to_vec())))
                                    .expect("206"),
                            );
                        }
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_LENGTH, total.to_string())
                                .header(ETAG, "v1")
                                .header(LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                                .body(Full::new(Bytes::from(payload.as_ref().clone())))
                                .expect("200"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });

    let dir = temp_dir("cookie_redirect_unpinned");
    let entry_url = format!("http://{addr}/entry");
    let fd = dir.join("out.bin").with_added_extension("fd");
    let part = dir.join("out.bin").with_added_extension("part");
    std::fs::write(&part, &payload[..half]).expect("seed .part");
    let mut record = Record::new(
        Url::parse(&entry_url).unwrap(),
        PartialConfig {
            cookie_store: Some(true),
            ..make_config(&dir)
        },
    );
    record.size = size as u64;
    record.etag = Some(std::sync::Arc::from("v1"));
    record.last_modified = Some(std::sync::Arc::from("Wed, 21 Oct 2026 07:28:00 GMT"));
    record.set_progress(vec![0..half as u64]);
    record.store(&fd).await.expect("write the .fd");

    let mut config = make_config(&dir);
    assert_eq!(
        config.cookie_store, None,
        "the caller leaves cookies unset (disabled by default); only the recorded .fd enables them"
    );
    config.min_chunk_size = Some(64 * 1024);
    config.stall_timeout = Some(Duration::from_secs(5));
    config.retry_gap = Some(Duration::from_millis(10));

    let (tx, rx) = create_channel();
    let ctx = Ctx::new();
    let ready = State::new(Url::parse(&entry_url).unwrap(), config)
        .build(&tx)
        .await
        .expect("build unpinned resume");
    assert!(
        matches!(ready.outcome, ResumeOutcome::Resumable),
        "the seeded .fd is found and resumed, got {:?}",
        ready.outcome
    );
    assert!(
        probe_with_cookie.load(Ordering::Relaxed) >= 1,
        "the range probe must carry the cookie saved from the 302 response"
    );
    let handle = ready.start(StartMode::Auto, tx, &ctx);
    while rx.recv().await.is_ok() {}

    assert_eq!(
        missing_cookie.load(Ordering::Relaxed),
        0,
        "every ranged request (probe and download) must carry the redirect cookie"
    );
    assert!(
        download_with_cookie.load(Ordering::Relaxed) >= 1,
        "the resumed download must issue ranged requests carrying the cookie"
    );
    assert_eq!(handle.await, TerminationReason::Completed);
    assert_eq!(std::fs::read(dir.join("out.bin")).unwrap(), *payload);
}

/// Counts of requests to a test server's `/file` endpoint, split by whether
/// they carried the configured custom `Host` header.
struct HostCapture {
    old_host: AtomicU64,
    other_host: AtomicU64,
    download_ranges: AtomicU64,
}

/// A local ranged file server. `/entry` answers with the configured redirect
/// location; `/file` records the `Host` header of every request and serves the
/// payload. Metadata is a plain `200`, ranged requests are `206`.
async fn spawn_host_file_server(
    payload: Arc<Vec<u8>>,
    redirect_location: Option<String>,
) -> (std::net::SocketAddr, Arc<HostCapture>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let capture = Arc::new(HostCapture {
        old_host: AtomicU64::new(0),
        other_host: AtomicU64::new(0),
        download_ranges: AtomicU64::new(0),
    });
    let served_payload = Arc::clone(&payload);
    let served_capture = Arc::clone(&capture);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.expect("accept");
            let payload = Arc::clone(&served_payload);
            let capture = Arc::clone(&served_capture);
            let redirect_location = redirect_location.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let payload = Arc::clone(&payload);
                    let capture = Arc::clone(&capture);
                    let redirect_location = redirect_location.clone();
                    async move {
                        if req.uri().path() == "/entry" {
                            let location = redirect_location.expect("entry redirect location");
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::FOUND)
                                    .header(LOCATION, location)
                                    .header(CONTENT_LENGTH, "0")
                                    .body(Full::new(Bytes::new()))
                                    .expect("302"),
                            );
                        }
                        if req
                            .headers()
                            .get("host")
                            .and_then(|value| value.to_str().ok())
                            == Some("virtual.example.com")
                        {
                            capture.old_host.fetch_add(1, Ordering::Relaxed);
                        } else {
                            capture.other_host.fetch_add(1, Ordering::Relaxed);
                        }
                        let total = payload.len();
                        let parsed = req
                            .headers()
                            .get(RANGE)
                            .and_then(|value| value.to_str().ok())
                            .and_then(|range| parse_range(range, total));
                        if let Some((start, end)) = parsed {
                            if (start, end) != (0, 1) {
                                capture.download_ranges.fetch_add(1, Ordering::Relaxed);
                            }
                            let body = &payload[start..end];
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header(
                                        CONTENT_RANGE,
                                        format!("bytes {start}-{}/{total}", end - 1),
                                    )
                                    .header(ACCEPT_RANGES, "bytes")
                                    .header(CONTENT_LENGTH, body.len().to_string())
                                    .header(ETAG, "v1")
                                    .header(LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                                    .body(Full::new(Bytes::from(body.to_vec())))
                                    .expect("206"),
                            );
                        }
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_LENGTH, total.to_string())
                                .header(ETAG, "v1")
                                .header(LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                                .body(Full::new(Bytes::from(payload.as_ref().clone())))
                                .expect("200"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, capture)
}

/// A configured custom `Host` belongs to the origin it was configured for. On
/// a same-origin redirect both the probe and the resumed download range
/// requests keep it; after a cross-origin redirect neither carries the old
/// virtual host to the target.
#[tokio::test(flavor = "multi_thread")]
async fn custom_host_follows_same_origin_and_is_dropped_across_origins_on_download() {
    let size = FILE_SIZE;
    let half = size / 2;
    let payload: Arc<Vec<u8>> = Arc::new((0..size).map(|i| (i % 251) as u8).collect());

    let (same_addr, same_stats) =
        spawn_host_file_server(Arc::clone(&payload), Some("/file".to_string())).await;
    let (target_addr, cross_stats) = spawn_host_file_server(Arc::clone(&payload), None).await;
    let (entry_addr, _entry_stats) = spawn_host_file_server(
        Arc::clone(&payload),
        Some(format!("http://{target_addr}/file")),
    )
    .await;

    for (name, addr, stats, expect_old_host) in [
        ("same-origin", same_addr, Arc::clone(&same_stats), true),
        ("cross-origin", entry_addr, Arc::clone(&cross_stats), false),
    ] {
        let dir = temp_dir(&format!("host_redirect_{name}"));
        let entry_url = format!("http://{addr}/entry");
        let fd = dir.join("out.bin").with_added_extension("fd");
        let part = dir.join("out.bin").with_added_extension("part");
        std::fs::write(&part, &payload[..half]).expect("seed .part");
        let mut record = Record::new(Url::parse(&entry_url).unwrap(), make_config(&dir));
        record.size = size as u64;
        record.etag = Some(std::sync::Arc::from("v1"));
        record.last_modified = Some(std::sync::Arc::from("Wed, 21 Oct 2026 07:28:00 GMT"));
        record.set_progress(vec![0..half as u64]);
        record.store(&fd).await.expect("write the .fd");

        let mut config = make_config(&dir);
        config.proxy = Some(fast_down_api::fast_down::Proxy::No);
        config.headers = Some(fast_down_api::Headers::from(
            std::collections::HashMap::from([(
                "Host".to_string(),
                "virtual.example.com".to_string(),
            )]),
        ));
        config.min_chunk_size = Some(64 * 1024);
        config.stall_timeout = Some(Duration::from_secs(5));
        config.retry_gap = Some(Duration::from_millis(10));

        let (tx, rx) = create_channel();
        let ctx = Ctx::new();
        let ready = State::new(Url::parse(&entry_url).unwrap(), config)
            .build(&tx)
            .await
            .unwrap_or_else(|error| panic!("{name}: build failed: {error:?}"));
        assert!(
            matches!(ready.outcome, ResumeOutcome::Resumable),
            "{name}: the seeded pair must resume, got {:?}",
            ready.outcome
        );
        let handle = ready.start(StartMode::Auto, tx, &ctx);
        while rx.recv().await.is_ok() {}
        assert_eq!(
            handle.await,
            TerminationReason::Completed,
            "{name}: download must complete"
        );
        assert_eq!(std::fs::read(dir.join("out.bin")).unwrap(), *payload);
        assert!(
            stats.download_ranges.load(Ordering::Relaxed) > 0,
            "{name}: the run must issue non-probe range requests to the final URL"
        );
        if expect_old_host {
            assert!(
                stats.old_host.load(Ordering::Relaxed) > 0,
                "same-origin final requests must keep the configured Host"
            );
            assert_eq!(
                stats.other_host.load(Ordering::Relaxed),
                0,
                "same-origin final requests must all carry the configured Host"
            );
        } else {
            assert_eq!(
                stats.old_host.load(Ordering::Relaxed),
                0,
                "the old Host must not be sent to the cross-origin download target"
            );
            assert!(
                stats.other_host.load(Ordering::Relaxed) > 0,
                "the cross-origin target should receive requests with its own Host"
            );
        }
    }
}
