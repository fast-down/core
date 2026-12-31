//! An HTTP implementation of the [`fast_pull::Puller`] trait.
//!
//! [`HttpPuller`] builds range requests through the generic [`crate::http::HttpClient`]
//! trait and streams the response body back as a [`fast_pull::PullStream`]. It
//! verifies the server's `ETag` / `Last-Modified` headers against the expected
//! [`crate::FileId`] so that a changed file is reported as [`crate::http::HttpError::MismatchedBody`]
//! rather than silently corrupting an incremental download, and it verifies the
//! `Content-Range` of every response: its first byte must be the offset that was
//! requested, a `Content-Range` whose complete length is shorter than the
//! request is reported as a changed resource, and a mid-file request answered
//! without one is refused — so a server that ignores `Range` cannot have its
//! whole-file body written at the requested offset.

use crate::http::{
    ContentRange, ContentRangeHeader, FileId, GetResponse, HttpClient, HttpError, HttpHeaders,
    HttpRequestBuilder, HttpResponse, content_encoding, declared_body_length,
    parse_content_range_header,
};
use crate::redact::redacted_url;
use async_stream::stream;
use fast_pull::{ProgressEntry, PullResult, PullStream, Puller};
use std::{fmt::Debug, future::poll_fn, sync::Arc, task::Poll, time::Duration};
use url::Url;

/// A [`Puller`] implementation that fetches data over HTTP.
///
/// Uses the generic [`HttpClient`] trait so it can work with any HTTP backend
/// (e.g. reqwest, custom clients). Supports range requests, file identity
/// checking, and reusing previously opened responses.
///
/// Every response must carry the resource's own bytes. `Accept-Encoding:
/// identity` is requested, but that only negotiates: a server may answer with a
/// coding anyway. A response whose visible `Content-Encoding` is not `identity`
/// is reported as [`HttpError::ContentEncoding`] instead of being streamed — the
/// engine writes bytes at the offsets it asked for, which a coded body does not
/// line up with. A backend that decodes the body also removes the header, so it
/// cannot be detected here; it must not decode.
pub struct HttpPuller<Client: HttpClient> {
    client: Client,
    url: Arc<Url>,
    file_id: FileId,
}
impl<C: HttpClient> Clone for HttpPuller<C> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            url: self.url.clone(),
            file_id: self.file_id.clone(),
        }
    }
}
impl<Client: HttpClient> HttpPuller<Client> {
    /// Create a new [`HttpPuller`].
    ///
    /// * `url` — the resource to download.
    /// * `client` — the HTTP client used to issue requests.
    /// * `file_id` — the expected [`crate::FileId`], compared against the
    ///   server's headers to detect a changed resource.
    pub const fn new(url: Arc<Url>, client: Client, file_id: FileId) -> Self {
        Self {
            client,
            url,
            file_id,
        }
    }

    /// Produce the response this pull streams: the prefetched one when it can
    /// serve the request, a freshly issued request otherwise.
    ///
    /// The prefetched whole-file response is reused whenever the requested range
    /// begins at offset 0. That covers both a whole-file request (`range ==
    /// None`) and a finite ranged slice (`Some(0..end)`): the prefetched body
    /// starts at 0, so it already contains the requested prefix. A slice with
    /// `start > 0` cannot be served from a response rooted at 0, so it issues
    /// its own ranged request and drops the prefetched value (the engine already
    /// decided this pull is the one allowed to consume it).
    ///
    /// The request is issued here, not inside the stream. The stream is lazy, so
    /// a request issued within it would not start until the first poll —
    /// `pull` would report success before a single byte was asked for, and a
    /// caller timing `pull` out would never see the wait. Awaiting here makes
    /// the request itself observable and cancellable.
    async fn obtain_response(
        &self,
        range: Option<&ProgressEntry>,
        prefetched: Option<GetResponse<Client>>,
    ) -> PullResult<GetResponse<Client>, HttpError<Client>> {
        let prefetched = if range.is_none_or(|r| r.start == 0) {
            prefetched
        } else {
            None
        };
        match prefetched {
            Some(resp) => Ok(resp),
            None => self
                .client
                .get((*self.url).clone(), range.cloned())
                .send()
                .await
                .map_err(|(e, retry)| (HttpError::Request(e), retry)),
        }
    }
}

impl<Client: HttpClient> Debug for HttpPuller<Client> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpPuller")
            // The URL is printed without userinfo or query: a presigned one
            // carries its credential there.
            .field("url", &redacted_url(&self.url))
            .field("file_id", &self.file_id)
            .field("client", &"...")
            .finish()
    }
}

/// Refuse a response whose body carries a content coding other than identity.
///
/// `Accept-Encoding: identity` only negotiates: a server may code the body
/// anyway, and `reqwest` decodes a coded body when its decompression features
/// are enabled. Decoded bytes are not the resource's bytes at the offsets the
/// caller is about to write, so the response is refused before any of it is
/// streamed. A backend that decodes the body also removes the header, so it
/// cannot be detected here; it must not decode.
fn reject_encoding<Client: HttpClient>(
    current: GetResponse<Client>,
) -> PullResult<GetResponse<Client>, HttpError<Client>> {
    let Some(encoding) = content_encoding(current.headers()) else {
        return Ok(current);
    };
    Err((
        HttpError::ContentEncoding {
            encoding,
            resp: current,
        },
        None,
    ))
}

/// Verify the response's file identity against the expected one.
///
/// The check runs on every response — the reused prefetched one and every
/// freshly requested one. A body that belongs to a different resource is
/// reported as [`HttpError::MismatchedBody`] rather than streamed: its bytes
/// would be written into a file that has changed underneath the download.
///
/// The identity the response reported is returned with it. A later refusal of
/// the same response (a resource declared shorter than the requested range)
/// reports that identity too, so the headers are read only here.
fn verify_identity<Client: HttpClient>(
    current: GetResponse<Client>,
    expected: &FileId,
) -> PullResult<(GetResponse<Client>, FileId), HttpError<Client>> {
    let reported = FileId::new(
        current.headers().get("etag").ok().as_deref(),
        current.headers().get("last-modified").ok().as_deref(),
    );
    if !expected.matches(&reported) {
        // Content changed underneath us. Surface it instead of streaming a body
        // that belongs to a different resource.
        return Err((HttpError::MismatchedBody(reported, current), None));
    }
    Ok((current, reported))
}

/// Read the response's `Content-Range` once and say what it proves.
///
/// A `Content-Range` is the only proof of where a body starts that reaches this
/// layer. It is parsed once because the offset, the declared span and the
/// complete length all come from the same value: re-reading it per check would
/// cost a second parse and let a hypothetical disagreement between calls pick
/// different answers for one response.
///
/// Every header field is read: a repeated `Content-Range` (or a non-empty value
/// that does not parse) is a protocol error and is refused rather than read as
/// "no header", which would let a request rooted at 0 accept a body of unknown
/// origin and write it at offset 0.
fn parse_content_range(headers: &impl HttpHeaders) -> ContentRangeHeader {
    parse_content_range_header(headers)
}

/// Refuse a response whose body does not start where the request asked.
///
/// A `206` states its offset in `Content-Range`, so any other offset means the
/// body belongs somewhere else and would be written at the wrong place. A `200`
/// without the header is fine only for a request rooted at byte 0: the server
/// ignored `Range` and sent the whole file, which starts there.
const fn reject_wrong_start<Client: HttpClient>(
    resp: GetResponse<Client>,
    requested_start: u64,
    answered_start: Option<u64>,
) -> Result<GetResponse<Client>, (HttpError<Client>, Option<Duration>)> {
    match answered_start {
        // The server echoed the start we asked for: the body begins there.
        Some(start) if start == requested_start => Ok(resp),
        // No `Content-Range` start is only acceptable for a request from byte 0;
        // a plain `200` carries none.
        None if requested_start == 0 => Ok(resp),
        // Anything else means the body does not start where we asked.
        _ => Err((
            HttpError::RangeIgnored {
                start: requested_start,
                resp,
            },
            None,
        )),
    }
}

