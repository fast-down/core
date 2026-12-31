//! Prefetch metadata for a downloadable URL over HTTP.
//!
//! [`Prefetch::prefetch`] issues the initial GET (and a range probe) through a
//! [`crate::http::HttpClient`], then assembles a [`crate::UrlInfo`] describing
//! the resource: its size, suggested filename, content type, range support, and
//! the [`crate::FileId`] used for resumable downloads.

use crate::{
    RangeProbe, UrlInfo,
    http::{
        ContentDisposition, ContentRange, ContentRangeHeader, GetResponse, HttpClient, HttpError,
        HttpHeaders, HttpRequestBuilder, HttpResponse, content_encoding, declared_body_length,
        parse_content_range_header,
    },
    url_info::FileId,
};
use fast_pull::PullResult;
use std::{borrow::Borrow, future::Future, time::Duration};
use url::Url;

/// Result of a prefetch operation: the metadata ([`UrlInfo`]) and the initial HTTP response.
///
/// The error is the layer's own [`HttpError`]: a transport failure surfaces as
/// [`HttpError::Request`], an attempt that outlives its budget as
/// [`HttpError::Timeout`], and a response carrying a content coding as
/// [`HttpError::ContentEncoding`].
pub type PrefetchResult<Client> = PullResult<(UrlInfo, GetResponse<Client>), HttpError<Client>>;

/// The caller's budgets and probe policy for one prefetch attempt.
///
/// The crate supplies no defaults. How long to wait, how many probe attempts to
/// spend and how far apart they sit all depend on the caller's latency budget
/// and on how much it cares about the multi-chunk fast path.
#[derive(Clone, Copy, Debug)]
pub struct PrefetchOptions {
    /// Upper bound on the range probe as a whole, retries included.
    /// [`Duration::ZERO`] disables the bound.
    pub probe_timeout: Duration,
    /// Upper bound on the metadata request and its response head.
    /// [`Duration::ZERO`] disables the bound.
    pub metadata_timeout: Duration,
    /// Number of probe attempts, the first one included. `0` skips the probe,
    /// which keeps the download on the single-stream path without asking the
    /// server whether it supports ranges. Attempts stop early once
    /// `probe_timeout` is spent.
    pub probe_attempts: usize,
    /// Wait between probe attempts.
    pub probe_gap: Duration,
}

impl PrefetchOptions {
    /// Build the options explicitly; there is no default.
    #[must_use]
    pub const fn new(
        probe_timeout: Duration,
        metadata_timeout: Duration,
        probe_attempts: usize,
        probe_gap: Duration,
    ) -> Self {
        Self {
            probe_timeout,
            metadata_timeout,
            probe_attempts,
            probe_gap,
        }
    }
}

/// Trait for fetching resource metadata (size, filename, range support) from a URL.
///
/// Implementors perform a GET request to gather [`UrlInfo`] and
/// the initial response for subsequent downloading.
pub trait Prefetch<Client: HttpClient> {
    /// Fetch the resource metadata and the initial response for `url`.
    ///
    /// `options` carries both budgets and the probe's retry policy. A request
    /// that outlives its budget fails with [`HttpError::Timeout`], which the
    /// caller treats like any other failed attempt (typically: retry).
    ///
    /// The response is the one later reused by
    /// [`HttpPuller`](crate::http::HttpPuller) for the first request, so a
    /// response that cannot be used as the resource's bytes — one carrying a
    /// `Content-Encoding` other than `identity` — fails the prefetch with
    /// [`HttpError::ContentEncoding`] instead of being handed on.
    fn prefetch(
        &self,
        url: Url,
        options: PrefetchOptions,
    ) -> impl Future<Output = PrefetchResult<Client>> + Send;
}

impl<Client, BorrowClient> Prefetch<Client> for BorrowClient
where
    Client: HttpClient,
    BorrowClient: Borrow<Client> + Sync,
{
    async fn prefetch(&self, url: Url, options: PrefetchOptions) -> PrefetchResult<Client> {
        prefetch_within(self.borrow(), url, options).await
    }
}

fn get_filename(headers: &impl HttpHeaders, url: &Url) -> String {
    headers
        .get("content-disposition")
        .ok()
        .and_then(|s| ContentDisposition::parse(s.as_ref()).filename)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .map(|s| {
                    let s = urlencoding::decode_binary(s.as_bytes());
                    String::from_utf8_lossy(&s).into_owned()
                })
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| url.host_str().map(|s| s.replace('.', "_")))
        .unwrap_or_else(|| url.to_string().replace('.', "_"))
}

/// [`Prefetch::prefetch`] with the caller's budgets and probe policy applied.
async fn prefetch_within<Client: HttpClient>(
    client: &Client,
    url: Url,
    options: PrefetchOptions,
) -> PrefetchResult<Client> {
    // The metadata request must be the first request the server sees: its
    // response is the one the download reuses, and some signed URLs serve a
    // single request only, so a probe that reached the server first would spend
    // the download's only chance. That rules out overlapping the two; the probe
    // starts once the metadata response head is in hand, and its own budget
    // bounds the wait this adds.
    let (mut info, resp, declared_size) =
        prefetch_no_range(client, url.clone(), options.metadata_timeout).await?;
    // Probe the URL the resource actually lives at (after any redirects), the
    // same URL the download itself will use. Probing the original URL would
    // replay the redirect chain on every attempt and can miss a server that
    // signed or routes the final target differently from the entry URL.
    let answer = is_support_range(client, info.final_url.clone(), options).await;
    match answer {
        ProbeAnswer::Supported(range) => {
            info.range_probe = RangeProbe::Supported;
            let probed_size = range.complete_length();
            // Both responses describe the same resource, so a size they disagree
            // on means one of them belongs to another version. Trusting either
            // would silently truncate the download (or chase a 416 forever).
            if let (Some(declared), Some(probed)) = (declared_size, probed_size)
                && declared != probed
            {
                return Err((
                    HttpError::SizeMismatch {
                        metadata: declared,
                        probe: probed,
                        resp,
                    },
                    None,
                ));
            }
            // A chunked metadata response declares no length, so the only size on
            // offer is the one the probe's `Content-Range` names. Without it the
            // fast path would stay closed even though the server honours ranges.
            if info.size == 0
                && let Some(complete) = probed_size
            {
                info.size = complete;
            }
            if info.size != 0 {
                info.fast_download = true;
            }
        }
        // An answered request without a usable `Content-Range` is the server
        // saying "no ranges", which is a valid single-stream outcome.
        ProbeAnswer::Unsupported => info.range_probe = RangeProbe::Unsupported,
        // No attempt produced an answer: range support is unknown, and callers
        // must not treat that as the server refusing ranges.
        ProbeAnswer::Unknown => info.range_probe = RangeProbe::Unknown,
        // A protocol-level answer (unexpected status, repeated or malformed
        // `Content-Range`) is not an advisory "no ranges": report it instead of
        // hiding it behind a single-stream fallback.
        ProbeAnswer::Error(error) => return Err((error, None)),
    }
    Ok((info, resp))
}

