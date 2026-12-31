use crate::{Config, Event, PlanError, Tx, utils::build_header};
use fast_down::{
    UrlInfo,
    fast_puller::{CookieStore, build_client},
    http::{HttpError, Prefetch, PrefetchOptions},
    reqwest::{ReqwestResponseError, Response, SmartRedirectClient},
};
use std::time::Duration;
use url::Url;

/// Longest wait a single retry may take when the server sends `Retry-After`.
///
/// `Retry-After` is untrusted input, and nothing can interrupt
/// [`prefetch`] once it is awaiting: [`State::build`](crate::State::build) is
/// only ever stopped by dropping its future, and the queue holds the slot for
/// the whole build. A server answering `503 + Retry-After: 3600` would park the
/// build — and that slot — for an hour. The header is therefore honoured up to
/// this ceiling and no further, and it only extends — never shortens — the
/// configured [`Config::retry_gap`], the caller's own knob. The retry budget is
/// [`Config::retry_times`](crate::Config::retry_times), so a cap on the wait
/// only makes the next attempt come sooner.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

/// How long to wait before the next metadata attempt.
///
/// A server-provided `Retry-After` is clamped to [`MAX_RETRY_WAIT`] and may only
/// lengthen the wait: it never shortens [`Config::retry_gap`], the caller's own
/// knob, which is therefore also the lower bound when the server sends
/// `Retry-After: 0`.
#[must_use]
fn retry_wait(retry_after: Option<Duration>, gap: Duration) -> Duration {
    retry_after.map_or(gap, |server| server.min(MAX_RETRY_WAIT).max(gap))
}

/// Whether a metadata failure is a deterministic client error that retrying
/// cannot fix: any 4xx status except `408 Request Timeout` and `429 Too Many
/// Requests`, which are transient and keep the configured retry budget (and
/// `Retry-After`, when sent).
#[must_use]
const fn is_permanent_status(status: u16) -> bool {
    matches!(status, 400..=499) && !matches!(status, 408 | 429)
}

/// Whether an error from one prefetch attempt should fail the build without
/// retrying. Transport failures, timeouts, 5xx and the retryable 4xx statuses
/// keep the existing retry policy.
#[must_use]
fn is_permanent_prefetch_failure(error: &HttpError<SmartRedirectClient>) -> bool {
    match error {
        HttpError::Request(ReqwestResponseError::StatusCode(resp)) => {
            is_permanent_status(resp.status())
        }
        _ => false,
    }
}

/// Choose the local address for prefetch attempt `attempt` (0-based).
///
/// Retries rotate through `config.local_address` instead of always binding the
/// first address, so a failing interface gets another one on the next attempt.
#[must_use]
const fn local_address_for_attempt(
    addresses: &[std::net::IpAddr],
    attempt: usize,
) -> Option<std::net::IpAddr> {
    if addresses.is_empty() {
        None
    } else {
        Some(addresses[attempt % addresses.len()])
    }
}

