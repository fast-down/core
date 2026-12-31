#![cfg(not(target_family = "wasm"))]

//! A `reqwest`-based implementation of the [`crate::http`] HTTP traits with
//! smart redirect handling.
//!
//! This module adapts `reqwest` to the backend-agnostic [`crate::http::HttpClient`]
//! trait family and, more importantly, provides [`SmartRedirectClient`]: a
//! `reqwest::Client` wrapper that follows redirects **manually** so it can honor
//! the `Referrer-Policy` header and strip resource-specific headers
//! (`Origin` / `Authorization` / `Cookie`) on cross-origin hops, per RFC 9110
//! §15.4. The corresponding request builder is [`ManualRedirectRequestBuilder`].
//!
//! Most users do not construct these types directly; instead they build a
//! `FastDownPuller` via `build_client`, which creates a
//! correctly-configured [`SmartRedirectClient`].

use crate::http::{
    HttpClient, HttpHeaders, HttpRequestBuilder, HttpResponse,
    manual_redirect::{ReferrerPolicy, compute_referer},
};
use crate::redact::redacted_url;
use fast_pull::{ProgressEntry, PullResult};
use httpdate::parse_http_date;
use reqwest::{
    Client, RequestBuilder, StatusCode,
    header::{self, HeaderMap, HeaderValue},
};
use std::{
    borrow::Cow,
    sync::OnceLock,
    time::{Duration, SystemTime},
};
use url::Url;

mod error;
pub use error::*;

/// The `reqwest` response type handed to callers by the high-level API's
/// `Ready::resp()` accessor.
///
/// Re-exported so that return type is nameable without adding a `reqwest`
/// dependency whose version must match this crate's exactly. Only the response
/// is re-exported; errors stay crate-owned (see [`BuildClientError`]).
pub use reqwest::Response;

/// The `Range` header value for `range`, or `None` when the range names no byte.
///
/// `end == u64::MAX` is the "to the end of the resource" sentinel callers pass
/// when the size is unknown; the byte-range syntax spells it as the open range
/// `bytes=<start>-`. The empty-range check comes first: `end <= start` covers
/// no byte at all (including the degenerate `u64::MAX..u64::MAX`), and
/// `bytes=<start>-<start - 1>` would be a reversed range that servers reject
/// with `416` or ignore, so no header is produced for it.
fn range_header(range: &ProgressEntry) -> Option<String> {
    if range.end <= range.start {
        return None;
    }
    if range.end == u64::MAX {
        return Some(format!("bytes={}-", range.start));
    }
    Some(format!("bytes={}-{}", range.start, range.end - 1))
}

impl HttpClient for Client {
    type RequestBuilder = RequestBuilder;
    fn get(&self, url: Url, range: Option<ProgressEntry>) -> Self::RequestBuilder {
        let mut req = self.get(url);
        // The `HttpClient` contract requires the response body to be the
        // resource's own bytes at the requested offsets. Request `identity`
        // explicitly; `RequestBuilder::header` appends to the request headers,
        // which prevents reqwest from applying a conflicting default
        // `Accept-Encoding` later.
        req = req.header(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        if let Some(value) = range.as_ref().and_then(range_header) {
            req = req.header(header::RANGE, value);
        }
        req
    }
}

/// Statuses the reqwest backend hands to the download layer, which validates
/// them per request.
///
/// `200 OK` carries the whole resource (or a ranged request the server ignored
/// and answered with the whole file); `206 Partial Content` carries a ranged
/// slice. `204 No Content` and `205 Reset Content` are terminal bodyless
/// successes and become an empty (zero-byte) resource; `202 Accepted` is only
/// an acknowledgement and must remain an error, not an empty response. `416
/// Range Not Satisfiable` is handed through instead of being turned into a
/// status error so the prefetch probe can classify it as "no range support" and
/// fall back to a single stream; the metadata request and the puller refuse it
/// through the same contract as any other unexpected status.
fn is_download_success(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::OK
            | StatusCode::NO_CONTENT
            | StatusCode::RESET_CONTENT
            | StatusCode::PARTIAL_CONTENT
            | StatusCode::RANGE_NOT_SATISFIABLE
    )
}

impl HttpRequestBuilder for RequestBuilder {
    type Response = Response;
    type RequestError = ReqwestResponseError;
    async fn send(self) -> PullResult<Self::Response, Self::RequestError> {
        let res = self
            .send()
            .await
            // `RequestError::from` drops the request URL before wrapping, so
            // the error keeps no query credential in Display/Debug/source.
            .map_err(|e| (ReqwestResponseError::Request(e.into()), None))?;
        let status = res.status();
        if is_download_success(status) {
            Ok(res)
        } else {
            let retry_after = parse_retry_after(res.headers());
            Err((ReqwestResponseError::from_response(res), retry_after))
        }
    }
}

impl HttpResponse for Response {
    type Headers = HeaderMap;
    type ChunkError = reqwest::Error;
    fn headers(&self) -> &Self::Headers {
        self.headers()
    }
    fn url(&self) -> &Url {
        self.url()
    }
    fn status(&self) -> Option<u16> {
        Some(self.status().as_u16())
    }
    async fn chunk(&mut self) -> Result<Option<bytes::Bytes>, Self::ChunkError> {
        self.chunk().await
    }
}

impl HttpHeaders for HeaderMap {
    type GetHeaderError = ReqwestGetHeaderError;
    fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
        let header_value = self.get(header).ok_or(ReqwestGetHeaderError::NotFound)?;
        Ok(String::from_utf8_lossy(header_value.as_bytes()))
    }
    fn get_all(&self, header: &str) -> Vec<Cow<'_, str>> {
        Self::get_all(self, header)
            .iter()
            .map(|value| Cow::Owned(String::from_utf8_lossy(value.as_bytes()).into_owned()))
            .collect()
    }
}

/// The longest wait a server's `Retry-After` may ask for.
///
/// The header is untrusted input. A server answering `503` with
/// `Retry-After: 86400` would otherwise park the retry for a day: the download
/// engine sleeps for the returned gap, so the stall timer is the only thing
/// left to end the session, and with `stall_timeout` disabled it never does.
/// The wait is advisory, so it is clamped here, at the single point both the
/// download and the prefetch read it through. A parsed value is a server hint
/// only: callers combine it with the configured retry gap using `max`, so
/// `Retry-After: 0` cannot shorten the caller's own backoff.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Parse the `Retry-After` response header into a [`Duration`].
///
/// Supports both the delta-seconds format (integer) and the HTTP-date format.
/// Returns `None` if the header is missing or unparseable. The result is capped
/// at [`MAX_RETRY_AFTER`]: the header is a hint from the server, not a bound the
/// caller agreed to. `0` returns `Some(Duration::ZERO)`; a past HTTP-date is
/// treated like a missing or unparseable header and returns `None`. The caller
/// must take the maximum with its configured retry gap so a zero hint never
/// removes the backoff.
#[must_use]
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let retry_after = headers.get(header::RETRY_AFTER)?;
    let retry_str = retry_after.to_str().ok()?;
    if let Ok(secs) = retry_str.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    let target_time = parse_http_date(retry_str).ok()?;
    let duration = target_time.duration_since(SystemTime::now()).ok()?;
    Some(duration.min(MAX_RETRY_AFTER))
}

/// Whether `name` is a credential-bearing request header that must not follow a
/// redirect across origins.
///
/// Covers the standard authentication/cookie headers, common custom API
/// key/token headers, and any header whose name mentions a credential-shaped
/// word (for example `cookie`, `token`, `secret`, `auth`, `key`, `session`,
/// `password`, `credential`, or `jwt`). Header names are matched
/// case-insensitively. Diagnostic headers such as `X-Request-Id`, `X-Reason`,
/// and `X-Api-Version` are not treated as credentials.
///
/// This function is the single source of truth for credential-header detection
/// across the crate (and callers such as `fast-down-api` that need the same
/// rule); use it instead of keeping a local copy of the pattern list.
///
/// # Examples
///
/// ```
/// use fast_down::reqwest::is_sensitive_header;
///
/// assert!(is_sensitive_header("Authorization"));
/// assert!(is_sensitive_header("X-Cookie"));
/// assert!(is_sensitive_header("X-Api-Key"));
/// assert!(is_sensitive_header("X-JFrog-Art-Api"));
/// assert!(!is_sensitive_header("X-Request-Id"));
/// assert!(!is_sensitive_header("X-Api-Version"));
/// ```
#[must_use]
pub fn is_sensitive_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
            | "x-jfrog-art-api"
            | "api-key"
            | "apikey"
            | "api"
    ) || name.ends_with("-api")
        || [
            "cookie",
            "token",
            "secret",
            "auth",
            "key",
            "signature",
            "session",
            "password",
            "passwd",
            "pwd",
            "credential",
            "jwt",
            "api-key",
            "apikey",
        ]
        .iter()
        .any(|needle| name.contains(needle))
}

/// A configured `Referer` rendered for logs, without its query values or
/// userinfo.
fn redacted_referer(value: &str) -> String {
    Url::parse(value).map_or_else(|_| "<redacted>".to_string(), |url| redacted_url(&url))
}

/// Where a redirect hop's `Referer` is computed from.
///
/// A configured initial `Referer` that belongs to the credential origin must
/// be dropped for good once the chain leaves that origin; it must never fall
/// back to the chain-start URL, which would leak that URL to a third party.
/// Only a genuinely unconfigured referer falls back to the chain start.
#[derive(Clone, Debug)]
enum RefererSource {
    /// A caller-configured initial `Referer` URL; used while hops stay on the
    /// credential origin.
    Configured(Url),
    /// No configured `Referer`: compute the next hop's referrer from the chain
    /// start URL.
    ChainStart,
    /// The configured `Referer` was discarded on leaving its origin; later
    /// hops send no `Referer` at all.
    Dropped,
}