/// Run the metadata request, also reporting the size its `Content-Length`
/// declared (as opposed to the size the assembled [`UrlInfo`] ends up with,
/// which may come from the probe).
async fn prefetch_no_range<Client: HttpClient>(
    client: &Client,
    url: Url,
    timeout: Duration,
) -> PullResult<(UrlInfo, GetResponse<Client>, Option<u64>), HttpError<Client>> {
    // The request and the wait for the response head share one budget: a server
    // that accepts the connection and then stays silent has to end the attempt
    // instead of pinning the whole prefetch to it. `ZERO` means the caller wants
    // no bound at all.
    let request = client.get(url, None).send();
    let attempt = if timeout.is_zero() {
        Ok(request.await)
    } else {
        tokio::time::timeout(timeout, request).await
    };
    let resp = attempt
        .map_err(|_| (HttpError::Timeout(timeout), None))?
        .map_err(|(e, retry)| (HttpError::Request(e), retry))?;
    // A metadata request asks for the whole resource. `200 OK` describes it,
    // and the terminal bodyless successes (`204 No Content`, `205 Reset
    // Content`) describe it as empty. `202 Accepted` is only an acknowledgement
    // that processing was accepted, not a completed representation; `206` is a
    // slice even when it omits `Content-Range` (the range probe is the only
    // request that may use a `206`), and other statuses are errors. When the
    // backend exposes the status, refuse anything else before assembling a
    // `UrlInfo` from it.
    if let Some(status) = resp.status()
        && !matches!(status, 200 | 204 | 205)
    {
        return Err((HttpError::UnexpectedStatus { status, resp }, None));
    }
    // `Accept-Encoding: identity` only negotiates, and the backend may decode a
    // coded body on its own, so the response itself is checked: its bytes have to
    // be the resource's bytes, because the downloader writes them at absolute
    // offsets and the prefetched response is reused for the first of them.
    if let Some(encoding) = content_encoding(resp.headers()) {
        return Err((HttpError::ContentEncoding { encoding, resp }, None));
    }
    let headers = resp.headers();
    // The metadata request asks for the whole resource, so a response naming a
    // range answered with a slice anyway. Its `Content-Length` is then the
    // slice's length, not the resource's size: adopting it would truncate the
    // download at the slice boundary. Every `Content-Range` field is inspected:
    // a blank first field must not hide a second real one, and a repeated field
    // is itself a protocol error.
    let range_values: Vec<String> = headers
        .get_all("content-range")
        .into_iter()
        .map(|raw| raw.trim().to_string())
        .collect();
    let non_empty: Vec<&str> = range_values
        .iter()
        .filter(|raw| !raw.is_empty())
        .map(String::as_str)
        .collect();
    let unexpected_range = if range_values.len() > 1 {
        Some(if non_empty.is_empty() {
            range_values.join(", ")
        } else {
            non_empty.join(", ")
        })
    } else {
        non_empty.first().map(|raw| (*raw).to_string())
    };
    // Refuse before assembling the `UrlInfo`: the filename parse and the header
    // copies would only be thrown away.
    if let Some(range) = unexpected_range {
        return Err((HttpError::UnexpectedContentRange { range, resp }, None));
    }
    let declared_size = declared_body_length(headers);
    let final_url = resp.url();
    let info = UrlInfo {
        final_url: final_url.clone(),
        raw_name: get_filename(headers, final_url),
        size: declared_size.unwrap_or(0),
        range_probe: RangeProbe::Unknown,
        fast_download: false,
        file_id: FileId::new(
            headers.get("etag").ok().as_deref(),
            headers.get("last-modified").ok().as_deref(),
        ),
        content_type: headers.get("content-type").ok().map(String::from),
    };
    Ok((info, resp, declared_size))
}

/// What the ranged probe found out.
enum ProbeAnswer<Client: HttpClient> {
    /// The server answered with a usable `Content-Range`.
    Supported(ContentRange),
    /// The server answered, but the answer is not a ranged body this layer can
    /// use: it carried no `Content-Range`, the body was content-coded, it was a
    /// `200` that ignored `Range`, a `204`/`205` terminal empty answer, or a
    /// `416`/`400` refusing the range. Such a server cannot serve the chunk
    /// offsets the fast path would ask for, so the download falls back to one
    /// stream.
    Unsupported,
    /// Every attempt failed without an answer, so range support is unknown.
    Unknown,
    /// The response itself violates the protocol (a genuine unexpected status
    /// such as 404/500, or a repeated/malformed `Content-Range`). This is not a
    /// valid "no ranges" answer and is reported to the caller.
    Error(HttpError<Client>),
}

/// Whether the server honours a `bytes=0-0` range request, returning the
/// `Content-Range` answer it gave when it does.
///
/// A server that genuinely ignores ranges answers with a success status and no
/// `Content-Range`, which resolves to `None` without any retry: degrading to a
/// single stream stays a valid outcome. A probe that *fails* — an error, or a
/// request that outlives the caller's `probe_timeout` — is not that answer, so the
/// failure is never folded into the "no ranges" result: the cheap probe is
/// retried up to `options.probe_attempts` times as long as the probe's single
/// time budget allows, and only a probe that never answers reports
/// [`ProbeAnswer::Unknown`] instead: the caller learns the probe never answered,
/// so it can refuse to replace state that may still be resumable.
///
/// The parsed value is returned rather than a bare `true` because the probe's
/// `Content-Range` is also where a chunked metadata response's size comes from.
///
/// Retrying is the handling here rather than reporting on
/// `Event::PrefetchError`, because this layer has no event channel: that event
/// carries a `ReqwestResponseError`, which only the `reqwest` backend can
/// build, while `prefetch` is generic over [`HttpClient`]. Fabricating one is
/// exactly what this probe must stop doing.
async fn is_support_range<Client: HttpClient>(
    client: &Client,
    url: Url,
    options: PrefetchOptions,
) -> ProbeAnswer<Client> {
    // `probe_attempts == 0`: the caller opted out of the probe entirely. That is
    // a configuration choice, not an unanswered probe, so it must not become
    // `Unknown` (which would stop every plan that has state to protect).
    if options.probe_attempts == 0 {
        return ProbeAnswer::Unsupported;
    }
    // One budget for every attempt, not one per attempt: retries exist to
    // recover from a fast failure (a reset, a momentary 5xx), while a probe that
    // hangs has already spent the time a retry could have saved. `ZERO` disables
    // the bound entirely; an overflowing deadline is treated the same way
    // instead of panicking in `Instant::now() + timeout`.
    let deadline = if options.probe_timeout.is_zero() {
        None
    } else {
        tokio::time::Instant::now().checked_add(options.probe_timeout)
    };
    let mut attempt = 0;
    loop {
        attempt += 1;
        let request = client.get(url.clone(), Some(0..1)).send();
        let answer = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return ProbeAnswer::Unknown;
                }
                tokio::time::timeout(remaining, request).await
            }
            None => Ok(request.await),
        };
        match answer {
            Ok(Ok(mut resp)) => {
                // A coded body is not the resource's bytes at the offsets the
                // probe asked for, and the downloader refuses one for the same
                // reason. Reporting range support here would open the fast path
                // only for every range pull to fail with `ContentEncoding`,
                // which the engine treats as retryable: the file would stall
                // until the stall timer instead of degrading to one stream.
                //
                // The connection is abandoned, so the drain is only the byte the
                // probe asked for: a coded `200` here is the whole resource, and
                // reading 64 KiB of it before dropping it is the one case where
                // the probe pays for data it throws away.
                if content_encoding(resp.headers()).is_some() {
                    discard_body(&mut resp, Some(1), deadline).await;
                    return ProbeAnswer::Unsupported;
                }
                // Statuses that answer "this server will not serve this range":
                // a `200` ignored `Range` and sent the whole resource, `204` /
                // `205` are terminal empty responses, and `416` / `400` reject
                // the range request itself (`416` is what a zero-byte resource
                // or a server with no range support returns for `bytes=0-0`).
                // All of them degrade to the single-stream path, without
                // retrying: a `416` is an answer, not a transient failure, and
                // must not be reported as a protocol error. A custom backend
                // that returns a genuine error status as `Ok` (404/500) still
                // fails the prefetch instead of silently closing the fast path.
                let status = resp.status();
                if let Some(status) = status {
                    match status {
                        200 | 204 | 205 | 400 | 416 => return ProbeAnswer::Unsupported,
                        206 => {}
                        _ => {
                            return ProbeAnswer::Error(HttpError::UnexpectedStatus {
                                status,
                                resp,
                            });
                        }
                    }
                }
                // Only a `206 Partial Content` (or a legacy backend with
                // `status() == None`) carrying a valid `Content-Range` can prove
                // range support.
                let parsed = parse_content_range_header(resp.headers());
                match parsed {
                    ContentRangeHeader::Invalid(range) => {
                        return ProbeAnswer::Error(HttpError::UnexpectedContentRange {
                            range,
                            resp,
                        });
                    }
                    ContentRangeHeader::Absent => return ProbeAnswer::Unsupported,
                    ContentRangeHeader::Range(range) if !range.is_zero_probe() => {
                        return ProbeAnswer::Unsupported;
                    }
                    ContentRangeHeader::Range(range) => {
                        // Read the one-byte body before dropping the response: an
                        // unread body keeps its connection out of the client's pool,
                        // so the probe would cost the download a fresh connection for
                        // nothing. Only the ranged answer is drained — a `200` here
                        // is the whole resource, and reading it just to discard it
                        // would download the file twice.
                        discard_body(&mut resp, range.span_len(), deadline).await;
                        return ProbeAnswer::Supported(range);
                    }
                }
            }
            // Retries exhausted: the caller keeps the download alive as a
            // single stream instead of failing on an advisory probe, but the plan
            // is told the probe never answered.
            Ok(Err(_)) | Err(_) if attempt >= options.probe_attempts => {
                return ProbeAnswer::Unknown;
            }
            Ok(Err(_)) | Err(_) => match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return ProbeAnswer::Unknown;
                    }
                    tokio::time::sleep(options.probe_gap.min(remaining)).await;
                }
                None => tokio::time::sleep(options.probe_gap).await,
            },
        }
    }
}

