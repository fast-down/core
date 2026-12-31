//! The default HTTP [`fast_pull::Puller`] for this crate.
//!
//! [`FastDownPuller`] ties together the [`crate::http::HttpPuller`] engine and a
//! `SmartRedirectClient`, adding proxy support, optional
//! multi-interface IP rotation, and file-identity-based resumability. Construct
//! one from [`FastDownPullerOptions`] (typically via [`build_client`] to wire up
//! the underlying reqwest client), then pass it to `fast_pull::download_multi`
//! or `fast_pull::download_single` alongside a `Pusher` such as
//! `fast_pull::StdFilePusher` (requires the `file` feature of `fast-pull`).
//!
//! `FastDownPuller` implements `Puller` only. It does not implement the
//! `Prefetch` trait: resolve `UrlInfo` by calling `Prefetch::prefetch` on the
//! `SmartRedirectClient` that [`build_client`] returns.

use crate::Proxy;
use crate::{
    FileId, ProgressEntry, PullResult, PullStream,
    http::{HttpError, HttpPuller, ReferrerPolicy},
    redact::redacted_url,
    reqwest::{BuildClientError, SmartRedirectClient, is_sensitive_header},
};
use fast_pull::Puller;
use reqwest::{
    ClientBuilder,
    header::{self, ACCEPT_ENCODING, HeaderMap, HeaderValue},
    redirect::Policy,
};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Default `User-Agent` sent by clients built by [`build_client`].
///
/// Some sites (for example Wikimedia) reject requests with no `User-Agent`, so
/// the HTTP clients carry a descriptive product token naming this crate and its
/// version together with the project URL. An explicit `User-Agent` supplied
/// through the configured headers is kept as-is and is never overwritten by
/// this default.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "fast-down/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/fast-down/core)"
);

/// The cookies a client built by [`build_client`] keeps.
///
/// A [`FastDownPuller`] shares one store across every client it builds, so a
/// clone — which rebuilds the client to rotate the local source address — still
/// inherits the session earlier responses established. Cloning the store shares
/// the jar; it never copies the cookies.
///
/// Cookie support is compiled in by the `cookie-store` feature (it enables
/// reqwest's `cookies` feature). Without it no client can retain a cookie, and
/// `enabled` has no effect — the same behaviour the plain `cookie_store` flag
/// always had.
#[derive(Clone, Default)]
pub struct CookieStore {
    #[cfg(feature = "cookie-store")]
    jar: Option<Arc<reqwest::cookie::Jar>>,
}

impl std::fmt::Debug for CookieStore {
    /// Prints whether a jar is in use, never its contents: the cookies in it are
    /// session credentials.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(feature = "cookie-store")]
        let jar = self.jar.as_ref().map(|_| "<cookie jar>");
        #[cfg(not(feature = "cookie-store"))]
        let jar: Option<&str> = None;
        f.debug_struct("CookieStore").field("jar", &jar).finish()
    }
}

impl CookieStore {
    /// A store that keeps cookies only when `enabled`.
    #[cfg(feature = "cookie-store")]
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self {
            jar: if enabled {
                Some(Arc::new(reqwest::cookie::Jar::default()))
            } else {
                None
            },
        }
    }

    /// A store that keeps cookies only when `enabled`.
    ///
    /// Without the `cookie-store` feature no client can retain a cookie, so the
    /// store is always empty and `enabled` has no effect.
    #[cfg(not(feature = "cookie-store"))]
    #[must_use]
    pub const fn new(_enabled: bool) -> Self {
        Self {}
    }

    /// Whether this store keeps cookies at all.
    ///
    /// Always `false` without the `cookie-store` feature.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        #[cfg(feature = "cookie-store")]
        {
            self.jar.is_some()
        }
        #[cfg(not(feature = "cookie-store"))]
        {
            false
        }
    }

    /// Copy `Set-Cookie` response headers into this store's jar.
    ///
    /// `url` is the URL the response came from, so the cookies are stored with
    /// the domain and path the response attributes name. This lets a caller
    /// seed a fresh store from a prefetch response (for example when prefetch
    /// ran with cookies disabled but the final configuration enables them).
    ///
    /// A store created with [`new(false)`](Self::new) ignores the headers, and
    /// without the `cookie-store` feature this is always a no-op.
    #[cfg_attr(not(feature = "cookie-store"), allow(clippy::missing_const_for_fn))]
    pub fn store_response_cookies(&self, url: &Url, headers: &HeaderMap) {
        #[cfg(feature = "cookie-store")]
        if let Some(jar) = &self.jar {
            for value in headers.get_all(header::SET_COOKIE) {
                if let Ok(cookie) = value.to_str() {
                    jar.add_cookie_str(cookie, url);
                }
            }
        }
        #[cfg(not(feature = "cookie-store"))]
        {
            let _ = (url, headers);
        }
    }
}

