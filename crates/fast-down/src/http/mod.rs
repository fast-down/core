//! A backend-agnostic HTTP download layer.
//!
//! This module defines a set of small traits — [`HttpClient`],
//! [`HttpRequestBuilder`], [`HttpResponse`], and [`HttpHeaders`] — that abstract
//! over any HTTP client implementation (for example the `reqwest` wrapper in
//! the `reqwest` module). On top of them it provides:
//!
//! * [`HttpPuller`]: a [`fast_pull::Puller`] that streams bytes over HTTP, with
//!   range support and file-identity (resumability) checks.
//! * [`Prefetch`]: resolves a [`crate::UrlInfo`] for a URL via a prefetch request.
//! * [`ContentDisposition`]: parses the `Content-Disposition` header for filenames.
//! * [`manual_redirect`]: RFC 9110-aware `Referer` computation for redirect following.
//! * [`HttpError`]: the error type produced by this layer.
//!
//! Most users do not use these types directly; instead they use
//! `FastDownPuller` (from the `fast-puller` feature), which wraps
//! [`HttpPuller`] with a smart-redirecting `reqwest` client. `FastDownPuller`
//! only pulls: resolving [`crate::UrlInfo`] is a separate step, done by calling
//! [`Prefetch::prefetch`] on an [`HttpClient`] (the `fast-puller` feature's
//! `build_client` returns one).

mod content_disposition;
pub mod manual_redirect;
mod prefetch;
mod puller;
pub use content_disposition::*;
pub use manual_redirect::*;
pub use prefetch::*;
pub use puller::*;

use crate::url_info::FileId;
use bytes::Bytes;
use fast_pull::{ProgressEntry, PullResult, PullerError};
use std::{borrow::Cow, fmt::Debug, future::Future, time::Duration};
use url::Url;

/// Abstraction over an HTTP client that can send GET requests with optional byte-range headers.
///
/// Implementations must return the response body **undecoded**: the downloader
/// writes body bytes at the absolute offsets it asks for, so a body that went
/// through a content coding is not the resource's bytes. Every request asks for
/// `Accept-Encoding: identity`, but a server may ignore that. A backend that
/// decodes on its own — as `reqwest` does when its decompression features are
/// enabled — also removes the `Content-Encoding` header, so this layer cannot
/// see the decoding; an implementation must not decode. [`HttpPuller`] and the
/// prefetch still check the header and report [`HttpError::ContentEncoding`]
/// when the coding is visible.
pub trait HttpClient: Clone + Send + Sync + Unpin + 'static {
    /// The request builder this client produces.
    type RequestBuilder: HttpRequestBuilder;
    /// Start a GET request, optionally restricted to `range`.
    fn get(&self, url: Url, range: Option<ProgressEntry>) -> Self::RequestBuilder;
}
/// Abstraction over an HTTP request builder that can be sent to produce a response.
pub trait HttpRequestBuilder {
    /// The response type produced on success.
    type Response: HttpResponse;
    /// The error type for a failed send.
    type RequestError: std::error::Error + Send + Sync + Unpin;
    /// Send the request, producing a response or a retryable error.
    fn send(self) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send;
}
/// Abstraction over an HTTP response that provides headers, final URL, and chunked body reading.
pub trait HttpResponse: Send + Sync + Debug + Unpin {
    /// The response's header map type.
    type Headers: HttpHeaders;
    /// The error type produced while reading a body chunk.
    type ChunkError: std::error::Error + Send + Sync + Unpin;
    /// The response headers.
    fn headers(&self) -> &Self::Headers;
    /// The URL the response was served from, after redirects.
    fn url(&self) -> &Url;
    /// The HTTP status code of the response, when the backend exposes one.
    ///
    /// The default is `None` for backends that do not track a status code.
    /// Callers that need to refuse unexpected statuses (for example a `206`
    /// metadata answer) check it only when it is known.
    fn status(&self) -> Option<u16> {
        None
    }
    /// Read the next body chunk, or `None` at end of body.
    fn chunk(&mut self) -> impl Future<Output = Result<Option<Bytes>, Self::ChunkError>> + Send;
}
/// Abstraction over HTTP response headers, providing typed get-by-name access.
pub trait HttpHeaders {
    /// The error type for a failed header lookup.
    type GetHeaderError: std::error::Error + Send + Sync + Unpin;
    /// Get a header value by name.
    ///
    /// # Errors
    /// Returns an error if the header cannot be retrieved
    fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError>;

    /// Get every value of a header by name.
    ///
    /// Header fields may be repeated (for example `Content-Encoding`), and
    /// treating a repeated header as a single value can hide a non-identity
    /// coding or a second token. The default implementation returns at most the
    /// single value from [`get`](Self::get), so existing implementors keep
    /// compiling; backends whose header map can carry repeated values should
    /// override it to return all of them in order.
    fn get_all(&self, header: &str) -> Vec<Cow<'_, str>> {
        self.get(header).ok().into_iter().collect()
    }
}