/// The scheme/host/port identity of the origin the configured credentials
/// belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OriginKey {
    scheme: String,
    host: Option<String>,
    port: Option<u16>,
}

impl OriginKey {
    fn from_url(url: &Url) -> Self {
        Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host: url.host_str().map(str::to_ascii_lowercase),
            port: url.port_or_known_default(),
        }
    }
}

/// A [`reqwest::Client`] wrapper that handles HTTP redirects manually,
/// respecting the `Referrer-Policy` header and RFC 9110 §15.4 redirect rules.
///
/// # Inner client default headers
///
/// `SmartRedirectClient` only manages the headers passed to [`new`](Self::new)
/// and [`with_sensitive_headers`](Self::with_sensitive_headers). Any default
/// header configured on the inner `reqwest::Client` is applied by reqwest on
/// **every** hop, including cross-origin redirects, and is not inspected or
/// stripped here. Do not put credentials (`Authorization`, `Cookie`, API keys,
/// …) in the inner client's default headers; build the client with
/// `build_client` (feature `fast-puller`) or pass those headers through
/// [`new`](Self::new) / [`with_sensitive_headers`](Self::with_sensitive_headers)
/// instead.
#[derive(Clone)]
pub struct SmartRedirectClient {
    client: Client,
    initial_referer: Option<HeaderValue>,
    referrer_policy: Option<ReferrerPolicy>,
    /// Per RFC 9110 §15.4 item 2.5, resource-specific headers that are dropped
    /// as soon as the redirect chain leaves the origin they were configured for.
    origin: HeaderMap,
    authorization: HeaderMap,
    cookie: HeaderMap,
    /// A caller-configured `Host` header, managed like the other origin-bound
    /// headers: kept on the configured origin and same-origin hops, dropped
    /// permanently by the first cross-origin hop. reqwest would otherwise keep
    /// it in its default headers and send the old virtual host to every hop.
    host: HeaderMap,
    /// Additional credential-bearing headers extracted from the inner client's
    /// default headers (`X-Api-Key`, `X-Auth-Token`, …). Managed like
    /// `authorization`/`cookie`: sent only while the chain stays on the initial
    /// origin, dropped permanently by the first cross-origin hop.
    sensitive_headers: Option<HeaderMap>,
    max_redirects: usize,
    /// Origin the configured credentials belong to. Bound to the first request
    /// URL unless set explicitly with [`with_credential_origin`](Self::with_credential_origin),
    /// so a later request to another origin (for example a probe sent directly
    /// to a cross-origin redirect target) does not receive credentials that the
    /// original chain had already stripped.
    credential_origin: OnceLock<OriginKey>,
}

impl std::fmt::Debug for SmartRedirectClient {
    /// Redacts the per-origin credentials: `authorization`, `cookie`, `origin`,
    /// and any additional sensitive headers are values a log line must never
    /// contain.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmartRedirectClient")
            // The inner client prints its default headers, which this type
            // cannot know are free of credentials.
            .field("client", &"<reqwest::Client>")
            .field(
                "initial_referer",
                &self.initial_referer.as_ref().map(|value| {
                    value
                        .to_str()
                        .ok()
                        .map_or_else(|| "<redacted>".to_string(), redacted_referer)
                }),
            )
            .field("referrer_policy", &self.referrer_policy)
            .field("origin", &(!self.origin.is_empty()).then_some("<redacted>"))
            .field(
                "authorization",
                &(!self.authorization.is_empty()).then_some("<redacted>"),
            )
            .field("cookie", &(!self.cookie.is_empty()).then_some("<redacted>"))
            .field("host", &(!self.host.is_empty()).then_some("<managed>"))
            .field(
                "sensitive_headers",
                &self.sensitive_headers.as_ref().map(|headers| {
                    headers
                        .keys()
                        .map(header::HeaderName::as_str)
                        .collect::<Vec<_>>()
                }),
            )
            .field("max_redirects", &self.max_redirects)
            .field("credential_origin", &self.credential_origin.get())
            .finish()
    }
}

impl SmartRedirectClient {
    /// Build a [`SmartRedirectClient`] from an already-constructed `reqwest::Client`.
    ///
    /// * `client` — the underlying client. **Must** be built with
    ///   `redirect(reqwest::redirect::Policy::none())`, otherwise the manual
    ///   redirect logic here conflicts with reqwest's own auto-follow.
    ///   **Must not** carry credentials in its default headers: reqwest
    ///   re-applies default headers on every hop, including cross-origin ones,
    ///   and this wrapper cannot strip them. Prefer `build_client` (feature
    ///   `fast-puller`) or pass credential headers through this constructor and
    ///   [`with_sensitive_headers`](Self::with_sensitive_headers).
    /// * `initial_referer` — the `Referer` sent on the first request.
    /// * `referrer_policy` — the policy applied when no `Referrer-Policy`
    ///   header is present on a response; per-hop headers override it.
    /// * `origin` / `authorization` / `cookie` — resource-specific headers sent
    ///   while the redirect chain stays on the initial origin; the first hop to
    ///   another origin drops them (RFC 9110 §15.4).
    /// * `max_redirects` — the maximum number of redirects to follow before
    ///   failing with a `StatusCode` error.
    ///
    /// The credentials are bound to the origin of the first URL passed to
    /// [`HttpClient::get`] unless [`with_credential_origin`](Self::with_credential_origin)
    /// sets it explicitly. A request to another origin never receives them
    /// (nor the configured initial `Referer`).
    #[must_use]
    pub fn new(
        client: Client,
        initial_referer: Option<HeaderValue>,
        referrer_policy: Option<ReferrerPolicy>,
        origin: Option<HeaderValue>,
        authorization: Option<HeaderValue>,
        cookie: Option<HeaderValue>,
        max_redirects: usize,
    ) -> Self {
        let mut origin_headers = HeaderMap::new();
        if let Some(value) = origin {
            origin_headers.insert(header::ORIGIN, value);
        }
        let mut authorization_headers = HeaderMap::new();
        if let Some(value) = authorization {
            authorization_headers.insert(header::AUTHORIZATION, value);
        }
        let mut cookie_headers = HeaderMap::new();
        if let Some(value) = cookie {
            cookie_headers.insert(header::COOKIE, value);
        }
        Self {
            client,
            initial_referer,
            referrer_policy,
            origin: origin_headers,
            authorization: authorization_headers,
            cookie: cookie_headers,
            host: HeaderMap::new(),
            sensitive_headers: None,
            max_redirects,
            credential_origin: OnceLock::new(),
        }
    }

    /// Pin the origin the configured credentials and initial `Referer` belong
    /// to.
    ///
    /// Without this, the origin of the first request URL is used. Setting it
    /// explicitly lets a client be built for a redirect target while still
    /// knowing the origin the credentials were configured for — for example
    /// after a prefetch resolved `UrlInfo::final_url` on another origin, the
    /// caller passes the original request URL here so a direct request to the
    /// target does not receive the credentials. `build_client` returns a
    /// `SmartRedirectClient`, so callers can chain this method on its result.
    #[must_use]
    pub fn with_credential_origin(mut self, url: &Url) -> Self {
        // Replace any previously bound origin: the caller may be overriding a
        // value initialized by an earlier request or copied by `clone`.
        self.credential_origin = OnceLock::from(OriginKey::from_url(url));
        self
    }

    /// Replace the resource-specific headers (`Origin`, `Authorization`,
    /// `Cookie`) with multi-valued maps, preserving repeated fields.
    #[cfg(feature = "fast-puller")]
    #[must_use]
    pub(crate) fn with_credential_headers(
        mut self,
        origin: HeaderMap,
        authorization: HeaderMap,
        cookie: HeaderMap,
    ) -> Self {
        self.origin = origin;
        self.authorization = authorization;
        self.cookie = cookie;
        self
    }

    /// Attach an origin-bound `Host` header map extracted from the inner
    /// client's default headers.
    ///
    /// `Host` is singletons in HTTP and reqwest would replay a default `Host`
    /// on every redirect hop, sending the original virtual host to a
    /// cross-origin target. `build_client` extracts it and calls this so the
    /// header is sent only while the chain stays on its configured origin.
    #[cfg(feature = "fast-puller")]
    #[must_use]
    pub(crate) fn with_host_header(mut self, host: HeaderMap) -> Self {
        self.host = host;
        self
    }

    /// Attach additional credential-bearing request headers managed with the
    /// redirect chain.
    ///
    /// These headers are sent on the first request and on same-origin redirects,
    /// and are dropped permanently by the first cross-origin redirect.
    /// `build_client` uses this to move headers such as `X-Api-Key` /
    /// `X-Auth-Token` out of the inner client's default headers, where reqwest
    /// would otherwise resend them across origins.
    /// `Proxy-Authorization` is never attached as an origin request header.
    #[must_use]
    pub fn with_sensitive_headers(mut self, headers: &HeaderMap) -> Self {
        let mut managed = self.sensitive_headers.take().unwrap_or_default();
        for (name, value) in headers {
            if name.as_str() == "proxy-authorization" {
                continue;
            }
            managed.append(name.clone(), value.clone());
        }
        self.sensitive_headers = (!managed.is_empty()).then_some(managed);
        self
    }
}

impl HttpClient for SmartRedirectClient {
    type RequestBuilder = ManualRedirectRequestBuilder;