/// Drain a probe response body so its connection can be reused.
///
/// The probe asks for one byte, so a well-behaved body is tiny; draining it is
/// the difference between returning the connection to the pool and opening a new
/// one for the download. A server may ignore the `Range` end and answer with the
/// whole resource, so the drain is bounded: `span` is the length the answer
/// declared, and an unknown one is capped at [`MAX_PROBE_DRAIN`]. Once either
/// bound is reached the connection is dropped instead of finishing the body.
///
/// The drain also shares the probe's remaining budget, so a server that answers
/// with an endless body cannot extend the prefetch.
async fn discard_body<R: HttpResponse>(
    resp: &mut R,
    span: Option<u64>,
    deadline: Option<tokio::time::Instant>,
) {
    // A body larger than this is not the probe's one byte; reading it only to
    // throw it away would spend the download's time.
    const MAX_PROBE_DRAIN: u64 = 64 * 1024;
    let budget = span.unwrap_or(MAX_PROBE_DRAIN).min(MAX_PROBE_DRAIN);
    let drain = async {
        let mut remaining = budget;
        while remaining > 0 {
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    let len = chunk.len() as u64;
                    if len == 0 {
                        // An empty chunk is no progress: the loop would spin
                        // forever, and with the probe budget disabled nothing
                        // would end it. The drain only saves a connection, so
                        // give that up instead.
                        return;
                    }
                    if len > remaining {
                        // Over-delivery: the connection cannot be reused.
                        return;
                    }
                    remaining -= len;
                }
                Ok(None) | Err(_) => return,
            }
        }
        // The announced body ended exactly at the budget: one more poll is what
        // tells the backend the body is complete, which is what returns the
        // connection to the pool. A further chunk means the server over-delivered,
        // and the connection is not reusable anyway.
        let _ = resp.chunk().await;
    };
    match deadline {
        Some(deadline) => {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(remaining, drain).await;
        }
        None => drain.await,
    }
}