/// Projected [`HttpClient::RequestBuilder`] type for a given client.
pub type GetRequestBuilder<Client> = <Client as HttpClient>::RequestBuilder;
/// Projected [`HttpResponse`] type for a given request builder.
pub type GetResponse<Client> = <GetRequestBuilder<Client> as HttpRequestBuilder>::Response;
/// Projected request error type for a given client.
pub type GetRequestError<Client> = <GetRequestBuilder<Client> as HttpRequestBuilder>::RequestError;
/// Projected chunk error type for a given client.
pub type GetChunkError<Client> = <GetResponse<Client> as HttpResponse>::ChunkError;
/// Projected headers type for a given client.
pub type GetHeader<Client> = <GetResponse<Client> as HttpResponse>::Headers;
/// Projected header-get error type for a given client.
pub type GetHeaderError<Client> = <GetHeader<Client> as HttpHeaders>::GetHeaderError;

/// A byte-range `Content-Range` header value (RFC 9110 §14.4).
///
/// The downloader and the prefetch probe ask different questions about the same
/// header, so they share this one parser: the downloader needs the body's first
/// byte, the probe needs to know whether the answer is the `bytes 0-0/<size>` it
/// asked for. One parser keeps both answers consistent with each other, but they
/// are deliberately not the same answer: the downloader accepts a body starting
/// at any offset, while the probe recognizes only the one-byte `0-0` shape it
/// itself asked for.
///
/// The range unit is matched case-insensitively and whitespace is tolerated
/// around both the unit and the byte offsets, because servers in the wild send
/// `Bytes 0-0/1024`, `bytes  0-0/1024`, and `bytes 0-0 / 1024`.
///
/// The complete length after the slash is kept for both forms. It is the only
/// size a chunked `200` leaves behind: with no `Content-Length` to read, the
/// `bytes 0-0/<size>` answer to the probe is where the size comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContentRange {
    /// The first byte offset of the enclosed range; `None` for the unsatisfied
    /// form `bytes */<size>`.
    first: Option<u64>,
    /// The last byte offset of the enclosed range, together with `first`.
    last: Option<u64>,
    /// The complete length the range is a part of, when the value names one;
    /// `None` for `bytes 0-0/*` or a value with no `/` part.
    complete: Option<u64>,
}

impl ContentRange {
    /// Parse `raw`. `None` means "not a byte range at all": a different or
    /// missing range unit, or a value with no `first-last` part.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        // The unit is the leading run of ASCII letters. Finding it by character
        // instead of by a fixed byte index keeps every slice on a UTF-8
        // boundary, so a multi-byte header value can never panic the parser.
        let unit_end = trimmed
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(trimmed.len());
        if !trimmed[..unit_end].eq_ignore_ascii_case("bytes") {
            return None;
        }
        let rest = trimmed[unit_end..].trim_start();
        // The complete length is optional: a value with no `/` still yields the
        // offsets it does carry, and `*` names no length at all. When a `/` is
        // present, however, the part after it must be `*` or a number: a
        // malformed suffix such as `bytes 0-0/abc` is not a valid byte range and
        // must be rejected instead of silently losing its complete length.
        let (range, complete) = match rest.split_once('/') {
            Some((range, raw_complete)) => {
                let raw_complete = raw_complete.trim();
                let complete = if raw_complete == "*" {
                    None
                } else {
                    Some(raw_complete.parse().ok()?)
                };
                (range, complete)
            }
            None => (rest, None),
        };
        // `bytes */<size>` answers an unsatisfiable range: a valid value, but
        // it describes no body offset.
        if range.trim() == "*" {
            return Some(Self {
                first: None,
                last: None,
                complete,
            });
        }
        let (first, last) = range.split_once('-')?;
        let first = first.trim().parse().ok()?;
        let last = last.trim().parse().ok()?;
        // `first > last` encloses no byte and is malformed; rejecting it here
        // keeps a reversed range from being accepted as a valid offset.
        if first > last {
            return None;
        }
        // The complete length is the resource size and `last` is inclusive, so
        // an enclosed range must end before it. `bytes 0-149/120` describes a
        // body that cannot fit in the resource it claims to belong to; rejecting
        // it here keeps `accept_span` from ever delivering bytes past the
        // declared length.
        if let Some(complete) = complete
            && complete <= last
        {
            return None;
        }
        Some(Self {
            first: Some(first),
            last: Some(last),
            complete,
        })
    }

    /// The first byte offset the response body starts at.
    pub(crate) const fn first_byte(self) -> Option<u64> {
        self.first
    }

    /// The number of bytes this range encloses: `last - first + 1`, because
    /// `last` is inclusive.
    ///
    /// `None` for a value that names no body (`bytes */<size>`) and for one whose
    /// end precedes its start — that encloses no byte, and the subtraction must
    /// not wrap. [`parse`](Self::parse) rejects such a reversed range, so this
    /// is a defensive check on a value built some other way.
    pub(crate) fn span_len(self) -> Option<u64> {
        let last = self.last?;
        let first = self.first?;
        last.checked_sub(first)?.checked_add(1)
    }

    /// The complete length of the resource this range belongs to, when the
    /// header names one.
    pub(crate) const fn complete_length(self) -> Option<u64> {
        self.complete
    }

    /// Whether this is the `bytes 0-0/<size>` answer to a `Range: bytes=0-0`
    /// probe: a `bytes` range enclosing exactly byte 0.
    pub(crate) const fn is_zero_probe(self) -> bool {
        matches!((self.first, self.last), (Some(0), Some(0)))
    }
}