/// `connect_timeout` bounds one TCP connect; [`Duration::ZERO`] leaves it
/// unbounded.
///
/// # Errors
/// Returns [`BuildClientError`] if the HTTP client cannot be built (TLS backend
/// failure or other `reqwest::ClientBuilder` errors), if a `Proxy::Custom` URL
/// cannot be parsed, has no host, or uses a scheme other than `http`/`https`
/// (or `socks4`/`socks4a`/`socks5`/`socks5h` when the `socks` feature is
/// enabled); a scheme-less proxy string is treated as `http://` as reqwest
/// does, and is validated after that prefix is added, so an unsupported proxy
/// is rejected instead of being silently ignored and connecting directly. It
/// also fails if a singleton header (`Referer`, `Host`) was supplied more than
/// once, or if a request header the
/// download GET cannot carry (`Proxy-Authorization`, `Content-Length`,
/// `Transfer-Encoding`) was supplied. Proxy credentials must be embedded in
/// the `Proxy::Custom` URL (for example `http://user:password@host:port`)
/// rather than passed as a request header; `Proxy-Authorization` is rejected
/// instead of being silently dropped. `Content-Length` and
/// `Transfer-Encoding` are rejected because the download request has no body
/// and replaying them across hops would corrupt framing. Proxy validation
/// errors never include the original URL or its credentials.
///
/// Multi-valued `Cookie` headers are combined with `; ` as RFC 6265 allows;
/// other managed multi-value headers (`Origin`, `Authorization`, sensitive
/// headers) keep every field. A custom `Host` header is managed like the other
/// origin-bound headers: kept on the configured origin and same-origin hops,
/// dropped on cross-origin redirects instead of being replayed to every hop.
#[allow(clippy::too_many_arguments)]
pub fn build_client(
    headers: HeaderMap,
    proxy: Proxy<&str>,
    accept_invalid_certs: bool,
    accept_invalid_hostnames: bool,
    cookie_store: &CookieStore,
    local_addr: Option<std::net::IpAddr>,
    max_redirects: usize,
    connect_timeout: Duration,
) -> Result<SmartRedirectClient, BuildClientError> {
    build_client_inner(
        headers,
        proxy,
        accept_invalid_certs,
        accept_invalid_hostnames,
        cookie_store,
        local_addr,
        max_redirects,
        connect_timeout,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_client_inner(
    mut headers: HeaderMap,
    proxy: Proxy<&str>,
    accept_invalid_certs: bool,
    accept_invalid_hostnames: bool,
    #[allow(unused)] cookie_store: &CookieStore,
    local_addr: Option<std::net::IpAddr>,
    max_redirects: usize,
    connect_timeout: Duration,
    credential_origin: Option<&Url>,
) -> Result<SmartRedirectClient, BuildClientError> {
    // The platform reqwest dependency always carries a TLS backend, so the
    // builder's `danger_accept_invalid_certs` / `danger_accept_invalid_hostnames`
    // controls are available whenever `reqwest` is compiled in.
    // Some sites reject requests that carry no User-Agent (Wikimedia answers
    // 403). Install a descriptive default unless the caller configured one;
    // HeaderMap names are case-insensitive, so `-H User-Agent: ...` (or any
    // casing) is preserved untouched.
    if !headers.contains_key(header::USER_AGENT) {
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static(DEFAULT_USER_AGENT),
        );
    }
    let managed = extract_managed_headers(&mut headers)?;
    // A content coding makes the body bytes something other than the resource's
    // bytes at the offsets `Content-Range` names, and the engine writes those
    // offsets verbatim. This is an invariant rather than a default: a
    // caller-supplied `Accept-Encoding` is overwritten instead of honoured.
    //
    // The client is built without `reqwest`'s decompression features, and they
    // must stay off. With one enabled, `reqwest` decodes a coded response and
    // removes `Content-Encoding` (and `Content-Length`) from the headers, so the
    // response checks below cannot see that the bytes were decoded. There is no
    // per-client switch to refuse them, because those builder methods only exist
    // when the feature is on.
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    let mut client = ClientBuilder::new()
        .default_headers(headers)
        .local_address(local_addr)
        .redirect(Policy::none());
    // `ZERO` means "no bound", the same convention as `PrefetchOptions`.
    // Passing it to reqwest would make every connect time out at once.
    if !connect_timeout.is_zero() {
        client = client.connect_timeout(connect_timeout);
    }
    client = match proxy {
        Proxy::No => client.no_proxy(),
        Proxy::System => client,
        Proxy::Custom(p) => {
            let proxy_url = parse_and_validate_proxy_url(p)?;
            // reqwest's matcher silently ignores a proxy URL with an unknown
            // scheme, which would turn the request into a direct connection.
            // Parsing and validating here rejects that before reqwest sees it.
            let proxy = reqwest::Proxy::all(proxy_url)
                .map_err(|_| BuildClientError::InvalidProxy("proxy URL could not be configured"))?;
            client.proxy(proxy)
        }
    };
    client = client
        .danger_accept_invalid_certs(accept_invalid_certs)
        .danger_accept_invalid_hostnames(accept_invalid_hostnames);
    #[cfg(feature = "cookie-store")]
    if let Some(jar) = &cookie_store.jar {
        // Hand over the puller's jar instead of letting the builder allocate a
        // private one: a rebuild must not lose the cookies the previous client
        // collected.
        client = client.cookie_provider(jar.clone());
    }
    let client = SmartRedirectClient::new(
        client.build()?,
        managed.referer,
        managed.referrer_policy,
        None,
        None,
        None,
        max_redirects,
    )
    .with_credential_headers(managed.origin, managed.authorization, managed.cookie)
    .with_host_header(managed.host)
    .with_sensitive_headers(&managed.sensitive_headers);
    Ok(match credential_origin {
        Some(origin) => client.with_credential_origin(origin),
        None => client,
    })
}

/// Normalize a custom proxy string the way `reqwest` accepts it.
///
/// `reqwest` first parses the string as a URL and, when that yields no host
/// (for example the opaque URL `Url::parse("user:pass@host:port")` makes by
/// reading `user` as a scheme), retries with `http://` prepended. Strings that
/// already name a scheme but have no host (`file:///...`) are rejected instead
/// of being reinterpreted. A missing host or unparseable value is an error
/// whose message is static: it never includes the URL or its credentials.
fn normalize_proxy_url(raw: &str) -> Result<Url, BuildClientError> {
    let url = match Url::parse(raw) {
        Ok(url) if url.host_str().is_some_and(|host| !host.is_empty()) => url,
        Ok(_) if !raw.contains("://") => Url::parse(&format!("http://{raw}"))
            .map_err(|_| BuildClientError::InvalidProxy("proxy URL could not be parsed"))?,
        Ok(_) => return Err(BuildClientError::InvalidProxy("proxy URL has no host")),
        Err(_) if !raw.contains("://") => Url::parse(&format!("http://{raw}"))
            .map_err(|_| BuildClientError::InvalidProxy("proxy URL could not be parsed"))?,
        Err(_) => {
            return Err(BuildClientError::InvalidProxy(
                "proxy URL could not be parsed",
            ));
        }
    };
    if url.host_str().is_none_or(str::is_empty) || url.cannot_be_a_base() {
        return Err(BuildClientError::InvalidProxy("proxy URL has no host"));
    }
    Ok(url)
}

/// Validate a normalized custom proxy URL and return it for `reqwest`.
///
/// Only `http` and `https` are accepted; SOCKS schemes are accepted only when
/// the crate's `socks` feature is compiled in. The scheme is checked here
/// because `reqwest`/`hyper-util` otherwise ignore an unknown proxy scheme and
/// silently connect directly.
fn parse_and_validate_proxy_url(raw: &str) -> Result<Url, BuildClientError> {
    let url = normalize_proxy_url(raw)?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        "socks4" | "socks4a" | "socks5" | "socks5h" => {
            #[cfg(feature = "socks")]
            {
                Ok(url)
            }
            #[cfg(not(feature = "socks"))]
            {
                Err(BuildClientError::MissingFeature(
                    "SOCKS proxy URLs require the `socks` feature",
                ))
            }
        }
        _ => Err(BuildClientError::InvalidProxy(
            "unsupported proxy scheme; use http or https, or SOCKS with the `socks` feature",
        )),
    }
}

/// Headers extracted from the configured defaults so `SmartRedirectClient` can
/// manage them per redirect hop instead of reqwest replaying them on every one.
struct ManagedHeaders {
    referer: Option<HeaderValue>,
    referrer_policy: Option<ReferrerPolicy>,
    origin: HeaderMap,
    authorization: HeaderMap,
    cookie: HeaderMap,
    host: HeaderMap,
    sensitive_headers: HeaderMap,
}

/// Validate and remove the headers that must not stay in reqwest's default
/// headers, returning them for per-hop management.
fn extract_managed_headers(headers: &mut HeaderMap) -> Result<ManagedHeaders, BuildClientError> {
    if headers.contains_key("proxy-authorization") {
        return Err(BuildClientError::UnsupportedHeader(
            "Proxy-Authorization request header is not supported; put proxy credentials in the Proxy::Custom URL (for example http://user:password@host:port)",
        ));
    }
    // A download is a GET with no body. Replaying a caller-supplied framing
    // header across redirects would tell the server to wait for a body that
    // never arrives; refuse it instead of silently forwarding it.
    if headers.contains_key(header::CONTENT_LENGTH) {
        return Err(BuildClientError::UnsupportedHeader(
            "Content-Length request header is not supported; download requests carry no body",
        ));
    }
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return Err(BuildClientError::UnsupportedHeader(
            "Transfer-Encoding request header is not supported; download requests carry no body",
        ));
    }
    let host_values: Vec<HeaderValue> = headers.get_all(header::HOST).iter().cloned().collect();
    headers.remove(header::HOST);
    if host_values.len() > 1 {
        return Err(BuildClientError::DuplicateHeader("host"));
    }
    let mut host = HeaderMap::new();
    if let Some(value) = host_values.into_iter().next() {
        host.insert(header::HOST, value);
    }
    let referer_values: Vec<HeaderValue> = headers.get_all("referer").iter().cloned().collect();
    headers.remove("referer");
    if referer_values.len() > 1 {
        return Err(BuildClientError::DuplicateHeader("referer"));
    }
    let referer = referer_values.into_iter().next();
    let policy_values: Vec<String> = headers
        .get_all("referrer-policy")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::to_string)
        .collect();
    headers.remove("referrer-policy");
    let referrer_policy = if policy_values.is_empty() {
        None
    } else {
        ReferrerPolicy::parse(&policy_values.join(", "))
    };
    // Per RFC 9110 §15.4 item 2.5, resource-specific headers MUST be stripped
    // on redirect. Extract them (preserving every field value) so they can be
    // injected only on same-origin hops.
    let mut origin = HeaderMap::new();
    for value in headers.get_all("origin") {
        origin.append(header::ORIGIN, value.clone());
    }
    headers.remove("origin");
    let mut authorization = HeaderMap::new();
    for value in headers.get_all("authorization") {
        authorization.append(header::AUTHORIZATION, value.clone());
    }
    headers.remove("authorization");
    let mut cookie = HeaderMap::new();
    let cookie_values: Vec<HeaderValue> = headers.get_all("cookie").iter().cloned().collect();
    headers.remove("cookie");
    if !cookie_values.is_empty() {
        // RFC 6265 / HTTP/2: multiple Cookie fields are combined with `; `.
        let mut combined = Vec::new();
        for (index, value) in cookie_values.iter().enumerate() {
            if index > 0 {
                combined.extend_from_slice(b"; ");
            }
            combined.extend_from_slice(value.as_bytes());
        }
        let value = HeaderValue::from_bytes(&combined)
            .map_err(|_| BuildClientError::InvalidHeader("cookie"))?;
        cookie.insert(header::COOKIE, value);
    }
    // Credential-bearing headers that reqwest would otherwise keep in the inner
    // client's default headers and resend on every redirect hop, including
    // cross-origin ones. Extract them so `SmartRedirectClient` can send them
    // only while the chain stays on the initial origin and drop them permanently
    // on the first cross-origin hop.
    let mut sensitive_headers = HeaderMap::new();
    let header_names: Vec<_> = headers.keys().cloned().collect();
    for name in header_names {
        if is_sensitive_header(name.as_str()) {
            for value in headers.get_all(&name) {
                sensitive_headers.append(name.clone(), value.clone());
            }
            headers.remove(&name);
        }
    }
    Ok(ManagedHeaders {
        referer,
        referrer_policy,
        origin,
        authorization,
        cookie,
        host,
        sensitive_headers,
    })
}