/// Resolve the remote file's metadata, retrying up to
/// [`Config::retry_times`](crate::Config::retry_times).
///
/// On success emits [`Event::Prefetch`] and hands back the [`UrlInfo`] together
/// with the open [`Response`], which the download pipeline reuses to seed the
/// first range request instead of paying for another round-trip.
///
/// `cookie_store` is the same store the download builds its clients from, so a
/// session this probe establishes survives into the run instead of dying with
/// the probe client.
///
/// # Errors
///
/// Retries that still have an attempt left are reported as
/// [`Event::PrefetchError`]; the attempt that exhausts the budget is returned
/// as [`PlanError::Prefetch`] instead, because the error cannot be cloned into
/// both places. A deterministic 4xx response (any 4xx except `408` and `429`)
/// is not retried at all and is returned as [`PlanError::Prefetch`] on the
/// first attempt. A client that cannot be built at all is returned as
/// [`PlanError::BuildClient`] without emitting an event.
///
/// A metadata request that outlives its own timeout is reported exactly like a
/// transport failure: [`HttpError::Timeout`](fast_down::http::HttpError::Timeout)
/// counts as one failed attempt, so the retry budget is what bounds a server that
/// accepts the connection and then never answers.
///
/// Configured headers that cannot be turned into request headers are reported as
/// [`Event::InvalidHeader`] before the first attempt: the probe is where a
/// mistyped `Authorization` first goes missing, and waiting for the pipeline to
/// report it would leave the caller with an unexplained 401/403.
#[allow(clippy::result_large_err)]
pub async fn prefetch(
    url: &Url,
    config: &Config,
    cookie_store: &CookieStore,
    tx: &Tx,
) -> Result<(UrlInfo, Response), PlanError> {
    let (headers, invalid) = build_header(&config.headers);
    // The probe is the first request a run sends. A header rejected here is
    // silently absent from every attempt, so report it now instead of leaving
    // the caller with an unexplained 401/403 from a mistyped `Authorization`.
    // This reports names from the prefetch configuration (which, for a pinned
    // `.fd`, already includes recorded headers); the pipeline builds from the
    // fully merged run configuration and must deduplicate against the names
    // already reported here instead of emitting them a second time.
    for name in invalid {
        let _ = tx.send(Event::InvalidHeader(name));
    }
    let mut retry_count = 0;
    let mut attempt = 0usize;
    let options = PrefetchOptions::new(
        config.probe_timeout,
        config.prefetch_timeout,
        config.probe_attempts,
        config.probe_gap,
    );
    loop {
        let client = build_client(
            headers.clone(),
            config.proxy.as_deref(),
            config.accept_invalid_certs,
            config.accept_invalid_hostnames,
            cookie_store,
            local_address_for_attempt(&config.local_address, attempt),
            config.max_redirects,
            config.connect_timeout,
        )
        .map_err(PlanError::BuildClient)?;
        match client.prefetch(url.clone(), options).await {
            Ok(t) => {
                let _ = tx.send(Event::Prefetch(t.0.clone()));
                break Ok(t);
            }
            Err((e, t)) => {
                // A permanent 4xx (403, 404, 405, 410, 451, …) says retrying
                // the same request cannot succeed: fail fast without spending
                // the retry budget. 408/429 remain retryable, as do transport
                // failures, timeouts and 5xx responses.
                if is_permanent_prefetch_failure(&e) {
                    return Err(PlanError::Prefetch(e));
                }
                retry_count += 1;
                attempt += 1;
                if retry_count >= config.retry_times {
                    return Err(PlanError::Prefetch(e));
                }
                let _ = tx.send(Event::PrefetchError(e));
                tokio::time::sleep(retry_wait(t, config.retry_gap)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::create_channel;
    use std::time::Duration;

    use bytes::Bytes;
    use fast_down::{Proxy, http::HttpError, reqwest::ReqwestResponseError};
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::header::{
        ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, RANGE,
        RETRY_AFTER,
    };
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn prefetch_gives_up_after_retries_on_transport_error() {
        // Exercises the Err branch of prefetch on a *transport* failure: a server
        // that accepts the connection and then drops it mid-response must make
        // `prefetch` emit `Event::PrefetchError` for every attempt that still has
        // a retry left, then return the final failure instead of emitting it. A
        // local accept-then-drop server is used instead of a refused/unreachable
        // address because a refused loopback connect costs ~2s per attempt on
        // some platforms, while this reproduces the same `Request` error in ~1ms.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                // Drop the socket without ever sending a response.
                drop(stream);
            }
        });
        let url = Url::parse(&format!("http://{addr}/never")).unwrap();
        let config = Config {
            // Bind to the local listener directly: the host's system proxy (if
            // any) must not intercept loopback traffic, or this would see a
            // proxy-generated error instead of the dropped connection.
            proxy: Proxy::No,
            retry_times: 2,
            retry_gap: Duration::ZERO,
            ..Default::default()
        };
        let (tx, rx) = create_channel();
        let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;
        match result {
            Err(PlanError::Prefetch(HttpError::Request(ReqwestResponseError::Request(_)))) => {}
            other => panic!(
                "a dropped connection must surface as a transport error after the \
                 retries are exhausted, got {other:?}"
            ),
        }
        drop(tx);
        let mut errors = 0;
        while let Ok(e) = rx.recv().await {
            if matches!(e, Event::PrefetchError(_)) {
                errors += 1;
            }
        }
        assert_eq!(
            errors, 1,
            "2 attempts means 1 retryable failure is reported as an event and 1 is returned"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn prefetch_succeeds_against_local_server() {
        // Exercises the Ok branch of `prefetch`: a server
        // that answers a normal GET with 200 + content-length/etag/last-modified and
        // a Range probe with 206 + content-range must make `prefetch` resolve to
        // `Some((UrlInfo, _))`, populate the UrlInfo correctly, and emit
        // `Event::Prefetch`. The existing test only covers the failure path.
        let body: Arc<Vec<u8>> = Arc::new(vec![0xABu8; 1024]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let stream = stream;
                let body = body.clone();
                let io = TokioIo::new(stream);
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let body = body.clone();
                        async move {
                            let total = body.len();
                            let is_range = req.headers().contains_key(RANGE);
                            let body_bytes: Bytes = if is_range {
                                Bytes::from(vec![0xABu8])
                            } else {
                                Bytes::from(body.to_vec())
                            };
                            let builder = Response::builder()
                                .status(if is_range {
                                    StatusCode::PARTIAL_CONTENT
                                } else {
                                    StatusCode::OK
                                })
                                .header(
                                    CONTENT_LENGTH,
                                    if is_range {
                                        "1".to_string()
                                    } else {
                                        total.to_string()
                                    },
                                )
                                .header(ACCEPT_RANGES, "bytes")
                                .header(ETAG, "etag-test")
                                .header(LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                                .header(CONTENT_TYPE, "application/octet-stream");
                            let builder = if is_range {
                                builder.header(CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            } else {
                                builder
                            };
                            let resp = builder.body(Full::new(body_bytes)).unwrap();
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, service).await;
                });
            }
        });

        let url = Url::parse(&format!("http://{addr}/file.bin")).unwrap();
        let config = Config {
            // Talk to the local listener directly; a host system proxy must not
            // sit between the client and a loopback test server.
            proxy: Proxy::No,
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;

        assert!(
            result.is_ok(),
            "prefetch must succeed against a well-behaved server"
        );
        let (info, _resp) = result.unwrap();
        assert_eq!(info.size, 1024, "size must come from content-length");
        assert_eq!(
            info.file_id.etag.as_deref(),
            Some("etag-test"),
            "etag must be read from the response"
        );
        assert_eq!(
            info.range_probe,
            fast_down::RangeProbe::Supported,
            "a 206 content-range response must advertise range support"
        );
        assert!(
            info.fast_download,
            "size > 0 with range support must enable fast_download"
        );

        drop(tx);
        let mut saw_prefetch = false;
        while let Ok(e) = rx.recv().await {
            if matches!(e, Event::Prefetch(_)) {
                saw_prefetch = true;
            }
        }
        assert!(
            saw_prefetch,
            "prefetch must emit Event::Prefetch on the success path"
        );
    }

    /// A server that rejects every request with `status` (and optionally the
    /// given `Retry-After`), counting how many requests it served.
    async fn status_server(
        status: StatusCode,
        retry_after: Option<&'static str>,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let served = hits.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let hits = served.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |_req: Request<Incoming>| {
                        let hits = hits.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let mut builder = Response::builder().status(status);
                            if let Some(retry_after) = retry_after {
                                builder = builder.header(RETRY_AFTER, retry_after);
                            }
                            Ok::<_, Infallible>(builder.body(Full::new(Bytes::new())).unwrap())
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        (addr, hits)
    }

    /// A server that rejects every request with `503` and the given
    /// `Retry-After`, counting how many requests it served.
    async fn retry_after_server(
        retry_after: &'static str,
    ) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        status_server(StatusCode::SERVICE_UNAVAILABLE, Some(retry_after)).await
    }

    /// A header the run cannot send must be reported on the first request: the
    /// probe goes out before the download pipeline exists, so a mistyped
    /// `Authorization` there would otherwise only show up as a bare 401/403.
    #[tokio::test]
    async fn a_rejected_header_is_reported_before_the_first_attempt() {
        let (addr, _hits) = retry_after_server("0").await;
        let url = Url::parse(&format!("http://{addr}/file.bin")).unwrap();
        let mut headers = std::collections::HashMap::new();
        headers.insert("Invalid Name".to_string(), "x".to_string());
        headers.insert("X-Ok".to_string(), "y".to_string());
        let config = Config {
            proxy: Proxy::No,
            retry_times: 1,
            retry_gap: Duration::ZERO,
            headers: headers.into(),
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let _ = prefetch(&url, &config, &CookieStore::default(), &tx).await;
        drop(tx);

        let mut reported = Vec::new();
        while let Ok(event) = rx.recv().await {
            if let Event::InvalidHeader(name) = event {
                reported.push(name);
            }
        }
        assert_eq!(
            reported,
            ["Invalid Name"],
            "only the rejected header is reported, and it is reported before \
             the attempt that it would have been missing from"
        );
    }

    /// `Proxy-Authorization` is a header the download client cannot send. It
    /// must be reported as `InvalidHeader` and omitted consistently, including
    /// from a recorded `.fd` merged into the download configuration, instead of
    /// failing later with `BuildClientError::UnsupportedHeader`.
    #[tokio::test]
    async fn a_proxy_authorization_header_is_reported_as_invalid_and_omitted() {
        let (addr, hits) = retry_after_server("0").await;
        let url = Url::parse(&format!("http://{addr}/file.bin")).unwrap();
        let mut headers = std::collections::HashMap::new();
        headers.insert(
            "Proxy-Authorization".to_string(),
            "Basic proxy-secret".to_string(),
        );
        let config = Config {
            proxy: Proxy::No,
            retry_times: 1,
            retry_gap: Duration::ZERO,
            headers: headers.into(),
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;
        drop(tx);

        assert!(
            matches!(
                result,
                Err(PlanError::Prefetch(HttpError::Request(
                    ReqwestResponseError::StatusCode(_)
                )))
            ),
            "the probe must still reach the server instead of failing client \
             construction, got {result:?}"
        );
        assert!(
            hits.load(Ordering::SeqCst) >= 1,
            "the request must have been attempted without the unsupported header"
        );
        let mut reported = Vec::new();
        while let Ok(event) = rx.recv().await {
            if let Event::InvalidHeader(name) = event {
                reported.push(name);
            }
        }
        assert_eq!(reported, ["Proxy-Authorization"]);
    }

    #[test]
    fn permanent_4xx_statuses_are_classified() {
        for status in [400u16, 401, 403, 404, 405, 406, 409, 410, 413, 451] {
            assert!(
                is_permanent_status(status),
                "HTTP {status} is a deterministic client error and must not be retried"
            );
        }
        for status in [408u16, 429, 500, 502, 503, 504] {
            assert!(
                !is_permanent_status(status),
                "HTTP {status} is transient and must keep the retry policy"
            );
        }
    }

    /// A deterministic 4xx prefetch failure must fail on the first attempt
    /// without consuming the retry budget or emitting a retryable error event.
    #[tokio::test]
    async fn permanent_4xx_prefetch_failure_is_not_retried() {
        let (addr, hits) = status_server(StatusCode::NOT_FOUND, None).await;
        let url = Url::parse(&format!("http://{addr}/missing")).unwrap();
        let config = Config {
            proxy: Proxy::No,
            retry_times: 5,
            retry_gap: Duration::from_millis(10),
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;
        drop(tx);

        match result {
            Err(PlanError::Prefetch(HttpError::Request(ReqwestResponseError::StatusCode(
                resp,
            )))) => assert_eq!(resp.status(), 404),
            other => panic!("expected the 404 status to be returned, got {other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "a 404 must not be retried");
        let mut retry_events = 0;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::PrefetchError(_)) {
                retry_events += 1;
            }
        }
        assert_eq!(
            retry_events, 0,
            "a permanent failure must not be reported as a retryable attempt"
        );
    }

    /// `408` and `429` are transient and keep the configured retry budget,
    /// honouring `Retry-After` through the same wait path as `503`.
    #[tokio::test]
    async fn retryable_4xx_statuses_are_retried() {
        for status in [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS] {
            let (addr, hits) = status_server(status, Some("0")).await;
            let url = Url::parse(&format!("http://{addr}/busy")).unwrap();
            let config = Config {
                proxy: Proxy::No,
                retry_times: 2,
                retry_gap: Duration::ZERO,
                ..Config::default()
            };
            let (tx, rx) = create_channel();
            let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;
            drop(tx);

            match result {
                Err(PlanError::Prefetch(HttpError::Request(ReqwestResponseError::StatusCode(
                    resp,
                )))) => assert_eq!(resp.status(), status.as_u16()),
                other => panic!("expected HTTP {status} to be returned, got {other:?}"),
            }
            assert!(
                hits.load(Ordering::SeqCst) >= 2,
                "HTTP {status} must be retried at least once"
            );
            let mut errors = 0;
            while let Ok(event) = rx.recv().await {
                if matches!(event, Event::PrefetchError(_)) {
                    errors += 1;
                }
            }
            assert_eq!(
                errors, 1,
                "HTTP {status}: only the retryable attempt is reported as an event"
            );
        }
    }

    #[test]
    fn local_address_rotates_across_prefetch_attempts() {
        use std::net::{IpAddr, Ipv4Addr};

        let a = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let b = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
        let list = [a, b];
        assert_eq!(local_address_for_attempt(&[], 0), None);
        assert_eq!(local_address_for_attempt(&list, 0), Some(a));
        assert_eq!(local_address_for_attempt(&list, 1), Some(b));
        assert_eq!(local_address_for_attempt(&list, 2), Some(a));
        assert_eq!(local_address_for_attempt(&list, 3), Some(b));
    }

    #[test]
    fn retry_wait_caps_the_server_header() {
        // `Retry-After` is untrusted and the attempt it delays cannot be
        // interrupted, so an hour-long header must not be slept verbatim.
        assert_eq!(
            retry_wait(Some(Duration::from_secs(3600)), Duration::from_millis(500)),
            MAX_RETRY_WAIT,
            "a hostile Retry-After must be clamped to the documented ceiling"
        );
        assert_eq!(
            retry_wait(Some(Duration::from_secs(5)), Duration::from_millis(500)),
            Duration::from_secs(5),
            "a Retry-After below the ceiling is still honoured as sent"
        );
        assert_eq!(
            retry_wait(None, Duration::from_millis(500)),
            Duration::from_millis(500),
            "without the header the configured gap is used as configured"
        );
        assert_eq!(
            retry_wait(Some(Duration::ZERO), Duration::from_millis(500)),
            Duration::from_millis(500),
            "Retry-After: 0 must not shorten the configured gap"
        );
        assert_eq!(
            retry_wait(Some(Duration::from_millis(100)), Duration::from_millis(500)),
            Duration::from_millis(500),
            "a server value below the configured gap cannot shorten it"
        );
        assert_eq!(
            retry_wait(Some(Duration::from_secs(3600)), Duration::from_secs(90)),
            Duration::from_secs(90),
            "the ceiling applies to the server value, not the caller's own gap"
        );
    }

    #[tokio::test]
    async fn a_zero_retry_after_still_waits_the_configured_gap() {
        // A 503 with `Retry-After: 0` must not turn the retry into a hot loop:
        // the configured `retry_gap` is the lower bound.
        let (addr, hits) = retry_after_server("0").await;
        let url = Url::parse(&format!("http://{addr}/blocked")).unwrap();
        let config = Config {
            proxy: Proxy::No,
            retry_times: 2,
            retry_gap: Duration::from_millis(100),
            ..Config::default()
        };
        let (tx, _rx) = create_channel();
        let started = tokio::time::Instant::now();
        let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;
        let waited = started.elapsed();
        assert!(result.is_err(), "the server always answers 503");
        assert!(
            hits.load(Ordering::SeqCst) >= 2,
            "the retry must reach the server: {} requests",
            hits.load(Ordering::SeqCst)
        );
        assert!(
            waited >= Duration::from_millis(70),
            "Retry-After: 0 must not clear the configured retry_gap, waited {waited:?}"
        );
    }

    #[tokio::test]
    async fn a_retry_after_is_honoured_without_parking_the_build() {
        // A `Retry-After` delays the build and the wait cannot be interrupted,
        // so it must be honoured but bounded. The header is small here so the
        // test runs in real time; the ceiling is pinned by
        // `retry_wait_caps_the_server_header`.
        let (addr, hits) = retry_after_server("1").await;
        let url = Url::parse(&format!("http://{addr}/blocked")).unwrap();
        let config = Config {
            proxy: Proxy::No,
            retry_times: 2,
            retry_gap: Duration::ZERO,
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let started = tokio::time::Instant::now();
        let result = prefetch(&url, &config, &CookieStore::default(), &tx).await;
        let waited = started.elapsed();
        drop(tx);

        let mut errors = 0;
        while let Ok(e) = rx.recv().await {
            if matches!(e, Event::PrefetchError(_)) {
                errors += 1;
            }
        }
        assert_eq!(errors, 1, "the retryable attempt must be reported");
        assert!(
            hits.load(Ordering::SeqCst) >= 2,
            "the retry must reach the server: {} requests",
            hits.load(Ordering::SeqCst)
        );
        match result {
            Err(PlanError::Prefetch(HttpError::Request(ReqwestResponseError::StatusCode(
                resp,
            )))) => assert_eq!(
                resp.status(),
                503,
                "every attempt must have been answered by the server, not cut \
                 short locally"
            ),
            other => panic!("the exhausting attempt is returned, got {other:?}"),
        }
        // The clock is not paused: a paused runtime advances to the next
        // pending timer whenever it goes idle, which can fire the connect
        // timeout while the retried request is still in flight and abort it
        // locally, so the retry would never reach the server. That is what made
        // this test fail on slower runners. `retry_gap` is ZERO here, so the
        // wait can only come from the header; the ceiling itself is pinned by
        // `retry_wait_caps_the_server_header`.
        assert!(
            waited >= Duration::from_secs(1),
            "the retry must honour the server's Retry-After, waited {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(60),
            "one retry must not turn a synthetic header into a long wait, waited {waited:?}"
        );
    }
}