/// The result of reading every `Content-Range` header value from a response.
///
/// Repeated fields are a protocol error rather than "take the first value":
/// `HeaderMap::get` only sees the first field, so a leading blank value would
/// hide a second real one. Non-empty values that do not parse are likewise
/// invalid rather than absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContentRangeHeader {
    /// No header field, or a single blank value.
    Absent,
    /// A repeated field or a non-empty value that is not a byte range. Carries
    /// the offending value(s) for diagnostics.
    Invalid(String),
    /// Exactly one valid byte-range value.
    Range(ContentRange),
}

impl ContentRangeHeader {
    /// The parsed value, when there was exactly one valid header.
    pub(crate) const fn content_range(&self) -> Option<ContentRange> {
        match self {
            Self::Range(range) => Some(*range),
            Self::Absent | Self::Invalid(_) => None,
        }
    }

    /// Whether a non-blank header was present, parsed or not.
    pub(crate) const fn is_present(&self) -> bool {
        !matches!(self, Self::Absent)
    }
}

/// Read all `Content-Range` header values and classify the response.
pub(crate) fn parse_content_range_header(headers: &impl HttpHeaders) -> ContentRangeHeader {
    let values: Vec<_> = headers.get_all("content-range");
    let Some(first) = values.first() else {
        return ContentRangeHeader::Absent;
    };
    if values.len() > 1 {
        let joined = values
            .iter()
            .map(|value| value.trim())
            .collect::<Vec<_>>()
            .join(", ");
        return ContentRangeHeader::Invalid(joined);
    }
    let raw = first.trim();
    if raw.is_empty() {
        return ContentRangeHeader::Absent;
    }
    ContentRange::parse(raw).map_or_else(
        || ContentRangeHeader::Invalid(raw.to_string()),
        ContentRangeHeader::Range,
    )
}

/// The content coding a response declares, when it changes the body's bytes.
///
/// `None` when the header is missing, empty, or `identity` (case-insensitive):
/// all three say the bytes on the wire are the resource's own. Every value the
/// backend reports is checked (repeated header fields and comma-separated lists
/// are split and trimmed), and any non-empty token other than `identity` is
/// returned so the caller can report it — the downloader writes body bytes at
/// the absolute offsets it asked for, which a coded representation does not
/// line up with.
pub(crate) fn content_encoding(headers: &impl HttpHeaders) -> Option<String> {
    for raw in headers.get_all("content-encoding") {
        for token in raw.split(',') {
            let token = token.trim();
            if token.is_empty() || token.eq_ignore_ascii_case("identity") {
                continue;
            }
            return Some(token.to_string());
        }
    }
    None
}