/// Pin the body's start to the requested offset and compute the span this
/// attempt must cover, or report why the response cannot serve the range.
///
/// A `Content-Range` is the only proof of where a body starts that reaches this
/// layer. When the response carries one, it must name the offset that was asked
/// for — including 0, both for a whole-file pull and for a slice that starts
/// there: a server answering `bytes 50-…` to a request rooted at 0 is sending a
/// different span than the caller is about to write, and the engine would write
/// it at the requested offset. A response without the header is still fine for
/// a request rooted at 0: a `200` with the whole body legitimately starts
/// there. A mid-file request without it is the case the check exists for — the
/// server ignored `Range` and answered with the whole file. A header that
/// parsed but names no offset (`bytes */<size>`) proves nothing either, so it
/// is refused like an unparseable one.
///
/// A finite range also says how long the resource must be: `requested_end` is a
/// half-open byte *position*, and `resource_len` is the resource's total length,
/// so both are measured from the start of the file and are directly
/// comparable: `resource_len == requested_end` is exactly enough (byte
/// `requested_end` itself is not requested). A shorter resource has replaced the
/// file, so this range can never be delivered: it is reported as the changed
/// resource instead of letting the body stop short and surface as an endless
/// short-body `Irrecoverable` downstream.
///
/// The response's declared span does not shorten a finite range: a `206` that
/// announces only `bytes 0-49/200` for a `0..100` request still owes 100 bytes,
/// so stopping at 50 is a short read reported by [`complete_stream`] instead of
/// a clean end. The declared span is kept separately as `declared_len` so a body
/// that outgrows its own announcement is still reported as over-delivery.
///
/// The remaining bounds all come from the response's own declarations; their
/// meaning as a [`Span`] is documented there.
fn accept_span<Client: HttpClient>(
    current: GetResponse<Client>,
    range: Option<&ProgressEntry>,
    parsed: &ContentRangeHeader,
    reported: FileId,
) -> PullResult<(GetResponse<Client>, Span), HttpError<Client>> {
    let content_range = parsed.content_range();
    let requested_start = range.map_or(0, |r| r.start);
    let answered_start = content_range.and_then(ContentRange::first_byte);
    // When the backend exposes a status, enforce the download contract before
    // trusting any header: a whole-file request requires `200` (or a terminal
    // bodyless `204`/`205`, which yields an empty resource); a ranged request
    // accepts `200` (server ignored Range, checked below) or `206` with a valid
    // enclosed `Content-Range`; every other status is an error instead of a
    // body that might be an error page. `None` keeps custom backends that do
    // not track a status working.
    if let Some(status) = current.status() {
        match status {
            200 => {}
            204 | 205 if range.is_none() && !parsed.is_present() => {}
            206 => {
                if range.is_none() {
                    return Err((
                        HttpError::UnexpectedStatus {
                            status,
                            resp: current,
                        },
                        None,
                    ));
                }
                if content_range.and_then(ContentRange::first_byte).is_none() {
                    return Err((
                        HttpError::RangeIgnored {
                            start: requested_start,
                            resp: current,
                        },
                        None,
                    ));
                }
            }
            other => {
                return Err((
                    HttpError::UnexpectedStatus {
                        status: other,
                        resp: current,
                    },
                    None,
                ));
            }
        }
    }
    if parsed.is_present() && answered_start.is_none() {
        return Err((
            HttpError::RangeIgnored {
                start: requested_start,
                resp: current,
            },
            None,
        ));
    }
    let current = reject_wrong_start(current, requested_start, answered_start)?;

    // The absolute offsets this attempt must deliver. A finite range names its
    // end directly. `u64::MAX` is the "to the end of the resource" sentinel
    // callers pass when the size is unknown (`0..u64::MAX`), and a whole-file
    // pull names no end at all — but a `206` reply to either still states the
    // resource's size in its `Content-Range`, which is then the only expected
    // end available. With neither, nothing says how long the body should be
    // and the end cannot be checked.
    let (start, requested_end) = range.map_or((0, None), |r| (r.start, Some(r.end)));
    let requested_end = requested_end.filter(|end| *end != u64::MAX);
    let resource_len = content_range.and_then(ContentRange::complete_length);
    if let Some(end) = requested_end
        && let Some(len) = resource_len
        && len < end
    {
        return Err((HttpError::MismatchedBody(reported, current), None));
    }

    // What the response itself says its body covers: the span of its
    // `Content-Range`, or its `Content-Length`. Both are measured from the
    // body's first byte, which the checks above pinned to `start`, so both
    // can be compared directly with the absolute request offsets. A `200`
    // has no `Content-Range`, so its `Content-Length` is the only statement
    // of its length; with neither, nothing says how long the body should be.
    let declared_len = content_range
        .and_then(ContentRange::span_len)
        .or_else(|| declared_body_length(current.headers()));
    let declared_end = declared_len.map(|len| start.saturating_add(len));
    // The response must not announce a body past the resource length it names.
    // `ContentRange::parse` already rejects an enclosed range ending at or past
    // the complete length; this keeps the invariant explicit at the point the
    // delivery bounds are assembled.
    if let (Some(declared_end), Some(resource_len)) = (declared_end, resource_len)
        && declared_end > resource_len
    {
        return Err((
            HttpError::RangeIgnored {
                start: requested_start,
                resp: current,
            },
            None,
        ));
    }

    // Delivery cap. A finite range ends at its own end and must never hand a
    // caller bytes past the range it asked for, nor read them. The response's
    // own shorter declaration must not shrink the range into a clean end: a
    // body that stops at the shorter span is a short read caught by
    // `complete_stream`. A whole-file pull (`range == None`, or the
    // `u64::MAX` sentinel) names no end, so it has no cap.
    let limit = requested_end;

    // The absolute end this attempt must reach for a clean finish: the
    // requested end for a finite range, else the resource's declared size
    // (`Content-Range` on a `206`), else the body's own declaration. Without any
    // of them an early stop is a genuine EOF and a truncated body would pass as
    // a completed download.
    let expected_end = requested_end.or(resource_len).or(declared_end);

    Ok((
        current,
        Span {
            start,
            expected_end,
            declared_len,
            limit,
        },
    ))
}

impl<Client: HttpClient> Puller for HttpPuller<Client> {
    type Error = HttpError<Client>;
    type Prefetched = GetResponse<Client>;
    /// Fetch the body for `range` and validate its head before streaming it.
    ///
    /// The head checks run in this order — content coding, file identity, then
    /// the body's span — because more than one of them can refuse the same
    /// response, and the first to fail is the error the caller sees. The
    /// request's outcome is resolved here rather than in the returned stream,
    /// so a caller timing `pull` observes (and can cancel) the wait.
    async fn pull(
        &mut self,
        range: Option<&ProgressEntry>,
        prefetched: Option<Self::Prefetched>,
    ) -> PullResult<impl PullStream<Self::Error>, Self::Error> {
        let current = self.obtain_response(range, prefetched).await?;
        let current = reject_encoding(current)?;
        let (current, reported) = verify_identity(current, &self.file_id)?;
        let parsed = parse_content_range(current.headers());
        let (current, span) = accept_span(current, range, &parsed, reported)?;
        Ok(complete_stream(current, span))
    }
}

/// The absolute offsets one attempt's body has to cover, and where it must stop.
///
/// Three bounds meet here, and they answer different questions:
///
/// * `expected_end` — "is this attempt complete?". A body that ends before it is
///   a short read, reported as `Irrecoverable`, never as a clean EOF.
/// * `limit` — "how far may bytes be delivered?". Only a finite range has one;
///   reaching it ends the pull cleanly and the rest of the body is not read.
/// * `declared_len` — "did the response outgrow its own announcement?". Checked
///   before `limit` can cut the excess away, so a broken response is still
///   reported instead of silently truncated.
///
/// In a finite range `expected_end == limit` (the cap is also what completes the
/// pull); a whole-file pull has neither a cap nor, usually, an expected end.
#[derive(Clone, Copy)]
struct Span {
    /// First byte of the body, in resource coordinates.
    start: u64,
    /// Absolute end that decides completion: the body must reach it to end
    /// cleanly. `None` when nothing declares one, so a genuine EOF of the body
    /// is the end.
    expected_end: Option<u64>,
    /// The length the response declared for its own body (`Content-Range` span,
    /// else `Content-Length`), so a body that sends past it is refused.
    declared_len: Option<u64>,
    /// Absolute end this pull may deliver, from a finite range. `None` for a
    /// whole-file pull, which has no cap.
    limit: Option<u64>,
}

/// Stream `current`'s body under the puller's EOF contract.
///
/// `Ok(None)` — a clean termination — is reached ONLY on a genuine EOF of the
/// response body. `current.chunk()` returning `Ok(None)` is not proof of one:
/// under chunked coding a body that stops early is a clean EOF, so the end is
/// accepted only when the expected length is unknown or this attempt has already
/// delivered all of it. Every other way the attempt can end (a short body, an
/// over-delivering one, a failed read) is funnelled through the single tail
/// below, which reports `Irrecoverable` forever: that makes the engine drop this
/// stream and re-pull from the cursor it has already accepted, so a truncated
/// body can never be mistaken for a completed download.
///
/// One response per call. Retrying is the engine's job: a chunk error ends this
/// attempt, the engine rebuilds the puller (new client, next local source IP)
/// and calls `pull` again with its own advanced cursor. Re-requesting here would
/// pin the retry to the same client and could never rotate away from a path the
/// server keeps cutting.
/// Yield once to the executor without depending on tokio's `rt` feature.
///
/// `complete_stream` may face a custom backend that keeps returning empty
/// chunks without ever being pending; yielding between them keeps timers and
/// cancellation alive instead of spinning inside a single poll.
async fn yield_once() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