/// The default [`Puller`] implementation for the fast-down crate.
///
/// Wraps an [`HttpPuller`] with a [`SmartRedirectClient`], IP rotation,
/// and proxy support. Cloning creates a new HTTP client with an optionally
/// rotated local address for multi-interface setups; the cookie jar (with the
/// `cookie-store` feature) is shared with every client the puller builds, so a
/// clone keeps the session earlier responses established.
pub struct FastDownPuller {
    inner: HttpPuller<SmartRedirectClient>,
    headers: Arc<HeaderMap>,
    proxy: Proxy<Arc<str>>,
    url: Arc<Url>,
    accept_invalid_certs: bool,
    accept_invalid_hostnames: bool,
    cookie_store: CookieStore,
    file_id: FileId,
    available_ips: Arc<[std::net::IpAddr]>,
    turn: Arc<std::sync::atomic::AtomicUsize>,
    max_redirects: usize,
    connect_timeout: Duration,
    /// Origin the configured credentials and initial `Referer` belong to.
    /// `None` binds them to the download URL's own origin on first use, the
    /// historical behaviour; set via [`FastDownPuller::with_credential_origin`].
    credential_origin: Option<Url>,
}
// Field-level docs live on [`FastDownPullerOptions`], the public construction
// surface; the runtime struct mirrors those fields.

/// A request header value rendered for logs.
///
/// Non-sensitive values are printed verbatim so a misconfigured non-credential
/// header stays diagnosable. Sensitive values are masked; `Authorization` keeps
/// its scheme (for example `Bearer <redacted>`) so the authentication type is
/// still visible without exposing the credential. A `Referer` URL keeps its
/// scheme, host, path and query parameter names while its query values are
/// hidden.
fn redacted_header_value(name: &str, value: &HeaderValue) -> String {
    if is_sensitive_header(name) {
        if name.eq_ignore_ascii_case("authorization")
            && let Ok(text) = value.to_str()
            && let Some(index) = text.find(char::is_whitespace)
        {
            let scheme = &text[..index];
            if !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphabetic()) {
                return format!("{scheme} <redacted>");
            }
        }
        return "<redacted>".to_string();
    }
    if name.eq_ignore_ascii_case("referer") {
        return value.to_str().map_or_else(
            |_| "<redacted>".to_string(),
            |text| {
                Url::parse(text).map_or_else(|_| "<redacted>".to_string(), |url| redacted_url(&url))
            },
        );
    }
    value
        .to_str()
        .map_or_else(|_| "<non-utf8>".to_string(), str::to_string)
}

/// A [`HeaderMap`] rendered for logs: every header name, non-sensitive values
/// verbatim, sensitive values masked.
struct RedactedHeaders<'a>(&'a HeaderMap);

impl std::fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (name, value) in self.0 {
            let rendered = redacted_header_value(name.as_str(), value);
            map.entry(&name.as_str(), &rendered);
        }
        map.finish()
    }
}

/// A proxy selection rendered for logs, without the credentials a custom proxy
/// URL may embed.
///
/// A scheme-less value is normalized to `http://` first, matching how `reqwest`
/// interprets it, so `proxyuser:hunter2@127.0.0.1:8080` is rendered as an
/// `http://` proxy without its userinfo. A value that still yields no safe
/// hierarchical URL is printed as `<custom>` rather than echoing any part of it.
fn redacted_proxy<T: std::fmt::Display>(proxy: &Proxy<T>) -> String {
    match proxy {
        Proxy::No => "No".to_string(),
        Proxy::System => "System".to_string(),
        Proxy::Custom(value) => {
            let raw = value.to_string();
            normalize_proxy_url(&raw).map_or_else(
                |_| "<custom>".to_string(),
                |url| {
                    let shown = redacted_url(&url);
                    if shown == "<redacted>" {
                        "<custom>".to_string()
                    } else {
                        shown
                    }
                },
            )
        }
    }
}

impl std::fmt::Debug for FastDownPuller {
    /// Prints header names with non-sensitive values verbatim and sensitive
    /// values masked (`Authorization` keeps its scheme, `Cookie` is
    /// `<redacted>`). Use [`FastDownPuller::headers`] for the full configured
    /// headers. The URL keeps scheme, host, port, path and query parameter
    /// names with values hidden, and a custom proxy is printed without its
    /// userinfo.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FastDownPuller")
            .field("inner", &self.inner)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("proxy", &redacted_proxy(&self.proxy))
            .field("url", &redacted_url(&self.url))
            .field("accept_invalid_certs", &self.accept_invalid_certs)
            .field("accept_invalid_hostnames", &self.accept_invalid_hostnames)
            .field("cookie_store", &self.cookie_store)
            .field("file_id", &self.file_id)
            .field("available_ips", &self.available_ips)
            .field("turn", &self.turn)
            .field("max_redirects", &self.max_redirects)
            .field("connect_timeout", &self.connect_timeout)
            .field(
                "credential_origin",
                &self.credential_origin.as_ref().map(redacted_url),
            )
            .finish()
    }
}

/// Options for constructing a [`FastDownPuller`].
pub struct FastDownPullerOptions<'a> {
    /// The URL to download.
    pub url: Url,
    /// Extra request headers sent on every request.
    pub headers: Arc<HeaderMap>,
    /// Proxy selection (no / system / custom URL).
    pub proxy: Proxy<&'a str>,
    /// Accept invalid TLS certificates.
    ///
    /// The platform `reqwest` dependency always includes a TLS backend in this
    /// build, so the flag is always honoured.
    pub accept_invalid_certs: bool,
    /// Accept invalid TLS hostnames.
    ///
    /// Like [`accept_invalid_certs`](Self::accept_invalid_certs), the flag is
    /// always honoured by the platform TLS backend.
    pub accept_invalid_hostnames: bool,
    /// The cookie store every client this puller builds shares (requires the
    /// `cookie-store` feature).
    ///
    /// Pass the same value to the prefetch client and to the puller so the
    /// session a probe established survives into the download. `CookieStore`'s
    /// `Clone` shares the jar; it never copies the cookies.
    pub cookie_store: CookieStore,
    /// The expected [`FileId`], used to detect a changed resource and resume safely.
    pub file_id: FileId,
    /// Candidate local source IPs for outbound connections; rotated across clones.
    pub available_ips: Arc<[std::net::IpAddr]>,
    /// Maximum number of redirects to follow before failing.
    pub max_redirects: usize,
    /// Bounds one TCP connect (DNS + proxy tunnel + TLS handshake).
    /// [`Duration::ZERO`] leaves the connect unbounded.
    pub connect_timeout: Duration,
}