/// The body length a response's `Content-Length` declares, if it carries a
/// parseable one.
pub(crate) fn declared_body_length(headers: &impl HttpHeaders) -> Option<u64> {
    headers
        .get("content-length")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// A response rendered for an error message: its URL without userinfo,
/// fragment, or query values (query parameter names are kept), and none of its
/// header values.
///
/// A response's own `Debug` prints the full URL and every header value, and both
/// routinely carry credentials (a presigned URL signs with its query, a failure
/// may carry `Set-Cookie`). An error message ends up in a log, so it carries
/// only the redacted URL — the same policy [`crate::redact::redacted_url`]
/// applies to the URL itself, extended to the response wrapper.
pub(crate) fn redacted_response(resp: &impl HttpResponse) -> String {
    crate::redact::redacted_url(resp.url())
}

/// Errors that can occur during HTTP download operations.
///
/// Maps to the various stages of an HTTP request: building, streaming chunks,
/// detecting mismatched file identity, and irrecoverable failures.
///
/// `#[non_exhaustive]`: new ways for a response to be wrong get their own
/// variant, and a caller outside this crate must not fail to compile because of
/// one it has never seen.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum HttpError<Client: HttpClient> {
    /// The HTTP request failed to send.
    #[error("HTTP request failed: {0}")]
    Request(#[source] GetRequestError<Client>),
    /// The request outlived the layer's own time budget without being answered.
    ///
    /// The backend may have timeouts of its own; this one bounds a request whose
    /// connection was accepted and then left silent. It surfaces as an ordinary
    /// failure, so a caller's retries apply exactly as they do to a reset.
    #[error("the HTTP request did not answer within {0:?}")]
    Timeout(Duration),
    /// Reading a response body chunk failed.
    ///
    /// The response is spent: the number of bytes lost to the failed read is
    /// unknown, so the puller ends the attempt and reports
    /// [`Irrecoverable`](Self::Irrecoverable) on any later poll. The engine
    /// therefore classifies this as an unusable stream, drops it and retries the
    /// range on a freshly built puller.
    #[error(
        "HTTP chunk read failed: {}\n  response: {}",
        _0,
        redacted_response(_1)
    )]
    Chunk(#[source] GetChunkError<Client>, GetResponse<Client>),
    /// The current stream is unusable: the engine must drop it and rebuild the
    /// puller before retrying the same range.
    ///
    /// This is not fatal and does not end the session. The engine abandons this
    /// attempt and requests the same range again after its backoff, exactly as
    /// it does for a recoverable failure; the difference is that the broken
    /// stream is discarded instead of being polled again.
    #[error("irrecoverable pull error")]
    Irrecoverable,
    /// The response's file identity did not match the expected one.
    ///
    /// The field is the identity the server just reported, which is *not* the
    /// expected one: the download started from a different version.
    #[error(
        "body mismatch: the server answered with {:?}, not the identity the download started from\n  response: {}",
        _0,
        redacted_response(_1)
    )]
    MismatchedBody(FileId, GetResponse<Client>),
    /// A response carried an unexpected or malformed `Content-Range`.
    ///
    /// A metadata request asks for the whole resource, so any `Content-Range`
    /// makes its `Content-Length` the length of that slice, which would become
    /// the download's size and truncate it. A range probe also reports a
    /// repeated or unparseable `Content-Range` through this variant.
    #[error(
        "the response carried an unexpected or malformed Content-Range ({range})\n  response: {}",
        redacted_response(resp)
    )]
    UnexpectedContentRange {
        /// The `Content-Range` value(s) the response declared.
        range: String,
        /// The response that carried it.
        resp: GetResponse<Client>,
    },
    /// A response carried a status this layer cannot use.
    ///
    /// A metadata request asks for the whole resource, so only `200 OK` can
    /// define the download's size and bytes; `206 Partial Content` is a slice
    /// even when it omits `Content-Range`, and other `2xx` statuses carry no
    /// resource representation. The downloader similarly refuses unexpected
    /// statuses when the backend exposes them (a whole-file request requires
    /// `200`, a ranged request `200` or `206`).
    #[error(
        "the response had HTTP status {status}\n  response: {}",
        redacted_response(resp)
    )]
    UnexpectedStatus {
        /// The status code the response carried.
        status: u16,
        /// The response that carried it.
        resp: GetResponse<Client>,
    },
    /// The metadata response and the range probe disagree about the resource's
    /// size, so one of them describes another version (or another resource).
    #[error(
        "the metadata response declares {metadata} bytes but the range probe reports {probe}\n  response: {}",
        redacted_response(resp)
    )]
    SizeMismatch {
        /// The size the metadata response's `Content-Length` declared.
        metadata: u64,
        /// The complete length the probe's `Content-Range` named.
        probe: u64,
        /// The metadata response.
        resp: GetResponse<Client>,
    },
    /// The server answered a ranged request with a body that does not start at
    /// the requested offset — typically a whole-file `200` reply to a `Range`
    /// request. Writing it where the caller asked for would corrupt the output.
    #[error(
        "server ignored the range request: expected a body starting at byte {start}\n  response: {}",
        redacted_response(resp)
    )]
    RangeIgnored {
        /// The offset the request asked for.
        start: u64,
        /// The response that did not honour it.
        resp: GetResponse<Client>,
    },
    /// The response body is longer than the span its `Content-Range` announced.
    /// The excess belongs to no offset the caller asked for, so the body cannot
    /// be streamed as the requested range. The bytes the response did deliver
    /// inside the announced span are handed over first; the response is then
    /// abandoned.
    #[error(
        "body over-delivery: the response announced {expected} bytes but delivered more\n  response: {}",
        redacted_response(resp)
    )]
    OverDelivery {
        /// The number of bytes the response's `Content-Range` named.
        expected: u64,
        /// The response that kept sending past it.
        resp: GetResponse<Client>,
    },
    /// The response body is not the resource's own bytes: it carries a
    /// `Content-Encoding` other than `identity`.
    ///
    /// The downloader writes body bytes at the absolute offsets named by the
    /// range it asked for, so a coded body cannot be used at all — its bytes
    /// are a representation, not the resource's bytes at those offsets.
    /// `identity` is requested on every request, but a server may ignore it. A
    /// backend that decodes on its own also removes the header, so this is only
    /// reported by a backend that leaves the coding visible; the `reqwest`
    /// client is built without its decompression features for exactly this
    /// reason.
    #[error(
        "the response body is `{encoding}`-encoded, not the resource's bytes\n  response: {}",
        redacted_response(resp)
    )]
    ContentEncoding {
        /// The `Content-Encoding` value the response declared.
        encoding: String,
        /// The response that carried it.
        resp: GetResponse<Client>,
    },
}