/// The `bytes 0-0/<size>` value a probe response carries, if any.
///
/// Uses the same [`ContentRange`] parser as the downloader but asks a narrower
/// question: only the literal one-byte `0-0` answer to the probe's own
/// `bytes=0-0` request counts as range support. A `bytes 0-5/<size>` value shows
/// the server did not honour the requested end, so it must not open the fast
/// path even though the downloader reads offset 0 from it. That difference is
/// deliberate; `both_content_range_call_sites_read_the_same_offset` pins it.
#[cfg(test)]
pub(super) fn zero_range_answer(headers: &impl HttpHeaders) -> Option<ContentRange> {
    parse_content_range_header(headers)
        .content_range()
        .filter(|range| range.is_zero_probe())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    /// Budgets and probe policy for the prefetch calls below: these tests
    /// exercise parsing and retry behaviour, not the timeout paths.
    const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
    const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
    const PROBE_ATTEMPTS: usize = 3;
    const PROBE_GAP: Duration = Duration::from_millis(1);

    fn options() -> PrefetchOptions {
        PrefetchOptions::new(PROBE_TIMEOUT, METADATA_TIMEOUT, PROBE_ATTEMPTS, PROBE_GAP)
    }

    #[derive(Debug)]
    struct MapHeaders(HashMap<String, String>);
    impl HttpHeaders for MapHeaders {
        type GetHeaderError = std::convert::Infallible;
        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            Ok(Cow::Borrowed(self.0.get(header).map_or("", String::as_str)))
        }
    }

    #[test]
    fn get_filename_filename_star_is_not_decoded_again() {
        // `ContentDisposition::parse` already percent-decodes `filename*`
        // ("%25100" -> "%100"). `get_filename` must not decode the
        // `Content-Disposition` value a second time, so a server that intends
        // the literal filename "%100" (sent as `filename*=UTF-8''%25100`)
        // survives unchanged. It only percent-decodes URL path segments, which
        // ARE encoded in the URL.
        let mut h = HashMap::new();
        h.insert(
            "content-disposition".to_string(),
            "attachment; filename*=UTF-8''%25100".to_string(),
        );
        let headers = MapHeaders(h);
        let url = Url::parse("http://example.com/").unwrap();
        assert_eq!(get_filename(&headers, &url), "%100");
    }

    #[test]
    fn get_filename_filename_star_no_percent_passthrough() {
        // Control: a decoded `filename*` that contains no literal '%' byte must
        // come through untouched, so a normal UTF-8 name is correct.
        let mut h = HashMap::new();
        h.insert(
            "content-disposition".to_string(),
            "attachment; filename*=UTF-8''%E6%B5%8B%E8%AF%95.txt".to_string(),
        );
        let headers = MapHeaders(h);
        let url = Url::parse("http://example.com/").unwrap();
        assert_eq!(get_filename(&headers, &url), "测试.txt");
    }

    #[test]
    fn get_filename_plain_filename_percent_stays_literal() {
        // Plain `filename` is no longer percent-decoded (RFC 6266: quoted-string
        // is literal). "%E6%B5%8B.txt" stays as-is, unlike the old behavior.
        let mut h = HashMap::new();
        h.insert(
            "content-disposition".to_string(),
            "attachment; filename=\"%E6%B5%8B.txt\"".to_string(),
        );
        let headers = MapHeaders(h);
        let url = Url::parse("http://example.com/").unwrap();
        assert_eq!(get_filename(&headers, &url), "%E6%B5%8B.txt");
    }

    #[test]
    fn get_filename_url_path_fallback_decodes_percent() {
        // No content-disposition → falls back to the last URL path segment,
        // which IS percent-decoded (URL paths are always encoded).
        let headers = MapHeaders(HashMap::new());
        let url = Url::parse("http://example.com/dir/%E6%B5%8B%E8%AF%95.txt").unwrap();
        assert_eq!(get_filename(&headers, &url), "测试.txt");
    }

    #[test]
    fn get_filename_url_path_invalid_utf8_uses_replacement() {
        // %FF is not valid UTF-8; from_utf8_lossy produces U+FFFD.
        let headers = MapHeaders(HashMap::new());
        let url = Url::parse("http://example.com/%FF.txt").unwrap();
        assert_eq!(get_filename(&headers, &url), "\u{FFFD}.txt");
    }

    #[test]
    fn get_filename_whitespace_cd_falls_through_to_url() {
        // Whitespace-only filename from CD is filtered out → URL path is used.
        let mut h = HashMap::new();
        h.insert(
            "content-disposition".to_string(),
            "attachment; filename=\"   \"".to_string(),
        );
        let headers = MapHeaders(h);
        let url = Url::parse("http://example.com/report.pdf").unwrap();
        assert_eq!(get_filename(&headers, &url), "report.pdf");
    }

    #[test]
    fn get_filename_empty_path_falls_back_to_host() {
        // Root URL (empty path segment) → host with dots replaced by underscores.
        let headers = MapHeaders(HashMap::new());
        let url = Url::parse("http://cdn.example.com/").unwrap();
        assert_eq!(get_filename(&headers, &url), "cdn_example_com");
    }

    #[test]
    fn get_filename_path_segment_spaces_fall_back_to_host() {
        // A path segment that is only spaces decodes to whitespace → filtered →
        // host fallback.
        let headers = MapHeaders(HashMap::new());
        let url = Url::parse("http://cdn.example.com/%20%20").unwrap();
        assert_eq!(get_filename(&headers, &url), "cdn_example_com");
    }

    /// A client that answers from memory, so the range probe can be observed
    /// without a server: it counts the ranged requests it receives and can fail
    /// the first few of them the way a reset or a timeout does.
    #[derive(Clone)]
    struct ProbeFixture {
        /// Ranged requests received so far.
        probe_attempts: Arc<AtomicUsize>,
        /// How many of the first ranged requests fail instead of answering.
        failing_probes: usize,
        /// Whether an answered ranged request carries a `Content-Range` header.
        serves_ranges: bool,
        /// The `Content-Length` the metadata response carries; `None` is the
        /// chunked case, where the metadata response declares no length at all.
        metadata_length: Option<&'static str>,
        /// The `Content-Encoding` the metadata response carries, if any.
        metadata_encoding: Option<&'static str>,
        /// The `Content-Encoding` the probe response carries, if any.
        probe_encoding: Option<&'static str>,
        /// The `Content-Range` the metadata response carries, if any.
        metadata_range: Option<&'static str>,
        /// The status the metadata response carries, when known.
        metadata_status: Option<u16>,
        /// The complete length the probe's `Content-Range` names.
        probe_complete: u64,
        /// The status the probe response carries, when known.
        probe_status: Option<u16>,
        /// Explicit probe `Content-Range` values, overriding the automatic
        /// `bytes 0-0/<complete>` when `serves_ranges` is set.
        probe_range: Option<&'static str>,
        /// Chunks the probe response's body hands out before ending.
        probe_body_chunks: usize,
        /// Body chunks read off the responses handed to the caller.
        body_reads: Arc<AtomicUsize>,
        /// Every `(url, ranged)` request the fixture received, in order.
        requested_urls: Arc<Mutex<Vec<(Url, bool)>>>,
        /// URL a metadata response reports as `resp.url()`, simulating a
        /// redirect without a client that follows one.
        metadata_final_url: Option<Url>,
    }

    impl ProbeFixture {
        fn new(failing_probes: usize, serves_ranges: bool) -> Self {
            Self {
                probe_attempts: Arc::new(AtomicUsize::new(0)),
                failing_probes,
                serves_ranges,
                metadata_length: Some("1024"),
                metadata_encoding: None,
                probe_encoding: None,
                metadata_range: None,
                metadata_status: Some(200),
                probe_complete: 1024,
                probe_status: Some(206),
                probe_range: None,
                probe_body_chunks: 1,
                body_reads: Arc::new(AtomicUsize::new(0)),
                requested_urls: Arc::new(Mutex::new(Vec::new())),
                metadata_final_url: None,
            }
        }

        /// Make the metadata response report `url` as the URL it was served
        /// from, as a followed redirect does.
        fn with_metadata_final_url(mut self, url: Url) -> Self {
            self.metadata_final_url = Some(url);
            self
        }

        /// A metadata response with no `Content-Length`, as a chunked one has.
        fn chunked_metadata(mut self) -> Self {
            self.metadata_length = None;
            self
        }

        /// A metadata response that declares `encoding`, as a server that
        /// ignored `Accept-Encoding: identity` does.
        fn coded_metadata(mut self, encoding: &'static str) -> Self {
            self.metadata_encoding = Some(encoding);
            self
        }

        /// A probe response that declares `encoding`, as a server that codes
        /// only the ranged answer does.
        fn coded_probe(mut self, encoding: &'static str) -> Self {
            self.probe_encoding = Some(encoding);
            self
        }

        /// A metadata response that carries a `Content-Range`, as a server that
        /// answered the whole-resource request with a slice does.
        fn ranged_metadata(mut self, range: &'static str) -> Self {
            self.metadata_range = Some(range);
            self
        }

        /// Make the probe's `Content-Range` name a different complete length
        /// than the metadata response does.
        fn probe_complete(mut self, complete: u64) -> Self {
            self.probe_complete = complete;
            self
        }

        /// Set the status the probe response carries (`None` for a backend that
        /// does not expose one).
        fn with_probe_status(mut self, status: Option<u16>) -> Self {
            self.probe_status = status;
            self
        }

        /// Give the probe response this explicit `Content-Range` value.
        fn with_probe_range(mut self, range: &'static str) -> Self {
            self.probe_range = Some(range);
            self
        }

        /// Give the metadata response a status other than `200 OK`.
        fn with_metadata_status(mut self, status: Option<u16>) -> Self {
            self.metadata_status = status;
            self
        }

        /// Set the `Content-Length` the metadata response carries (`None` for
        /// no declared length).
        fn with_metadata_length(mut self, length: Option<&'static str>) -> Self {
            self.metadata_length = length;
            self
        }

        /// Give the probe response a body of `chunks` one-byte chunks, so how
        /// much of it the drain reads is observable.
        fn long_probe_body(mut self, chunks: usize) -> Self {
            self.probe_body_chunks = chunks;
            self
        }

        fn probes(&self) -> usize {
            self.probe_attempts.load(Ordering::SeqCst)
        }

        fn body_reads(&self) -> usize {
            self.body_reads.load(Ordering::SeqCst)
        }
    }

    impl HttpClient for ProbeFixture {
        type RequestBuilder = FixtureRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            let ranged = range.is_some();
            self.requested_urls
                .lock()
                .unwrap()
                .push((url.clone(), ranged));
            FixtureRequestBuilder {
                url,
                ranged,
                fixture: self.clone(),
            }
        }
    }

    struct FixtureRequestBuilder {
        url: Url,
        ranged: bool,
        fixture: ProbeFixture,
    }

    impl FixtureRequestBuilder {
        /// What the fixture answers for this request: a metadata `200`, a ranged
        /// `206`, a transport failure for the configured leading probes, or a
        /// plain `200` without `Content-Range` when ranges are not served.
        fn answer(self) -> PullResult<FixtureResponse, FixtureError> {
            let mut headers = HashMap::new();
            if self.ranged {
                let attempt = self.fixture.probe_attempts.fetch_add(1, Ordering::SeqCst);
                if attempt < self.fixture.failing_probes {
                    return Err((FixtureError, None));
                }
                if let Some(range) = self.fixture.probe_range {
                    headers.insert("content-range".to_string(), range.to_string());
                } else if self.fixture.serves_ranges {
                    headers.insert(
                        "content-range".to_string(),
                        format!("bytes 0-0/{}", self.fixture.probe_complete),
                    );
                }
                if let Some(encoding) = self.fixture.probe_encoding {
                    headers.insert("content-encoding".to_string(), encoding.to_string());
                }
            } else {
                if let Some(length) = self.fixture.metadata_length {
                    headers.insert("content-length".to_string(), length.to_string());
                }
                if let Some(range) = self.fixture.metadata_range {
                    headers.insert("content-range".to_string(), range.to_string());
                }
                if let Some(encoding) = self.fixture.metadata_encoding {
                    headers.insert("content-encoding".to_string(), encoding.to_string());
                }
            }
            let status = if self.ranged {
                self.fixture.probe_status
            } else {
                self.fixture.metadata_status
            };
            let response_url = if self.ranged {
                self.url.clone()
            } else {
                self.fixture
                    .metadata_final_url
                    .clone()
                    .unwrap_or_else(|| self.url.clone())
            };
            Ok(
                FixtureResponse::new(response_url, MapHeaders(headers), self.fixture.body_reads)
                    .with_chunk_count(self.fixture.probe_body_chunks)
                    .with_status(status),
            )
        }
    }

    impl HttpRequestBuilder for FixtureRequestBuilder {
        type Response = FixtureResponse;
        type RequestError = FixtureError;

        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            std::future::ready(self.answer())
        }
    }

    #[derive(Debug)]
    struct FixtureResponse {
        url: Url,
        headers: MapHeaders,
        /// One body chunk left to hand out, so a consumer that reads the body
        /// can be told apart from one that drops it unread.
        chunks_left: usize,
        body_reads: Arc<AtomicUsize>,
        status: Option<u16>,
    }

    impl FixtureResponse {
        fn new(url: Url, headers: MapHeaders, body_reads: Arc<AtomicUsize>) -> Self {
            Self {
                url,
                headers,
                chunks_left: 1,
                body_reads,
                status: Some(200),
            }
        }

        /// Hand out `chunks` one-byte chunks before ending the body.
        fn with_chunk_count(mut self, chunks: usize) -> Self {
            self.chunks_left = chunks;
            self
        }

        /// Report `status` from [`HttpResponse::status`].
        fn with_status(mut self, status: Option<u16>) -> Self {
            self.status = status;
            self
        }
    }

    impl HttpResponse for FixtureResponse {
        type Headers = MapHeaders;
        type ChunkError = FixtureError;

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
        ) -> impl Future<Output = Result<Option<bytes::Bytes>, Self::ChunkError>> + Send {
            self.body_reads.fetch_add(1, Ordering::SeqCst);
            let next = if self.chunks_left == 0 {
                None
            } else {
                self.chunks_left -= 1;
                Some(bytes::Bytes::from_static(b"x"))
            };
            std::future::ready(Ok(next))
        }
    }

    #[derive(Debug, thiserror::Error)]
    #[error("fixture transport failure")]
    struct FixtureError;

    #[tokio::test]
    async fn probe_failure_is_retried_instead_of_reading_as_no_ranges() {
        // A probe that fails once (timeout, reset, momentary 5xx) used to be
        // indistinguishable from a server that answers "no ranges": the result
        // silently degraded to a single stream with nothing reported. The probe
        // must be retried, and the retry must recover range support.
        let client = ProbeFixture::new(1, true);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(
            client.probes(),
            2,
            "a failed probe must be retried once before it counts as an answer"
        );
        assert_eq!(
            info.range_probe,
            RangeProbe::Supported,
            "an answered probe must be recorded as a definite answer"
        );
        assert!(
            info.fast_download,
            "the recovered probe must keep the multi-chunk fast path"
        );
    }

    #[tokio::test]
    async fn genuine_no_ranges_answer_stays_a_single_stream() {
        // Control: a server that answers the ranged request with a plain
        // success and no `Content-Range` says "no ranges" on purpose. That must
        // stay a valid outcome, reached with a single probe and no retry.
        let client = ProbeFixture::new(0, false);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(client.probes(), 1, "an answer must not be retried");
        assert!(!info.fast_download);
        assert_eq!(
            info.range_probe,
            RangeProbe::Unsupported,
            "an answered request without Content-Range is a definite `no ranges`"
        );
    }

    /// `probe_attempts == 0` is the caller turning the probe off, not a probe
    /// that failed. Reporting it as `Unknown` would make every plan with state
    /// wait for an answer that will never come.
    #[tokio::test]
    async fn opting_out_of_the_probe_is_not_an_unknown_answer() {
        let client = ProbeFixture::new(usize::MAX, true);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(
            &client,
            url,
            PrefetchOptions::new(PROBE_TIMEOUT, METADATA_TIMEOUT, 0, PROBE_GAP),
        )
        .await
        .unwrap();

        assert_eq!(client.probes(), 0, "the probe must not run at all");
        assert_eq!(
            info.range_probe,
            RangeProbe::Unsupported,
            "an opted-out probe answered nothing, so it is not an unknown answer"
        );
    }

    /// `Accept-Encoding: identity` only negotiates: a server may code the body
    /// anyway, and the backend decodes it when its decompression features are
    /// enabled. The decoded bytes are not the resource's, and the response is
    /// reused for the first bytes of the download, so the prefetch must refuse it.
    #[tokio::test]
    async fn a_coded_metadata_response_is_refused() {
        let client = ProbeFixture::new(0, true).coded_metadata("gzip");
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let err = match prefetch_within(&client, url, options()).await {
            Ok(_) => panic!("a gzip-coded metadata response must not be reused"),
            Err((e, _)) => e,
        };

        match err {
            HttpError::ContentEncoding { encoding, .. } => assert_eq!(encoding, "gzip"),
            other => panic!("expected the response's coding to be reported, got {other:?}"),
        }
    }

    /// A coded `206` names a range but its bytes are not the resource's bytes at
    /// those offsets, so the downloader refuses it and the engine retries that
    /// failure. Reading it as range support would open the fast path only for
    /// every range pull to fail, stalling until the stall timer. It must degrade to
    /// the single stream instead.
    #[tokio::test]
    async fn a_coded_probe_answer_does_not_open_the_fast_path() {
        let client = ProbeFixture::new(0, true).coded_probe("gzip");
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert!(
            !info.fast_download,
            "a coded 206 cannot serve the ranged offsets the fast path asks for"
        );
        assert_eq!(
            info.range_probe,
            RangeProbe::Unsupported,
            "a coded answer is not a usable ranged answer"
        );
    }

    /// The coded answer is discarded either way, so the drain must not read more
    /// than the byte the probe asked for: a `200 + gzip` here is the whole
    /// resource, and reading 64 KiB of it is the probe re-downloading the file
    /// it throws away.
    #[tokio::test]
    async fn a_coded_probe_answer_is_drained_at_most_one_byte() {
        let client = ProbeFixture::new(0, true)
            .coded_probe("gzip")
            .long_probe_body(100);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(info.range_probe, RangeProbe::Unsupported);
        assert_eq!(
            client.body_reads(),
            2,
            "one byte of the coded body plus the confirming poll, not the 64 KiB cap"
        );
    }

    #[tokio::test]
    async fn chunked_metadata_takes_its_size_from_the_range_probe() {
        // A chunked metadata response carries no `Content-Length`, so the size
        // is 0 after the metadata request alone. The probe's `bytes 0-0/1024`
        // still names the complete length, and without it the download would
        // silently degrade to a single stream even though the server supports
        // ranges — exactly what the fast path exists for.
        let client = ProbeFixture::new(0, true).chunked_metadata();
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(info.range_probe, RangeProbe::Supported);
        assert_eq!(
            info.size, 1024,
            "the complete length must come from the probe's Content-Range"
        );
        assert!(
            info.fast_download,
            "a known size plus range support must keep the multi-chunk fast path"
        );
    }

    #[tokio::test]
    async fn chunked_metadata_without_ranges_stays_sizeless_and_single_stream() {
        // Control: neither response declares a length, and the ranged request
        // is answered with a plain `200` and no `Content-Range`. Nothing may be
        // invented: the size stays unknown and the download stays single-stream.
        let client = ProbeFixture::new(0, false).chunked_metadata();
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(client.probes(), 1, "an answer must not be retried");
        assert!(!info.fast_download);
        assert_eq!(info.range_probe, RangeProbe::Unsupported);
        assert_eq!(
            info.size, 0,
            "a server that says no ranges declares no size"
        );
    }

    /// The range probe must ask the URL the metadata request was actually served
    /// from, not replay the original (possibly redirecting or signed) entry URL.
    #[tokio::test]
    async fn probe_uses_the_metadata_final_url() {
        let entry = Url::parse("http://origin.example.com/entry.bin").unwrap();
        let final_url = Url::parse("http://cdn.example.com/final.bin").unwrap();
        let client = ProbeFixture::new(0, true).with_metadata_final_url(final_url.clone());

        let (info, _resp) = prefetch_within(&client, entry.clone(), options())
            .await
            .unwrap();

        assert_eq!(info.final_url, final_url);
        let requested = client.requested_urls.lock().unwrap().clone();
        assert_eq!(
            requested,
            vec![(entry, false), (final_url, true)],
            "metadata asks the entry URL; the probe and download use the final URL"
        );
    }

    /// A metadata request asks for the whole resource. A `206` without a
    /// `Content-Range` is still a partial answer, not the whole resource; when
    /// the backend exposes the status it must be refused instead of being read
    /// as a plain 200.
    #[tokio::test]
    async fn a_metadata_206_without_content_range_is_refused() {
        let client = ProbeFixture::new(0, true).with_metadata_status(Some(206));
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let err = match prefetch_within(&client, url, options()).await {
            Ok(_) => panic!("a 206 metadata response must not define the whole resource"),
            Err((e, _)) => e,
        };

        assert!(
            matches!(err, HttpError::UnexpectedStatus { status: 206, .. }),
            "expected UnexpectedStatus(206), got {err:?}"
        );
        assert_eq!(
            client.probes(),
            0,
            "the metadata failure must not wait for or issue the probe"
        );
    }

    /// `202 Accepted` is only an acknowledgement that processing was accepted,
    /// not a completed resource representation; it must be refused even though
    /// it passes `is_success()`.
    #[tokio::test]
    async fn metadata_202_is_refused() {
        let client = ProbeFixture::new(0, true).with_metadata_status(Some(202));
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let err = match prefetch_within(&client, url, options()).await {
            Ok(_) => panic!("HTTP 202 must not be accepted as metadata"),
            Err((e, _)) => e,
        };

        assert!(
            matches!(err, HttpError::UnexpectedStatus { status: 202, .. }),
            "expected UnexpectedStatus(202), got {err:?}"
        );
    }

    /// `204 No Content` and `205 Reset Content` are terminal bodyless success
    /// responses: they describe a zero-byte resource, so metadata is accepted
    /// with size 0 and the download stays on the single-stream path.
    #[tokio::test]
    async fn empty_success_metadata_statuses_yield_a_zero_byte_resource() {
        for status in [204u16, 205] {
            let client = ProbeFixture::new(0, false)
                .chunked_metadata()
                .with_metadata_status(Some(status))
                .with_probe_status(Some(status));
            let url = Url::parse("http://example.com/empty").unwrap();

            let (info, _resp) = prefetch_within(&client, url, options())
                .await
                .unwrap_or_else(|(e, _)| panic!("HTTP {status} must be accepted as empty: {e:?}"));

            assert_eq!(info.size, 0, "HTTP {status} declares an empty resource");
            assert!(
                !info.fast_download,
                "an empty resource has no chunks to download in parallel"
            );
            assert_eq!(info.range_probe, RangeProbe::Unsupported);
        }
    }

    /// A zero-byte `200` resource answers a `Range: bytes=0-0` probe with
    /// `416`: that is an answer ("no range here"), not a protocol error, and
    /// must fall back to the single stream after one probe.
    #[tokio::test]
    async fn zero_byte_resource_with_416_probe_falls_back_to_single_stream() {
        let client = ProbeFixture::new(0, true)
            .with_metadata_length(Some("0"))
            .with_probe_status(Some(416));
        let url = Url::parse("http://example.com/empty").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options())
            .await
            .unwrap_or_else(|(e, _)| {
                panic!("a 416 probe must not fail a zero-byte prefetch: {e:?}")
            });

        assert_eq!(
            client.probes(),
            1,
            "416 is an answer, not a transient failure"
        );
        assert_eq!(info.size, 0);
        assert!(!info.fast_download);
        assert_eq!(info.range_probe, RangeProbe::Unsupported);
    }

    /// A server that rejects the probe with `416` (or `400`) on a non-empty
    /// resource degrades to the already-fetched whole-file response instead of
    /// retrying forever or failing the prefetch.
    #[tokio::test]
    async fn rejected_probe_status_falls_back_to_single_stream_once() {
        for status in [416u16, 400] {
            let client = ProbeFixture::new(0, true).with_probe_status(Some(status));
            let url = Url::parse("http://example.com/file.bin").unwrap();

            let (info, _resp) = prefetch_within(&client, url, options())
                .await
                .unwrap_or_else(|(e, _)| panic!("HTTP {status} probe must fall back: {e:?}"));

            assert_eq!(
                client.probes(),
                1,
                "HTTP {status} is an answer and must not be retried"
            );
            assert_eq!(info.size, 1024, "the metadata size must be kept");
            assert!(!info.fast_download);
            assert_eq!(info.range_probe, RangeProbe::Unsupported);
        }
    }

    /// A metadata request asks for the whole resource. A response that names a
    /// `Content-Range` answered with a slice anyway, so its `Content-Length` is
    /// the slice's length: adopting it would truncate the download at the slice
    /// boundary and report success.
    #[tokio::test]
    async fn a_metadata_response_with_a_content_range_is_refused() {
        let client = ProbeFixture::new(0, true).ranged_metadata("bytes 0-99/1000");
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let err = match prefetch_within(&client, url, options()).await {
            Ok((info, _)) => panic!(
                "a sliced metadata response must not define the size, got {}",
                info.size
            ),
            Err((e, _)) => e,
        };

        match err {
            HttpError::UnexpectedContentRange { range, .. } => {
                assert_eq!(range, "bytes 0-99/1000");
            }
            other => panic!("expected the unexpected range to be reported, got {other:?}"),
        }
    }

    /// The metadata response and the probe describe the same resource, so their
    /// sizes must agree. A disagreement means one of them is another version (or
    /// another resource), and trusting either would truncate the file or chase a
    /// 416 forever.
    #[tokio::test]
    async fn metadata_and_probe_sizes_must_agree() {
        let client = ProbeFixture::new(0, true).probe_complete(2048);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let err = match prefetch_within(&client, url, options()).await {
            Ok((info, _)) => panic!(
                "responses that disagree about the size must not be accepted, got {}",
                info.size
            ),
            Err((e, _)) => e,
        };

        match err {
            HttpError::SizeMismatch {
                metadata, probe, ..
            } => {
                assert_eq!(metadata, 1024);
                assert_eq!(probe, 2048);
            }
            other => panic!("expected the size disagreement to be reported, got {other:?}"),
        }
    }

    /// The probe asks for one byte, but its response still has a body. Leaving
    /// that body unread keeps the connection out of the client's pool, so the
    /// probe costs the download a fresh connection for nothing.
    #[tokio::test]
    async fn the_probe_response_body_is_drained() {
        let client = ProbeFixture::new(0, true);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (_info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert!(
            client.body_reads() >= 2,
            "the probe body must be read to EOF so its connection can be reused, reads={}",
            client.body_reads()
        );
    }

    /// A probe answer whose body is many times the byte that was asked for, so
    /// how much the drain reads is observable. `chunk_len` is the size of every
    /// chunk it hands out.
    #[derive(Debug)]
    struct LongProbeBody {
        chunks_left: usize,
        chunk_len: usize,
        reads: Arc<AtomicUsize>,
        headers: MapHeaders,
    }

    impl HttpResponse for LongProbeBody {
        type Headers = MapHeaders;
        type ChunkError = FixtureError;

        fn headers(&self) -> &Self::Headers {
            &self.headers
        }

        fn url(&self) -> &Url {
            static URL: std::sync::LazyLock<Url> =
                std::sync::LazyLock::new(|| Url::parse("http://mock-url").unwrap());
            &URL
        }

        fn chunk(
            &mut self,
        ) -> impl Future<Output = Result<Option<bytes::Bytes>, Self::ChunkError>> + Send {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let next = if self.chunks_left == 0 {
                None
            } else {
                self.chunks_left -= 1;
                Some(bytes::Bytes::from(vec![b'x'; self.chunk_len]))
            };
            std::future::ready(Ok(next))
        }
    }

    /// The announced span is the drain's budget: reading it exactly and then
    /// polling once more is what tells the backend the body is complete, which
    /// is what returns the connection to the pool. Both halves are asserted by
    /// the read count, so deleting the confirming poll or failing to decrement
    /// the budget turns this red.
    #[tokio::test]
    async fn the_probe_drain_reads_the_announced_span_and_confirms_the_end() {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut resp = LongProbeBody {
            chunks_left: 1,
            chunk_len: 1,
            reads: reads.clone(),
            headers: MapHeaders(HashMap::new()),
        };
        discard_body(&mut resp, Some(1), None).await;
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "one byte of the announced span plus one confirming poll"
        );

        // A longer body with a wider span: the budget, not the body, bounds it.
        let reads = Arc::new(AtomicUsize::new(0));
        let mut resp = LongProbeBody {
            chunks_left: usize::MAX,
            chunk_len: 1,
            reads: reads.clone(),
            headers: MapHeaders(HashMap::new()),
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            discard_body(&mut resp, Some(3), None),
        )
        .await
        .expect("the announced span must bound the drain");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            4,
            "three span bytes plus one confirming poll"
        );
    }

    /// A chunk that crosses the budget is over-delivery: the connection cannot
    /// be reused, so the drain stops at the first such chunk, even when its
    /// length would have covered the remaining span and more.
    #[tokio::test]
    async fn the_probe_drain_abandons_an_over_delivering_body() {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut resp = LongProbeBody {
            chunks_left: usize::MAX,
            chunk_len: 1024,
            reads: reads.clone(),
            headers: MapHeaders(HashMap::new()),
        };
        discard_body(&mut resp, Some(1), None).await;
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "a 1024-byte chunk for a one-byte span is abandoned after one read"
        );
    }

    /// An empty chunk makes no progress. The drain would loop without ever
    /// reducing its budget, and with the probe budget disabled nothing would end
    /// it; it has to give up the connection instead.
    #[tokio::test]
    async fn an_empty_probe_chunk_ends_the_drain() {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut resp = LongProbeBody {
            chunks_left: usize::MAX,
            chunk_len: 0,
            reads: reads.clone(),
            headers: MapHeaders(HashMap::new()),
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            discard_body(&mut resp, Some(1), None),
        )
        .await
        .expect("the drain must not spin on an empty chunk");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the first empty chunk is where the drain gives up"
        );
    }

    /// An answer with no usable span is still bounded instead of reading an
    /// endless body: the 64 KiB cap plus one poll shows the body did not end.
    #[tokio::test]
    async fn the_probe_drain_caps_an_unknown_span() {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut resp = LongProbeBody {
            chunks_left: usize::MAX,
            chunk_len: 1024,
            reads: reads.clone(),
            headers: MapHeaders(HashMap::new()),
        };
        discard_body(&mut resp, None, None).await;
        assert_eq!(
            reads.load(Ordering::SeqCst),
            65,
            "64 chunks fill the 64 KiB cap and one more poll shows the body did not end there"
        );
    }

    /// A `200` answer to the probe is the whole resource, not the one byte that
    /// was asked for. Draining it for connection reuse would download the file
    /// twice, so it is dropped instead.
    #[tokio::test]
    async fn a_whole_file_probe_answer_is_dropped_unread() {
        let client = ProbeFixture::new(0, false);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(info.range_probe, RangeProbe::Unsupported);
        assert_eq!(
            client.body_reads(),
            0,
            "the whole-file body must not be read just to reuse the connection"
        );
    }

    /// The metadata request can fail long before the probe budget is spent. Its
    /// answer must be returned at once; waiting for the advisory probe first is
    /// what made a 404 cost the whole probe budget.
    #[tokio::test]
    async fn a_metadata_failure_does_not_wait_for_the_probe() {
        let client = FailingMetadataClient;
        let url = Url::parse("http://example.com/file.bin").unwrap();
        let started = std::time::Instant::now();

        let result = prefetch_within(&client, url, options()).await;

        assert!(
            matches!(result, Err((HttpError::Request(_), None))),
            "the metadata failure must be reported, got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a failed metadata request must not wait out the probe, took {:?}",
            started.elapsed()
        );
    }

    /// Fails the metadata request at once and lets the ranged probe run for
    /// seconds, so waiting for the probe before reporting the failure is
    /// observable.
    #[derive(Clone, Debug)]
    struct FailingMetadataClient;

    impl HttpClient for FailingMetadataClient {
        type RequestBuilder = FailingMetadataRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            FailingMetadataRequestBuilder {
                url,
                ranged: range.is_some(),
            }
        }
    }

    struct FailingMetadataRequestBuilder {
        url: Url,
        ranged: bool,
    }

    impl HttpRequestBuilder for FailingMetadataRequestBuilder {
        type Response = FixtureResponse;
        type RequestError = FixtureError;

        async fn send(self) -> PullResult<Self::Response, Self::RequestError> {
            if !self.ranged {
                return Err((FixtureError, None));
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            let mut headers = HashMap::new();
            headers.insert("content-range".to_string(), "bytes 0-0/1024".to_string());
            Ok(FixtureResponse::new(
                self.url,
                MapHeaders(headers),
                Arc::new(AtomicUsize::new(0)),
            ))
        }
    }

    /// Some signed URLs serve exactly one request. The metadata response is the
    /// one the download reuses, so it must reach the server first: a probe that
    /// went first would consume that single request and leave nothing to
    /// download. The probe therefore waits for the metadata response.
    #[tokio::test]
    async fn the_probe_is_not_sent_before_the_metadata_response() {
        let client = OrderingClient::default();
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(
            client.probes_sent_early.load(Ordering::SeqCst),
            0,
            "the probe was issued while the metadata response was still pending"
        );
        assert!(info.fast_download);
    }

    /// Records whether a ranged request is sent before the metadata one answered.
    #[derive(Clone, Default)]
    struct OrderingClient {
        metadata_answered: Arc<AtomicBool>,
        probes_sent_early: Arc<AtomicUsize>,
        body_reads: Arc<AtomicUsize>,
    }

    struct OrderingRequestBuilder {
        url: Url,
        ranged: bool,
        client: OrderingClient,
    }

    impl HttpClient for OrderingClient {
        type RequestBuilder = OrderingRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            OrderingRequestBuilder {
                url,
                ranged: range.is_some(),
                client: self.clone(),
            }
        }
    }

    impl HttpRequestBuilder for OrderingRequestBuilder {
        type Response = FixtureResponse;
        type RequestError = FixtureError;

        async fn send(self) -> PullResult<Self::Response, Self::RequestError> {
            let mut headers = HashMap::new();
            if self.ranged {
                if !self.client.metadata_answered.load(Ordering::SeqCst) {
                    self.client.probes_sent_early.fetch_add(1, Ordering::SeqCst);
                }
                headers.insert("content-range".to_string(), "bytes 0-0/1024".to_string());
            } else {
                // Hold the metadata attempt open so a concurrent probe would get
                // polled first; issuing it there is exactly what must not happen.
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.client.metadata_answered.store(true, Ordering::SeqCst);
                headers.insert("content-length".to_string(), "1024".to_string());
            }
            Ok(FixtureResponse::new(
                self.url,
                MapHeaders(headers),
                self.client.body_reads.clone(),
            )
            .with_status(Some(if self.ranged { 206 } else { 200 })))
        }
    }

    #[tokio::test]
    async fn exhausted_probe_retries_fall_back_to_a_single_stream() {
        // A probe that never answers must not fail a download whose metadata
        // request succeeded: after the bounded attempts the prefetch still
        // resolves, conservatively, as a single-stream download.
        let client = ProbeFixture::new(usize::MAX, true);
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let (info, _resp) = prefetch_within(&client, url, options()).await.unwrap();

        assert_eq!(
            client.probes(),
            PROBE_ATTEMPTS,
            "the probe must be attempted exactly probe_attempts times"
        );
        assert!(!info.fast_download);
        assert_eq!(
            info.range_probe,
            RangeProbe::Unknown,
            "a probe that never answered must not be reported as `no ranges`"
        );
    }

    /// Answers the metadata request from memory and lets the ranged probe reach a
    /// real server that accepts the connection and then never replies: the case
    /// where the request is delivered but no answer ever arrives.
    #[cfg(feature = "reqwest")]
    #[derive(Clone, Debug)]
    struct HangingProbeClient {
        /// Address of the server that accepts and stays silent.
        addr: std::net::SocketAddr,
        /// Ranged requests sent so far, including the ones that timed out.
        attempts: Arc<AtomicUsize>,
    }

    #[cfg(feature = "reqwest")]
    impl HangingProbeClient {
        fn new(addr: std::net::SocketAddr) -> Self {
            Self {
                addr,
                attempts: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn probes(&self) -> usize {
            self.attempts.load(Ordering::SeqCst)
        }
    }

    #[cfg(feature = "reqwest")]
    impl HttpClient for HangingProbeClient {
        type RequestBuilder = HangingProbeRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            HangingProbeRequestBuilder {
                url,
                ranged: range.is_some(),
                client: self.clone(),
            }
        }
    }

    #[cfg(feature = "reqwest")]
    struct HangingProbeRequestBuilder {
        url: Url,
        ranged: bool,
        client: HangingProbeClient,
    }

    #[cfg(feature = "reqwest")]
    impl HttpRequestBuilder for HangingProbeRequestBuilder {
        type Response = FixtureResponse;
        type RequestError = FixtureError;

        async fn send(self) -> PullResult<Self::Response, Self::RequestError> {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            if !self.ranged {
                let mut headers = HashMap::new();
                headers.insert("content-length".to_string(), "1024".to_string());
                return Ok(FixtureResponse::new(
                    self.url,
                    MapHeaders(headers),
                    Arc::new(AtomicUsize::new(0)),
                ));
            }

            self.client.attempts.fetch_add(1, Ordering::SeqCst);
            let mut stream = tokio::net::TcpStream::connect(self.client.addr)
                .await
                .map_err(|_| (FixtureError, None))?;
            stream
                .write_all(b"GET /probe HTTP/1.1\r\nRange: bytes=0-0\r\n\r\n")
                .await
                .map_err(|_| (FixtureError, None))?;
            // The server holds the connection open without answering, so this
            // read stays pending and only the probe's timeout can end the
            // attempt.
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf).await;
            Err((FixtureError, None))
        }
    }

    /// A server that accepts a connection and never answers must not keep the
    /// prefetch waiting forever: the probe is bounded by its total time budget,
    /// so the first hanging attempt spends it, and range support is reported as
    /// unknown.
    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn a_probe_that_never_answers_times_out_into_a_single_stream() {
        use tokio::net::TcpListener;

        // Hold every accepted connection open without writing a byte.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                // Keep the connection open without answering: the probe waits for
                // a response that never comes.
                tokio::spawn(async move {
                    let _socket = socket;
                    std::future::pending::<()>().await;
                });
            }
        });

        let client = HangingProbeClient::new(addr);
        let url = Url::parse(&format!("http://{addr}/file.bin")).unwrap();
        let started = std::time::Instant::now();
        let (info, _resp) = prefetch_within(
            &client,
            url,
            PrefetchOptions::new(
                Duration::from_millis(100),
                METADATA_TIMEOUT,
                PROBE_ATTEMPTS,
                PROBE_GAP,
            ),
        )
        .await
        .expect("a hanging probe must not fail a prefetch whose metadata arrived");
        let elapsed = started.elapsed();

        assert!(!info.fast_download, "the fast path needs a range answer");
        assert_eq!(
            info.range_probe,
            RangeProbe::Unknown,
            "a timed-out probe leaves range support unknown"
        );
        assert_eq!(
            info.size, 1024,
            "the metadata request still supplies the size"
        );
        assert_eq!(
            client.probes(),
            1,
            "a hanging attempt spends the probe's single budget, so it is not retried"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the probe must end once its total budget is spent, took {elapsed:?}"
        );
        server.abort();
    }

    /// A client whose metadata request reaches a real server that accepts the
    /// connection and never answers, while the ranged probe answers at once with
    /// no range support. The metadata budget is the only thing under test.
    #[cfg(feature = "reqwest")]
    #[derive(Clone, Debug)]
    struct SilentMetadataClient {
        /// Address of the server that accepts and stays silent.
        addr: std::net::SocketAddr,
    }

    #[cfg(feature = "reqwest")]
    impl HttpClient for SilentMetadataClient {
        type RequestBuilder = SilentMetadataRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            SilentMetadataRequestBuilder {
                url,
                ranged: range.is_some(),
                addr: self.addr,
            }
        }
    }

    #[cfg(feature = "reqwest")]
    struct SilentMetadataRequestBuilder {
        url: Url,
        ranged: bool,
        addr: std::net::SocketAddr,
    }

    #[cfg(feature = "reqwest")]
    impl HttpRequestBuilder for SilentMetadataRequestBuilder {
        type Response = FixtureResponse;
        type RequestError = FixtureError;

        async fn send(self) -> PullResult<Self::Response, Self::RequestError> {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            if self.ranged {
                // A plain `200` without `Content-Range`: no ranges, so the probe
                // resolves without waiting on the silent server.
                return Ok(FixtureResponse::new(
                    self.url,
                    MapHeaders(HashMap::new()),
                    Arc::new(AtomicUsize::new(0)),
                ));
            }

            let mut stream = tokio::net::TcpStream::connect(self.addr)
                .await
                .map_err(|_| (FixtureError, None))?;
            stream
                .write_all(b"GET /file.bin HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .map_err(|_| (FixtureError, None))?;
            // The server holds the connection open without answering, so this read
            // stays pending and only the metadata timeout can end the attempt.
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf).await;
            Err((FixtureError, None))
        }
    }

    /// A metadata request that is accepted but never answered must fail once its
    /// budget is spent, so the caller's retries can run, instead of parking the
    /// resolve step on a dead socket forever.
    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn a_metadata_request_that_never_answers_times_out() {
        use tokio::net::TcpListener;

        // Hold every accepted connection open without writing a byte.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _socket = socket;
                    std::future::pending::<()>().await;
                });
            }
        });

        let client = SilentMetadataClient { addr };
        let url = Url::parse(&format!("http://{addr}/file.bin")).unwrap();
        let budget = Duration::from_millis(100);
        let started = std::time::Instant::now();
        let result = prefetch_within(
            &client,
            url,
            PrefetchOptions::new(Duration::from_millis(50), budget, PROBE_ATTEMPTS, PROBE_GAP),
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err((HttpError::Timeout(timeout), None)) if timeout == budget),
            "a metadata request that never answered must time out, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the metadata budget must end the request, took {elapsed:?}"
        );
        server.abort();
    }

    /// Only a `206` with a valid `Content-Range` proves range support. A `200`
    /// with a stray header (or a `206` without one) must not open the fast path.
    #[tokio::test]
    async fn probe_requires_206_with_valid_content_range() {
        let url = Url::parse("http://example.com/file.bin").unwrap();

        let client = ProbeFixture::new(0, true)
            .with_probe_status(Some(200))
            .with_probe_range("bytes 0-0/1024");
        let (info, _) = prefetch_within(&client, url.clone(), options())
            .await
            .unwrap();
        assert_eq!(
            info.range_probe,
            RangeProbe::Unsupported,
            "a 200 answer is not a ranged answer even with a Content-Range header"
        );
        assert!(!info.fast_download);

        let client = ProbeFixture::new(0, false);
        let (info, _) = prefetch_within(&client, url.clone(), options())
            .await
            .unwrap();
        assert_eq!(
            info.range_probe,
            RangeProbe::Unsupported,
            "a 206 without Content-Range cannot prove range support"
        );

        let client = ProbeFixture::new(0, true).with_probe_status(None);
        let (info, _) = prefetch_within(&client, url, options()).await.unwrap();
        assert_eq!(
            info.range_probe,
            RangeProbe::Supported,
            "a custom backend with status() == None keeps the legacy header-only path"
        );
    }

    /// A custom backend that turns a 404/500 into `Ok` must not be read as a
    /// server that refuses ranges; the unexpected status is reported.
    #[tokio::test]
    async fn probe_unexpected_status_is_an_error() {
        for status in [404u16, 500] {
            let client = ProbeFixture::new(0, true).with_probe_status(Some(status));
            let url = Url::parse("http://example.com/file.bin").unwrap();
            let err = match prefetch_within(&client, url, options()).await {
                Ok((info, _)) => panic!(
                    "HTTP {status} must not be accepted as a probe answer, got {:?}",
                    info.range_probe
                ),
                Err((err, _)) => err,
            };
            assert!(
                matches!(err, HttpError::UnexpectedStatus { status: got, .. } if got == status),
                "expected UnexpectedStatus({status}), got {err:?}"
            );
        }
    }

    /// A probe `Content-Range` that is malformed or names bytes past the
    /// resource is a protocol error, not "no ranges".
    #[tokio::test]
    async fn probe_malformed_content_range_is_an_error() {
        let client = ProbeFixture::new(0, true).with_probe_range("bytes 0-149/120");
        let url = Url::parse("http://example.com/file.bin").unwrap();
        let err = match prefetch_within(&client, url, options()).await {
            Ok(_) => panic!("a malformed probe Content-Range must be refused"),
            Err((err, _)) => err,
        };
        assert!(
            matches!(err, HttpError::UnexpectedContentRange { .. }),
            "expected UnexpectedContentRange, got {err:?}"
        );
    }

    /// `Duration::MAX` overflows `Instant + Duration`; it must mean "no bound"
    /// rather than panicking.
    #[tokio::test]
    async fn probe_timeout_overflow_is_unbounded() {
        let client = ProbeFixture::new(0, true);
        let url = Url::parse("http://example.com/file.bin").unwrap();
        let (info, _) = prefetch_within(
            &client,
            url,
            PrefetchOptions::new(Duration::MAX, METADATA_TIMEOUT, PROBE_ATTEMPTS, PROBE_GAP),
        )
        .await
        .expect("an overflowing probe timeout must not panic");
        assert_eq!(info.range_probe, RangeProbe::Supported);
    }

    /// Headers exposing repeated `content-range` fields.
    #[derive(Debug)]
    struct DuplicateRangeHeaders(Vec<(&'static str, Vec<&'static str>)>);

    impl HttpHeaders for DuplicateRangeHeaders {
        type GetHeaderError = FixtureError;

        fn get(&self, header: &str) -> Result<Cow<'_, str>, Self::GetHeaderError> {
            self.0
                .iter()
                .find(|(name, _)| *name == header)
                .and_then(|(_, values)| values.first().copied())
                .map(Cow::Borrowed)
                .ok_or(FixtureError)
        }

        fn get_all(&self, header: &str) -> Vec<Cow<'_, str>> {
            self.0
                .iter()
                .find(|(name, _)| *name == header)
                .map(|(_, values)| values.iter().map(|value| Cow::Borrowed(*value)).collect())
                .unwrap_or_default()
        }
    }

    #[derive(Debug)]
    struct DuplicateRangeResponse {
        url: Url,
        headers: DuplicateRangeHeaders,
        status: Option<u16>,
    }

    impl HttpResponse for DuplicateRangeResponse {
        type Headers = DuplicateRangeHeaders;
        type ChunkError = FixtureError;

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
        ) -> impl Future<Output = Result<Option<bytes::Bytes>, Self::ChunkError>> + Send {
            std::future::ready(Ok(None))
        }
    }

    #[derive(Clone)]
    struct DuplicateRangeClient;

    struct DuplicateRangeRequestBuilder {
        url: Url,
        ranged: bool,
    }

    impl HttpClient for DuplicateRangeClient {
        type RequestBuilder = DuplicateRangeRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            DuplicateRangeRequestBuilder {
                url,
                ranged: range.is_some(),
            }
        }
    }

    impl HttpRequestBuilder for DuplicateRangeRequestBuilder {
        type Response = DuplicateRangeResponse;
        type RequestError = FixtureError;

        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            let headers = if self.ranged {
                DuplicateRangeHeaders(vec![("content-range", vec!["", "bytes 0-0/1024"])])
            } else {
                DuplicateRangeHeaders(vec![
                    ("content-length", vec!["1024"]),
                    ("content-range", vec!["", "bytes 0-99/1024"]),
                ])
            };
            std::future::ready(Ok(DuplicateRangeResponse {
                url: self.url,
                headers,
                status: Some(if self.ranged { 206 } else { 200 }),
            }))
        }
    }

    /// A blank first `Content-Range` field must not hide a second real one; a
    /// repeated field is rejected as a protocol error in both the metadata
    /// response and the probe.
    #[tokio::test]
    async fn duplicate_content_range_fields_are_rejected() {
        let url = Url::parse("http://example.com/file.bin").unwrap();
        let err = match prefetch_within(&DuplicateRangeClient, url.clone(), options()).await {
            Ok(_) => panic!("a duplicated metadata Content-Range must be refused"),
            Err((err, _)) => err,
        };
        assert!(
            matches!(err, HttpError::UnexpectedContentRange { ref range, .. } if range.contains("bytes 0-99/1024")),
            "expected UnexpectedContentRange from the metadata response, got {err:?}"
        );

        // Metadata succeeds; the probe response repeats the header.
        let client = DuplicateProbeClient;
        let err = match prefetch_within(&client, url, options()).await {
            Ok(_) => panic!("a duplicated probe Content-Range must be refused"),
            Err((err, _)) => err,
        };
        assert!(
            matches!(err, HttpError::UnexpectedContentRange { ref range, .. } if range.contains("bytes 0-0/1024")),
            "expected UnexpectedContentRange from the probe, got {err:?}"
        );
    }

    /// Serves a clean metadata `200` and a probe `206` with a repeated
    /// `Content-Range` field (the first one blank).
    #[derive(Clone)]
    struct DuplicateProbeClient;

    impl HttpClient for DuplicateProbeClient {
        type RequestBuilder = DuplicateProbeRequestBuilder;

        fn get(&self, url: Url, range: Option<fast_pull::ProgressEntry>) -> Self::RequestBuilder {
            DuplicateProbeRequestBuilder {
                url,
                ranged: range.is_some(),
            }
        }
    }

    struct DuplicateProbeRequestBuilder {
        url: Url,
        ranged: bool,
    }

    impl HttpRequestBuilder for DuplicateProbeRequestBuilder {
        type Response = DuplicateRangeResponse;
        type RequestError = FixtureError;

        fn send(
            self,
        ) -> impl Future<Output = PullResult<Self::Response, Self::RequestError>> + Send {
            let headers = if self.ranged {
                DuplicateRangeHeaders(vec![("content-range", vec!["", "bytes 0-0/1024"])])
            } else {
                DuplicateRangeHeaders(vec![("content-length", vec!["1024"])])
            };
            std::future::ready(Ok(DuplicateRangeResponse {
                url: self.url,
                headers,
                status: Some(if self.ranged { 206 } else { 200 }),
            }))
        }
    }
}