    fn get(&self, url: Url, range: Option<ProgressEntry>) -> Self::RequestBuilder {
        let chain_start = url.clone();
        let bound_origin = self
            .credential_origin
            .get_or_init(|| OriginKey::from_url(&url));
        let same_origin = *bound_origin == OriginKey::from_url(&url);
        let referer_source = if !same_origin && self.initial_referer.is_some() {
            // The configured referer belongs to the credential origin, not this
            // request's origin: never send it and never fall back to the
            // chain-start URL on a later hop.
            RefererSource::Dropped
        } else {
            self.initial_referer
                .as_ref()
                .and_then(|value| value.to_str().ok())
                .and_then(|value| Url::parse(value).ok())
                .map_or(RefererSource::ChainStart, RefererSource::Configured)
        };
        ManualRedirectRequestBuilder {
            client: self.client.clone(),
            url,
            chain_start,
            bound_origin: bound_origin.clone(),
            range,
            next_referer: if same_origin {
                self.initial_referer.clone()
            } else {
                None
            },
            referer_source,
            referrer_policy: self.referrer_policy,
            origin: self.origin.clone(),
            authorization: self.authorization.clone(),
            cookie: self.cookie.clone(),
            host: self.host.clone(),
            sensitive_headers: self.sensitive_headers.clone(),
            max_redirects: self.max_redirects,
            redirect_count: 0,
            send_credentials: same_origin,
        }
    }
}

/// Request builder that follows redirects manually.
///
/// On each redirect it:
/// - Reads `Referrer-Policy` from the response (overriding the previous policy).
/// - Applies the policy to compute the `Referer` for the next request.
/// - Strips resource-specific headers (Origin, Authorization, Cookie) per
///   RFC 9110 §15.4 item 2.5.
/// - Inherits the fragment from the original URL if the Location header
///   lacks one, per RFC 9110 §10.2.2.
/// - Follows only 301, 302, 303, 307, 308 status codes.
pub struct ManualRedirectRequestBuilder {
    client: Client,
    url: Url,
    /// The URL the chain started from. Every hop's `Referer` is computed against
    /// it: the referrer is the document that started the request, not the hop
    /// before it, so an intermediate (often signed) URL is never forwarded.
    chain_start: Url,
    /// Origin the configured credentials belong to.
    bound_origin: OriginKey,
    range: Option<ProgressEntry>,
    next_referer: Option<HeaderValue>,
    /// Where the next hop's referrer source comes from. A configured referer
    /// becomes [`RefererSource::Dropped`] on crossing off its origin; it never
    /// falls back to `chain_start`.
    referer_source: RefererSource,
    referrer_policy: Option<ReferrerPolicy>,
    /// Resource-specific headers injected on the first hop and dropped as soon
    /// as a redirect leaves the initial origin.
    origin: HeaderMap,
    authorization: HeaderMap,
    cookie: HeaderMap,
    /// A caller-configured `Host` header, sent only while the chain stays on
    /// the origin it was configured for.
    host: HeaderMap,
    /// Additional credential-bearing headers managed like `authorization` and
    /// `cookie`; dropped permanently by the first cross-origin redirect.
    sensitive_headers: Option<HeaderMap>,
    max_redirects: usize,
    redirect_count: usize,
    /// Whether `origin`/`authorization`/`cookie` may still be sent. Cleared
    /// permanently by the first cross-origin redirect: the credentials belong to
    /// the origin they were configured for, so a later hop back to it must not
    /// resurrect them mid-chain.
    send_credentials: bool,
}

impl ManualRedirectRequestBuilder {
    /// Attach the origin-scoped headers (`Origin`, `Authorization`, `Cookie`,
    /// a configured `Host`, and extra sensitive headers) while the chain still
    /// belongs to its configured origin.
    fn apply_managed_headers(&self, mut req: RequestBuilder) -> RequestBuilder {
        if !self.send_credentials {
            return req;
        }
        for (name, value) in &self.origin {
            req = req.header(name, value);
        }
        for (name, value) in &self.authorization {
            req = req.header(name, value);
        }
        for (name, value) in &self.cookie {
            req = req.header(name, value);
        }
        for (name, value) in &self.host {
            req = req.header(name, value);
        }
        if let Some(sensitive_headers) = &self.sensitive_headers {
            for (name, value) in sensitive_headers {
                if name.as_str() == "proxy-authorization" {
                    continue;
                }
                req = req.header(name, value);
            }
        }
        req
    }
}

impl HttpRequestBuilder for ManualRedirectRequestBuilder {
    type Response = Response;
    type RequestError = ReqwestResponseError;

    async fn send(mut self) -> PullResult<Response, Self::RequestError> {
        loop {
            let mut req = self
                .client
                .get(self.url.clone())
                // Keep the downloader's byte offsets valid even when the inner
                // client was built with decompression features.
                .header(
                    header::ACCEPT_ENCODING,
                    HeaderValue::from_static("identity"),
                );
            if let Some(value) = self.range.as_ref().and_then(range_header) {
                req = req.header(header::RANGE, value);
            }
            if let Some(ref referer) = self.next_referer {
                req = req.header(header::REFERER, referer);
            }
            // Per RFC 9110 §15.4 item 2.5, resource-specific headers follow the
            // origin they were configured for: a same-origin redirect keeps them,
            // the first cross-origin one strips them for the rest of the chain.
            req = self.apply_managed_headers(req);
            let resp = req
                .send()
                .await
                // `RequestError::from` drops the URL so the error keeps no query
                // credential in Display/Debug/source.
                .map_err(|e| (ReqwestResponseError::Request(e.into()), None))?;

            // DEBUG ASSERT: If reqwest auto-followed redirects, resp.url() will differ
            // from the URL we sent the request to. This means the inner Client was NOT
            // built with `redirect::Policy::none()`, which breaks manual redirect logic.
            // This check is removed entirely in release builds (zero cost).
            debug_assert!(
                resp.url() == &self.url,
                "SmartRedirectClient: inner reqwest::Client has auto-redirect ENABLED. \
                 Build it with `.redirect(reqwest::redirect::Policy::none())`. \
                 The Referer-Policy aware redirect logic requires full control over redirects."
            );

            let status = resp.status();
            if !is_redirection(status) {
                return if is_download_success(status) {
                    Ok(resp)
                } else {
                    let retry_after = parse_retry_after(resp.headers());
                    Err((ReqwestResponseError::from_response(resp), retry_after))
                };
            }
            if self.redirect_count >= self.max_redirects {
                let retry_after = parse_retry_after(resp.headers());
                return Err((ReqwestResponseError::from_response(resp), retry_after));
            }
            let location = if let Some(v) = resp.headers().get(header::LOCATION)
                && let Ok(s) = v.to_str()
            {
                s
            } else {
                let retry_after = parse_retry_after(resp.headers());
                return Err((ReqwestResponseError::from_response(resp), retry_after));
            };
            let Ok(mut next_url) = self.url.join(location) else {
                let retry_after = parse_retry_after(resp.headers());
                return Err((ReqwestResponseError::from_response(resp), retry_after));
            };
            // RFC 9110 §10.2.2: If the Location header lacks a fragment,
            // inherit it from the original request URI.
            if next_url.fragment().is_none()
                && let Some(fragment) = self.url.fragment()
            {
                next_url.set_fragment(Some(fragment));
            }
            if let Some(policy_header) = resp.headers().get("referrer-policy")
                && let Ok(s) = policy_header.to_str()
                && let Some(p) = ReferrerPolicy::parse(s)
            {
                self.referrer_policy = Some(p);
            }
            // The referrer is the document that started the request, so every hop
            // is computed against the configured initial `Referer` (when it is a
            // URL) or else the URL the chain started from, not the hop that
            // redirected here: an intermediate URL is often a signed one, and
            // forwarding it leaks it while making the same-origin comparison use
            // the wrong origin. Once the chain leaves the origin the configured
            // referer belongs to, it is dropped for the rest of the chain rather
            // than handed to a cross-origin target.
            let next_same_origin = OriginKey::from_url(&next_url) == self.bound_origin;
            let next_referer = match &self.referer_source {
                RefererSource::Configured(configured) if next_same_origin => {
                    compute_referer(self.referrer_policy, configured, &next_url)
                }
                RefererSource::Configured(_) => {
                    // The configured referer belongs to the original origin;
                    // never hand it to a cross-origin target. Mark it dropped
                    // for good so a later hop does not fall back to chain_start.
                    self.referer_source = RefererSource::Dropped;
                    None
                }
                RefererSource::ChainStart => {
                    compute_referer(self.referrer_policy, &self.chain_start, &next_url)
                }
                RefererSource::Dropped => None,
            };
            self.next_referer = next_referer.and_then(|s| HeaderValue::from_str(&s).ok());
            // The configured Origin/Authorization/Cookie belong to the origin
            // this request started on, so the first hop to another origin ends
            // their use for the whole chain -- a later hop back must not
            // resurrect them.
            if self.send_credentials && !next_same_origin {
                self.send_credentials = false;
            }
            self.url = next_url;
            self.redirect_count += 1;
        }
    }
}