impl<Client: HttpClient> std::fmt::Debug for HttpError<Client> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(e) => f.debug_tuple("Request").field(e).finish(),
            Self::Timeout(timeout) => f.debug_tuple("Timeout").field(timeout).finish(),
            Self::Chunk(e, r) => f
                .debug_tuple("Chunk")
                .field(e)
                .field(&redacted_response(r))
                .finish(),
            Self::Irrecoverable => f.write_str("Irrecoverable"),
            Self::MismatchedBody(id, r) => f
                .debug_tuple("MismatchedBody")
                .field(id)
                .field(&redacted_response(r))
                .finish(),
            Self::UnexpectedContentRange { range, resp } => f
                .debug_struct("UnexpectedContentRange")
                .field("range", range)
                .field("resp", &redacted_response(resp))
                .finish(),
            Self::UnexpectedStatus { status, resp } => f
                .debug_struct("UnexpectedStatus")
                .field("status", status)
                .field("resp", &redacted_response(resp))
                .finish(),
            Self::SizeMismatch {
                metadata,
                probe,
                resp,
            } => f
                .debug_struct("SizeMismatch")
                .field("metadata", metadata)
                .field("probe", probe)
                .field("resp", &redacted_response(resp))
                .finish(),
            Self::RangeIgnored { start, resp } => f
                .debug_struct("RangeIgnored")
                .field("start", start)
                .field("resp", &redacted_response(resp))
                .finish(),
            Self::OverDelivery { expected, resp } => f
                .debug_struct("OverDelivery")
                .field("expected", expected)
                .field("resp", &redacted_response(resp))
                .finish(),
            Self::ContentEncoding { encoding, resp } => f
                .debug_struct("ContentEncoding")
                .field("encoding", encoding)
                .field("resp", &redacted_response(resp))
                .finish(),
        }
    }
}

