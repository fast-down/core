//! Errors produced by the `reqwest` HTTP backend.
//!
//! Each type wraps the underlying `reqwest`/`http` value privately and forwards
//! what a caller needs to render, classify, or inspect it, so code that does not
//! opt in is not tied to the exact client version. [`StatusCodeError::into_response`]
//! is the deliberate escape hatch for callers that do want the raw response.

use crate::redact::redacted_url;
use reqwest::Response;
use std::time::Duration;
use url::Url;

/// Errors that can occur when getting a header value from a reqwest response.
#[derive(thiserror::Error, Debug)]
pub enum ReqwestGetHeaderError {
    /// The requested header is not present.
    #[error("Header not found")]
    NotFound,
}

/// A failure while building the underlying HTTP client: an invalid proxy URL, a
/// TLS backend that failed to initialize, and so on.
///
/// [`Client`](Self::Client) is transparent over the underlying client error: it
/// renders and sources through to it. [`MissingFeature`](Self::MissingFeature)
/// reports a configuration this build cannot honour at all, such as asking to
/// skip certificate validation without the `reqwest-tls` feature.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildClientError {
    /// The underlying client builder rejected the configuration.
    #[error(transparent)]
    Client(#[from] reqwest::Error),
    /// The configuration needs a feature that was not compiled in.
    #[error("{0}")]
    MissingFeature(&'static str),
    /// A singleton request header was configured more than once.
    #[error("duplicate `{0}` request header is not supported")]
    DuplicateHeader(&'static str),
    /// A request header cannot be honored by this client.
    #[error("{0}")]
    UnsupportedHeader(&'static str),
    /// A combined header value could not be represented as an HTTP header value.
    #[error("invalid `{0}` request header value")]
    InvalidHeader(&'static str),
    /// A `Proxy::Custom` URL was rejected instead of being silently ignored.
    ///
    /// `reqwest`/`hyper-util` ignore a proxy URL whose scheme they do not
    /// understand, which would let the download connect directly; this error
    /// reports the refusal up front. The message is static so the original URL
    /// (which may embed `user:password@` credentials) never reaches the error.
    #[error("invalid proxy URL: {0}")]
    InvalidProxy(&'static str),
}

/// A transport-level failure from the underlying HTTP client.
///
/// Wraps the underlying client error: it forwards rendering and sources to it,
/// and derefs to it so its classification methods (for example `is_timeout`)
/// are callable without naming the client crate.
///
/// The client's own error renders the request URL query included in `Display`
/// and `Debug`, and a presigned download URL signs with its query. The
/// [`From<reqwest::Error>`] conversion therefore calls `.without_url()` before
/// wrapping and keeps only [`crate::redact::redacted_url`] of the request URL,
/// so the public `Display`, `Debug`, and `source` chain never carry the query
/// values. The redacted URL (parameter names kept, values replaced by
/// `<redacted>`) stays visible for diagnosis. Request headers are not captured
/// here; only the response side (`StatusCodeError`) carries a header snapshot.
pub struct RequestError {
    error: reqwest::Error,
    /// The request URL rendered by [`crate::redact::redacted_url`] when the
    /// error was wrapped; `None` when the client error carried no URL.
    url: Option<String>,
}

impl From<reqwest::Error> for RequestError {
    /// Wrap a client error after dropping its URL, retaining only the redacted
    /// rendering so no public output or error source can leak a presigned query.
    fn from(error: reqwest::Error) -> Self {
        let url = error.url().map(redacted_url);
        Self {
            error: error.without_url(),
            url,
        }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.url {
            Some(url) => write!(f, "{} (url: {url})", self.error),
            None => self.error.fmt(f),
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl std::fmt::Debug for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut rendered = f.debug_struct("RequestError");
        if let Some(url) = &self.url {
            rendered.field("url", url);
        }
        rendered
            .field("timeout", &self.error.is_timeout())
            .field("connect", &self.error.is_connect())
            .finish_non_exhaustive()
    }
}

impl std::ops::Deref for RequestError {
    type Target = reqwest::Error;
    fn deref(&self) -> &Self::Target {
        &self.error
    }
}

/// A non-success HTTP response, captured without exposing the response type of
/// the underlying HTTP client.
///
/// Status, URL, and headers are available synchronously. The body is **not**
/// read up front: the failed response is kept alive and [`body`](Self::body)
/// streams it on demand, so constructing the error is pure and does no I/O.
/// Since the response is consumed to read the body, `body` takes `self`.
///
/// Rendering it is safe to log: the `Display` output names the status, a URL
/// without query values, and each response header name with its non-sensitive
/// values, while credentials (`Set-Cookie`, `Authorization`, token/key headers,
/// `Location` query values, …) are masked. Header values and the URL's query
/// remain reachable through [`header`](Self::header), [`url`](Self::url) and
/// [`into_response`](Self::into_response) — none of these accessors redacts
/// them, so what a caller logs is the caller's choice.
///
/// Reading stops at [`MAX_ERROR_BODY`] bytes: an error response belongs to the
/// server, and a hostile or misconfigured one must not be able to make this
/// allocate an unbounded buffer.
pub struct StatusCodeError {
    resp: Response,
}

impl std::fmt::Display for StatusCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Url: {}, Status Code: {}, Headers: {}",
            redacted_url(self.resp.url()),
            self.resp.status().as_u16(),
            header_summary(self.resp.headers())
        )
    }
}

impl std::fmt::Debug for StatusCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusCodeError")
            .field("status", &self.status())
            .field("url", &redacted_url(self.resp.url()))
            .finish_non_exhaustive()
    }
}

impl std::error::Error for StatusCodeError {}

/// The response headers rendered for a log line.
///
/// Names and non-sensitive values stay visible for diagnosis; credential-shaped
/// headers (`Set-Cookie`, `Authorization`, token/key headers, …) are masked, and
/// a `Location` URL has its query values hidden. Values that are not UTF-8 are
/// shown as `<non-utf8>` rather than raw bytes.
fn header_summary(headers: &reqwest::header::HeaderMap) -> String {
    let mut entries: Vec<_> = headers.iter().collect();
    entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    entries
        .into_iter()
        .map(|(name, value)| {
            let name = name.as_str();
            let shown = if super::is_sensitive_header(name) {
                "<redacted>".to_string()
            } else if let Ok(text) = value.to_str() {
                if name.eq_ignore_ascii_case("location") {
                    redact_location(text)
                } else {
                    text.to_string()
                }
            } else {
                "<non-utf8>".to_string()
            };
            format!("{name}: {shown}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Hide the query (which commonly carries a signature) and any userinfo of a
/// `Location` header. Relative and scheme-relative locations (such as
/// `//user:password@host/path?x=1`) are resolved against a placeholder base
/// first so their userinfo and query are redacted the same way as an absolute
/// URL.
fn redact_location(location: &str) -> String {
    let parsed = Url::parse(location).or_else(|_| {
        Url::parse("https://placeholder.invalid/").and_then(|base| base.join(location))
    });
    parsed.map_or_else(|_| "<redacted>".to_string(), |url| redacted_url(&url))
}

/// Most bytes of an error body read by [`StatusCodeError::body`].
pub const MAX_ERROR_BODY: usize = 64 * 1024;

/// Default whole-read timeout for [`StatusCodeError::body`].
///
/// A server can send an error status and headers and then stall the body
/// forever. The error path is diagnostic, not the download itself, so it must
/// not hang the caller: `body` stops once this budget is spent and returns the
/// bytes read so far. [`StatusCodeError::body_with_timeout`] lets a caller pick
/// its own bound.
pub const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

impl StatusCodeError {
    /// Capture a failed response. No body is read here.
    pub(crate) const fn from_response(resp: Response) -> Self {
        Self { resp }
    }

    /// The HTTP status code of the failed response.
    #[must_use]
    pub fn status(&self) -> u16 {
        self.resp.status().as_u16()
    }

    /// The URL the failed response came from.
    #[must_use]
    pub fn url(&self) -> &Url {
        self.resp.url()
    }

    /// A header value from the failed response, if present and valid UTF-8.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.resp.headers().get(name).and_then(|v| v.to_str().ok())
    }

    /// Take back the raw failed response for full access to the underlying HTTP
    /// client.
    ///
    /// This is an opt-in escape hatch: the signature names `reqwest::Response`,
    /// but **only callers who use it** need to depend on `reqwest`. Code that
    /// does not call it is unaffected and can keep using [`body`](Self::body) /
    /// [`body_text`](Self::body_text) without naming the client crate.
    ///
    /// Consumes the error, since a response body can only be read once.
    #[must_use]
    pub fn into_response(self) -> Response {
        self.resp
    }

    /// Read the body of the failed response, capped at [`MAX_ERROR_BODY`] bytes
    /// and bounded by [`ERROR_BODY_TIMEOUT`].
    ///
    /// Consumes the response; a body can only be read once. Stops once the cap
    /// is reached, the timeout expires, or the body ends, so a hostile or
    /// stalled server cannot force an unbounded allocation or hang the caller.
    /// On timeout the bytes read so far are returned. An empty chunk makes no
    /// progress and ends the read instead of spinning.
    pub async fn body(self) -> Vec<u8> {
        self.body_with_timeout(ERROR_BODY_TIMEOUT).await
    }

    /// Read the body of the failed response with an explicit whole-read timeout.
    ///
    /// [`Duration::ZERO`] disables the timeout bound; the read is still capped
    /// at [`MAX_ERROR_BODY`] bytes. On timeout the bytes read so far are
    /// returned. An empty chunk ends the read instead of spinning.
    pub async fn body_with_timeout(mut self, timeout: Duration) -> Vec<u8> {
        // `Duration::MAX` and other huge values overflow `Instant + Duration`;
        // treat an overflowing deadline as unbounded instead of panicking.
        let deadline = if timeout.is_zero() {
            None
        } else {
            tokio::time::Instant::now().checked_add(timeout)
        };
        let mut body = Vec::new();
        while body.len() < MAX_ERROR_BODY {
            let chunk = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(remaining, self.resp.chunk()).await {
                        Ok(chunk) => chunk,
                        Err(_) => break,
                    }
                }
                None => self.resp.chunk().await,
            };
            match chunk {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        // An empty chunk is no progress; stop instead of
                        // spinning until the cap or timeout.
                        break;
                    }
                    let remaining = MAX_ERROR_BODY - body.len();
                    body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                Ok(None) | Err(_) => break,
            }
        }
        body
    }

    /// Read the body of the failed response and decode it as UTF-8, lossily.
    pub async fn body_text(self) -> String {
        String::from_utf8_lossy(&self.body().await).into_owned()
    }
}

/// Errors that can occur when sending a reqwest request.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum ReqwestResponseError {
    /// The request could not be completed (connection, TLS, timeout, …).
    #[error(transparent)]
    Request(RequestError),
    /// The server answered with a non-success status code.
    #[error(transparent)]
    StatusCode(Box<StatusCodeError>),
}