fn complete_stream<Client: HttpClient>(
    mut current: GetResponse<Client>,
    span: Span,
) -> impl PullStream<HttpError<Client>> {
    Box::pin(stream! {
        let mut yielded: u64 = 0;
        loop {
            match current.chunk().await {
                Ok(Some(chunk)) if chunk.is_empty() => {
                    // An empty chunk makes no progress; skip it but yield so a
                    // backend that returns empty chunks forever cannot starve
                    // timers or cancellation.
                    yield_once().await;
                }
                Ok(Some(chunk)) => {
                    let len = chunk.len() as u64;
                    // The three bounds, as room left in this attempt:
                    // `declared_room` is what the response announced minus what
                    // has been delivered (unbounded when it announced nothing),
                    // and `limit_room` is the same for the range's own cap. The
                    // smallest of them decides how much of this chunk may be
                    // handed over — the slice is computed in one place, whether
                    // the body is being cut by its own declaration or by the
                    // pull's end.
                    let declared_room = span
                        .declared_len
                        .map_or(u64::MAX, |declared| declared.saturating_sub(yielded));
                    let limit_room = span
                        .limit
                        .map_or(u64::MAX, |limit| limit.saturating_sub(span.start.saturating_add(yielded)));
                    let keep = usize::try_from(len.min(declared_room).min(limit_room))
                        .unwrap_or(chunk.len());
                    if keep > 0 {
                        yield Ok(chunk.slice(..keep));
                        yielded = yielded.saturating_add(keep as u64);
                    }
                    // A body longer than its own declaration is a broken
                    // response. The in-span prefix above is still exactly those
                    // bytes, so it is delivered first: dropping it would make a
                    // server that always over-delivers by a byte impossible to
                    // advance past. `expected` is the declared length itself,
                    // not what was left of it.
                    if let Some(expected) = span.declared_len
                        && len > declared_room
                    {
                        yield Err((
                            HttpError::OverDelivery {
                                expected,
                                resp: current,
                            },
                            None,
                        ));
                        break;
                    }
                    // The range's own end: once it is reached the pull is
                    // complete, and the rest of the body is neither delivered
                    // nor read.
                    if let Some(limit) = span.limit
                        && span.start.saturating_add(yielded) >= limit
                    {
                        return;
                    }
                }
                Ok(None) => {
                    if let Some(end) = span.expected_end
                        && span.start.saturating_add(yielded) < end
                    {
                        // A short body must never look like a clean end: fall
                        // through to the tail and keep reporting the failure.
                        break;
                    }
                    return;
                }
                Err(e) => {
                    // Report the underlying read failure (carries `current` for
                    // diagnostics). The response is spent, so there is nothing
                    // to resume from: hand the range back to the engine, which
                    // re-pulls from the bytes it has already accepted.
                    yield Err((HttpError::Chunk(e, current), None));
                    break;
                }
            }
        }
        // The one place an attempt that did not reach a genuine EOF ends. Every
        // `break` above lands here; `Irrecoverable` is the engine's signal to
        // drop this stream and rebuild the puller, and no `Ok(None)` follows, so
        // a consumer that polls again can never read the truncation as EOF.
        loop {
            yield Err((HttpError::Irrecoverable, None));
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use std::borrow::Cow;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::Duration;

    use bytes::Bytes;

    use super::*;
    use futures::TryStreamExt;

    /// A mock client whose single response carries a `Content-Range` starting at
    /// the given offset (`None` = no such header, like a `200` reply).
    #[derive(Clone, Debug)]
    struct MockClient(Option<u64>);
    impl HttpClient for MockClient {
        type RequestBuilder = MockRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            MockRequestBuilder(self.0)
        }
    }
    struct MockRequestBuilder(Option<u64>);
    impl HttpRequestBuilder for MockRequestBuilder {
        type Response = MockResponse;
        type RequestError = MockError;
        fn send(self) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> {
            std::future::ready(Ok(MockResponse::new(self.0)))
        }
    }
    #[derive(Debug)]
    struct MockResponse {
        headers: MockHeaders,
        url: Url,
    }
    impl MockResponse {
        fn new(content_range: Option<u64>) -> Self {
            Self {
                headers: MockHeaders(content_range),
                url: Url::parse("http://mock-url").unwrap(),
            }
        }
    }
    impl HttpResponse for MockResponse {
        type Headers = MockHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &self.headers
        }
        fn url(&self) -> &Url {
            &self.url
        }
        async fn chunk(&mut self) -> Result<Option<Bytes>, Self::ChunkError> {
            DelayChunk::new().await
        }
    }
    /// Only `content-range` is ever present; every other header reads as absent.
    /// The value describes a 1024-byte body starting at the given offset, in the
    /// `Content-Range` form the parser reads.
    #[derive(Debug)]
    struct MockHeaders(Option<u64>);
    impl HttpHeaders for MockHeaders {
        type GetHeaderError = MockError;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            match (header, self.0) {
                ("content-range", Some(start)) => {
                    // A span wide enough for the handful of bytes these mocks
                    // deliver, so only a test that means to over-deliver trips
                    // the check.
                    let last = start.saturating_add(1023);
                    let complete = start.saturating_add(1024);
                    Ok(Cow::Owned(format!("bytes {start}-{last}/{complete}")))
                }
                _ => Err(MockError),
            }
        }
    }
    #[derive(Debug, thiserror::Error)]
    #[error("MockError")]
    struct MockError;

    struct DelayChunk {
        polled_once: bool,
    }
    impl DelayChunk {
        fn new() -> Self {
            Self { polled_once: false }
        }
    }
    impl Future for DelayChunk {
        type Output = Result<Option<Bytes>, MockError>;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if !self.polled_once {
                self.polled_once = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Poll::Ready(Ok(Some(Bytes::from_static(b"success"))))
        }
    }

    #[tokio::test]
    async fn test_http_puller_infinite_loop_fix() {
        let url = Url::parse("http://localhost").unwrap();
        let client = MockClient(None);
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), client, file_id);
        let range = 0..7;
        let mut stream = Puller::pull(&mut puller, Some(&range), None)
            .await
            .expect("Failed to create stream");
        let result =
            tokio::time::timeout(Duration::from_secs(1), async { stream.try_next().await }).await;
        match result {
            Ok(Ok(Some(bytes))) => {
                assert_eq!(bytes, Bytes::from_static(b"success"));
            }
            e => {
                panic!(
                    "Test failed: timeout! This indicates HttpPuller may have lost the Future state after receiving Pending and entered an infinite loop. {e:?}"
                );
            }
        }
    }

    #[derive(Debug)]
    struct MismatchHeaders;
    impl HttpHeaders for MismatchHeaders {
        type GetHeaderError = MockError;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            if header == "etag" {
                Ok(Cow::Borrowed("etag-x"))
            } else {
                Err(MockError)
            }
        }
    }

    #[derive(Clone, Debug)]
    struct MismatchClient;
    impl HttpClient for MismatchClient {
        type RequestBuilder = MismatchRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            MismatchRequestBuilder
        }
    }
    struct MismatchRequestBuilder;
    impl HttpRequestBuilder for MismatchRequestBuilder {
        type Response = MismatchResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(MismatchResponse::new()))
        }
    }
    #[derive(Debug)]
    struct MismatchResponse {
        url: Url,
    }
    impl MismatchResponse {
        fn new() -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
            }
        }
    }
    impl HttpResponse for MismatchResponse {
        type Headers = MismatchHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &MismatchHeaders
        }
        fn url(&self) -> &Url {
            &self.url
        }
        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send {
            std::future::ready(Ok(None))
        }
    }

    #[derive(Clone, Debug)]
    struct ReqErrClient;
    impl HttpClient for ReqErrClient {
        type RequestBuilder = ReqErrRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            ReqErrRequestBuilder
        }
    }
    struct ReqErrRequestBuilder;
    impl HttpRequestBuilder for ReqErrRequestBuilder {
        type Response = MockResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Err((MockError, None)))
        }
    }

    #[derive(Clone, Debug)]
    struct ChunkErrClient;
    impl HttpClient for ChunkErrClient {
        type RequestBuilder = ChunkErrRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            ChunkErrRequestBuilder
        }
    }
    struct ChunkErrRequestBuilder;
    impl HttpRequestBuilder for ChunkErrRequestBuilder {
        type Response = ChunkErrResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(ChunkErrResponse::new()))
        }
    }
    #[derive(Debug)]
    struct ChunkErrResponse {
        url: Url,
    }
    impl ChunkErrResponse {
        fn new() -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
            }
        }
    }
    impl HttpResponse for ChunkErrResponse {
        type Headers = MockHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &MockHeaders(None)
        }
        fn url(&self) -> &Url {
            &self.url
        }
        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send {
            std::future::ready(Err(MockError))
        }
    }

    #[test]
    fn http_puller_debug_formats() {
        let url = Url::parse("http://localhost").unwrap();
        let puller = HttpPuller::new(Arc::new(url), MockClient(None), FileId::new(None, None));
        let s = format!("{puller:?}");
        assert!(s.contains("HttpPuller"));
        assert!(s.contains("url"));
    }

    #[test]
    fn mock_response_url_is_accessible() {
        let r = MockResponse::new(None);
        assert_eq!(r.url().as_str(), "http://mock-url/");
    }

    #[tokio::test]
    async fn test_http_puller_mismatched_body() {
        // The identity check runs on the response head, so a changed resource is
        // reported by `pull` itself rather than by the stream. Both sides name an
        // `ETag` and the values differ, which is the case the check exists for.
        let url = Url::parse("http://localhost").unwrap();
        let client = MismatchClient;
        let file_id = FileId::new(Some("etag-expected"), None);
        let mut puller = HttpPuller::new(Arc::new(url), client, file_id);
        let result = Puller::pull(&mut puller, None, None).await;
        assert!(matches!(
            result,
            Err((HttpError::MismatchedBody(_, _), None))
        ));
    }

    #[tokio::test]
    async fn test_http_puller_request_error() {
        // A failed request is a failed `pull`, not a stream that reports the error
        // on its first poll.
        let url = Url::parse("http://localhost").unwrap();
        let client = ReqErrClient;
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), client, file_id);
        let result = Puller::pull(&mut puller, None, None).await;
        assert!(matches!(result, Err((HttpError::Request(_), None))));
    }

    #[tokio::test]
    async fn test_http_puller_chunk_error_then_irrecoverable() {
        let url = Url::parse("http://localhost").unwrap();
        let client = ChunkErrClient;
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), client, file_id);
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        // The first poll reports the read failure, carrying the spent response.
        let first = stream.try_next().await;
        assert!(matches!(first, Err((HttpError::Chunk(_, _), None))));
        // The response is spent, so the stream reports `Irrecoverable` from then on.
        // That is what makes the engine drop the stream and rebuild the puller; a
        // recoverable error would leave it polling a stream that never yields again.
        let second = stream.try_next().await;
        assert!(matches!(second, Err((HttpError::Irrecoverable, None))));
    }

    #[tokio::test]
    async fn test_http_puller_error_stream_never_terminates() {
        // After a read failure the stream must keep reporting `Irrecoverable` and
        // never produce `Ok(None)`: `Ok(None)` is reserved for a genuine EOF, so the
        // engine can never treat a failed pull as finished.
        let url = Url::parse("http://localhost").unwrap();
        let client = ChunkErrClient;
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), client, file_id);
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        assert!(matches!(
            stream.try_next().await,
            Err((HttpError::Chunk(_, _), None))
        ));
        for _ in 0..5 {
            let polled = tokio::time::timeout(Duration::from_millis(50), stream.try_next()).await;
            assert!(
                matches!(polled, Ok(Err((HttpError::Irrecoverable, None)))),
                "a spent stream must keep reporting Irrecoverable"
            );
        }
    }

    #[tokio::test]
    async fn test_http_puller_partial_range_request() {
        let url = Url::parse("http://localhost").unwrap();
        let client = MockClient(Some(10));
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), client, file_id);
        let range = 10..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), stream.try_next()).await;
        match result {
            Ok(Ok(Some(bytes))) => assert_eq!(bytes, Bytes::from_static(b"success")),
            e => panic!("expected a successful chunk, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn test_http_puller_reuses_response() {
        let url = Url::parse("http://localhost").unwrap();
        // Hand a pre-opened response to the pull; a full-file pull should reuse
        // it directly instead of issuing a new request.
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), MockClient(None), file_id);
        let mut stream = Puller::pull(&mut puller, None, Some(MockResponse::new(None)))
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), stream.try_next()).await;
        match result {
            Ok(Ok(Some(bytes))) => assert_eq!(bytes, Bytes::from_static(b"success")),
            e => panic!("expected the reused response to yield data, got {e:?}"),
        }
    }

    /// A client that counts the requests it is asked to send, so a pull served
    /// from the prefetched response can be told apart from one that opened a new
    /// request.
    #[derive(Clone, Debug)]
    struct CountingClient {
        calls: Arc<AtomicUsize>,
    }

    struct CountingRequestBuilder;

    impl HttpClient for CountingClient {
        type RequestBuilder = CountingRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            self.calls.fetch_add(1, Ordering::SeqCst);
            CountingRequestBuilder
        }
    }

    impl HttpRequestBuilder for CountingRequestBuilder {
        type Response = EndingResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(EndingResponse::new(100, None, None)))
        }
    }

    /// A finite slice rooted at 0 is served from the prefetched whole-file
    /// response, just like a whole-file pull: the response already starts at 0,
    /// so its body contains the requested prefix. It is cut at the slice's end
    /// while streaming; this pins the reuse (no second request), which is the
    /// part of the reuse contract visible from here.
    #[tokio::test]
    async fn a_finite_zero_offset_range_reuses_the_prefetched_response() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse("http://localhost").unwrap()),
            CountingClient {
                calls: calls.clone(),
            },
            FileId::new(None, None),
        );
        let range = 0..10;
        let mut stream = Puller::pull(
            &mut puller,
            Some(&range),
            Some(EndingResponse::new(100, None, None)),
        )
        .await
        .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the prefetched response must be reused instead of requesting the range again"
        );
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("the prefetched body must stream cleanly, got {e:?}"),
            }
        }
        assert_eq!(
            total, 10,
            "a reused prefetched body must be cut at the requested end"
        );
    }

    /// The prefetched body is the whole file, but the pull only asked for
    /// `0..10`: the stream delivers those 10 bytes, ends cleanly, and stops
    /// reading. Handing the rest of the file to the caller would break the
    /// `Puller::pull` range contract and force every caller to trim it.
    #[tokio::test]
    async fn a_reused_prefetch_delivers_only_the_requested_slice() {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse("http://localhost").unwrap()),
            // Never used: the prefetched response serves this pull.
            EndingClient::new(0, None),
            FileId::new(None, None),
        );
        let range = 0..10;
        let mut stream = Puller::pull(
            &mut puller,
            Some(&range),
            Some(EndingResponse::new(100, None, None).counting_reads(reads.clone())),
        )
        .await
        .expect("the prefetched response serves the slice");
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a slice cut at its end must end cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 10, "only `start..end` may be delivered");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the puller must stop at the requested end instead of reading the rest of the file"
        );
    }

    /// The cap applies to every finite range, not only to a reused prefetch: a
    /// ranged request whose body reaches past the requested end (but stays
    /// within what the response declared) is cut at that end, ends cleanly, and
    /// does not read the rest.
    #[tokio::test]
    async fn a_finite_range_is_cut_at_its_end() {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse("http://localhost").unwrap()),
            EndingClient::new(100, None)
                .with_content_length("100")
                .counting_reads(reads.clone()),
            FileId::new(None, None),
        );
        let range = 0..10;
        let mut stream = Puller::pull(&mut puller, Some(&range), None)
            .await
            .expect("the ranged request is answered");
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a longer body must be cut cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 10, "only `start..end` may be delivered");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the puller must stop at the requested end instead of reading the rest of the body"
        );
    }

    /// A prefetched response can only serve a pull rooted at 0. A mid-file pull
    /// drops the value the engine handed it and issues its own ranged request,
    /// because a body rooted at 0 cannot be written at a later offset.
    #[tokio::test]
    async fn a_mid_file_pull_drops_the_prefetched_response() {
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse("http://localhost").unwrap()),
            EndingClient::new(100, Some("bytes 5000-5099/6000")),
            FileId::new(None, None),
        );
        let range = 5000..5100;
        // The prefetched body is rooted at 0; the pull must ignore it and ask for
        // the mid-file range itself, or it could never deliver bytes at 5000.
        let mut stream = Puller::pull(
            &mut puller,
            Some(&range),
            Some(EndingResponse::new(100, Some("bytes 0-99/100"), None)),
        )
        .await
        .expect("a mid-file range issues its own request");
        let chunk = stream
            .try_next()
            .await
            .expect("the ranged request must deliver")
            .expect("not EOF");
        assert_eq!(chunk.len(), 64, "the first ranged chunk");
    }

    // Resume-range test: verifies that after a mid-stream chunk error the retry
    // request starts from the advanced offset, not the original range.start.
    static RESUME_RANGE_START: AtomicU64 = AtomicU64::new(0);
    #[derive(Clone, Debug)]
    struct ResumeClient;
    impl HttpClient for ResumeClient {
        type RequestBuilder = ResumeRequestBuilder;
        fn get(&self, _url: Url, range: Option<ProgressEntry>) -> Self::RequestBuilder {
            if let Some(r) = &range {
                RESUME_RANGE_START.store(r.start, Ordering::SeqCst);
            }
            ResumeRequestBuilder(range.map_or(0, |r| r.start))
        }
    }
    struct ResumeRequestBuilder(u64);
    impl HttpRequestBuilder for ResumeRequestBuilder {
        type Response = ResumeResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(ResumeResponse::new(self.0)))
        }
    }
    #[derive(Debug)]
    struct ResumeResponse {
        url: Url,
        calls: u32,
        headers: MockHeaders,
    }
    impl ResumeResponse {
        fn new(start: u64) -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
                calls: 0,
                headers: MockHeaders(Some(start)),
            }
        }
    }
    impl HttpResponse for ResumeResponse {
        type Headers = MockHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &self.headers
        }
        fn url(&self) -> &Url {
            &self.url
        }
        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send {
            self.calls += 1;
            let first = self.calls == 1;
            let fut = async move {
                if first {
                    Ok(Some(Bytes::from_static(b"success")))
                } else {
                    Err(MockError)
                }
            };
            Box::pin(fut) as Pin<Box<dyn Future<Output = Result<Option<Bytes>, MockError>> + Send>>
        }
    }

    #[tokio::test]
    async fn test_chunk_error_hands_the_range_back_to_the_engine() {
        // A chunk error ends the attempt: the stream must not re-request on its own
        // (that would pin the retry to the same client). It reports the failure, then
        // keeps yielding `Irrecoverable` so the engine rebuilds the puller and
        // re-pulls from its own advanced cursor.
        let url = Url::parse("http://localhost").unwrap();
        let file_id = FileId::new(None, None);
        let mut puller = HttpPuller::new(Arc::new(url), ResumeClient, file_id);
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        // First chunk succeeds ("success" = 7 bytes).
        assert!(matches!(stream.try_next().await, Ok(Some(_))));
        // Next poll reports the read failure, carrying the response for diagnostics.
        assert!(matches!(
            stream.try_next().await,
            Err((HttpError::Chunk(_, _), None))
        ));
        // From there on the stream is spent: it issues no second request, and every
        // later poll says `Irrecoverable` — the error that makes the engine drop it.
        for _ in 0..3 {
            let polled = tokio::time::timeout(Duration::from_millis(50), stream.try_next()).await;
            assert!(
                matches!(polled, Ok(Err((HttpError::Irrecoverable, None)))),
                "a spent stream must report Irrecoverable, not go silent"
            );
        }
        assert_eq!(
            RESUME_RANGE_START.load(Ordering::SeqCst),
            0,
            "the stream must not issue a follow-up request of its own"
        );
        drop(stream);

        // The engine's retry, expressed as a fresh pull from the advanced offset,
        // does resume at 7.
        let mut stream = Puller::pull(&mut puller, Some(&(7..100)), None)
            .await
            .unwrap();
        assert!(matches!(stream.try_next().await, Ok(Some(_))));
        assert_eq!(RESUME_RANGE_START.load(Ordering::SeqCst), 7);
    }

    /// The corruption case this guards: a server that ignores `Range` answers
    /// `200` with the whole file. Streaming it at the requested offset would
    /// overwrite the wrong bytes, so the pull must fail instead.
    #[tokio::test]
    async fn a_whole_file_answer_to_a_mid_file_range_is_rejected() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(Arc::new(url), MockClient(None), FileId::new(None, None));
        let range = 5..10;
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("a body without Content-Range must not be streamed as a chunk")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 5, .. }),
            "expected RangeIgnored at the requested offset, got {err:?}"
        );
    }

    #[tokio::test]
    async fn a_body_starting_at_the_requested_offset_is_accepted() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller =
            HttpPuller::new(Arc::new(url), MockClient(Some(5)), FileId::new(None, None));
        let range = 5..10;
        assert!(
            Puller::pull(&mut puller, Some(&range), None).await.is_ok(),
            "a response whose Content-Range starts at the requested byte is a valid chunk"
        );
    }

    #[tokio::test]
    async fn a_zero_offset_range_needs_no_content_range() {
        // A whole-file pull legitimately starts at 0, and a `200` reply to it
        // carries the right bytes, so the header is not required.
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(Arc::new(url), MockClient(None), FileId::new(None, None));
        let range = 0..10;
        assert!(
            Puller::pull(&mut puller, Some(&range), None).await.is_ok(),
            "a range starting at 0 must not require Content-Range"
        );
    }

    /// A response that delivers `body_len` bytes and then ends, so a body that
    /// stops before the end of the requested range can be told apart from a
    /// complete one. `content_range` is the header the response carries, verbatim.
    #[derive(Clone, Debug)]
    struct EndingClient {
        body_len: usize,
        content_range: Option<&'static str>,
        content_range_values: Option<Vec<&'static str>>,
        content_length: Option<&'static str>,
        status: Option<u16>,
        /// Number of empty chunks handed out before the body starts.
        empty_chunks: u64,
        /// Optional counter for the body reads, so a test can tell a pull that
        /// stopped at its end from one that kept reading.
        reads: Option<Arc<AtomicUsize>>,
    }
    impl EndingClient {
        fn new(body_len: usize, content_range: Option<&'static str>) -> Self {
            Self {
                body_len,
                content_range,
                content_range_values: None,
                content_length: None,
                status: None,
                empty_chunks: 0,
                reads: None,
            }
        }

        /// Make the response carry a `Content-Length`, as a `200` does when the
        /// whole body is framed rather than chunked.
        fn with_content_length(mut self, length: &'static str) -> Self {
            self.content_length = Some(length);
            self
        }

        /// Make the response expose an HTTP status.
        fn with_status(mut self, status: u16) -> Self {
            self.status = Some(status);
            self
        }

        /// Make `content-range` report these repeated field values.
        fn with_content_range_values(mut self, values: Vec<&'static str>) -> Self {
            self.content_range_values = Some(values);
            self
        }

        /// Hand out `count` empty chunks before the body bytes.
        fn with_empty_chunks(mut self, count: u64) -> Self {
            self.empty_chunks = count;
            self
        }

        /// Count the body reads of the response this client produces.
        fn counting_reads(mut self, reads: Arc<AtomicUsize>) -> Self {
            self.reads = Some(reads);
            self
        }
    }
    impl HttpClient for EndingClient {
        type RequestBuilder = EndingRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            EndingRequestBuilder(self.clone())
        }
    }
    struct EndingRequestBuilder(EndingClient);
    impl HttpRequestBuilder for EndingRequestBuilder {
        type Response = EndingResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            let mut resp =
                EndingResponse::new(self.0.body_len, self.0.content_range, self.0.content_length);
            resp.headers.range_values = self.0.content_range_values;
            resp.status = self.0.status;
            resp.empty_chunks = self.0.empty_chunks;
            if let Some(reads) = self.0.reads {
                resp = resp.counting_reads(reads);
            }
            std::future::ready(Ok(resp))
        }
    }
    #[derive(Debug)]
    struct EndingResponse {
        url: Url,
        remaining: usize,
        headers: EndingHeaders,
        status: Option<u16>,
        empty_chunks: u64,
        /// Counts the body reads, so a test can tell a pull that stopped at its
        /// end from one that kept reading the rest of the body.
        reads: Option<Arc<AtomicUsize>>,
    }
    impl EndingResponse {
        fn new(
            body_len: usize,
            content_range: Option<&'static str>,
            content_length: Option<&'static str>,
        ) -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
                remaining: body_len,
                headers: EndingHeaders {
                    range: content_range,
                    range_values: None,
                    length: content_length,
                },
                status: None,
                empty_chunks: 0,
                reads: None,
            }
        }

        /// Count how many times the body is read from this response.
        fn counting_reads(mut self, reads: Arc<AtomicUsize>) -> Self {
            self.reads = Some(reads);
            self
        }
    }
    /// Only `content-range` and `content-length` are ever present; their values
    /// are the fixture's verbatim.
    #[derive(Debug)]
    struct EndingHeaders {
        range: Option<&'static str>,
        range_values: Option<Vec<&'static str>>,
        length: Option<&'static str>,
    }
    impl HttpHeaders for EndingHeaders {
        type GetHeaderError = MockError;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            match (header, self.range, self.length) {
                ("content-range", Some(value), _) | ("content-length", _, Some(value)) => {
                    Ok(Cow::Borrowed(value))
                }
                _ => Err(MockError),
            }
        }
        fn get_all(&self, header: &str) -> Vec<Cow<'_, str>> {
            if header == "content-range"
                && let Some(values) = &self.range_values
            {
                return values.iter().map(|value| Cow::Borrowed(*value)).collect();
            }
            self.get(header).ok().into_iter().collect()
        }
    }
    impl HttpResponse for EndingResponse {
        type Headers = EndingHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &self.headers
        }
        fn url(&self) -> &Url {
            &self.url
        }
        fn status(&self) -> Option<u16> {
            self.status
        }
        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send {
            if let Some(reads) = &self.reads {
                reads.fetch_add(1, Ordering::SeqCst);
            }
            if self.empty_chunks > 0 {
                self.empty_chunks -= 1;
                return std::future::ready(Ok(Some(Bytes::new())));
            }
            let next = match self.remaining {
                0 => None,
                remaining => {
                    let len = remaining.min(64);
                    self.remaining -= len;
                    Some(Bytes::from(vec![b'x'; len]))
                }
            };
            std::future::ready(Ok(next))
        }
    }

    /// A body that ends before the requested range is short, not finished: under
    /// chunked coding that is a clean EOF, so `Ok(None)` alone would let a
    /// truncated download pass as a completed one.
    #[tokio::test]
    async fn a_body_that_stops_before_the_range_end_is_irrecoverable() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, None),
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        assert_eq!(stream.try_next().await.unwrap().unwrap().len(), 50);
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "a body shorter than the range must be reported as Irrecoverable, not as EOF"
        );
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "a short body must keep reporting the failure, never a clean EOF"
        );
    }

    /// Control: a body that fills the requested range still ends cleanly.
    #[tokio::test]
    async fn a_body_that_fills_the_range_ends_cleanly() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, None),
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a complete body must end cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 100);
    }

    /// Drain a stream that must never end cleanly: whatever it still delivers,
    /// its first failure and every poll after it must be errors, and `Ok(None)`
    /// must never appear.
    async fn assert_never_a_clean_eof<C: HttpClient>(mut stream: impl PullStream<HttpError<C>>) {
        loop {
            match stream.try_next().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("an attempt that ended early must not produce a clean EOF"),
                Err(_) => break,
            }
        }
        for _ in 0..3 {
            let polled = tokio::time::timeout(Duration::from_millis(50), stream.try_next()).await;
            assert!(
                matches!(polled, Ok(Err((HttpError::Irrecoverable, None)))),
                "a dead stream must keep reporting Irrecoverable"
            );
        }
    }

    /// The three ways an attempt can end without a genuine EOF — a body shorter
    /// than the requested range, a body longer than the span it announced, and a
    /// failed read — all end in the same `Irrecoverable` tail. None of them may
    /// ever look like a clean `Ok(None)`, which is what would report a truncated
    /// download as a completed one.
    #[tokio::test]
    async fn every_early_end_is_irrecoverable_not_eof() {
        let url = Arc::new(Url::parse("http://localhost").unwrap());
        let range = 0..100;

        // Stops after 50 of the 100 requested bytes.
        let mut short = HttpPuller::new(
            url.clone(),
            EndingClient::new(50, None),
            FileId::new(None, None),
        );
        assert_never_a_clean_eof(Puller::pull(&mut short, Some(&range), None).await.unwrap()).await;

        // Keeps sending past the 50-byte span its `Content-Range` announced.
        let mut over = HttpPuller::new(
            url.clone(),
            EndingClient::new(60, Some("bytes 0-49/200")),
            FileId::new(None, None),
        );
        assert_never_a_clean_eof(Puller::pull(&mut over, Some(&range), None).await.unwrap()).await;

        // The body read itself fails.
        let mut broken = HttpPuller::new(url, ChunkErrClient, FileId::new(None, None));
        assert_never_a_clean_eof(Puller::pull(&mut broken, None, None).await.unwrap()).await;
    }

    /// Without a range the expected length is unknown, so `Ok(None)` is the only
    /// signal the body has ended and no short-body check may reject it.
    #[tokio::test]
    async fn an_unknown_expected_length_ends_cleanly() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, None),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("an unknown-length body may end at any size, got {e:?}"),
            }
        }
        assert_eq!(total, 50);
    }

    /// `0..u64::MAX` is how a caller asks for "the rest of the resource" when the
    /// size is unknown; it names no length, so it must not turn a normal EOF into
    /// a short-body error.
    #[tokio::test]
    async fn the_to_the_end_sentinel_ends_cleanly() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, None),
            FileId::new(None, None),
        );
        let range = 0..u64::MAX;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a to-the-end range has no length to enforce, got {e:?}"),
            }
        }
        assert_eq!(total, 50);
    }

    /// A whole-file pull has no range to measure against, but a `206` reply still
    /// names the resource's size in `Content-Range`: a body that stops short of it
    /// is truncated, and reporting that as a completed download is what let the
    /// single-stream path keep a partial file.
    #[tokio::test]
    async fn a_declared_complete_length_is_enforced_for_a_whole_file_pull() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, Some("bytes 0-99/100")),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        assert_eq!(stream.try_next().await.unwrap().unwrap().len(), 50);
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "a body short of the declared complete length must be Irrecoverable"
        );
    }

    /// Control for the case above: when the `Content-Range` names no complete
    /// length, nothing says how long the body should be and the end is accepted.
    #[tokio::test]
    async fn a_whole_file_pull_without_a_declared_length_ends_cleanly() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, None),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("an undeclared length cannot be enforced, got {e:?}"),
            }
        }
        assert_eq!(total, 50);
    }

    /// A `200` carries no `Content-Range`, but its `Content-Length` still says
    /// how long the body should be. A body that stops short of it is truncated,
    /// and accepting the clean EOF would report a partial file as complete.
    #[tokio::test]
    async fn a_200_body_that_stops_before_its_content_length_is_irrecoverable() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, None).with_content_length("100"),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        assert_eq!(stream.try_next().await.unwrap().unwrap().len(), 50);
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "a body short of its Content-Length must be Irrecoverable, not EOF"
        );
    }

    /// Control: a `200` whose body matches its `Content-Length` still ends
    /// cleanly.
    #[tokio::test]
    async fn a_200_body_that_matches_its_content_length_ends_cleanly() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, None).with_content_length("100"),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a body that matches its length must end cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 100);
    }

    /// A slice rooted at 0 used to skip the `Content-Range` check because its
    /// start was 0. A `bytes 50-149/200` answer to a `0..100` request is a
    /// different span, and streaming it at 0 would write the wrong bytes.
    #[tokio::test]
    async fn a_zero_offset_range_rejects_a_body_that_starts_later() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, Some("bytes 50-149/200")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("a body starting at 50 cannot serve a range rooted at 0")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 0, .. }),
            "expected RangeIgnored at 0, got {err:?}"
        );
    }

    /// A whole-file pull names no range, but its body still has to start at 0:
    /// `bytes 5-…` is a different span and cannot be written at offset 0.
    #[tokio::test]
    async fn a_whole_file_pull_rejects_a_body_that_starts_later() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, Some("bytes 5-104/200")),
            FileId::new(None, None),
        );
        let err = Puller::pull(&mut puller, None, None)
            .await
            .err()
            .expect("a whole-file pull must start at 0")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 0, .. }),
            "expected RangeIgnored at 0, got {err:?}"
        );
    }

    /// A `Content-Range` that is present but unparseable says nothing about
    /// where the body starts. It must not be read as "no header": a request
    /// rooted at 0 would accept it as a whole-file answer and write a body of
    /// unknown origin at offset 0, which is the corruption the range check
    /// exists to prevent.
    #[tokio::test]
    async fn a_malformed_content_range_is_not_read_as_absent() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, Some("bytes 100..199/200")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("a malformed Content-Range cannot prove the body starts at 0")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 0, .. }),
            "expected RangeIgnored at 0 for a malformed header, got {err:?}"
        );
    }

    /// A blank `Content-Range` is not a header: the prefetch already treats an
    /// empty value as absent, and the downloader must read it the same way.
    /// Refusing it here would reject, on every attempt, a `200` the prefetch
    /// accepted — a download that used to work would never make progress.
    #[tokio::test]
    async fn a_blank_content_range_is_read_as_absent() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, Some("")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None)
            .await
            .expect("a blank Content-Range says nothing, so a 0-rooted body is accepted");
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a blank Content-Range must not fail the pull, got {e:?}"),
            }
        }
        assert_eq!(total, 100);
    }

    /// `bytes */<size>` names no body offset: it answers an unsatisfiable range
    /// (`416`) and cannot prove the body starts at 0 just because it parses.
    #[tokio::test]
    async fn an_unsatisfied_content_range_is_not_a_body_proof() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(100, Some("bytes */1000")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("bytes */N names no offset, so the body's start is unknown")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 0, .. }),
            "expected RangeIgnored at 0 for an unsatisfied range, got {err:?}"
        );
    }

    /// The `Content-Range` can also say the resource is now shorter than the
    /// range being requested. Retrying that range can never fill it, so it is
    /// reported as a changed resource instead of reaching the short-body loop.
    #[tokio::test]
    async fn a_declared_resource_shorter_than_the_range_is_a_mismatch() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(200, Some("bytes 0-49/50")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("a 50-byte resource cannot serve a 100-byte range")
            .0;
        assert!(
            matches!(err, HttpError::MismatchedBody(_, _)),
            "a resource that shrank must read as a changed file, got {err:?}"
        );
    }

    /// A body longer than the span its own `Content-Range` announced is not the
    /// range that was asked for; the excess belongs to no requested offset. The
    /// part inside the span is still exactly the requested bytes, so it is
    /// delivered before the excess is reported: dropping it would make a server
    /// that always over-delivers by a byte impossible to advance past.
    #[tokio::test]
    async fn a_body_longer_than_the_announced_span_is_rejected() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(60, Some("bytes 0-49/200")),
            FileId::new(None, None),
        );
        let range = 0..50;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        let prefix = stream
            .try_next()
            .await
            .expect("the in-span prefix is still the requested range")
            .expect("the prefix must be delivered, not dropped");
        assert_eq!(
            prefix.len(),
            50,
            "the whole announced span must be handed over before the excess"
        );
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::OverDelivery { expected: 50, .. }, None))
            ),
            "a 60-byte body over-runs the 50-byte span it announced"
        );
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "an over-delivering body must keep reporting the failure, never EOF"
        );
    }

    /// The delivery cap must not hide over-delivery: the two limits are
    /// separate. A body that outgrows the span its own `Content-Range` declared
    /// is still an error even when the request's end comes first, and the prefix
    /// handed over before the error stops at the requested end, not at the
    /// declared span's.
    #[tokio::test]
    async fn over_delivery_is_reported_even_when_the_request_ends_sooner() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(60, Some("bytes 0-49/200")),
            FileId::new(None, None),
        );
        let range = 0..10;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        let prefix = stream
            .try_next()
            .await
            .expect("the prefix is still the requested range")
            .expect("the prefix must be delivered, not dropped");
        assert_eq!(
            prefix.len(),
            10,
            "even the over-delivery prefix may not pass the requested end"
        );
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::OverDelivery { expected: 50, .. }, None))
            ),
            "a 60-byte body over-runs the 50-byte span it announced"
        );
    }

    /// The end an attempt has to reach is the shorter of the requested end and
    /// the end the response declared, so a body that stops earlier than both is
    /// a short read — never a completed download.
    #[tokio::test]
    async fn a_body_shorter_than_the_declared_span_is_irrecoverable() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(40, Some("bytes 0-49/200")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        assert_eq!(stream.try_next().await.unwrap().unwrap().len(), 40);
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "40 bytes are short of both the request's 100 and the declared span's 50"
        );
    }

    /// A `206` whose `Content-Range` announces a span shorter than the
    /// requested range cannot complete that range. Delivering the announced 50
    /// bytes and then returning a clean EOF would report a truncated download as
    /// finished; the short body must end in `Irrecoverable` instead.
    #[tokio::test]
    async fn a_206_span_shorter_than_the_requested_range_is_not_a_clean_eof() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, Some("bytes 0-49/200")),
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        assert_eq!(stream.try_next().await.unwrap().unwrap().len(), 50);
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "50 delivered bytes are short of the requested 100-byte range"
        );
        assert!(
            matches!(
                stream.try_next().await,
                Err((HttpError::Irrecoverable, None))
            ),
            "a short ranged body must keep reporting the failure, never EOF"
        );
    }

    /// Control: a body that fills exactly the announced span ends cleanly.
    #[tokio::test]
    async fn a_body_that_matches_the_announced_span_ends_cleanly() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            EndingClient::new(50, Some("bytes 0-49/200")),
            FileId::new(None, None),
        );
        let range = 0..50;
        let mut stream = Puller::pull(&mut puller, Some(&range), None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("a body that matches its span must end cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 50);
    }

    #[cfg(feature = "reqwest")]
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn a_chunked_206_that_stops_short_is_irrecoverable() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/short")
            .with_status(206)
            .with_header("content-range", "bytes 0-99/100")
            .with_chunked_body(|w| w.write_all(&[b'x'; 50]))
            .create_async()
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse(&format!("{}/short", server.url())).unwrap()),
            client,
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None)
            .await
            .expect("the 206 must be accepted");
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => panic!("a 50-byte body for a 100-byte range must not end cleanly"),
                Err((e, _)) => {
                    assert!(
                        matches!(e, HttpError::Irrecoverable),
                        "expected Irrecoverable, got {e:?}"
                    );
                    break;
                }
            }
        }
        assert_eq!(total, 50);
    }

    /// Regression: a chunked `206` that delivers the whole range still ends with
    /// a clean `Ok(None)`.
    #[cfg(feature = "reqwest")]
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn a_chunked_206_that_fills_the_range_ends_cleanly() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/full")
            .with_status(206)
            .with_header("content-range", "bytes 0-99/100")
            .with_chunked_body(|w| w.write_all(&[b'x'; 100]))
            .create_async()
            .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse(&format!("{}/full", server.url())).unwrap()),
            client,
            FileId::new(None, None),
        );
        let range = 0..100;
        let mut stream = Puller::pull(&mut puller, Some(&range), None)
            .await
            .expect("the 206 must be accepted");
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err((e, _)) => panic!("a complete body must end cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 100);
    }

    /// A response carrying the given validators, so the identity check can be
    /// exercised field by field.
    #[derive(Clone, Debug)]
    struct IdentityClient {
        etag: Option<&'static str>,
        last_modified: Option<&'static str>,
    }
    impl HttpClient for IdentityClient {
        type RequestBuilder = IdentityRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            IdentityRequestBuilder(self.clone())
        }
    }
    struct IdentityRequestBuilder(IdentityClient);
    impl HttpRequestBuilder for IdentityRequestBuilder {
        type Response = IdentityResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(IdentityResponse::new(self.0.etag, self.0.last_modified)))
        }
    }
    #[derive(Debug)]
    struct IdentityResponse {
        url: Url,
        headers: IdentityHeaders,
    }
    impl IdentityResponse {
        fn new(etag: Option<&'static str>, last_modified: Option<&'static str>) -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
                headers: IdentityHeaders {
                    etag,
                    last_modified,
                },
            }
        }
    }
    impl HttpResponse for IdentityResponse {
        type Headers = IdentityHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &self.headers
        }
        fn url(&self) -> &Url {
            &self.url
        }
        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send {
            std::future::ready(Ok(None))
        }
    }
    /// Only the two validators are ever present.
    #[derive(Debug)]
    struct IdentityHeaders {
        etag: Option<&'static str>,
        last_modified: Option<&'static str>,
    }
    impl HttpHeaders for IdentityHeaders {
        type GetHeaderError = MockError;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            match header {
                "etag" => self.etag.map(Cow::Borrowed).ok_or(MockError),
                "last-modified" => self.last_modified.map(Cow::Borrowed).ok_or(MockError),
                _ => Err(MockError),
            }
        }
    }

    /// The metadata `200` carries `Last-Modified`; the ranged `206` the puller
    /// sees for a slice does not. A whole-identity comparison reported that
    /// omission as a changed file, and since `MismatchedBody` is retryable the
    /// download never finished.
    #[tokio::test]
    async fn a_validator_missing_from_the_ranged_reply_is_not_a_mismatch() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            IdentityClient {
                etag: None,
                last_modified: None,
            },
            FileId::new(None, Some("Mon, 01 Jan 2024 00:00:00 GMT")),
        );
        let range = 0..20;
        assert!(
            Puller::pull(&mut puller, Some(&range), None).await.is_ok(),
            "a validator the 206 omits must not read as a changed file"
        );
    }

    /// A validator both sides carry and that differs is the case the check
    /// exists for: the body belongs to another resource.
    #[tokio::test]
    async fn a_different_etag_is_a_mismatch() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            IdentityClient {
                etag: Some("v2"),
                last_modified: None,
            },
            FileId::new(Some("v1"), None),
        );
        let result = Puller::pull(&mut puller, None, None).await;
        assert!(matches!(
            result,
            Err((HttpError::MismatchedBody(_, _), None))
        ));
    }

    /// Neither side names a validator: nothing changed as far as the headers can
    /// tell, so the body is streamed rather than refused.
    #[tokio::test]
    async fn identities_without_validators_match() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(
            Arc::new(url),
            IdentityClient {
                etag: None,
                last_modified: None,
            },
            FileId::new(None, None),
        );
        assert!(Puller::pull(&mut puller, None, None).await.is_ok());
    }

    /// A response that declares `Content-Encoding: gzip`, as a server that
    /// ignored `Accept-Encoding: identity` does.
    #[derive(Clone, Debug)]
    struct EncodedClient;
    impl HttpClient for EncodedClient {
        type RequestBuilder = EncodedRequestBuilder;
        fn get(&self, _url: Url, _range: Option<ProgressEntry>) -> Self::RequestBuilder {
            EncodedRequestBuilder
        }
    }
    struct EncodedRequestBuilder;
    impl HttpRequestBuilder for EncodedRequestBuilder {
        type Response = EncodedResponse;
        type RequestError = MockError;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(EncodedResponse::new()))
        }
    }
    #[derive(Debug)]
    struct EncodedResponse {
        url: Url,
    }
    impl EncodedResponse {
        fn new() -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
            }
        }
    }
    impl HttpResponse for EncodedResponse {
        type Headers = EncodedHeaders;
        type ChunkError = MockError;
        fn headers(&self) -> &Self::Headers {
            &EncodedHeaders
        }
        fn url(&self) -> &Url {
            &self.url
        }
        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send {
            // The body a backend with decompression enabled would hand over. It
            // must never reach the caller: decoded bytes do not line up with the
            // offsets that were requested.
            std::future::ready(Ok(Some(Bytes::from_static(b"decoded"))))
        }
    }
    /// Only `content-encoding` is present.
    #[derive(Debug)]
    struct EncodedHeaders;
    impl HttpHeaders for EncodedHeaders {
        type GetHeaderError = MockError;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            match header {
                "content-encoding" => Ok(Cow::Borrowed("gzip")),
                _ => Err(MockError),
            }
        }
    }

    /// `Accept-Encoding: identity` only negotiates; it cannot stop a server from
    /// coding the body, nor the backend from decoding it. A coded response must
    /// fail the pull instead of being streamed at the requested offsets.
    #[tokio::test]
    async fn a_coded_response_is_refused_before_any_byte_is_streamed() {
        let url = Url::parse("http://localhost").unwrap();
        let mut puller = HttpPuller::new(Arc::new(url), EncodedClient, FileId::new(None, None));
        let err = Puller::pull(&mut puller, None, None)
            .await
            .err()
            .expect("a gzip-coded body must not be streamed")
            .0;
        match err {
            HttpError::ContentEncoding { encoding, .. } => assert_eq!(encoding, "gzip"),
            other => panic!("expected the response's coding to be reported, got {other:?}"),
        }
    }

    /// Control: `identity` (in any case), an empty value, and a missing header
    /// all mean the body is the resource's own bytes.
    #[test]
    fn identity_is_not_a_coding() {
        struct EncodingHeader(&'static str);
        impl HttpHeaders for EncodingHeader {
            type GetHeaderError = MockError;
            fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
                match header {
                    "content-encoding" => Ok(Cow::Borrowed(self.0)),
                    _ => Err(MockError),
                }
            }
        }
        assert_eq!(content_encoding(&EncodingHeader("identity")), None);
        assert_eq!(content_encoding(&EncodingHeader("IDENTITY")), None);
        assert_eq!(content_encoding(&EncodingHeader("  ")), None);
        assert_eq!(content_encoding(&MockHeaders(None)), None);
        assert_eq!(
            content_encoding(&EncodingHeader("gzip")).as_deref(),
            Some("gzip")
        );
    }

    /// When the backend exposes a status, a whole-file request requires `200`
    /// (or a terminal bodyless `204`/`205` for a zero-byte resource), a ranged
    /// request accepts `200` or a `206` with a valid `Content-Range`, and every
    /// other status is refused instead of streamed as an error page.
    #[tokio::test]
    async fn unexpected_statuses_are_refused_when_status_is_known() {
        let url = Arc::new(Url::parse("http://localhost").unwrap());
        let range = 0..10u64;

        for status in [202u16, 404, 500] {
            let mut puller = HttpPuller::new(
                url.clone(),
                EndingClient::new(10, None).with_status(status),
                FileId::new(None, None),
            );
            let err = Puller::pull(&mut puller, None, None)
                .await
                .err()
                .expect("an error status must not be accepted as a whole file")
                .0;
            assert!(
                matches!(err, HttpError::UnexpectedStatus { status: got, .. } if got == status),
                "expected UnexpectedStatus({status}), got {err:?}"
            );
        }

        // `204`/`205` are terminal bodyless successes: a whole-file pull
        // accepts them as an empty resource.
        for status in [204u16, 205] {
            let mut puller = HttpPuller::new(
                url.clone(),
                EndingClient::new(0, None).with_status(status),
                FileId::new(None, None),
            );
            assert!(
                Puller::pull(&mut puller, None, None).await.is_ok(),
                "HTTP {status} must be accepted as a zero-byte whole-file response"
            );
        }

        // A whole-file request must not accept an unsolicited 206.
        let mut puller = HttpPuller::new(
            url.clone(),
            EndingClient::new(10, Some("bytes 0-9/10")).with_status(206),
            FileId::new(None, None),
        );
        let err = Puller::pull(&mut puller, None, None)
            .await
            .err()
            .expect("a whole-file request requires 200")
            .0;
        assert!(
            matches!(err, HttpError::UnexpectedStatus { status: 206, .. }),
            "expected UnexpectedStatus(206), got {err:?}"
        );

        // A 206 must carry a valid Content-Range even at offset 0.
        let mut puller = HttpPuller::new(
            url.clone(),
            EndingClient::new(10, None).with_status(206),
            FileId::new(None, None),
        );
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("a 206 without Content-Range cannot prove where the body starts")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 0, .. }),
            "expected RangeIgnored, got {err:?}"
        );

        // Control: a valid 206 and an ignored-Range 200 remain accepted.
        let mut puller = HttpPuller::new(
            url.clone(),
            EndingClient::new(10, Some("bytes 0-9/10")).with_status(206),
            FileId::new(None, None),
        );
        assert!(
            Puller::pull(&mut puller, Some(&range), None).await.is_ok(),
            "a valid 206 remains a valid ranged response"
        );
        let mut puller = HttpPuller::new(
            url,
            EndingClient::new(10, None).with_status(200),
            FileId::new(None, None),
        );
        assert!(
            Puller::pull(&mut puller, Some(&range), None).await.is_ok(),
            "a 200 answer to a range rooted at 0 keeps the existing semantics"
        );
    }

    /// A blank first `Content-Range` field must not hide a second real one; a
    /// repeated header is a protocol error.
    #[tokio::test]
    async fn duplicate_content_range_fields_are_refused() {
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse("http://localhost").unwrap()),
            EndingClient::new(100, Some("bytes 0-99/100"))
                .with_content_range_values(vec!["", "bytes 0-99/100"]),
            FileId::new(None, None),
        );
        let range = 0..100;
        let err = Puller::pull(&mut puller, Some(&range), None)
            .await
            .err()
            .expect("a repeated Content-Range must not be accepted")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { start: 0, .. }),
            "expected RangeIgnored, got {err:?}"
        );
    }

    /// `bytes 0-149/120` encloses bytes past the complete length and is
    /// malformed; the puller must refuse it instead of delivering 120 bytes
    /// into a resource declared 120 bytes long.
    #[tokio::test]
    async fn content_range_past_the_complete_length_is_refused() {
        let mut puller = HttpPuller::new(
            Arc::new(Url::parse("http://localhost").unwrap()),
            EndingClient::new(100, Some("bytes 0-149/120")),
            FileId::new(None, None),
        );
        let err = Puller::pull(&mut puller, None, None)
            .await
            .err()
            .expect("a range past the declared resource length must be refused")
            .0;
        assert!(
            matches!(err, HttpError::RangeIgnored { .. }),
            "expected RangeIgnored, got {err:?}"
        );
    }

    /// Empty chunks are skipped, and a backend that returns them forever cannot
    /// busy-spin the executor and starve timers.
    #[tokio::test]
    async fn empty_chunks_are_skipped_without_busy_spinning() {
        let url = Arc::new(Url::parse("http://localhost").unwrap());
        let mut puller = HttpPuller::new(
            url.clone(),
            EndingClient::new(5, None).with_empty_chunks(3),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        let mut total = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => total += chunk.len(),
                Ok(None) => break,
                Err(e) => panic!("empty chunks must be skipped cleanly, got {e:?}"),
            }
        }
        assert_eq!(total, 5);

        let mut puller = HttpPuller::new(
            url,
            EndingClient::new(5, None).with_empty_chunks(u64::MAX),
            FileId::new(None, None),
        );
        let mut stream = Puller::pull(&mut puller, None, None).await.unwrap();
        let polled = tokio::time::timeout(Duration::from_millis(50), stream.try_next()).await;
        assert!(
            polled.is_err(),
            "an endless empty-chunk stream must yield to the executor so timers can fire"
        );
    }
}