impl<C: HttpClient> PullerError for HttpError<C> {
    fn is_irrecoverable(&self) -> bool {
        // `Chunk` and `OverDelivery` are reported after the response has been
        // (or must be) abandoned: `complete_stream` only continues with the
        // `Irrecoverable` tail, which would produce a second error and a second
        // backoff for one bad body. Report them as an unusable stream up front
        // so the engine drops this response, rebuilds the puller and re-pulls
        // the range exactly once. Reading on would also be unsafe: the number of
        // bytes lost to a failed read is unknown, and the engine continues at
        // the last *delivered* byte.
        matches!(
            self,
            Self::Irrecoverable | Self::Chunk(..) | Self::OverDelivery { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::{
        ContentRange, ContentRangeHeader, HttpClient, HttpError, HttpHeaders, HttpRequestBuilder,
        HttpResponse, content_encoding, parse_content_range_header, prefetch::zero_range_answer,
    };
    use crate::url_info::FileId;
    use bytes::Bytes;
    use fast_pull::{PullResult, PullerError};
    use std::{borrow::Cow, future::Future};
    use url::Url;

    /// A header map holding a single `content-range` value; every other header
    /// reads as absent.
    struct RangeHeader(&'static str);
    impl HttpHeaders for RangeHeader {
        type GetHeaderError = std::convert::Infallible;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            Ok(Cow::Borrowed(if header == "content-range" {
                self.0
            } else {
                ""
            }))
        }
    }

    /// The shared parser's own contract, independent of either call site.
    #[test]
    fn content_range_parser_reads_units_and_offsets() {
        for raw in [
            "bytes 0-0/1024",
            "Bytes 0-0/1024",
            "bytes  0-0/1024",
            "bytes\t0-0/1024",
            " bytes 0-0/1024 ",
            "bytes 0 - 0 / 1024",
            "bytes0-0/1024",
        ] {
            let parsed = ContentRange::parse(raw).unwrap();
            assert_eq!(parsed.first_byte(), Some(0), "start offset of {raw:?}");
            assert!(parsed.is_zero_probe(), "{raw:?} encloses byte 0 only");
        }

        // The complete length is not part of either answer, but it must survive
        // parsing: it is the size a chunked metadata response otherwise lacks.
        let ranged = ContentRange::parse("bytes 5-9/20").unwrap();
        assert_eq!(ranged.first_byte(), Some(5));
        assert_eq!(ranged.complete_length(), Some(20));
        assert!(!ranged.is_zero_probe());

        // The unsatisfied form is a valid value that names no body offset.
        let unsatisfied = ContentRange::parse("bytes */1024").unwrap();
        assert_eq!(unsatisfied.first_byte(), None);
        assert_eq!(unsatisfied.complete_length(), Some(1024));
        assert!(!unsatisfied.is_zero_probe());

        // A wildcard or absent length parses as "unknown", never as 0.
        assert_eq!(
            ContentRange::parse("bytes 0-0/*")
                .unwrap()
                .complete_length(),
            None
        );
        assert_eq!(
            ContentRange::parse("bytes 0-0").unwrap().complete_length(),
            None
        );

        // A different unit is not a byte range at all.
        assert_eq!(ContentRange::parse("items 0-0/1024"), None);
        // Nor is a value with no range part.
        assert_eq!(ContentRange::parse("bytes"), None);
        assert_eq!(ContentRange::parse(""), None);

        // Multi-byte UTF-8 must be rejected, never sliced mid-character.
        assert_eq!(ContentRange::parse("字节 0-0/1024"), None);
        assert_eq!(ContentRange::parse("bytes 😀"), None);
    }

    #[test]
    fn content_range_parser_rejects_reversed_and_malformed_values() {
        // `first > last` encloses no byte.
        assert_eq!(ContentRange::parse("bytes 5-4/10"), None);
        assert_eq!(ContentRange::parse("bytes 5-4/*"), None);
        // The complete length must exceed the inclusive `last`; otherwise the
        // range describes bytes outside the resource it belongs to.
        assert_eq!(ContentRange::parse("bytes 0-149/120"), None);
        assert_eq!(ContentRange::parse("bytes 0-99/99"), None);
        assert_eq!(
            ContentRange::parse("bytes 0-99/100").unwrap().span_len(),
            Some(100)
        );
        // `bytes */size` names no enclosed span, so the check does not apply.
        assert_eq!(
            ContentRange::parse("bytes */0").unwrap().complete_length(),
            Some(0)
        );
        // A slash must be followed by `*` or a number; a malformed suffix is
        // not a valid range even when the offsets parse.
        assert_eq!(ContentRange::parse("bytes 0-0/abc"), None);
        assert_eq!(ContentRange::parse("bytes 0-0/"), None);
        assert_eq!(ContentRange::parse("bytes */abc"), None);
        assert_eq!(ContentRange::parse("bytes */"), None);
        // The valid wildcard forms still parse.
        assert_eq!(
            ContentRange::parse("bytes 0-0/*")
                .unwrap()
                .complete_length(),
            None
        );
        let unsatisfied = ContentRange::parse("bytes */1024").unwrap();
        assert_eq!(unsatisfied.first_byte(), None);
        assert_eq!(unsatisfied.complete_length(), Some(1024));
    }

    /// A header map with repeated `content-range` values.
    struct MultiRangeHeaders(Vec<&'static str>);
    impl HttpHeaders for MultiRangeHeaders {
        type GetHeaderError = std::convert::Infallible;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            Ok(Cow::Borrowed(if header == "content-range" {
                self.0.first().copied().unwrap_or("")
            } else {
                ""
            }))
        }
        fn get_all(&self, header: &str) -> Vec<Cow<'_, str>> {
            if header == "content-range" {
                self.0.iter().map(|value| Cow::Borrowed(*value)).collect()
            } else {
                Vec::new()
            }
        }
    }

    #[test]
    fn repeated_or_malformed_content_range_is_a_protocol_error() {
        assert_eq!(
            parse_content_range_header(&MultiRangeHeaders(vec![])),
            ContentRangeHeader::Absent
        );
        assert_eq!(
            parse_content_range_header(&MultiRangeHeaders(vec!["   "])),
            ContentRangeHeader::Absent
        );
        assert!(matches!(
            parse_content_range_header(&MultiRangeHeaders(vec!["", "bytes 0-99/100"])),
            ContentRangeHeader::Invalid(_)
        ));
        assert!(matches!(
            parse_content_range_header(&MultiRangeHeaders(vec![
                "bytes 0-99/100",
                "bytes 0-49/100"
            ])),
            ContentRangeHeader::Invalid(_)
        ));
        assert!(matches!(
            parse_content_range_header(&MultiRangeHeaders(vec!["bytes 0-149/120"])),
            ContentRangeHeader::Invalid(_)
        ));
        assert!(matches!(
            parse_content_range_header(&MultiRangeHeaders(vec!["bytes 0-99/100"])),
            ContentRangeHeader::Range(_)
        ));
    }

    /// A header repeated across several fields, as `HeaderMap::get_all` reports.
    struct MultiEncodingHeaders(Vec<&'static str>);
    impl HttpHeaders for MultiEncodingHeaders {
        type GetHeaderError = std::convert::Infallible;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            Ok(Cow::Borrowed(if header == "content-encoding" {
                self.0.first().copied().unwrap_or("")
            } else {
                ""
            }))
        }
        fn get_all(&self, header: &str) -> Vec<Cow<'_, str>> {
            if header == "content-encoding" {
                self.0.iter().map(|value| Cow::Borrowed(*value)).collect()
            } else {
                Vec::new()
            }
        }
    }

    #[test]
    fn content_encoding_checks_all_values_and_splits_lists() {
        assert_eq!(
            content_encoding(&MultiEncodingHeaders(vec!["identity", "gzip"])).as_deref(),
            Some("gzip"),
            "a coding in a repeated header field must not be hidden by the first identity value"
        );
        assert_eq!(
            content_encoding(&MultiEncodingHeaders(vec!["identity, identity"])),
            None
        );
        assert_eq!(
            content_encoding(&MultiEncodingHeaders(vec![" identity , br "])).as_deref(),
            Some("br")
        );
        assert_eq!(
            content_encoding(&MultiEncodingHeaders(vec!["", "identity"])),
            None
        );
        assert_eq!(content_encoding(&MultiEncodingHeaders(vec![])), None);
    }

    /// Both call sites read the same header through the same parser, so they
    /// must agree about the offset it names. They do **not** agree about range
    /// support, and that difference is deliberate: the downloader accepts a body
    /// starting at any offset, while the probe only counts the literal `bytes
    /// 0-0` answer to the request it sent.
    ///
    /// The bug this guards: the probe used to require the literal prefix
    /// `bytes 0-0/`, so `bytes  0-0/1024` was range-capable for the downloader
    /// and not for the probe, and a large file silently degraded to one stream.
    /// The `bytes 0-5/100` row pins the opposite direction: the downloader reads
    /// offset 0 from it, but the probe must not call it range support.
    #[test]
    fn both_content_range_call_sites_read_the_same_offset() {
        let cases: &[(&str, Option<u64>, bool)] = &[
            ("bytes 0-0/1024", Some(0), true),
            ("Bytes 0-0/1024", Some(0), true),
            ("bytes  0-0/1024", Some(0), true),
            ("bytes\t0-0/1024", Some(0), true),
            (" bytes 0-0/1024 ", Some(0), true),
            ("bytes */1024", None, false),
            ("bytes 5-9/20", Some(5), false),
            ("bytes 0-5/100", Some(0), false),
            ("items 0-0/1024", None, false),
            ("", None, false),
            ("字节 0-0/1024", None, false),
        ];
        for &(raw, expected_start, probe_accepts) in cases {
            let headers = RangeHeader(raw);
            let start = ContentRange::parse(raw).and_then(ContentRange::first_byte);
            assert_eq!(start, expected_start, "downloader's offset for {raw:?}");
            assert_eq!(
                zero_range_answer(&headers).is_some(),
                probe_accepts,
                "the probe accepts only the `bytes 0-0` shape it asked for, for {raw:?}"
            );
        }
    }

    #[derive(Clone, Debug)]
    struct MockClient;
    impl HttpClient for MockClient {
        type RequestBuilder = MockRequestBuilder;
        fn get(&self, _url: Url, _range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            MockRequestBuilder
        }
    }
    struct MockRequestBuilder;
    impl HttpRequestBuilder for MockRequestBuilder {
        type Response = MockResponse;
        type RequestError = MockErr;
        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(Ok(MockResponse::new()))
        }
    }
    /// A response whose URL carries credentials in both the userinfo and the
    /// query, as a presigned download URL does.
    fn secret_response() -> MockResponse {
        MockResponse {
            url: Url::parse("http://user:hunter2@example.com/a.bin?X-Amz-Signature=hunter2")
                .unwrap(),
        }
    }