impl std::fmt::Debug for FastDownPullerOptions<'_> {
    /// Prints header names with non-sensitive values verbatim and sensitive
    /// values masked (`Authorization` keeps its scheme, `Cookie` is
    /// `<redacted>`). The URL keeps query parameter names with values hidden,
    /// and a custom proxy is printed without its query/userinfo.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FastDownPullerOptions")
            .field("url", &redacted_url(&self.url))
            .field("headers", &RedactedHeaders(&self.headers))
            .field("proxy", &redacted_proxy(&self.proxy))
            .field("accept_invalid_certs", &self.accept_invalid_certs)
            .field("accept_invalid_hostnames", &self.accept_invalid_hostnames)
            .field("cookie_store", &self.cookie_store)
            .field("file_id", &self.file_id)
            .field("available_ips", &self.available_ips)
            .field("max_redirects", &self.max_redirects)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl FastDownPuller {
    /// The full configured request headers, including any credentials.
    ///
    /// This is the opt-in escape hatch for callers that need to inspect or
    /// reuse the exact headers; [`Debug`](std::fmt::Debug) masks sensitive
    /// values instead.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// # Errors
    /// Returns [`BuildClientError`] if the underlying HTTP client cannot be
    /// built (invalid proxy, TLS setup failure, etc.).
    pub fn new(option: FastDownPullerOptions<'_>) -> Result<Self, BuildClientError> {
        Self::from_options(option, None)
    }

    /// Like [`new`](Self::new), but pins the configured credentials and initial
    /// `Referer` to `origin`'s origin.
    ///
    /// Use this when the download URL is a cross-origin redirect target (for
    /// example `UrlInfo::final_url` from a prefetch of another URL): the
    /// credentials belong to the upstream URL the caller was configured for,
    /// not to the target. Without a pinned origin the first request URL's
    /// origin is assumed, which would hand credentials to the cross-origin
    /// target.
    ///
    /// # Errors
    /// Returns [`BuildClientError`] if the underlying HTTP client cannot be
    /// built (invalid proxy, TLS setup failure, etc.).
    pub fn new_with_credential_origin(
        option: FastDownPullerOptions<'_>,
        origin: &Url,
    ) -> Result<Self, BuildClientError> {
        Self::from_options(option, Some(origin.clone()))
    }

    fn from_options(
        option: FastDownPullerOptions<'_>,
        credential_origin: Option<Url>,
    ) -> Result<Self, BuildClientError> {
        let turn = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let available_ips = option.available_ips;
        let local_addr = next_local_addr(&available_ips, &turn);
        let client = build_client_inner(
            option.headers.as_ref().clone(),
            option.proxy,
            option.accept_invalid_certs,
            option.accept_invalid_hostnames,
            &option.cookie_store,
            local_addr,
            option.max_redirects,
            option.connect_timeout,
            credential_origin.as_ref(),
        )?;
        let url = Arc::new(option.url);
        Ok(Self {
            inner: HttpPuller::new(url.clone(), client, option.file_id.clone()),
            headers: option.headers,
            proxy: option.proxy.map(Arc::from),
            url,
            accept_invalid_certs: option.accept_invalid_certs,
            accept_invalid_hostnames: option.accept_invalid_hostnames,
            cookie_store: option.cookie_store,
            file_id: option.file_id,
            available_ips,
            turn,
            max_redirects: option.max_redirects,
            connect_timeout: option.connect_timeout,
            credential_origin,
        })
    }

    /// Pin the origin the configured credentials and initial `Referer` belong
    /// to, rebuilding the HTTP client with that origin bound.
    ///
    /// [`new`](Self::new) leaves the origin unset, so credentials are bound to
    /// the download URL's own origin. When the download URL is a cross-origin
    /// redirect target (for example `UrlInfo::final_url` resolved by a prefetch
    /// of the original URL), call this with the original URL so a request to
    /// the target is treated as cross-origin and does not receive the
    /// credentials. The setting is preserved by `Clone`.
    ///
    /// # Errors
    /// Returns [`BuildClientError`] if the underlying HTTP client cannot be
    /// rebuilt (invalid proxy, TLS setup failure, etc.).
    pub fn with_credential_origin(mut self, origin: &Url) -> Result<Self, BuildClientError> {
        let local_addr = next_local_addr(&self.available_ips, &self.turn);
        let client = build_client_inner(
            self.headers.as_ref().clone(),
            self.proxy.as_deref(),
            self.accept_invalid_certs,
            self.accept_invalid_hostnames,
            &self.cookie_store,
            local_addr,
            self.max_redirects,
            self.connect_timeout,
            Some(origin),
        )?;
        self.inner = HttpPuller::new(self.url.clone(), client, self.file_id.clone());
        self.credential_origin = Some(origin.clone());
        Ok(self)
    }
}

/// The next local source address in the rotation, or `None` when the caller
/// configured no addresses.
fn next_local_addr(
    available: &[std::net::IpAddr],
    turn: &std::sync::atomic::AtomicUsize,
) -> Option<std::net::IpAddr> {
    if available.is_empty() {
        return None;
    }
    let index = turn.fetch_add(1, std::sync::atomic::Ordering::AcqRel) % available.len();
    available.get(index).copied()
}

impl Clone for FastDownPuller {
    /// Rebuilds the HTTP client so a retry can leave the previous client and
    /// local source address behind. The cookie store (with the `cookie-store`
    /// feature) is shared with the previous client, so the rebuild keeps the
    /// session earlier responses established. If rebuilding fails, the previous
    /// client is kept: `Clone` cannot report the failure and a download must not
    /// panic.
    fn clone(&self) -> Self {
        let available_ips = self.available_ips.clone();
        let turn = self.turn.clone();
        let local_addr = next_local_addr(&available_ips, &turn);
        Self {
            inner: build_client_inner(
                self.headers.as_ref().clone(),
                self.proxy.as_deref(),
                self.accept_invalid_certs,
                self.accept_invalid_hostnames,
                &self.cookie_store,
                local_addr,
                self.max_redirects,
                self.connect_timeout,
                self.credential_origin.as_ref(),
            )
            .map_or_else(
                |_| self.inner.clone(),
                |client| HttpPuller::new(self.url.clone(), client, self.file_id.clone()),
            ),
            headers: self.headers.clone(),
            proxy: self.proxy.clone(),
            url: self.url.clone(),
            accept_invalid_certs: self.accept_invalid_certs,
            accept_invalid_hostnames: self.accept_invalid_hostnames,
            cookie_store: self.cookie_store.clone(),
            file_id: self.file_id.clone(),
            available_ips,
            turn,
            max_redirects: self.max_redirects,
            connect_timeout: self.connect_timeout,
            credential_origin: self.credential_origin.clone(),
        }
    }
}

impl Puller for FastDownPuller {
    type Error = HttpError<SmartRedirectClient>;
    type Prefetched = <HttpPuller<SmartRedirectClient> as Puller>::Prefetched;
    async fn pull(
        &mut self,
        range: Option<&ProgressEntry>,
        prefetched: Option<Self::Prefetched>,
    ) -> PullResult<impl PullStream<Self::Error>, Self::Error> {
        Puller::pull(&mut self.inner, range, prefetched).await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::http::{HttpClient, HttpRequestBuilder};

    fn make_options(url: Url) -> FastDownPullerOptions<'static> {
        FastDownPullerOptions {
            url,
            headers: Arc::new(HeaderMap::new()),
            proxy: Proxy::No,
            accept_invalid_certs: false,
            accept_invalid_hostnames: false,
            cookie_store: CookieStore::default(),
            file_id: FileId::default(),
            available_ips: Arc::from(Vec::<std::net::IpAddr>::new()),
            max_redirects: 10,
            connect_timeout: Duration::from_secs(10),
        }
    }

    /// Plan A stores the URL in a single `Arc<Url>` shared between the
    /// `FastDownPuller` and its `HttpPuller` inner, and carried across `Clone`.
    /// This asserts that cloning a `FastDownPuller` shares the exact same
    /// `Arc<Url>` (i.e. the URL is stored only once).
    #[test]
    fn test_fast_down_puller_clone_shares_url_arc() {
        let opts = make_options(Url::parse("http://example.com/a.bin").unwrap());
        let puller = FastDownPuller::new(opts).expect("FastDownPuller::new must succeed");
        let cloned = puller.clone();
        assert!(
            Arc::ptr_eq(&puller.url, &cloned.url),
            "clone() must share the same Arc<Url> (URL stored once)"
        );
    }

    /// `clone()` rebuilds the client, but the rebuilt client must be handed the
    /// very same jar: a jar per client is what made `cookie-store` useless on the
    /// download path.
    #[cfg(feature = "cookie-store")]
    #[test]
    fn clone_shares_the_cookie_jar() {
        let mut opts = make_options(Url::parse("http://example.com/a.bin").unwrap());
        opts.cookie_store = CookieStore::new(true);
        let puller = FastDownPuller::new(opts).expect("new must succeed");
        assert!(
            puller.cookie_store.is_enabled(),
            "cookie_store = true must create a jar"
        );
        let cloned = puller.clone();
        let jar = puller
            .cookie_store
            .jar
            .as_ref()
            .expect("the puller must hold a jar");
        let cloned_jar = cloned
            .cookie_store
            .jar
            .as_ref()
            .expect("the clone must hold a jar");
        assert!(
            Arc::ptr_eq(jar, cloned_jar),
            "clone() must share the cookie jar instead of starting a new one"
        );
    }

    /// The first response sets a cookie; a clone (the retry) must send it.
    /// `/b` only answers when the `cookie` header the jar collected is present,
    /// so a clone with a fresh jar cannot pass.
    #[cfg(feature = "cookie-store")]
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn clone_keeps_the_cookies_the_first_response_set() {
        use futures::TryStreamExt;

        let mut server = mockito::Server::new_async().await;
        let sets_cookie = server
            .mock("GET", "/a")
            .with_status(200)
            .with_header("set-cookie", "k=v")
            .with_body("a")
            .expect(1)
            .create_async()
            .await;
        let needs_cookie = server
            .mock("GET", "/b")
            .match_header("cookie", "k=v")
            .with_status(200)
            .with_body("b")
            .expect(1)
            .create_async()
            .await;

        let mut opts = make_options(Url::parse(&format!("{}/a", server.url())).unwrap());
        opts.cookie_store = CookieStore::new(true);
        let mut puller = FastDownPuller::new(opts).expect("new must succeed");
        let mut first = FastDownPuller::pull(&mut puller, None, None)
            .await
            .expect("the request that sets the cookie must succeed");
        while first
            .try_next()
            .await
            .expect("the first body must arrive")
            .is_some()
        {}
        // The stream borrows the puller for as long as it lives.
        drop(first);

        // A retry is a clone: same jar, rebuilt client, next resource.
        puller.url = Arc::new(Url::parse(&format!("{}/b", server.url())).unwrap());
        let mut retry = puller.clone();
        let mut second = FastDownPuller::pull(&mut retry, None, None)
            .await
            .expect("the clone must request /b with the cookie the first response set");
        while second
            .try_next()
            .await
            .expect("the second body must arrive")
            .is_some()
        {}

        needs_cookie.assert_async().await;
        sets_cookie.assert_async().await;
    }