impl ReqwestResponseError {
    /// Capture a failed response as a status-code variant. No body is read.
    pub(crate) fn from_response(resp: Response) -> Self {
        Self::StatusCode(Box::new(StatusCodeError::from_response(resp)))
    }

    /// The status code of a non-success response, or `None` for a transport
    /// failure.
    #[must_use]
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::Request(_) => None,
            Self::StatusCode(resp) => Some(resp.status()),
        }
    }

    /// The URL of a non-success response, or `None` for a transport failure.
    #[must_use]
    pub fn url(&self) -> Option<&Url> {
        match self {
            Self::Request(_) => None,
            Self::StatusCode(resp) => Some(resp.url()),
        }
    }

    /// Whether the failure was a timeout (never true for a status code).
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        match self {
            Self::Request(e) => e.is_timeout(),
            Self::StatusCode(_) => false,
        }
    }

    /// Whether the failure was a connection error (never true for a status
    /// code).
    #[must_use]
    pub fn is_connect(&self) -> bool {
        match self {
            Self::Request(e) => e.is_connect(),
            Self::StatusCode(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::significant_drop_tightening
    )]
    use super::*;
    use crate::http::{HttpError, Prefetch, PrefetchOptions};
    use reqwest::{Client, StatusCode};
    use std::time::Duration;

    /// These tests exercise status mapping, not the request budgets.
    fn options() -> PrefetchOptions {
        PrefetchOptions::new(
            Duration::from_secs(5),
            Duration::from_secs(5),
            3,
            Duration::from_millis(1),
        )
    }

    /// A scheme-relative `Location` with embedded userinfo must not leak the
    /// credentials even though `Url::parse` alone rejects it.
    #[test]
    fn redact_location_hides_scheme_relative_userinfo_and_query() {
        let shown = redact_location("//user:hunter2@cdn.example.com/path?signature=hunter2");
        assert!(
            !shown.contains("user") && !shown.contains("hunter2"),
            "scheme-relative Location leaked credentials: {shown}"
        );
        assert!(shown.contains("cdn.example.com/path"), "{shown}");
        assert!(shown.contains("signature=<redacted>"), "{shown}");

        let relative = redact_location("/next?token=hunter2");
        assert!(
            !relative.contains("hunter2"),
            "relative Location leaked its query: {relative}"
        );
        assert!(relative.contains("token=<redacted>"), "{relative}");
    }

    /// An opaque `Location` (the parser reads `foo:secret@host` as a scheme
    /// named `foo`) has no userinfo or query the URL API can rewrite, so it
    /// must become the fixed placeholder instead of echoing the credential.
    #[test]
    fn redact_location_hides_opaque_scheme_urls() {
        for location in ["foo:secret@host", "foo:user:hunter2@host?token=hunter2"] {
            let shown = redact_location(location);
            assert_eq!(shown, "<redacted>", "opaque Location {location:?}");
            assert!(
                !shown.contains("secret") && !shown.contains("hunter2") && !shown.contains("host"),
                "opaque Location leaked content: {shown}"
            );
        }
    }

    #[tokio::test]
    async fn test_error_handling() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock1 = server
            .mock("GET", "/404")
            .with_status(404)
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/404", server.url())).unwrap();
        match client.prefetch(url, options()).await {
            Ok(info) => unreachable!("404 status code should not success: {info:?}"),
            Err((err, _)) => match err {
                HttpError::Request(ReqwestResponseError::Request(error)) => {
                    unreachable!("{error:?}")
                }
                HttpError::Request(ReqwestResponseError::StatusCode(resp)) => {
                    assert_eq!(resp.status(), StatusCode::NOT_FOUND.as_u16());
                }
                other => unreachable!("unexpected prefetch error: {other:?}"),
            },
        }
    }

    #[tokio::test]
    async fn status_code_error_exposes_headers_and_body() {
        // A non-success response must be captured losslessly: the caller can
        // read the status, a response header, and the raw body without naming
        // reqwest.
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/boom")
            .with_status(502)
            .with_header("x-reason", "upstream down")
            .with_body("bad gateway")
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/boom", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("502 must fail");
        match err {
            HttpError::Request(ReqwestResponseError::StatusCode(resp)) => {
                assert_eq!(resp.status(), 502);
                assert_eq!(resp.url().path(), "/boom");
                assert_eq!(resp.header("x-reason"), Some("upstream down"));
                assert_eq!(resp.body_text().await, "bad gateway");
            }
            other => unreachable!("expected a status code error, got {other:?}"),
        }
    }

    /// A failed response's headers and URL routinely carry credentials: a
    /// `Set-Cookie` value is a session, a `Location` may sign its query, and a
    /// download URL signs with its own query. Rendering the error must keep the
    /// status, header names and non-sensitive values, but mask credentials.
    #[tokio::test]
    async fn status_code_error_renders_no_credentials() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/denied?token=hunter2")
            .with_status(403)
            .with_header("set-cookie", "session=hunter2")
            .with_header("x-reason", "upstream down")
            .with_header("location", "https://cdn.example.com/next?signature=hunter2")
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/denied?token=hunter2", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("403 must fail");

        let shown = err.to_string();
        assert!(
            !shown.contains("hunter2"),
            "Display leaked a credential: {shown}"
        );
        assert!(
            shown.contains("403"),
            "the status must stay visible: {shown}"
        );
        assert!(
            shown.contains("set-cookie"),
            "the header names must stay visible: {shown}"
        );
        assert!(
            shown.contains("set-cookie: <redacted>"),
            "a credential header value must be masked: {shown}"
        );
        assert!(
            shown.contains("x-reason: upstream down"),
            "non-sensitive header values stay readable: {shown}"
        );
        assert!(
            shown.contains("signature=<redacted>"),
            "a Location query must keep its parameter name but hide its value: {shown}"
        );

        let debug = format!("{err:?}");
        assert!(
            !debug.contains("hunter2"),
            "Debug leaked a credential: {debug}"
        );
        assert!(
            debug.contains("token=<redacted>"),
            "the query parameter name must stay visible while its value is hidden: {debug}"
        );
    }

    /// Newly covered credential header names (`X-JFrog-Art-Api`, `X-Credential`,
    /// `X-Goog-Credential`) must be masked in `StatusCodeError` output too.
    #[tokio::test]
    async fn status_code_error_redacts_credential_headers() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/denied")
            .with_status(403)
            .with_header("x-jfrog-art-api", "jfrog-secret")
            .with_header("x-credential", "cred-secret")
            .with_header("x-goog-credential", "goog-secret")
            .with_header("x-reason", "upstream down")
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/denied", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("403 must fail");
        let shown = err.to_string();
        for secret in ["jfrog-secret", "cred-secret", "goog-secret"] {
            assert!(
                !shown.contains(secret),
                "StatusCodeError Display leaked {secret}: {shown}"
            );
        }
        for name in ["x-jfrog-art-api", "x-credential", "x-goog-credential"] {
            assert!(
                shown.contains(&format!("{name}: <redacted>")),
                "credential header {name} must be masked: {shown}"
            );
        }
        assert!(
            shown.contains("x-reason: upstream down"),
            "non-sensitive headers stay diagnosable: {shown}"
        );
    }

    #[tokio::test]
    async fn status_code_error_into_response_escape_hatch() {
        // The raw `reqwest::Response` is retrievable for callers that opt in,
        // with full access to the underlying client's API.
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/raw")
            .with_status(503)
            .with_body("unavailable")
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/raw", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("503 must fail");
        let HttpError::Request(ReqwestResponseError::StatusCode(resp)) = err else {
            unreachable!("expected a status code error")
        };
        let raw = resp.into_response();
        assert_eq!(raw.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(raw.text().await.unwrap(), "unavailable");
    }

    #[tokio::test]
    async fn status_code_error_caps_body() {
        // The body read is bounded even when the server sends more than
        // `MAX_ERROR_BODY` bytes.
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let payload = vec![b'x'; MAX_ERROR_BODY + 4096];
        let _mock = server
            .mock("GET", "/big")
            .with_status(500)
            .with_body(payload)
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/big", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("500 must fail");
        match err {
            HttpError::Request(ReqwestResponseError::StatusCode(resp)) => {
                assert_eq!(resp.body().await.len(), MAX_ERROR_BODY);
            }
            other => unreachable!("expected a status code error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn request_error_classifies_transport_failure() {
        // A dropped connection surfaces as `Request`, and the classification
        // helpers must report it without the caller naming reqwest.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                drop(stream);
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let url = Url::parse(&format!("http://{addr}/x")).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("dropped conn must fail");
        match err {
            HttpError::Request(ReqwestResponseError::Request(e)) => {
                assert!(!e.is_timeout());
                assert!(e.is_connect() || e.is_request());
                assert_eq!(e.status(), None);
            }
            other => unreachable!("expected a transport error, got {other:?}"),
        }
    }

    /// A transport failure renders the request URL (query included) in both the
    /// client's own `Display` and `Debug`. A presigned download signs with that
    /// query, so the wrapper must drop the raw URL from the underlying error
    /// while keeping only its redacted rendering for diagnosis.
    #[tokio::test]
    async fn transport_errors_render_the_redacted_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                drop(stream);
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let url = Url::parse(&format!("http://{addr}/x?token=hunter2&x=1")).unwrap();

        // A raw error still carries its URL; wrapping one directly (the public
        // `From`) must replace it with the redacted form in `Display`/`Debug`
        // and keep it out of `source`.
        let raw = client
            .get(url.clone())
            .send()
            .await
            .expect_err("dropped conn must fail");
        assert!(
            raw.url().is_some(),
            "precondition: an un-stripped error carries the URL"
        );
        let wrapped = RequestError::from(raw);
        let debug = format!("{wrapped:?}");
        assert!(
            !debug.contains("hunter2"),
            "RequestError Debug leaked a credential: {debug}"
        );
        assert!(
            debug.contains(&format!("{addr}/x?token=<redacted>&x=<redacted>")),
            "RequestError Debug must keep the redacted URL: {debug}"
        );
        let shown = wrapped.to_string();
        assert!(
            !shown.contains("hunter2"),
            "RequestError Display leaked a credential: {shown}"
        );
        assert!(
            shown.contains(&format!("{addr}/x?token=<redacted>&x=<redacted>")),
            "RequestError Display must keep the redacted URL: {shown}"
        );
        let mut source = std::error::Error::source(&wrapped);
        while let Some(error) = source {
            let rendered = error.to_string();
            assert!(
                !rendered.contains("hunter2"),
                "RequestError source leaked a credential: {rendered}"
            );
            source = error.source();
        }

        // The prefetch path goes through the request sites, which strip the raw
        // URL before wrapping while retaining its redacted rendering.
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("dropped conn must fail");
        let shown = err.to_string();
        assert!(
            !shown.contains("hunter2"),
            "Display leaked a credential: {shown}"
        );
        assert!(
            shown.contains("/x?token=<redacted>&x=<redacted>"),
            "Display must keep the redacted URL: {shown}"
        );
        let debug = format!("{err:?}");
        assert!(
            !debug.contains("hunter2"),
            "Debug leaked a credential: {debug}"
        );
        assert!(
            debug.contains("/x?token=<redacted>&x=<redacted>"),
            "Debug must keep the redacted URL: {debug}"
        );
    }

    /// `202 Accepted` passes `is_success()` but is only an acknowledgement, not
    /// a completed resource body; it must remain a status error. `204 No
    /// Content` and `205 Reset Content` are terminal bodyless successes and
    /// become a zero-byte resource, while a `416` range refusal makes prefetch
    /// fall back to a single stream instead of failing.
    #[tokio::test]
    async fn status_202_is_refused_and_empty_successes_are_zero_byte_resources() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/status")
            .with_status(202)
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/status", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("202 Accepted is not a completed resource response");
        match err {
            HttpError::Request(ReqwestResponseError::StatusCode(resp)) => {
                assert_eq!(resp.status(), 202);
            }
            other => panic!("expected StatusCode(202), got {other:?}"),
        }

        for status in [204u16, 205] {
            let mut server = mockito::Server::new_async().await;
            let client = Client::builder().no_proxy().build().unwrap();
            let _mock = server
                .mock("GET", "/empty")
                .with_status(status as usize)
                .create_async()
                .await;
            let url = Url::parse(&format!("{}/empty", server.url())).unwrap();
            let (info, _resp) = client
                .prefetch(url, options())
                .await
                .unwrap_or_else(|(e, _)| panic!("HTTP {status} must be an empty success: {e:?}"));
            assert_eq!(info.size, 0, "HTTP {status} is a zero-byte resource");
            assert!(
                !info.fast_download,
                "a zero-byte resource stays on the single-stream path"
            );
            assert_eq!(info.range_probe, crate::RangeProbe::Unsupported);
        }
    }

    /// A 0-byte `200 OK` resource whose range probe is answered `416` must
    /// still yield a usable zero-byte task, with one probe and a single-stream
    /// fallback, rather than failing the prefetch.
    #[tokio::test]
    async fn zero_byte_200_with_416_probe_falls_back_to_single_stream() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let range_probe = server
            .mock("GET", "/empty")
            .match_header("range", "bytes=0-0")
            .with_status(416)
            .with_header("content-range", "bytes */0")
            .expect(1)
            .create_async()
            .await;
        let metadata = server
            .mock("GET", "/empty")
            .match_header("range", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "0")
            .expect(1)
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/empty", server.url())).unwrap();
        let (info, _resp) = client
            .prefetch(url, options())
            .await
            .unwrap_or_else(|(e, _)| panic!("a 416 probe must fall back: {e:?}"));
        assert_eq!(info.size, 0);
        assert!(!info.fast_download);
        assert_eq!(info.range_probe, crate::RangeProbe::Unsupported);
        range_probe.assert_async().await;
        metadata.assert_async().await;
    }

    /// A non-empty resource whose server refuses the probe with `416` falls
    /// back to the metadata response (single stream) after exactly one probe;
    /// it must not retry the refused range or fail the prefetch.
    #[tokio::test]
    async fn non_empty_416_probe_falls_back_to_single_stream_once() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let range_probe = server
            .mock("GET", "/file")
            .match_header("range", "bytes=0-0")
            .with_status(416)
            .with_header("content-range", "bytes */4")
            .expect(1)
            .create_async()
            .await;
        let metadata = server
            .mock("GET", "/file")
            .match_header("range", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "4")
            .with_body("data")
            .expect(1)
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/file", server.url())).unwrap();
        let (info, _resp) = client
            .prefetch(url, options())
            .await
            .unwrap_or_else(|(e, _)| panic!("a 416 probe must fall back: {e:?}"));
        assert_eq!(info.size, 4);
        assert!(!info.fast_download);
        assert_eq!(info.range_probe, crate::RangeProbe::Unsupported);
        range_probe.assert_async().await;
        metadata.assert_async().await;
    }

    /// A `206` is a valid range answer, so the transport accepts it, but a
    /// metadata request asks for the whole resource: a `206` without
    /// `Content-Range` must still be refused by the prefetch.
    #[tokio::test]
    async fn metadata_206_without_content_range_is_refused() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/partial")
            .with_status(206)
            .with_header("content-length", "5")
            .with_body("hello")
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/partial", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("a 206 metadata response is not the whole resource");
        assert!(
            matches!(err, HttpError::UnexpectedStatus { status: 206, .. }),
            "expected UnexpectedStatus(206), got {err:?}"
        );
    }

    /// `Duration::MAX` overflows `Instant + Duration`; the body read must treat
    /// it as unbounded instead of panicking.
    #[tokio::test]
    async fn status_code_error_body_accepts_overflowing_timeout() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/boom")
            .with_status(500)
            .with_body("boom")
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/boom", server.url())).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("500 must fail");
        let HttpError::Request(ReqwestResponseError::StatusCode(resp)) = err else {
            panic!("expected a status code error, got {err:?}");
        };
        let body = resp.body_with_timeout(Duration::MAX).await;
        assert_eq!(body, b"boom");
    }

    /// A failed response whose body stalls after the headers must not hang the
    /// error path: `body_with_timeout` returns what arrived and stops.
    #[tokio::test]
    async fn status_code_error_body_read_is_bounded_by_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\n\
                          content-length: 100\r\n\
                          connection: close\r\n\r\npartial",
                    )
                    .await;
                let _ = stream.flush().await;
                // Keep the connection open without sending the rest of the body.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let url = Url::parse(&format!("http://{addr}/stall")).unwrap();
        let (err, _) = client
            .prefetch(url, options())
            .await
            .expect_err("500 must fail");
        let HttpError::Request(ReqwestResponseError::StatusCode(resp)) = err else {
            panic!("expected a status code error, got {err:?}");
        };
        let started = std::time::Instant::now();
        let body = resp.body_with_timeout(Duration::from_millis(100)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the error body read must be bounded, took {:?}",
            started.elapsed()
        );
        assert!(
            body.len() <= b"partial".len(),
            "no more than the delivered prefix may be returned"
        );
        server.abort();
    }
}