    /// A response's `Debug` prints the full URL and every header value, so an
    /// error message that embeds it puts a presigned URL's signature and any
    /// `Set-Cookie` into the log the caller writes. `Display` is what the
    /// README example prints, so both renderings are checked.
    #[test]
    fn error_rendering_redacts_the_response_url() {
        let errors: Vec<HttpError<MockClient>> = vec![
            HttpError::Chunk(MockErr, secret_response()),
            HttpError::MismatchedBody(FileId::new(None, None), secret_response()),
            HttpError::UnexpectedContentRange {
                range: "bytes 0-9/10".to_string(),
                resp: secret_response(),
            },
            HttpError::UnexpectedStatus {
                status: 206,
                resp: secret_response(),
            },
            HttpError::SizeMismatch {
                metadata: 1,
                probe: 2,
                resp: secret_response(),
            },
            HttpError::RangeIgnored {
                start: 0,
                resp: secret_response(),
            },
            HttpError::OverDelivery {
                expected: 1,
                resp: secret_response(),
            },
            HttpError::ContentEncoding {
                encoding: "gzip".to_string(),
                resp: secret_response(),
            },
        ];
        for error in &errors {
            let shown = error.to_string();
            assert!(
                !shown.contains("hunter2"),
                "Display leaked a credential: {shown}"
            );
            assert!(
                shown.contains("/a.bin"),
                "the path must stay for diagnosis: {shown}"
            );
            assert!(
                shown.contains("X-Amz-Signature=<redacted>"),
                "the query parameter name must stay while its value is hidden: {shown}"
            );
            let debug = format!("{error:?}");
            assert!(
                !debug.contains("hunter2"),
                "Debug leaked a credential: {debug}"
            );
        }
    }