    /// `ZERO` is the documented "no bound". Handing it to reqwest makes every
    /// connect time out before it starts, so a client built that way must still
    /// reach a local server.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn a_zero_connect_timeout_means_no_bound() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/zero")
            .with_status(200)
            .with_header("content-length", "1")
            .with_body("x")
            .create_async()
            .await;
        let client = build_client(
            HeaderMap::new(),
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::ZERO,
        )
        .expect("ZERO is a valid timeout");
        let resp = client
            .get(Url::parse(&format!("{}/zero", server.url())).unwrap(), None)
            .send()
            .await
            .expect("ZERO must not make the connect time out at once");
        assert!(resp.status().is_success());
        mock.assert_async().await;
    }

    /// The headers commonly carry `Authorization` / `Cookie`, a presigned URL
    /// carries its credential in the query, and a custom proxy URL can embed
    /// userinfo; none of the credential values may reach a log line. Header
    /// names and non-sensitive values stay visible for diagnosis, and
    /// `FastDownPuller::headers()` is the opt-in escape hatch for full access.
    #[test]
    fn debug_output_redacts_request_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer hunter2"));
        headers.insert("cookie", HeaderValue::from_static("session=hunter2"));
        headers.insert(
            "referer",
            HeaderValue::from_static("https://example.com/page?token=hunter2"),
        );
        headers.insert("x-request-id", HeaderValue::from_static("visible-123"));
        headers.insert("x-jfrog-art-api", HeaderValue::from_static("jfrog-secret"));
        headers.insert("x-credential", HeaderValue::from_static("cred-secret"));
        headers.insert("x-goog-credential", HeaderValue::from_static("goog-secret"));
        let mut opts = make_options(
            Url::parse("http://user:hunter2@example.com/a.bin?X-Amz-Signature=hunter2").unwrap(),
        );
        opts.headers = Arc::new(headers);
        opts.proxy = Proxy::Custom("http://user:hunter2@127.0.0.1:1080");

        let options = format!("{opts:?}");
        assert!(
            !options.contains("hunter2")
                && !options.contains("jfrog-secret")
                && !options.contains("cred-secret")
                && !options.contains("goog-secret"),
            "options Debug leaked a credential: {options}"
        );
        assert!(options.contains("authorization"), "{options}");
        assert!(options.contains("Bearer <redacted>"), "{options}");
        assert!(options.contains("cookie"), "{options}");
        assert!(
            options.contains("https://example.com/page?token=<redacted>"),
            "a Referer keeps its path and query parameter name while hiding the value: {options}"
        );
        assert!(options.contains("x-request-id"), "{options}");
        assert!(options.contains("visible-123"), "{options}");
        assert!(options.contains("<redacted>"));

        let puller = FastDownPuller::new(opts).expect("new must succeed");
        let puller_debug = format!("{puller:?}");
        assert!(
            !puller_debug.contains("hunter2")
                && !puller_debug.contains("jfrog-secret")
                && !puller_debug.contains("cred-secret")
                && !puller_debug.contains("goog-secret"),
            "puller Debug leaked a credential: {puller_debug}"
        );
        assert!(puller_debug.contains("authorization"), "{puller_debug}");
        assert!(puller_debug.contains("Bearer <redacted>"), "{puller_debug}");
        assert!(puller_debug.contains("cookie"), "{puller_debug}");
        assert!(
            puller_debug.contains("https://example.com/page?token=<redacted>"),
            "Referer query values must be redacted in the puller too: {puller_debug}"
        );
        assert!(puller_debug.contains("x-request-id"), "{puller_debug}");
        assert!(puller_debug.contains("visible-123"), "{puller_debug}");
        assert!(puller_debug.contains("<redacted>"));

        // The explicit accessor returns the full configured headers.
        assert_eq!(
            puller.headers().get("authorization").unwrap(),
            "Bearer hunter2"
        );
        assert_eq!(puller.headers().get("cookie").unwrap(), "session=hunter2");
        assert_eq!(
            puller.headers().get("referer").unwrap(),
            "https://example.com/page?token=hunter2"
        );
        assert_eq!(puller.headers().get("x-request-id").unwrap(), "visible-123");
    }

    /// A scheme-less custom proxy is logged in the `http://` form reqwest gives
    /// it, with userinfo removed; a value that cannot be normalized safely is
    /// replaced by a fixed placeholder instead of echoing its contents.
    #[test]
    fn redacted_proxy_normalizes_schemeless_and_hides_credentials() {
        let shown = redacted_proxy(&Proxy::Custom("proxyuser:hunter2@127.0.0.1:8080"));
        assert_eq!(shown, "http://127.0.0.1:8080/");
        assert!(
            !shown.contains("proxyuser") && !shown.contains("hunter2"),
            "scheme-less proxy leaked credentials: {shown}"
        );

        let explicit = redacted_proxy(&Proxy::Custom(
            "http://user:pass@127.0.0.1:1080/p?token=secret",
        ));
        assert_eq!(explicit, "http://127.0.0.1:1080/p?token=<redacted>");

        for raw in [
            "not a proxy url hunter2",
            "file:///secret/hunter2",
            "http://",
        ] {
            let shown = redacted_proxy(&Proxy::Custom(raw));
            assert_eq!(shown, "<custom>", "unsafe proxy {raw:?} was not hidden");
            assert!(
                !shown.contains("hunter2") && !shown.contains("secret"),
                "proxy placeholder leaked credentials: {shown}"
            );
        }

        // An opaque-looking userinfo string of the `user:pass@host` shape is
        // normalized as `http://` like reqwest does, leaving only the host.
        let opaque = redacted_proxy(&Proxy::Custom("foo:hunter2@host"));
        assert!(
            !opaque.contains("foo:") && !opaque.contains("hunter2"),
            "opaque proxy leaked credentials: {opaque}"
        );
        assert!(opaque.starts_with("http://host"), "{opaque}");
    }

    /// A `Referer` that parses as an opaque URL (no host) must not be echoed in
    /// logs, and a scheme-less custom proxy in the same Debug output must show
    /// only its safe normalized form.
    #[test]
    fn debug_output_hides_opaque_referer_and_schemeless_proxy() {
        let mut headers = HeaderMap::new();
        headers.insert("referer", HeaderValue::from_static("foo:user:hunter2@host"));
        let mut opts = make_options(Url::parse("http://example.com/a.bin").unwrap());
        opts.headers = Arc::new(headers);
        opts.proxy = Proxy::Custom("proxyuser:hunter2@127.0.0.1:8080");

        let shown = format!("{opts:?}");
        assert!(
            !shown.contains("hunter2") && !shown.contains("proxyuser"),
            "options Debug leaked a credential: {shown}"
        );
        assert!(shown.contains("referer"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(
            shown.contains("http://127.0.0.1:8080/"),
            "the scheme-less proxy must be shown as a safe http proxy: {shown}"
        );
    }

    /// Sensitive headers extracted from the default headers must still be sent
    /// while the chain stays on the initial origin; `Proxy-Authorization` is
    /// never sent as an ordinary origin request header.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn build_client_sends_sensitive_headers_same_origin_without_proxy_authorization() {
        let mut server = mockito::Server::new_async().await;
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("key-secret"));
        headers.insert("x-auth-token", HeaderValue::from_static("token-secret"));
        let first = server
            .mock("GET", "/a")
            .match_header("x-api-key", "key-secret")
            .match_header("x-auth-token", "token-secret")
            .match_header("proxy-authorization", mockito::Matcher::Missing)
            .with_status(302)
            .with_header("location", "/b")
            .create_async()
            .await;
        let dst = server
            .mock("GET", "/b")
            .match_header("x-api-key", "key-secret")
            .match_header("x-auth-token", "token-secret")
            .match_header("proxy-authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let url = Url::parse(&format!("{}/a", server.url())).unwrap();
        let resp = client
            .get(url, None)
            .send()
            .await
            .expect("same-origin redirect must keep X-Api-Key/X-Auth-Token");
        assert_eq!(resp.status().as_u16(), 200);
        first.assert_async().await;
        dst.assert_async().await;
    }

    /// The first cross-origin hop drops `X-Api-Key`, `X-Auth-Token`, and other
    /// sensitive default headers permanently; `Proxy-Authorization` is dropped
    /// before the first request too.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn build_client_drops_sensitive_headers_cross_origin() {
        let mut first = mockito::Server::new_async().await;
        let mut second = mockito::Server::new_async().await;
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("key-secret"));
        headers.insert("x-auth-token", HeaderValue::from_static("token-secret"));
        headers.insert("x-custom-secret", HeaderValue::from_static("secret-value"));
        headers.insert("x-jfrog-art-api", HeaderValue::from_static("jfrog-secret"));
        headers.insert("x-credential", HeaderValue::from_static("cred-secret"));
        headers.insert("x-goog-credential", HeaderValue::from_static("goog-secret"));
        let target = format!("{}/b", second.url());
        let first_mock = first
            .mock("GET", "/a")
            .match_header("x-api-key", "key-secret")
            .match_header("x-jfrog-art-api", "jfrog-secret")
            .match_header("x-credential", "cred-secret")
            .match_header("x-goog-credential", "goog-secret")
            .match_header("proxy-authorization", mockito::Matcher::Missing)
            .with_status(302)
            .with_header("location", &target)
            .create_async()
            .await;
        let dst = second
            .mock("GET", "/b")
            .match_header("x-api-key", mockito::Matcher::Missing)
            .match_header("x-auth-token", mockito::Matcher::Missing)
            .match_header("x-custom-secret", mockito::Matcher::Missing)
            .match_header("x-jfrog-art-api", mockito::Matcher::Missing)
            .match_header("x-credential", mockito::Matcher::Missing)
            .match_header("x-goog-credential", mockito::Matcher::Missing)
            .match_header("proxy-authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let url = Url::parse(&format!("{}/a", first.url())).unwrap();
        let resp = client
            .get(url, None)
            .send()
            .await
            .expect("cross-origin redirect must not forward sensitive headers");
        assert_eq!(resp.status().as_u16(), 200);
        first_mock.assert_async().await;
        dst.assert_async().await;
    }

    /// A hop back to the original origin after a cross-origin hop must not
    /// resurrect the sensitive headers: they were dropped for the whole chain.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn build_client_does_not_resurrect_sensitive_headers_after_cross_origin_hop() {
        let mut first = mockito::Server::new_async().await;
        let mut second = mockito::Server::new_async().await;
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("key-secret"));
        let back = format!("{}/c", first.url());
        let outbound = format!("{}/b", second.url());
        let start = first
            .mock("GET", "/a")
            .match_header("x-api-key", "key-secret")
            .with_status(302)
            .with_header("location", &outbound)
            .create_async()
            .await;
        let middle = second
            .mock("GET", "/b")
            .match_header("x-api-key", mockito::Matcher::Missing)
            .with_status(302)
            .with_header("location", &back)
            .create_async()
            .await;
        let end = first
            .mock("GET", "/c")
            .match_header("x-api-key", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let url = Url::parse(&format!("{}/a", first.url())).unwrap();
        let resp = client
            .get(url, None)
            .send()
            .await
            .expect("the chain must complete without resurrecting sensitive headers");
        assert_eq!(resp.status().as_u16(), 200);
        start.assert_async().await;
        middle.assert_async().await;
        end.assert_async().await;
    }

    /// `Proxy-Authorization` is never forwarded as an origin request header;
    /// silently dropping it would make a configured proxy credential appear to
    /// work when it never reaches the proxy, so `build_client` rejects it and
    /// points the caller at the `Proxy::Custom` URL.
    #[test]
    fn build_client_rejects_proxy_authorization_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "proxy-authorization",
            HeaderValue::from_static("Basic proxy-secret"),
        );
        let err = build_client(
            headers,
            Proxy::Custom("http://127.0.0.1:1080"),
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect_err("Proxy-Authorization must not be silently dropped");
        assert!(
            matches!(err, BuildClientError::UnsupportedHeader(_)),
            "expected UnsupportedHeader, got {err:?}"
        );
        let shown = err.to_string();
        assert!(
            shown.contains("Proxy::Custom"),
            "the error must explain where proxy credentials belong: {shown}"
        );
        assert!(
            !shown.contains("proxy-secret"),
            "the error must not echo the credential: {shown}"
        );
    }

    /// Repeated managed headers are not silently truncated: multiple
    /// `Authorization`/`Origin` values survive as repeated fields and multiple
    /// `Cookie` values are combined with `; `.
    #[tokio::test]
    async fn build_client_preserves_multiple_managed_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut chunk = [0u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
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
            String::from_utf8_lossy(&head).to_ascii_lowercase()
        });

        let mut headers = HeaderMap::new();
        headers.append("authorization", HeaderValue::from_static("Bearer one"));
        headers.append("authorization", HeaderValue::from_static("Bearer two"));
        headers.append("cookie", HeaderValue::from_static("a=1"));
        headers.append("cookie", HeaderValue::from_static("b=2"));
        headers.append("origin", HeaderValue::from_static("https://one.example"));
        headers.append("origin", HeaderValue::from_static("https://two.example"));
        headers.append("x-api-key", HeaderValue::from_static("key-one"));
        headers.append("x-api-key", HeaderValue::from_static("key-two"));
        let client = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let resp = client
            .get(Url::parse(&format!("http://{addr}/x")).unwrap(), None)
            .send()
            .await
            .expect("the listener answers");
        drop(resp);
        let head = server.await.unwrap();
        assert!(
            head.contains("authorization: bearer one\r\n")
                && head.contains("authorization: bearer two\r\n"),
            "both Authorization values must be sent: {head}"
        );
        assert!(
            head.contains("cookie: a=1; b=2\r\n"),
            "multiple Cookie fields must be combined with `; `: {head}"
        );
        assert!(
            head.contains("origin: https://one.example\r\n")
                && head.contains("origin: https://two.example\r\n"),
            "both Origin values must be sent: {head}"
        );
        assert!(
            head.contains("x-api-key: key-one\r\n") && head.contains("x-api-key: key-two\r\n"),
            "both sensitive header values must be sent: {head}"
        );
    }

    /// `Referer` is a singleton header; silently keeping only its first value
    /// would drop configuration, so a duplicate is rejected.
    #[test]
    fn build_client_rejects_duplicate_referer() {
        let mut headers = HeaderMap::new();
        headers.append("referer", HeaderValue::from_static("https://a.example/"));
        headers.append("referer", HeaderValue::from_static("https://b.example/"));
        let err = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect_err("duplicate Referer must not be silently truncated");
        assert!(
            matches!(err, BuildClientError::DuplicateHeader("referer")),
            "expected DuplicateHeader(referer), got {err:?}"
        );
    }

    #[test]
    fn build_client_custom_proxy_succeeds() {
        let headers = HeaderMap::new();
        let client = build_client(
            headers,
            Proxy::Custom("http://127.0.0.1:1080"),
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client with a custom proxy must succeed");
        let _ = client;
    }

    /// `reqwest` treats a scheme-less proxy string as an `http://` proxy. That
    /// includes the opaque-looking `user:pass@host:port` form, which must be
    /// accepted after the same normalization (and logged without its userinfo).
    #[test]
    fn build_client_custom_proxy_accepts_schemeless_url_as_http() {
        for raw in ["proxyuser:hunter2@127.0.0.1:1080", "127.0.0.1:1080"] {
            let client = build_client(
                HeaderMap::new(),
                Proxy::Custom(raw),
                false,
                false,
                &CookieStore::new(false),
                None,
                10,
                Duration::from_secs(10),
            )
            .unwrap_or_else(|err| panic!("scheme-less proxy {raw:?} was rejected: {err}"));
            let _ = client;
        }
    }

    /// An unsupported scheme must be refused at construction: reqwest's matcher
    /// would otherwise ignore it and connect directly. A hostless URL is refused
    /// too, and neither error may echo the URL or its embedded credentials.
    #[test]
    fn build_client_rejects_unsupported_or_hostless_proxy_without_leaking() {
        for raw in [
            "ftp://proxyuser:hunter2@127.0.0.1:1080",
            "file:///proxyuser:hunter2@127.0.0.1:1080",
            "file:///tmp/proxy-secret",
            "http://",
            "not a valid proxy url",
        ] {
            let err = build_client(
                HeaderMap::new(),
                Proxy::Custom(raw),
                false,
                false,
                &CookieStore::new(false),
                None,
                10,
                Duration::from_secs(10),
            )
            .expect_err("unsupported or malformed proxy URL must be rejected");
            assert!(
                matches!(err, BuildClientError::InvalidProxy(_)),
                "expected InvalidProxy for {raw:?}, got {err:?}"
            );
            let shown = err.to_string();
            for secret in [
                "hunter2",
                "proxyuser",
                "proxy-secret",
                "127.0.0.1",
                "ftp://",
                "file://",
                "not a valid",
            ] {
                assert!(
                    !shown.contains(secret),
                    "proxy error leaked {secret:?}: {shown}"
                );
            }
        }

        // A hostless URL is diagnosed as such rather than as an unparseable URL.
        let err = build_client(
            HeaderMap::new(),
            Proxy::Custom("file:///tmp/proxy-secret"),
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect_err("a proxy URL without a host must be rejected");
        assert!(err.to_string().contains("host"), "{err}");
    }

    #[cfg(not(feature = "socks"))]
    #[test]
    fn build_client_rejects_socks_proxy_without_socks_feature() {
        for raw in [
            "socks4://127.0.0.1:1080",
            "socks4a://127.0.0.1:1080",
            "socks5://proxyuser:hunter2@127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
        ] {
            let err = build_client(
                HeaderMap::new(),
                Proxy::Custom(raw),
                false,
                false,
                &CookieStore::new(false),
                None,
                10,
                Duration::from_secs(10),
            )
            .expect_err("SOCKS proxy requires the socks feature");
            assert!(
                matches!(err, BuildClientError::MissingFeature(_)),
                "expected MissingFeature for {raw:?}, got {err:?}"
            );
            let shown = err.to_string();
            assert!(shown.to_ascii_lowercase().contains("socks"), "{shown}");
            assert!(
                !shown.contains("hunter2") && !shown.contains("proxyuser"),
                "the error must not echo proxy credentials: {shown}"
            );
        }
    }

    #[cfg(feature = "socks")]
    #[test]
    fn build_client_accepts_socks_proxy_with_socks_feature() {
        for raw in [
            "socks4://127.0.0.1:1080",
            "socks4a://127.0.0.1:1080",
            "socks5://proxyuser:hunter2@127.0.0.1:1080",
            "socks5h://127.0.0.1:1080",
        ] {
            let client = build_client(
                HeaderMap::new(),
                Proxy::Custom(raw),
                false,
                false,
                &CookieStore::new(false),
                None,
                10,
                Duration::from_secs(10),
            )
            .unwrap_or_else(|err| panic!("SOCKS proxy {raw:?} was rejected: {err}"));
            let _ = client;
        }
    }

    #[test]
    fn new_with_available_ips_rotates_local_address() {
        let ips: Vec<std::net::IpAddr> = vec!["127.0.0.1".parse().unwrap()];
        let mut opts = make_options(Url::parse("http://example.com/a.bin").unwrap());
        opts.available_ips = Arc::from(ips);
        let puller = FastDownPuller::new(opts).expect("FastDownPuller::new with ips must succeed");
        let cloned = puller.clone();
        assert!(Arc::ptr_eq(&puller.url, &cloned.url));
    }

    #[test]
    fn clone_with_available_ips_rotates_local_address() {
        let ips: Vec<std::net::IpAddr> = vec!["127.0.0.1".parse().unwrap()];
        let mut opts = make_options(Url::parse("http://example.com/a.bin").unwrap());
        opts.available_ips = Arc::from(ips);
        let puller = FastDownPuller::new(opts).expect("FastDownPuller::new with ips must succeed");
        // Cloning with non-empty available_ips rotates the local address and
        // rebuilds a client via the `map_or_else` success branch.
        let cloned = puller.clone();
        assert!(Arc::ptr_eq(&puller.url, &cloned.url));
    }

    #[test]
    fn build_client_system_proxy_succeeds() {
        let headers = HeaderMap::new();
        let client = build_client(
            headers,
            Proxy::System,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client with the system proxy must succeed");
        let _ = client;
    }

    /// The TLS backend can disable certificate and hostname validation when the
    /// caller opts in explicitly.
    #[test]
    fn build_client_honours_invalid_cert_settings_with_tls() {
        let client = build_client(
            HeaderMap::new(),
            Proxy::No,
            true,
            true,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("the TLS backend can accept invalid certificates and hostnames");
        let _ = client;
    }

    #[tokio::test]
    async fn fast_down_puller_pull_forwards_to_inner() {
        // `pull` now issues the request before returning, so it needs a server that
        // actually answers. Bind an ephemeral port and serve one ranged response.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 206 Partial Content\r\n\
                          Content-Length: 4\r\n\
                          Content-Range: bytes 0-3/4\r\n\
                          Accept-Ranges: bytes\r\n\r\nbody",
                    )
                    .await;
            }
        });
        let opts = make_options(Url::parse(&format!("http://{addr}/a.bin")).unwrap());
        let mut puller = FastDownPuller::new(opts).expect("FastDownPuller::new must succeed");
        // `pull` forwards to the inner `HttpPuller`; a reachable server makes the
        // forwarding observable as an `Ok`. A ranged request matches the 206
        // response the listener sends.
        let range = 0..4u64;
        let stream = FastDownPuller::pull(&mut puller, Some(&range), None).await;
        assert!(stream.is_ok());
    }

    #[test]
    fn clone_falls_back_to_the_existing_client_when_the_rebuild_fails() {
        // `Clone` cannot return an error. A rebuild that fails (here: a proxy
        // edited into an unparseable value) keeps the previous client rather than
        // panicking; the proxy field is still reproduced for the next clone.
        let mut puller = FastDownPuller::new(make_options(
            Url::parse("http://example.com/a.bin").unwrap(),
        ))
        .expect("new must succeed");
        // Inject an invalid custom proxy that makes `build_client` fail on clone.
        puller.proxy = Proxy::Custom(Arc::from("not a valid proxy url"));
        let cloned = puller.clone();
        assert_eq!(
            cloned.proxy, puller.proxy,
            "clone must reproduce the proxy and not panic on a bad one"
        );
    }

    #[test]
    fn next_local_addr_starts_at_the_first_configured_ip() {
        let ips: Vec<std::net::IpAddr> = vec![
            "127.0.0.1".parse().unwrap(),
            "127.0.0.2".parse().unwrap(),
            "127.0.0.3".parse().unwrap(),
        ];
        let turn = std::sync::atomic::AtomicUsize::new(0);
        assert_eq!(next_local_addr(&ips, &turn), Some(ips[0]));
        assert_eq!(next_local_addr(&ips, &turn), Some(ips[1]));
        assert_eq!(next_local_addr(&ips, &turn), Some(ips[2]));
        assert_eq!(next_local_addr(&ips, &turn), Some(ips[0]));
        assert_eq!(next_local_addr(&[], &turn), None);
    }

    #[test]
    fn turn_counter_advances_once_per_client() {
        // `turn` starts at 0, so the first instance uses IP index 0 and every
        // clone advances to the next address. The counter is shared through the
        // `Arc`, so both handles observe the same value.
        let ips: Vec<std::net::IpAddr> = vec![
            "127.0.0.1".parse().unwrap(),
            "127.0.0.2".parse().unwrap(),
            "127.0.0.3".parse().unwrap(),
        ];
        let mut opts = make_options(Url::parse("http://example.com/a.bin").unwrap());
        opts.available_ips = Arc::from(ips);
        let puller = FastDownPuller::new(opts).expect("new with ips must succeed");
        // new() consumed 0 and advanced the counter to 1.
        assert_eq!(puller.turn.load(std::sync::atomic::Ordering::Acquire), 1);
        let cloned = puller.clone();
        // clone() consumed 1 and advanced the counter to 2.
        assert_eq!(cloned.turn.load(std::sync::atomic::Ordering::Acquire), 2);
        assert_eq!(puller.turn.load(std::sync::atomic::Ordering::Acquire), 2);
    }

    /// The engine writes the body at the offsets `Content-Range` names, so a
    /// content coding would corrupt the output. Identity is not a default a
    /// caller may override: a `gzip` request header is replaced.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn store_response_cookies_disabled_store_saves_nothing() {
        let mut server = mockito::Server::new_async().await;
        let url = Url::parse(&format!("{}/set", server.url())).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::SET_COOKIE, HeaderValue::from_static("k=v"));
        let store = CookieStore::new(false);
        store.store_response_cookies(&url, &headers);
        let needs = server
            .mock("GET", "/needs")
            .match_header("cookie", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            HeaderMap::new(),
            Proxy::No,
            false,
            false,
            &store,
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let resp = client
            .get(
                Url::parse(&format!("{}/needs", server.url())).unwrap(),
                None,
            )
            .send()
            .await
            .expect("the request must succeed");
        assert_eq!(resp.status().as_u16(), 200);
        needs.assert_async().await;
    }

    #[cfg(feature = "cookie-store")]
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn store_response_cookies_seeds_an_enabled_store() {
        let mut server = mockito::Server::new_async().await;
        let url = Url::parse(&format!("{}/set", server.url())).unwrap();
        let mut headers = HeaderMap::new();
        headers.append(header::SET_COOKIE, HeaderValue::from_static("a=1; Path=/"));
        headers.append(header::SET_COOKIE, HeaderValue::from_static("b=2; Path=/"));
        let store = CookieStore::new(true);
        store.store_response_cookies(&url, &headers);
        let needs = server
            .mock("GET", "/needs")
            .match_header(
                "cookie",
                mockito::Matcher::Regex(r"^(?:a=1; b=2|b=2; a=1)$".to_string()),
            )
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            HeaderMap::new(),
            Proxy::No,
            false,
            false,
            &store,
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let resp = client
            .get(
                Url::parse(&format!("{}/needs", server.url())).unwrap(),
                None,
            )
            .send()
            .await
            .expect("the request must succeed");
        assert_eq!(resp.status().as_u16(), 200);
        needs.assert_async().await;
    }

    /// A custom `Host` is kept on same-origin redirects and is not replayed to
    /// a cross-origin target (where the target's own host must be used).
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn build_client_manages_host_header_per_origin() {
        // Same-origin: both hops keep the configured Host.
        let mut same = mockito::Server::new_async().await;
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("custom.example"));
        let same_first = same
            .mock("GET", "/a")
            .match_header("host", "custom.example")
            .with_status(302)
            .with_header("location", "/b")
            .create_async()
            .await;
        let same_dst = same
            .mock("GET", "/b")
            .match_header("host", "custom.example")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            headers.clone(),
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let resp = client
            .get(Url::parse(&format!("{}/a", same.url())).unwrap(), None)
            .send()
            .await
            .expect("same-origin redirect must succeed");
        assert_eq!(resp.status().as_u16(), 200);
        same_first.assert_async().await;
        same_dst.assert_async().await;

        // Cross-origin: the first hop gets the configured Host, the target gets
        // its own host instead of the old one.
        let mut first = mockito::Server::new_async().await;
        let mut second = mockito::Server::new_async().await;
        let target_url = Url::parse(&format!("{}/b", second.url())).unwrap();
        let target_host = target_url
            .host_str()
            .map(|host| {
                target_url
                    .port()
                    .map_or_else(|| host.to_string(), |port| format!("{host}:{port}"))
            })
            .expect("the mock server URL has a host");
        let target = format!("{}/b", second.url());
        let first_mock = first
            .mock("GET", "/a")
            .match_header("host", "custom.example")
            .with_status(302)
            .with_header("location", &target)
            .create_async()
            .await;
        let dst = second
            .mock("GET", "/b")
            .match_header("host", target_host.as_str())
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let client = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::from_secs(10),
        )
        .expect("build_client must succeed");
        let resp = client
            .get(Url::parse(&format!("{}/a", first.url())).unwrap(), None)
            .send()
            .await
            .expect("cross-origin redirect must use the target host");
        assert_eq!(resp.status().as_u16(), 200);
        first_mock.assert_async().await;
        dst.assert_async().await;
    }

    #[test]
    fn build_client_rejects_body_framing_headers() {
        for name in ["content-length", "transfer-encoding"] {
            let mut headers = HeaderMap::new();
            headers.insert(name, HeaderValue::from_static("10"));
            let err = build_client(
                headers,
                Proxy::No,
                false,
                false,
                &CookieStore::new(false),
                None,
                10,
                Duration::from_secs(10),
            )
            .expect_err("a framing header must be refused for a bodyless GET");
            assert!(
                matches!(err, BuildClientError::UnsupportedHeader(_)),
                "expected UnsupportedHeader for {name}, got {err:?}"
            );
        }
    }

    /// A puller whose URL is a cross-origin redirect target must not send the
    /// configured credentials when the credential origin names the original
    /// source origin; it must send them when the URL is same-origin. `Clone`
    /// preserves the pinned origin.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn fast_down_puller_with_credential_origin_guards_cross_origin() {
        fn secret_headers() -> Arc<HeaderMap> {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
            headers.insert("x-api-key", HeaderValue::from_static("key-secret"));
            Arc::new(headers)
        }

        // Cross-origin: URL is the target server, credentials belong to another
        // origin, so no sensitive header is sent. The clone keeps the origin.
        let mut target = mockito::Server::new_async().await;
        let target_dst = target
            .mock("GET", "/final")
            .match_header("authorization", mockito::Matcher::Missing)
            .match_header("x-api-key", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .expect(2)
            .create_async()
            .await;
        let mut opts = make_options(Url::parse(&format!("{}/final", target.url())).unwrap());
        opts.headers = secret_headers();
        let origin = Url::parse("https://original.example/start").unwrap();
        let puller = FastDownPuller::new_with_credential_origin(opts, &origin)
            .expect("new_with_credential_origin must succeed");
        let cloned = puller.clone();
        for mut puller in [puller, cloned] {
            let stream = FastDownPuller::pull(&mut puller, None, None)
                .await
                .expect("cross-origin pull must skip sensitive headers");
            drop(stream);
        }
        target_dst.assert_async().await;

        // Same-origin: credential origin is the target's own origin, so the
        // headers are sent (also after a chainable `with_credential_origin`).
        let mut same = mockito::Server::new_async().await;
        let same_dst = same
            .mock("GET", "/final")
            .match_header("authorization", "Bearer secret")
            .match_header("x-api-key", "key-secret")
            .with_status(200)
            .with_header("content-length", "2")
            .with_body("ok")
            .create_async()
            .await;
        let same_origin = Url::parse(&format!("{}/start", same.url())).unwrap();
        let mut opts = make_options(Url::parse(&format!("{}/final", same.url())).unwrap());
        opts.headers = secret_headers();
        let mut puller = FastDownPuller::new(opts)
            .expect("new must succeed")
            .with_credential_origin(&same_origin)
            .expect("with_credential_origin must succeed");
        let stream = FastDownPuller::pull(&mut puller, None, None)
            .await
            .expect("same-origin pull must send sensitive headers");
        drop(stream);
        same_dst.assert_async().await;
    }

    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn build_client_sends_default_user_agent() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/user-agent")
            .match_header("user-agent", DEFAULT_USER_AGENT)
            .with_status(200)
            .with_header("content-length", "1")
            .with_body("x")
            .create_async()
            .await;
        let client = build_client(
            HeaderMap::new(),
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::ZERO,
        )
        .expect("client must build");
        let resp = client
            .get(
                Url::parse(&format!("{}/user-agent", server.url())).unwrap(),
                None,
            )
            .send()
            .await
            .expect("the request must succeed");
        assert!(resp.status().is_success());
        mock.assert_async().await;
    }

    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn explicit_user_agent_overrides_default() {
        let explicit = "custom-agent/1.0 (+https://example.com/bot)";
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/user-agent")
            .match_header("user-agent", explicit)
            .with_status(200)
            .with_header("content-length", "1")
            .with_body("x")
            .create_async()
            .await;
        let mut headers = HeaderMap::new();
        // Lower-case spelling proves the override is matched case-insensitively
        // and the default does not replace or duplicate it.
        headers.insert("user-agent", HeaderValue::from_static(explicit));
        let client = build_client(
            headers,
            Proxy::No,
            false,
            false,
            &CookieStore::new(false),
            None,
            10,
            Duration::ZERO,
        )
        .expect("client must build");
        let resp = client
            .get(
                Url::parse(&format!("{}/user-agent", server.url())).unwrap(),
                None,
            )
            .send()
            .await
            .expect("the request must succeed");
        assert!(resp.status().is_success());
        mock.assert_async().await;
    }

    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn build_client_forces_the_identity_encoding() {
        use futures::TryStreamExt;

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/identity")
            .match_header("accept-encoding", "identity")
            .with_status(200)
            .with_body("x")
            .create_async()
            .await;

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let mut opts = make_options(Url::parse(&format!("{}/identity", server.url())).unwrap());
        opts.headers = Arc::new(headers);
        let mut puller = FastDownPuller::new(opts).expect("new must succeed");
        let mut stream = FastDownPuller::pull(&mut puller, None, None)
            .await
            .expect("the request must succeed");
        while stream
            .try_next()
            .await
            .expect("the body must arrive")
            .is_some()
        {}
        drop(stream);

        mock.assert_async().await;
    }

    /// A ranged request lands in the same byte space as the whole-file one, so
    /// it asks for identity as well.
    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn ranged_requests_also_ask_for_identity() {
        use futures::TryStreamExt;

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/range")
            .match_header("accept-encoding", "identity")
            .match_header("range", "bytes=0-0")
            .with_status(206)
            .with_header("content-range", "bytes 0-0/1")
            .with_header("content-length", "1")
            .with_body("x")
            .create_async()
            .await;

        let opts = make_options(Url::parse(&format!("{}/range", server.url())).unwrap());
        let mut puller = FastDownPuller::new(opts).expect("new must succeed");
        let range = 0..1u64;
        let mut stream = FastDownPuller::pull(&mut puller, Some(&range), None)
            .await
            .expect("the request must succeed");
        while stream
            .try_next()
            .await
            .expect("the body must arrive")
            .is_some()
        {}
        drop(stream);

        mock.assert_async().await;
    }
}