fn is_redirection(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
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
    use crate::{
        http::{HttpPuller, Prefetch, PrefetchOptions},
        url_info::FileId,
    };
    use fast_pull::{
        Event, MemPusher, Merge,
        mock::build_mock_data,
        multi::{self, download_multi},
        single::{self, download_single},
    };
    use reqwest::{Client, StatusCode};
    use std::sync::Arc;
    use std::time::Duration;

    /// These tests exercise the client, not the request budgets.
    fn options() -> PrefetchOptions {
        PrefetchOptions::new(
            Duration::from_secs(5),
            Duration::from_secs(5),
            3,
            Duration::from_millis(1),
        )
    }

    #[tokio::test]
    async fn test_redirect_and_content_range() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();

        let _mock_redirect = server
            .mock("GET", "/redirect")
            .with_status(301)
            .with_header("Location", "/%e4%bd%a0%e5%a5%bd.txt")
            .create_async()
            .await;

        // The probe asks for `bytes=0-0`, so only that request is answered with
        // a partial response. The metadata request asks for the whole resource
        // and must get a `200`: a `206` there is refused as a sliced metadata
        // answer.
        let _mock_probe = server
            .mock("GET", "/%e4%bd%a0%e5%a5%bd.txt")
            .match_header("Range", "bytes=0-0")
            .with_status(206)
            .with_header("Content-Length", "1")
            .with_header("Content-Range", "bytes 0-0/1024")
            .with_body(vec![0; 1])
            .create_async()
            .await;
        let _mock_file = server
            .mock("GET", "/%e4%bd%a0%e5%a5%bd.txt")
            .with_status(200)
            .with_header("Content-Length", "1024")
            .with_body(vec![0; 1024])
            .create_async()
            .await;

        let url = Url::parse(&format!("{}/redirect", server.url())).unwrap();
        let (url_info, _) = client
            .prefetch(url, options())
            .await
            .expect("Request should succeed");

        assert_eq!(
            url_info.final_url.as_str(),
            format!("{}/%e4%bd%a0%e5%a5%bd.txt", server.url())
        );
        assert_eq!(url_info.size, 1024);
        assert_eq!(url_info.raw_name, "你好.txt");
        assert_eq!(url_info.range_probe, crate::RangeProbe::Supported);
    }

    #[tokio::test]
    async fn test_filename_sources() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();

        // Test with Content-Disposition header
        let _mock1 = server
            .mock("GET", "/test1")
            .with_header("Content-Disposition", r#"attachment; filename="test.txt""#)
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/test1", server.url())).unwrap();
        let (url_info, _) = client.prefetch(url, options()).await.unwrap();
        assert_eq!(url_info.raw_name, "test.txt");

        // Test filename* only (UTF-8 encoding)
        let _mock_star = server
            .mock("GET", "/test_star")
            .with_header(
                "Content-Disposition",
                "attachment; filename*=UTF-8''%E6%B5%8B%E8%AF%95.txt",
            ) // decodes to "测试.txt"
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/test_star", server.url())).unwrap();
        let (url_info, _) = client.prefetch(url, options()).await.unwrap();
        assert_eq!(url_info.raw_name, "测试.txt");

        let _mock_both = server
            .mock("GET", "/test_both")
            .with_header(
                "Content-Disposition",
                r#"attachment; filename="fallback.txt"; filename*=UTF-8''%E6%B5%8B%E8%AF%95.txt"#,
            )
            .create_async()
            .await;
        let url = Url::parse(&format!("{}/test_both", server.url())).unwrap();
        let (url_info, _) = client.prefetch(url, options()).await.unwrap();
        assert_eq!(url_info.raw_name, "测试.txt");

        // Test URL path source
        let _mock2 = server
            .mock("GET", "/test2/%E5%A5%BD%E5%A5%BD%E5%A5%BD.pdf")
            .create_async()
            .await;
        let url = Url::parse(&format!(
            "{}/test2/%E5%A5%BD%E5%A5%BD%E5%A5%BD.pdf",
            server.url()
        ))
        .unwrap();
        let (url_info, _) = client.prefetch(url, options()).await.unwrap();
        assert_eq!(url_info.raw_name, "好好好.pdf");
    }

    #[tokio::test]
    async fn test_concurrent_download() {
        // 8 MiB is ample to exercise many concurrent range requests over a real
        // socket; a larger payload only slows the test down (the server copies
        // each requested slice) without covering more behavior.
        let mock_data = build_mock_data(8 * 1024 * 1024);
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = mount_range_endpoint(&mut server, "/concurrent", mock_data.clone()).await;
        let puller = HttpPuller::new(
            Arc::new(format!("{}/concurrent", server.url()).parse().unwrap()),
            client,
            FileId::default(),
        );
        let pusher = MemPusher::with_capacity(mock_data.len());
        // Keep only the data handle for the final assertion; the whole `pusher`
        // (whose listener holds a clone of the `event_chain` sender) is moved into
        // the download, so `event_chain` closes once the push thread finishes,
        // terminating the single drain loop below.
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = vec![0..mock_data.len() as u64];
        let result = download_multi(
            puller,
            None,
            pusher,
            multi::DownloadOptions {
                concurrent: 32,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(5),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        let mut pull_progress: Vec<ProgressEntry> = Vec::new();
        let mut push_progress: Vec<ProgressEntry> = Vec::new();
        // `PushProgress` now flows on the same `event_chain` as the engine events
        // (the sink's listener emits it the moment data is actually written), so a
        // single drain collects both pull and push progress.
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

    /// Mount an endpoint that serves `body` and honours `Range` requests, as a
    /// server advertising `Accept-Ranges: bytes` would.
    ///
    /// A `206` reply must also carry the `Content-Range` of the slice it sends;
    /// the puller rejects a body that does not start where it asked, so the
    /// header is derived from the request like the body is.
    async fn mount_range_endpoint(
        server: &mut mockito::ServerGuard,
        path: &str,
        body: Vec<u8>,
    ) -> mockito::Mock {
        let body_len = body.len();
        server
            .mock("GET", path)
            .with_status(206)
            .with_header("Accept-Ranges", "bytes")
            .with_header_from_request("Content-Range", move |request| {
                request.header("Range").first().map_or_else(
                    // No Range header: the whole file, which any response may carry.
                    || format!("bytes 0-{}/{}", body_len.saturating_sub(1), body_len),
                    |value| {
                        let spec = value.to_str().unwrap_or_default().to_string();
                        let range = spec.rsplit('=').next().unwrap_or_default().trim();
                        format!("bytes {range}/*")
                    },
                )
            })
            .with_body_from_request(move |request| {
                if !request.has_header("Range") {
                    return body.clone();
                }
                request.header("Range")[0]
                    .to_str()
                    .unwrap()
                    .rsplit('=')
                    .next()
                    .unwrap()
                    .split(',')
                    .map(|p| p.trim().splitn(2, '-'))
                    .map(|mut p| {
                        let start = p.next().unwrap().parse::<usize>().unwrap();
                        let end = p.next().unwrap().parse::<usize>().unwrap();
                        start..=end
                    })
                    .flat_map(|p| body[p].to_vec())
                    .collect()
            })
            .create_async()
            .await
    }

    /// Create an empty temp file of `size` bytes and map it for writing.
    ///
    /// The returned pusher owns the `File` too, so `flush` can `sync_all` the
    /// very file it mapped.
    #[cfg(feature = "file")]
    async fn temp_mmap_target(
        tag: &str,
        size: u64,
    ) -> (fast_pull::MmapFilePusher, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fast-down-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.bin");
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .await
            .unwrap();
        let pusher = fast_pull::MmapFilePusher::new(file, size, false)
            .await
            .unwrap();
        (pusher, path)
    }

    /// A latched gate that test-wrapped streams wait on before reading their
    /// next chunk. Opening it wakes every waiter and lets later chunks through.
    #[cfg(feature = "file")]
    #[derive(Clone, Default)]
    struct TestGate {
        state: Arc<std::sync::Mutex<TestGateState>>,
    }

    #[cfg(feature = "file")]
    #[derive(Default)]
    struct TestGateState {
        open: bool,
        waiters: Vec<std::task::Waker>,
    }

    #[cfg(feature = "file")]
    impl TestGate {
        fn open(&self) {
            let waiters = {
                let mut state = self.state.lock().unwrap();
                state.open = true;
                std::mem::take(&mut state.waiters)
            };
            for waker in waiters {
                waker.wake();
            }
        }

        async fn wait(&self) {
            std::future::poll_fn(|cx| {
                let mut state = self.state.lock().unwrap();
                if state.open {
                    std::task::Poll::Ready(())
                } else {
                    state.waiters.push(cx.waker().clone());
                    std::task::Poll::Pending
                }
            })
            .await;
        }
    }

    /// Wraps a real [`HttpPuller`] so the test can hold an in-flight transfer
    /// open while it resizes the pool. Each stream delivers its first chunk from
    /// the live response body immediately, then waits on the gate before every
    /// later read.
    #[cfg(feature = "file")]
    struct TestSlowHttpPuller {
        inner: HttpPuller<Client>,
        gate: TestGate,
    }

    #[cfg(feature = "file")]
    impl Clone for TestSlowHttpPuller {
        fn clone(&self) -> Self {
            Self {
                inner: self.inner.clone(),
                gate: self.gate.clone(),
            }
        }
    }

    #[cfg(feature = "file")]
    impl fast_pull::Puller for TestSlowHttpPuller {
        type Error = <HttpPuller<Client> as fast_pull::Puller>::Error;
        type Prefetched = <HttpPuller<Client> as fast_pull::Puller>::Prefetched;

        async fn pull(
            &mut self,
            range: Option<&ProgressEntry>,
            prefetched: Option<Self::Prefetched>,
        ) -> PullResult<impl fast_pull::PullStream<Self::Error>, Self::Error> {
            use futures::TryStreamExt as _;

            let stream = fast_pull::Puller::pull(&mut self.inner, range, prefetched).await?;
            let gate = self.gate.clone();
            let gated = futures::stream::unfold(
                (stream, gate, true),
                |(mut stream, gate, first)| async move {
                    if !first {
                        gate.wait().await;
                    }
                    let item = match stream.try_next().await {
                        Ok(Some(chunk)) => Ok(chunk),
                        Ok(None) => return None,
                        Err(error) => Err(error),
                    };
                    Some((item, (stream, gate, false)))
                },
            );
            Ok(Box::pin(gated))
        }
    }

    /// Repeatedly resize the worker pool while a real HTTP download streams
    /// into a real memory-mapped file.
    ///
    /// The in-memory unit tests resize a pool fed by a mock puller and sink, so
    /// they cannot observe how a resize interacts with live sockets, chunked
    /// transfer and page-cache writes. This drives all three at once and checks
    /// the bytes that actually reached the disk.
    ///
    /// The transfer is held open deterministically by [`TestSlowHttpPuller`]:
    /// the first chunk proves bytes are already flowing through a live socket
    /// into the mapping, then every stream blocks before its next read while
    /// the event loop drives a fixed sequence of pool sizes and waits for each
    /// growth to start pulling before continuing. Once the sequence completes
    /// the gate opens and the rest of the download drains.
    #[cfg(feature = "file")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[allow(clippy::too_many_lines)]
    async fn test_concurrent_download_thread_churn_preserves_all_bytes() {
        use std::collections::BTreeSet;

        let mock_data = build_mock_data(4 * 1024 * 1024);
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = mount_range_endpoint(&mut server, "/churn", mock_data.clone()).await;

        let size = mock_data.len() as u64;
        let (pusher, path) = temp_mmap_target("churn", size).await;

        let gate = TestGate::default();
        let puller = TestSlowHttpPuller {
            inner: HttpPuller::new(
                Arc::new(format!("{}/churn", server.url()).parse().unwrap()),
                client,
                FileId::default(),
            ),
            gate: gate.clone(),
        };
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = vec![0..size];
        // Start with a single worker so growth has somewhere to go, and keep
        // `min_chunk_size` at 1 so a resize can split whatever remains.
        let result = download_multi(
            puller,
            None,
            pusher,
            multi::DownloadOptions {
                concurrent: 1,
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                download_chunks: download_chunks.clone(),
                pull_timeout: Duration::from_secs(30),
                stall_timeout: Duration::from_secs(60),
                min_chunk_size: 1,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        );

        // Pool sizes to drive after the first chunk has been written; the 3 is
        // a shrink that is immediately followed by growth back to 8.
        let stages = [2usize, 4, 7, 3, 8];
        let mut next_stage = 0usize;
        let mut waiting_for_pulling: Option<usize> = None;
        let mut churn_started = false;
        let mut gate_opened = false;
        let mut seen = BTreeSet::new();
        let mut inflight = 0usize;
        let mut written = 0u64;
        let mut pulling_total = 0usize;
        let mut push_progress: Vec<ProgressEntry> = Vec::new();
        loop {
            let event =
                match tokio::time::timeout(Duration::from_secs(30), result.event_chain().recv())
                    .await
                {
                    Ok(Ok(event)) => event,
                    Ok(Err(_)) => break,
                    Err(elapsed) => {
                        panic!("download stalled while churning the worker pool: {elapsed:?}")
                    }
                };
            match event {
                Event::Pulling(_) => pulling_total += 1,
                Event::PushProgress(p) => {
                    written = written.saturating_add(p.end - p.start);
                    push_progress.merge_progress(p);
                    if written > 0 {
                        churn_started = true;
                    }
                }
                _ => {}
            }
            if !churn_started {
                continue;
            }
            if waiting_for_pulling.is_some_and(|target| pulling_total >= target) {
                waiting_for_pulling = None;
            }
            while waiting_for_pulling.is_none() && next_stage < stages.len() {
                let threads = stages[next_stage];
                seen.insert(threads);
                // Every stage runs after the first bytes were written, so each
                // resize lands while the transfer is in flight.
                inflight += 1;
                result.set_threads(threads);
                next_stage += 1;
                // Growth must actually start new workers before the next stage.
                // The 7-worker stage proves real growth; the shrink-then-8 stage
                // waits for at least one worker from the new growth.
                let target = match next_stage {
                    1 => 2,
                    2 => 4,
                    3 => 7,
                    4 => pulling_total,
                    _ => pulling_total + 1,
                };
                if target > pulling_total {
                    waiting_for_pulling = Some(target);
                }
            }
            if next_stage == stages.len() && waiting_for_pulling.is_none() && !gate_opened {
                gate.open();
                gate_opened = true;
            }
        }

        assert!(
            gate_opened,
            "the transfer never reached the point where the gate opened"
        );
        // Without these the test silently degrades into a plain download the
        // moment resizing stops taking effect.
        assert!(
            seen.len() > 2,
            "churn never varied the pool size, so nothing was exercised: {seen:?}"
        );
        assert!(
            inflight > 0,
            "every resize landed outside the transfer, so churn was a no-op"
        );
        // Every effective resize reclaims and re-hands-out the remaining range,
        // so a live pool emits far more `Pulling` events than the session had
        // starting chunks. Equality with the chunk count means resizing was
        // inert and one worker pulled everything.
        assert!(
            pulling_total >= 8,
            "ranges were never redistributed across workers (pulling={pulling_total}, chunks={})",
            download_chunks.len()
        );
        assert_eq!(
            push_progress, download_chunks,
            "repeated resizing lost or duplicated pushed ranges"
        );

        // The mapping is unmapped once the push driver drops the pusher, so the
        // file now holds everything the session claimed to have written.
        let on_disk = tokio::fs::read(&path).await.unwrap();
        assert!(
            on_disk == mock_data,
            "repeated resizing corrupted the bytes written to disk"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn test_sequential_download() {
        // 8 MiB is enough to stream a real response body end-to-end; the point
        // is the single-stream path, not raw size.
        let mock_data = build_mock_data(8 * 1024 * 1024);
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder().no_proxy().build().unwrap();
        let _mock = server
            .mock("GET", "/sequential")
            .with_status(200)
            .with_body(mock_data.clone())
            .create_async()
            .await;
        let puller = HttpPuller::new(
            Arc::new(format!("{}/sequential", server.url()).parse().unwrap()),
            client,
            FileId::default(),
        );
        let pusher = MemPusher::with_capacity(mock_data.len());
        // Keep only the data handle for the final assertion; the whole `pusher`
        // (whose listener holds a clone of the `event_chain` sender) is moved into
        // the download, so `event_chain` closes once the push thread finishes,
        // terminating the single drain loop below.
        let receive = pusher.receive.clone();
        #[allow(clippy::single_range_in_vec_init)]
        let download_chunks = vec![0..mock_data.len() as u64];
        let result = download_single(
            puller,
            None,
            pusher,
            single::DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        );

        let mut pull_progress: Vec<ProgressEntry> = Vec::new();
        let mut push_progress: Vec<ProgressEntry> = Vec::new();
        // `PushProgress` now flows on the same `event_chain` as the engine events
        // (the sink's listener emits it the moment data is actually written), so a
        // single drain collects both pull and push progress.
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

    /// Drives `ManualRedirectRequestBuilder::send` directly via `SmartRedirectClient`
    /// (the production code path, as opposed to the plain `reqwest::Client` impl that
    /// relies on reqwest's native auto-redirect). Confirms that `self.url = next_url`
    /// correctly advances the request URL across a manual redirect so the final
    /// response lands on the redirected location.
    #[tokio::test]
    async fn test_smart_redirect_follows_redirect() {
        let mut server = mockito::Server::new_async().await;
        // The inner reqwest client MUST use Policy::none() so that the manual
        // redirect logic in `ManualRedirectRequestBuilder` is the one driving
        // following (this is what `build_client` does in production).
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let _mock_redirect = server
            .mock("GET", "/src")
            .with_status(302)
            .with_header("Location", "/dst")
            .create_async()
            .await;
        let _mock_dst = server
            .mock("GET", "/dst")
            .with_status(200)
            .with_header("Content-Length", "11")
            .with_body("hello world")
            .create_async()
            .await;

        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/src", server.url())).unwrap();
        let resp = redirect_client
            .get(url, None)
            .send()
            .await
            .expect("manual redirect should succeed");
        assert_eq!(resp.status(), StatusCode::OK);
        // `ManualRedirectRequestBuilder::send` must have advanced `self.url`
        // to the redirected destination.
        assert_eq!(resp.url().path(), "/dst");
    }

    /// Confirms `ManualRedirectRequestBuilder::send` honors `max_redirects`
    /// (an infinite redirect loop must fail once the cap is exceeded, rather
    /// than looping forever or silently succeeding).
    #[tokio::test]
    async fn test_smart_redirect_respects_max_redirects() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock_loop = server
            .mock("GET", "/loop")
            .with_status(301)
            .with_header("Location", "/loop")
            .create_async()
            .await;

        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 2);
        let url = Url::parse(&format!("{}/loop", server.url())).unwrap();
        let err = redirect_client
            .get(url, None)
            .send()
            .await
            .expect_err("exceeding max_redirects should fail");
        assert!(matches!(err.0, ReqwestResponseError::StatusCode(_)));
    }

    #[test]
    fn parse_retry_after_missing_is_none() {
        let headers = HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn parse_retry_after_delta_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(30)));
    }

    /// The header is untrusted input: a day-long `Retry-After` must not park the
    /// download for a day. The engine sleeps for the returned gap, so an
    /// unbounded value is a hang whenever `stall_timeout` is disabled.
    #[test]
    fn parse_retry_after_is_capped() {
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("86400"));
        assert_eq!(
            parse_retry_after(&headers),
            Some(MAX_RETRY_AFTER),
            "delta-seconds past the cap must be clamped"
        );

        // The HTTP-date form goes through the same clamp: a date an hour out is
        // still a minute of waiting.
        let future = SystemTime::now() + Duration::from_hours(1);
        let date_str = httpdate::fmt_http_date(future);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&date_str).unwrap(),
        );
        let delay = parse_retry_after(&headers).expect("a future date parses");
        assert!(
            delay <= MAX_RETRY_AFTER,
            "an HTTP-date past the cap must be clamped, got {delay:?}"
        );
    }

    #[test]
    fn parse_retry_after_http_date() {
        let mut headers = HeaderMap::new();
        // Build a guaranteed-valid future HTTP date via httpdate's own formatter,
        // so `parse_http_date` round-trips it successfully.
        let future = SystemTime::now() + Duration::from_hours(1);
        let date_str = httpdate::fmt_http_date(future);
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&date_str).unwrap(),
        );
        let delay = parse_retry_after(&headers);
        assert!(delay.is_some());
        assert!(delay.unwrap() > Duration::ZERO);
    }

    #[test]
    fn parse_retry_after_unparseable_is_none() {
        // Not a number and not a valid HTTP date -> falls through to `None`.
        let mut headers = HeaderMap::new();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("not-a-time"));
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn parse_retry_after_past_date_is_none() {
        // A valid HTTP date in the past yields a negative duration -> `None`.
        let mut headers = HeaderMap::new();
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_static("Mon, 01 Jan 2001 00:00:00 GMT"),
        );
        assert_eq!(parse_retry_after(&headers), None);
    }

    #[tokio::test]
    async fn test_smart_redirect_404_returns_status_code_error() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock = server
            .mock("GET", "/404")
            .with_status(404)
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/404", server.url())).unwrap();
        let err = redirect_client
            .get(url, None)
            .send()
            .await
            .expect_err("404 should produce a StatusCode error");
        assert!(matches!(err.0, ReqwestResponseError::StatusCode(_)));
    }

    #[tokio::test]
    async fn test_smart_redirect_302_without_location_errors() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock = server
            .mock("GET", "/redir")
            .with_status(302)
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/redir", server.url())).unwrap();
        let err = redirect_client
            .get(url, None)
            .send()
            .await
            .expect_err("a 302 without Location should error");
        assert!(matches!(err.0, ReqwestResponseError::StatusCode(_)));
    }

    #[tokio::test]
    async fn test_smart_redirect_302_unjoinable_location_errors() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock = server
            .mock("GET", "/redir")
            .with_status(302)
            .with_header("Location", "http://")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/redir", server.url())).unwrap();
        let err = redirect_client
            .get(url, None)
            .send()
            .await
            .expect_err("an unjoinable Location should error");
        assert!(matches!(err.0, ReqwestResponseError::StatusCode(_)));
    }

    /// A redirect may downgrade or forbid the referrer: `no-referrer` must leave
    /// the destination request without a `Referer`. The destination mock only
    /// matches when none arrives, so ignoring the policy makes it 501.
    #[tokio::test]
    async fn test_smart_redirect_reads_referrer_policy() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock_redir = server
            .mock("GET", "/src")
            .match_header("referer", mockito::Matcher::Missing)
            .with_status(302)
            .with_header("Location", "/dst")
            .with_header("Referrer-Policy", "no-referrer")
            .create_async()
            .await;
        let dst = server
            .mock("GET", "/dst")
            .match_header("referer", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("Content-Length", "5")
            .with_body("hello")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/src", server.url())).unwrap();
        let resp = redirect_client
            .get(url, None)
            .send()
            .await
            .expect("redirect with Referrer-Policy should succeed");
        assert_eq!(resp.status(), StatusCode::OK);
        dst.assert_async().await;
    }

    /// Every hop's `Referer` is the URL the chain started from. Computing it
    /// from the previous hop forwards an intermediate (often signed) URL and
    /// makes the same-origin comparison use the wrong origin.
    #[tokio::test]
    async fn every_redirect_hop_refers_to_the_chain_start() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let start = format!("{}/a", server.url());
        // The first hop has no configured referrer, so it must send none; the
        // later hops name the chain start instead of the hop before them.
        let first = server
            .mock("GET", "/a")
            .match_header("referer", mockito::Matcher::Missing)
            .with_status(302)
            .with_header("Location", "/b")
            .create_async()
            .await;
        // Both hops must name the chain start. The second hop is the one the old
        // code got wrong: it would have sent `/b` as the referer.
        let second = server
            .mock("GET", "/b")
            .match_header("referer", start.as_str())
            .with_status(302)
            .with_header("Location", "/c")
            .create_async()
            .await;
        let third = server
            .mock("GET", "/c")
            .match_header("referer", start.as_str())
            .with_status(200)
            .with_header("Content-Length", "2")
            .with_body("ok")
            .create_async()
            .await;

        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let resp = redirect_client
            .get(Url::parse(&start).unwrap(), None)
            .send()
            .await
            .expect("the chain must be followed");
        assert_eq!(resp.status(), StatusCode::OK);
        first.assert_async().await;
        second.assert_async().await;
        third.assert_async().await;
    }

    /// Once a configured initial `Referer` is dropped on the first cross-origin
    /// hop, later hops must not fall back to the chain-start URL and send it to
    /// a third party.
    #[tokio::test]
    async fn configured_referer_dropped_on_cross_origin_hop_stays_dropped() {
        let mut first = mockito::Server::new_async().await;
        let mut second = mockito::Server::new_async().await;
        let mut third = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let third_url = format!("{}/step3", third.url());
        let second_url = format!("{}/step2", second.url());
        let start_url = format!("{}/secret-path", first.url());

        let first_mock = first
            .mock("GET", "/secret-path")
            .match_header("referer", "https://origin.example/page")
            .with_status(302)
            .with_header("location", &second_url)
            .create_async()
            .await;
        let second_mock = second
            .mock("GET", "/step2")
            .match_header("referer", mockito::Matcher::Missing)
            .with_status(302)
            .with_header("location", &third_url)
            .create_async()
            .await;
        let third_mock = third
            .mock("GET", "/step3")
            .match_header("referer", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;

        let redirect_client = SmartRedirectClient::new(
            client,
            Some(HeaderValue::from_static("https://origin.example/page")),
            None,
            None,
            None,
            None,
            10,
        );
        let resp = redirect_client
            .get(Url::parse(&start_url).unwrap(), None)
            .send()
            .await
            .expect("the two-hop cross-origin chain must be followed");
        assert_eq!(resp.status(), StatusCode::OK);
        first_mock.assert_async().await;
        second_mock.assert_async().await;
        third_mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_smart_redirect_injects_resource_headers() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock = server
            .mock("GET", "/dst")
            .match_header("origin", "https://origin.example")
            .match_header("authorization", "secret-token")
            .match_header("cookie", "cookie-value")
            .with_status(200)
            .with_header("Content-Length", "5")
            .with_body("hello")
            .create_async()
            .await;
        // The delivery of the headers is the assertion: the mock matches only when
        // all three arrive, so a reply of 200 means they were injected. Without the
        // match this test passed even when nothing was sent.
        let redirect_client = SmartRedirectClient::new(
            client,
            None,
            Some(ReferrerPolicy::NoReferrer),
            Some(HeaderValue::from_static("https://origin.example")),
            Some(HeaderValue::from_static("secret-token")),
            Some(HeaderValue::from_static("cookie-value")),
            10,
        );
        let url = Url::parse(&format!("{}/dst", server.url())).unwrap();
        let resp = redirect_client
            .get(url, None)
            .send()
            .await
            .expect("request with resource headers should succeed");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// RFC 9110 §15.4: a redirect that stays on the same origin keeps the
    /// resource-specific headers. The destination mock only matches when they
    /// arrive, so its status reports what was actually sent.
    #[tokio::test]
    async fn test_smart_redirect_keeps_resource_headers_on_same_origin() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _redirect = server
            .mock("GET", "/a")
            .with_status(302)
            .with_header("Location", "/b")
            .create_async()
            .await;
        let _dst = server
            .mock("GET", "/b")
            .match_header("authorization", "secret-token")
            .match_header("cookie", "cookie-value")
            .with_status(200)
            .with_body("ok")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(
            client,
            None,
            Some(ReferrerPolicy::NoReferrer),
            None,
            Some(HeaderValue::from_static("secret-token")),
            Some(HeaderValue::from_static("cookie-value")),
            10,
        );
        let url = Url::parse(&format!("{}/a", server.url())).unwrap();
        let resp = redirect_client
            .get(url, None)
            .send()
            .await
            .expect("same-origin redirect should succeed");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a same-origin redirect must keep Authorization/Cookie"
        );
    }

    /// RFC 9110 §15.4: once the chain leaves the origin, the resource-specific
    /// headers are not sent again. Two `mockito` servers differ in port, hence in
    /// origin; the destination mock only matches when the headers are absent.
    #[tokio::test]
    async fn test_smart_redirect_strips_resource_headers_cross_origin() {
        let mut first = mockito::Server::new_async().await;
        let mut second = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let target = format!("{}/b", second.url());
        let _redirect = first
            .mock("GET", "/a")
            .with_status(302)
            .with_header("Location", &target)
            .create_async()
            .await;
        // The destination mock matches only when all three resource-specific
        // headers are absent. Each one is a credential (or, for `Origin`, the
        // requesting site), and none may survive a cross-origin hop. A leaked
        // header leaves mockito with no match, so the 501 makes `send` fail.
        let dst = second
            .mock("GET", "/b")
            .match_header("authorization", mockito::Matcher::Missing)
            .match_header("cookie", mockito::Matcher::Missing)
            .match_header("origin", mockito::Matcher::Missing)
            .with_status(200)
            .with_body("ok")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(
            client,
            None,
            Some(ReferrerPolicy::NoReferrer),
            Some(HeaderValue::from_static("https://origin.example")),
            Some(HeaderValue::from_static("secret-token")),
            Some(HeaderValue::from_static("cookie-value")),
            10,
        );
        let url = Url::parse(&format!("{}/a", first.url())).unwrap();
        let resp = redirect_client
            .get(url, None)
            .send()
            .await
            .expect("a cross-origin redirect must not forward Authorization/Cookie/Origin");
        assert_eq!(resp.status(), StatusCode::OK);
        dst.assert_async().await;
    }

    /// `204 No Content` and `205 Reset Content` are terminal bodyless successes
    /// (the download layer records them as zero-byte resources), while `202
    /// Accepted` is only an acknowledgement and must stay a status error. `416`
    /// is exposed so the prefetch probe can fall back to a single stream.
    #[tokio::test]
    async fn test_smart_redirect_handles_empty_success_and_range_refusal_statuses() {
        for (status, accepted) in [(202u16, false), (204, true), (205, true), (416, true)] {
            let mut server = mockito::Server::new_async().await;
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap();
            let _mock = server
                .mock("GET", "/status")
                .with_status(status as usize)
                .create_async()
                .await;
            let redirect_client =
                SmartRedirectClient::new(client, None, None, None, None, None, 10);
            let url = Url::parse(&format!("{}/status", server.url())).unwrap();
            let result = redirect_client.get(url, None).send().await;
            match (accepted, result) {
                (true, Ok(resp)) => assert_eq!(resp.status().as_u16(), status),
                (false, Err(err)) => assert!(
                    matches!(
                        err.0,
                        ReqwestResponseError::StatusCode(ref resp) if resp.status() == status
                    ),
                    "expected StatusCode({status}), got {:?}",
                    err.0
                ),
                (accepted, result) => panic!(
                    "unexpected result for status {status} (accepted={accepted}): {result:?}"
                ),
            }
        }
    }

    #[test]
    fn header_map_get_all_collects_repeated_values() {
        let mut headers = HeaderMap::new();
        headers.append("content-encoding", HeaderValue::from_static("identity"));
        headers.append("content-encoding", HeaderValue::from_static("gzip"));
        let values: Vec<_> = HttpHeaders::get_all(&headers, "content-encoding")
            .into_iter()
            .map(Cow::into_owned)
            .collect();
        assert_eq!(values, vec!["identity", "gzip"]);
    }

    /// The client holds the credentials it injects on the first hop, and the
    /// configured referrer is often a URL with a signature in its query; `Debug`
    /// must not turn a log line into a token leak.
    #[test]
    fn smart_redirect_client_debug_redacts_credentials() {
        let client = Client::builder().no_proxy().build().unwrap();
        let mut sensitive = HeaderMap::new();
        sensitive.insert("x-api-key", HeaderValue::from_static("hunter2"));
        let redirect_client = SmartRedirectClient::new(
            client,
            Some(HeaderValue::from_static(
                "https://origin.example/path?token=hunter2",
            )),
            None,
            Some(HeaderValue::from_static(
                "https://origin.example?token=hunter2",
            )),
            Some(HeaderValue::from_static("Bearer hunter2")),
            Some(HeaderValue::from_static("session=hunter2")),
            10,
        )
        .with_sensitive_headers(&sensitive);
        let shown = format!("{redirect_client:?}");
        assert!(
            !shown.contains("hunter2"),
            "Debug leaked a credential: {shown}"
        );
        assert!(shown.contains("SmartRedirectClient"));
        assert!(
            shown.contains("https://origin.example/path"),
            "the referrer's endpoint must stay readable for diagnostics: {shown}"
        );
        assert!(
            shown.contains("x-api-key"),
            "sensitive header names may stay for diagnostics: {shown}"
        );
    }

    #[tokio::test]
    async fn test_smart_redirect_with_range_request() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock = server
            .mock("GET", "/range")
            .with_status(200)
            .with_header("Content-Length", "4")
            .with_body("data")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/range", server.url())).unwrap();
        // A ranged request exercises the `if let Some(ref range)` branch that
        // attaches the `Range` header.
        let resp = redirect_client
            .get(url, Some(0..3))
            .send()
            .await
            .expect("ranged request must succeed");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Verifies the `Range` header survives a manual redirect: the request is
    /// re-issued to the redirect target with the same byte range, so a ranged
    /// download still works when the URL redirects.
    #[tokio::test]
    async fn test_smart_redirect_preserves_range_across_redirect() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock_src = server
            .mock("GET", "/src")
            .with_status(302)
            .with_header("Location", "/dst")
            .create_async()
            .await;
        // The target only matches if the Range header survives the redirect hop.
        let _mock_dst = server
            .mock("GET", "/dst")
            .match_header("Range", "bytes=0-2")
            .with_status(206)
            .with_header("Content-Length", "3")
            .with_body("dat")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let url = Url::parse(&format!("{}/src", server.url())).unwrap();
        // Range 0..3 -> "bytes=0-2"; must be re-sent to /dst after the hop.
        let resp = redirect_client
            .get(url, Some(0..3))
            .send()
            .await
            .expect("ranged request across redirect must succeed");
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    }

    #[test]
    fn sensitive_header_patterns_cover_common_credential_headers() {
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "Set-Cookie",
            "X-Cookie",
            "Cookie2",
            "Set-Cookie2",
            "X-Api-Key",
            "X-Auth-Token",
            "X-JFrog-Art-Api",
            "X-Credential",
            "X-Goog-Credential",
            "X-Goog-OAuth-Token",
            "X-Jwt",
            "X-Passwd",
            "X-Pwd",
            "X-Custom-Secret",
        ] {
            assert!(
                is_sensitive_header(name),
                "{name} must be treated as credential-bearing"
            );
        }
        for name in ["X-Request-Id", "X-Reason", "X-Api-Version", "Content-Type"] {
            assert!(
                !is_sensitive_header(name),
                "{name} is a diagnostic header and must stay visible"
            );
        }
    }

    /// A cross-origin redirect drops the configured credentials, and a later
    /// request on the same client sent straight to the redirect target must not
    /// resurrect them (nor the configured initial `Referer`).
    #[tokio::test]
    async fn cross_origin_redirect_credentials_are_not_resent_to_final_url() {
        let mut first = mockito::Server::new_async().await;
        let mut second = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let target = format!("{}/final", second.url());
        let start = first
            .mock("GET", "/start")
            .match_header("authorization", "Bearer secret")
            .match_header("cookie", "sid=secret")
            .match_header("origin", "https://origin.example")
            .match_header("x-api-key", "key-secret")
            .match_header("referer", "https://origin.example/page")
            .with_status(302)
            .with_header("location", &target)
            .create_async()
            .await;
        let dst = second
            .mock("GET", "/final")
            .match_header("authorization", mockito::Matcher::Missing)
            .match_header("cookie", mockito::Matcher::Missing)
            .match_header("origin", mockito::Matcher::Missing)
            .match_header("x-api-key", mockito::Matcher::Missing)
            .match_header("referer", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .expect(2)
            .create_async()
            .await;
        let mut sensitive = HeaderMap::new();
        sensitive.insert("x-api-key", HeaderValue::from_static("key-secret"));
        let redirect_client = SmartRedirectClient::new(
            client,
            Some(HeaderValue::from_static("https://origin.example/page")),
            None,
            Some(HeaderValue::from_static("https://origin.example")),
            Some(HeaderValue::from_static("Bearer secret")),
            Some(HeaderValue::from_static("sid=secret")),
            10,
        )
        .with_sensitive_headers(&sensitive);

        let start_url = Url::parse(&format!("{}/start", first.url())).unwrap();
        let resp = redirect_client
            .get(start_url, None)
            .send()
            .await
            .expect("the redirect chain must complete");
        assert_eq!(resp.status(), StatusCode::OK);

        // Same client, direct request to the cross-origin redirect target.
        let final_url = Url::parse(&target).unwrap();
        let resp = redirect_client
            .get(final_url, None)
            .send()
            .await
            .expect("the direct request to the final URL must complete");
        assert_eq!(resp.status(), StatusCode::OK);

        start.assert_async().await;
        dst.assert_async().await;
    }

    /// A same-origin redirect keeps the configured credentials, and a second
    /// request to the same origin on the same client still receives them.
    #[tokio::test]
    async fn same_origin_redirect_and_followup_keep_credentials() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let start = server
            .mock("GET", "/a")
            .match_header("authorization", "Bearer secret")
            .match_header("cookie", "sid=secret")
            .match_header("x-api-key", "key-secret")
            .with_status(302)
            .with_header("location", "/b")
            .create_async()
            .await;
        let dst = server
            .mock("GET", "/b")
            .match_header("authorization", "Bearer secret")
            .match_header("cookie", "sid=secret")
            .match_header("x-api-key", "key-secret")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .expect(2)
            .create_async()
            .await;
        let mut sensitive = HeaderMap::new();
        sensitive.insert("x-api-key", HeaderValue::from_static("key-secret"));
        let redirect_client = SmartRedirectClient::new(
            client,
            None,
            None,
            None,
            Some(HeaderValue::from_static("Bearer secret")),
            Some(HeaderValue::from_static("sid=secret")),
            10,
        )
        .with_sensitive_headers(&sensitive);

        let start_url = Url::parse(&format!("{}/a", server.url())).unwrap();
        assert_eq!(
            redirect_client
                .get(start_url, None)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let dst_url = Url::parse(&format!("{}/b", server.url())).unwrap();
        assert_eq!(
            redirect_client
                .get(dst_url, None)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        start.assert_async().await;
        dst.assert_async().await;
    }

    /// An explicit credential origin keeps credentials off a request whose URL
    /// differs from the origin they were configured for.
    #[tokio::test]
    async fn explicit_credential_origin_guards_another_origin() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let dst = server
            .mock("GET", "/b")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(
            client,
            None,
            None,
            None,
            Some(HeaderValue::from_static("Bearer secret")),
            None,
            10,
        )
        .with_credential_origin(&Url::parse("https://other.example/a").unwrap());
        let url = Url::parse(&format!("{}/b", server.url())).unwrap();
        assert_eq!(
            redirect_client
                .get(url, None)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        dst.assert_async().await;
    }

    /// A later `with_credential_origin` call replaces an earlier one instead of
    /// being ignored once the origin has already been set.
    #[tokio::test]
    async fn chained_credential_origin_last_call_wins() {
        let origin_a = mockito::Server::new_async().await;
        let mut origin_b = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mock_b = origin_b
            .mock("GET", "/b")
            .match_header("authorization", "Bearer secret")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(
            client,
            None,
            None,
            None,
            Some(HeaderValue::from_static("Bearer secret")),
            None,
            10,
        )
        .with_credential_origin(&Url::parse(&origin_a.url()).unwrap())
        .with_credential_origin(&Url::parse(&origin_b.url()).unwrap());
        let url = Url::parse(&format!("{}/b", origin_b.url())).unwrap();
        assert_eq!(
            redirect_client
                .get(url, None)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        mock_b.assert_async().await;
    }

    /// Replacing the credential origin works on a client that has already
    /// issued a request and on a clone carrying the initialized origin.
    #[tokio::test]
    async fn credential_origin_can_be_replaced_after_use_and_clone() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let first = server
            .mock("GET", "/a")
            .match_header("authorization", "Bearer secret")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let cloned = server
            .mock("GET", "/b")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let direct = server
            .mock("GET", "/c")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let used = SmartRedirectClient::new(
            client,
            None,
            None,
            None,
            Some(HeaderValue::from_static("Bearer secret")),
            None,
            10,
        );
        let url = Url::parse(&format!("{}/a", server.url())).unwrap();
        assert_eq!(
            used.get(url, None).send().await.unwrap().status(),
            StatusCode::OK
        );
        first.assert_async().await;

        let other = Url::parse("https://other.example/a").unwrap();
        let from_clone = used.clone().with_credential_origin(&other);
        let url = Url::parse(&format!("{}/b", server.url())).unwrap();
        assert_eq!(
            from_clone.get(url, None).send().await.unwrap().status(),
            StatusCode::OK
        );
        cloned.assert_async().await;

        let from_used = used.with_credential_origin(&other);
        let url = Url::parse(&format!("{}/c", server.url())).unwrap();
        assert_eq!(
            from_used.get(url, None).send().await.unwrap().status(),
            StatusCode::OK
        );
        direct.assert_async().await;
    }

    /// A configured `Referer` remains the referrer source after a same-origin
    /// redirect (with the policy applied to it), instead of being replaced by
    /// the request URL.
    #[tokio::test]
    async fn configured_referer_is_used_as_the_redirect_source() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let start = server
            .mock("GET", "/a")
            .match_header("referer", "http://origin.example/page")
            .with_status(302)
            .with_header("location", "/b")
            .create_async()
            .await;
        let dst = server
            .mock("GET", "/b")
            .match_header("referer", "http://origin.example/page")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(
            client,
            Some(HeaderValue::from_static("http://origin.example/page")),
            None,
            None,
            None,
            None,
            10,
        );
        let url = Url::parse(&format!("{}/a", server.url())).unwrap();
        assert_eq!(
            redirect_client
                .get(url, None)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        start.assert_async().await;
        dst.assert_async().await;
    }

    /// With a policy header, the redirect referer is computed from the
    /// configured referer source, not from the request URL.
    #[tokio::test]
    async fn configured_referer_is_policy_filtered_on_redirect() {
        let mut server = mockito::Server::new_async().await;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _start = server
            .mock("GET", "/a")
            .with_status(302)
            .with_header("location", "/b")
            .with_header("referrer-policy", "origin")
            .create_async()
            .await;
        let dst = server
            .mock("GET", "/b")
            .match_header("referer", "https://origin.example")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let redirect_client = SmartRedirectClient::new(
            client,
            Some(HeaderValue::from_static("https://origin.example/page")),
            None,
            None,
            None,
            None,
            10,
        );
        let url = Url::parse(&format!("{}/a", server.url())).unwrap();
        assert_eq!(
            redirect_client
                .get(url, None)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        dst.assert_async().await;
    }

    /// `reqwest::Client` used directly as an `HttpClient` must request
    /// `identity`, even when its default headers ask for a coding.
    #[tokio::test]
    async fn reqwest_client_http_get_forces_identity_encoding() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/identity")
            .match_header("accept-encoding", "identity")
            .with_status(200)
            .with_header("content-length", "1")
            .with_body("x")
            .create_async()
            .await;
        let mut defaults = HeaderMap::new();
        defaults.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let client = Client::builder()
            .no_proxy()
            .default_headers(defaults)
            .build()
            .unwrap();
        let url = Url::parse(&format!("{}/identity", server.url())).unwrap();
        let resp = HttpClient::get(&client, url, None)
            .send()
            .await
            .expect("request with identity must succeed");
        assert_eq!(resp.status(), StatusCode::OK);
        mock.assert_async().await;
    }
}

#[cfg(test)]
mod range_underflow_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::http::HttpClient;

    #[test]
    fn client_get_empty_range_does_not_underflow() {
        // Regression guard: `range.end.saturating_sub(1)` must not
        // underflow u64 when `range.end == 0`. Building the Range header for an
        // empty range (`0..0`) must construct a request without panicking.
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let _ = HttpClient::get(
            &client,
            Url::parse("http://example.com/x").unwrap(),
            Some(0..0u64),
        );
    }

    #[tokio::test]
    async fn smart_redirect_get_empty_range_does_not_underflow() {
        // Same fix in the production path (`ManualRedirectRequestBuilder::send`).
        // A local mock server avoids a real network call while still exercising
        // the Range-header construction inside `send`.
        let mut server = mockito::Server::new_async().await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let _mock = server
            .mock("GET", "/x")
            .with_status(200)
            .with_header("Content-Length", "1")
            .with_body("a")
            .create_async()
            .await;
        let rc = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let resp = rc
            .get(
                Url::parse(&format!("{}/x", server.url())).unwrap(),
                Some(0..0u64),
            )
            .send()
            .await;
        // The mock server is no longer needed once the response is received.
        drop(server);
        assert!(resp.is_ok(), "empty-range request must not panic");
    }

    /// The mapping from an internal range to the on-the-wire value: the end is
    /// exclusive here and inclusive in the header, `u64::MAX` names no end, and
    /// an empty range names nothing to ask for.
    #[test]
    fn range_header_maps_the_end_and_the_sentinel() {
        assert_eq!(range_header(&(0..u64::MAX)), Some("bytes=0-".to_string()));
        assert_eq!(range_header(&(3..8u64)), Some("bytes=3-7".to_string()));
        assert_eq!(range_header(&(0..0u64)), None);
        assert_eq!(range_header(&(5..5u64)), None);
        // A reversed range cannot come out of the queue (the task invariant
        // forbids it), but the mapping must still refuse to ask the server for
        // it. Built without the `start..end` syntax so it is not mistaken for a
        // reversed loop.
        let reversed = core::ops::Range { start: 5, end: 4 };
        assert_eq!(range_header(&reversed), None);
        // `u64::MAX` is only a sentinel for `end`; it is not a start that can
        // produce a non-empty range when the range is empty.
        assert_eq!(range_header(&(u64::MAX..u64::MAX)), None);
    }

    /// The `Range` header value as it reaches the wire for `range`.
    ///
    /// Sends one request through [`SmartRedirectClient`] to a bare listener that
    /// answers with an empty `200`, so the request head can be inspected byte
    /// for byte instead of trusting the builder.
    async fn request_head(range: Option<ProgressEntry>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            // Read exactly the request head, so the header assertion below sees
            // every header the client sent regardless of how the bytes were
            // segmented.
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n".as_slice()) {
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&chunk[..read]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1\r\nconnection: close\r\n\r\nx")
                .await
                .unwrap();
            String::from_utf8_lossy(&head).into_owned()
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let redirect = SmartRedirectClient::new(client, None, None, None, None, None, 10);
        let resp = redirect
            .get(Url::parse(&format!("http://{addr}/x")).unwrap(), range)
            .send()
            .await
            .expect("the listener answers every request with a 200");
        drop(resp);
        server.await.unwrap().to_ascii_lowercase()
    }

    /// `end == u64::MAX` is the "rest of the resource" sentinel a caller passes
    /// when the size is unknown. It must reach the server as the open range
    /// `bytes=<start>-`; `bytes=<start>-<u64::MAX - 1>` asks for a range no
    /// server can satisfy.
    #[tokio::test]
    async fn a_to_the_end_range_asks_for_the_open_range() {
        let head = request_head(Some(0..u64::MAX)).await;
        assert!(
            head.contains("\r\nrange: bytes=0-\r\n"),
            "the to-the-end sentinel must be sent as an open range, got:\n{head}"
        );
    }

    /// An empty range covers no byte, so there is nothing to ask for. Sending
    /// `bytes=5-4` would be a reversed range, and `bytes=0-18446744073709551614`
    /// a range that no server can satisfy.
    #[tokio::test]
    async fn an_empty_range_sends_no_range_header() {
        for range in [0..0u64, 5..5, u64::MAX..u64::MAX] {
            let head = request_head(Some(range.clone())).await;
            assert!(
                !head.contains("\r\nrange:"),
                "an empty range ({range:?}) must not send a Range header, got:\n{head}"
            );
        }
    }
}