    #[derive(Debug)]
    struct MockResponse {
        url: Url,
    }
    impl MockResponse {
        fn new() -> Self {
            Self {
                url: Url::parse("http://mock-url").unwrap(),
            }
        }
    }
    impl HttpResponse for MockResponse {
        type Headers = MockHeaders;
        type ChunkError = MockErr;
        fn headers(&self) -> &Self::Headers {
            &MockHeaders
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
    #[derive(Debug)]
    struct MockHeaders;
    impl HttpHeaders for MockHeaders {
        type GetHeaderError = MockErr;
        fn get(&self, _header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            Err(MockErr)
        }
    }
    #[derive(Debug, thiserror::Error)]
    #[error("MockError")]
    struct MockErr;

    #[test]
    fn debug_impl_formats_every_variant() {
        let request = HttpError::<MockClient>::Request(MockErr);
        assert!(format!("{request:?}").contains("Request"));

        let timeout = HttpError::<MockClient>::Timeout(std::time::Duration::from_secs(30));
        assert!(format!("{timeout:?}").contains("Timeout"));

        let chunk = HttpError::<MockClient>::Chunk(MockErr, MockResponse::new());
        assert!(format!("{chunk:?}").contains("Chunk"));

        let irrecoverable = HttpError::<MockClient>::Irrecoverable;
        assert_eq!(format!("{irrecoverable:?}"), "Irrecoverable");

        let mismatched = HttpError::<MockClient>::MismatchedBody(
            FileId::new(Some("etag-x"), None),
            MockResponse::new(),
        );
        assert!(format!("{mismatched:?}").contains("MismatchedBody"));

        let range_ignored = HttpError::<MockClient>::RangeIgnored {
            start: 5,
            resp: MockResponse::new(),
        };
        assert!(format!("{range_ignored:?}").contains("RangeIgnored"));

        let over_delivery = HttpError::<MockClient>::OverDelivery {
            expected: 50,
            resp: MockResponse::new(),
        };
        assert!(format!("{over_delivery:?}").contains("OverDelivery"));

        let content_encoding = HttpError::<MockClient>::ContentEncoding {
            encoding: "gzip".to_string(),
            resp: MockResponse::new(),
        };
        assert!(format!("{content_encoding:?}").contains("ContentEncoding"));

        let unexpected_range = HttpError::<MockClient>::UnexpectedContentRange {
            range: "bytes 0-9/10".to_string(),
            resp: MockResponse::new(),
        };
        assert!(format!("{unexpected_range:?}").contains("UnexpectedContentRange"));

        let unexpected_status = HttpError::<MockClient>::UnexpectedStatus {
            status: 206,
            resp: MockResponse::new(),
        };
        assert!(format!("{unexpected_status:?}").contains("UnexpectedStatus"));

        let size_mismatch = HttpError::<MockClient>::SizeMismatch {
            metadata: 10,
            probe: 20,
            resp: MockResponse::new(),
        };
        assert!(format!("{size_mismatch:?}").contains("SizeMismatch"));
    }

    /// The `MismatchedBody` field is the identity the server just reported, so
    /// Display must not call it the expected file — that is what made a changed
    /// resource read as if the download itself had asked for the new identity.
    #[test]
    fn mismatched_body_display_names_the_received_identity() {
        let error = HttpError::<MockClient>::MismatchedBody(
            FileId::new(Some("server-etag"), None),
            MockResponse::new(),
        );
        let shown = error.to_string();
        assert!(
            shown.contains("server answered with"),
            "Display must label the carried identity as the received one: {shown}"
        );
        assert!(
            !shown.contains("expected file"),
            "the received identity is not the expected one: {shown}"
        );
    }

    #[test]
    fn request_error_exposes_the_backend_error_as_source() {
        // `fast-down-api` walks the error chain to report the underlying cause;
        // an `HttpError::Request` with no `source()` truncates that chain to a
        // bare "HTTP request failed", losing what the backend actually said.
        let error = HttpError::<MockClient>::Request(MockErr);
        assert!(
            std::error::Error::source(&error).is_some(),
            "the request error must be reachable through std::error::Error::source"
        );
    }

    #[test]
    fn is_irrecoverable_classifies_spent_streams() {
        assert!(HttpError::<MockClient>::Irrecoverable.is_irrecoverable());
        assert!(!HttpError::<MockClient>::Request(MockErr).is_irrecoverable());
        assert!(
            !HttpError::<MockClient>::Timeout(std::time::Duration::from_secs(30))
                .is_irrecoverable(),
            "a timed-out attempt is retried like a reset"
        );
        assert!(
            HttpError::<MockClient>::Chunk(MockErr, MockResponse::new()).is_irrecoverable(),
            "a failed chunk read leaves the response spent: polling the same stream \
             would only report Irrecoverable next"
        );
        assert!(
            !HttpError::<MockClient>::MismatchedBody(
                FileId::new(Some("x"), None),
                MockResponse::new()
            )
            .is_irrecoverable()
        );
        assert!(
            !HttpError::<MockClient>::RangeIgnored {
                start: 5,
                resp: MockResponse::new()
            }
            .is_irrecoverable(),
            "a range-ignoring server may answer correctly on the retry"
        );
        assert!(
            HttpError::<MockClient>::OverDelivery {
                expected: 50,
                resp: MockResponse::new()
            }
            .is_irrecoverable(),
            "the over-delivering response is abandoned after its in-span prefix; \
             the retry may answer with the right span"
        );
        assert!(
            !HttpError::<MockClient>::UnexpectedContentRange {
                range: "bytes 0-9/10".to_string(),
                resp: MockResponse::new()
            }
            .is_irrecoverable(),
            "the metadata request may get a whole-resource answer on the retry"
        );
        assert!(
            !HttpError::<MockClient>::SizeMismatch {
                metadata: 10,
                probe: 20,
                resp: MockResponse::new()
            }
            .is_irrecoverable(),
            "the two responses may agree once the resource settles"
        );
    }
}
