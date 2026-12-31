# fast-down

[![GitHub last commit](https://img.shields.io/github/last-commit/fast-down/core/main)](https://github.com/fast-down/core/commits/main)
[![Test](https://github.com/fast-down/core/workflows/Test/badge.svg)](https://github.com/fast-down/core/actions)
[![codecov](https://codecov.io/gh/fast-down/core/branch/main/graph/badge.svg)](https://codecov.io/gh/fast-down/core)
[![Latest version](https://img.shields.io/crates/v/fast-down.svg)](https://crates.io/crates/fast-down)
[![Documentation](https://docs.rs/fast-down/badge.svg)](https://docs.rs/fast-down)
[![License](https://img.shields.io/crates/l/fast-down.svg)](https://github.com/fast-down/core/blob/main/LICENSE)

`fast-down` is a fast, concurrent file downloader library built on top of the
[`fast_pull`](https://crates.io/crates/fast-pull) pull/push engine, with first-class
HTTP support.

**[Official Website (Simplified Chinese)](https://fd.s121.top/)**

## What this crate provides

`fast-down` re-exports the entire [`fast_pull`](https://crates.io/crates/fast-pull)
pull/push engine (the `download_single` / `download_multi` entry points, the `Puller`
and `Pusher` traits, and the file/memory pushers) and adds the following on top of it:

1. **HTTP / reqwest puller** — `FastDownPuller` (with `FastDownPullerOptions`) is the
   default `Puller` for HTTP(S) sources. It builds on a `SmartRedirectClient` that
   follows redirects _manually_ so it can honor the `Referrer-Policy` header and strip
   resource-specific headers (`Origin` / `Authorization` / `Cookie`) on cross-origin
   hops, per RFC 9110 §15.4.
2. **URL info resolution** — `UrlInfo` and `FileId` capture a resource's size, suggested
   filename, content type, range support, and a stable identity derived from the
   `ETag` / `Last-Modified` headers, which validates resumable downloads.
3. **Proxy support** — the `Proxy` enum selects no proxy, the system proxy, or a custom
   proxy URL for outgoing requests.
4. **Result + event stream** — download functions return a `DownloadResult` whose
   `event_chain` receiver disconnects once the pipeline has fully flushed; awaiting
   that disconnect is the completion signal (no separate join handle).

Supporting building blocks (behind feature flags) include the backend-agnostic
`http` module (`HttpClient` traits, `HttpPuller`, `Prefetch`, `ContentDisposition`,
`HttpError`) and the `reqwest` module (`SmartRedirectClient`,
`ManualRedirectRequestBuilder`).

## Features

- `http` — the backend-agnostic `http` module: the `HttpClient` trait family,
  `HttpPuller`, `Prefetch`, and `HttpError`. It ships no client of its own.
- `reqwest` — the `reqwest` backend on top of `http`: `SmartRedirectClient` and
  `ManualRedirectRequestBuilder`, with manual RFC 9110 redirect handling.
- `fast-puller` — `FastDownPuller`, the default HTTP puller, and
  `FastDownPullerOptions`. Enables `reqwest` (and with it `http`) and the
  `reqwest` `system-proxy` support that `Proxy::System` relies on, so the system
  proxy is honoured as soon as this feature is on.
- `socks` — `reqwest`'s SOCKS proxy support (also enables `fast-puller`). A
  `Proxy::Custom` URL using `socks4://`, `socks4a://`, `socks5://` or
  `socks5h://` is only accepted when `socks` is enabled; without `socks`,
  client construction rejects it. Unsupported proxy schemes and proxy URLs
  without a host are rejected at construction rather than being silently
  ignored into a direct connection.
- `http2` — `reqwest`'s HTTP/2 support for the clients a puller builds (also
  enables `fast-puller`). HTTP/1.1 remains available when it is off.
- `reqwest-tls` — the TLS backend (enables `fast-puller` and `reqwest`'s
  `default-tls`). **HTTPS downloads need it**: `fast-puller` alone builds a
  client that speaks plain HTTP only. `accept_invalid_certs` and
  `accept_invalid_hostnames` on `FastDownPullerOptions` also require this
  feature; without it client construction fails instead of silently ignoring
  the flags. TLS is opt-in so a build that only fetches over plain HTTP stays
  small and free of a TLS stack.
- `cookie-store` — a shared cookie jar (`CookieStore`) for the clients a puller
  builds and for its clones (enables `fast-puller` and `reqwest`'s `cookies`).
  Pass the same `CookieStore` to the prefetch client and the puller so cookies
  set during prefetch are sent on the download.
- `serde` — `Serialize` / `Deserialize` for `UrlInfo` and `FileId`.
- `sanitize-filename` — `UrlInfo::filename()`.
- `getifaddrs` — enables `get_available_local_ips()`, a helper that enumerates
  the host's UP, non-loopback, non-virtual, non-link-local, non-unspecified
  local IP addresses for multi-interface setups. It is only an enumeration
  helper: source address rotation is driven by
  `FastDownPullerOptions::available_ips` and does not require this feature.
  The module is only compiled on non-wasm targets, where network interfaces
  exist.
- `file` — re-exports `fast-pull`'s file pushers such as `StdFilePusher`.

## Proxy, credentials and Debug output

`Proxy<T>` selects no proxy (`Proxy::No`), the system proxy (`Proxy::System`, the
default), or a custom proxy URL (`Proxy::Custom`). Custom URLs may embed
`user:password@` credentials, so `Proxy`'s `Debug` never prints the custom value:
it renders `Custom(<redacted>)` and leaves the rest (`No` / `System`) unchanged.
A scheme-less custom proxy string (for example `user:password@host:8080`) is
normalized as `http://` before validation and logging, matching reqwest. Only
`http://`/`https://` proxy URLs are supported; SOCKS4/SOCKS5 proxy URLs require
the `socks` feature (which enables `fast-puller`), and without it (or for any
other scheme, or a proxy URL without a host) `build_client` rejects the
configuration instead of letting reqwest silently connect directly. Proxy
validation errors never echo the original URL or its credentials.
Proxy credentials must be carried in the `Proxy::Custom` URL (for example
`http://user:password@host:port`); a `Proxy-Authorization` request header is
rejected by `build_client` with an explicit error instead of being silently
dropped.

`SmartRedirectClient` binds the credentials configured for a request (and its
initial `Referer` and custom `Host`) to the origin of the first request URL, or
to an origin set explicitly with `with_credential_origin`. A later request to
another origin — for example a range probe sent directly to a cross-origin
redirect target — does not receive them, and a cross-origin redirect strips
them for the rest of the chain. Its inner `reqwest::Client` must not carry
credentials in its default headers, because reqwest reapplies default headers on
every hop; use `build_client` or `with_sensitive_headers` instead. A custom
`Host` header is extracted and managed per origin by `build_client`;
`Content-Length` and `Transfer-Encoding` request headers are rejected because a
download GET carries no body.

When the download URL is a cross-origin redirect target such as
`UrlInfo::final_url` resolved by prefetching a different URL, the configured
credentials belong to the **original** URL's origin. Pass that URL to
`FastDownPuller::new_with_credential_origin` or the chainable
`FastDownPuller::with_credential_origin` (or call
`SmartRedirectClient::with_credential_origin` on the client returned by
`build_client`); otherwise the puller binds the credentials to `final_url`'s
origin and sends them to the cross-origin target. Callers that strip credential
headers themselves while resolving `final_url` can instead build the download
headers without credentials.

`UrlInfo`, `FastDownPuller`, and `FastDownPullerOptions` also redact credentials
in their `Debug` output: request headers keep their names and non-sensitive
values, while sensitive values (`Authorization`, `Cookie`, API keys and similar
credential-shaped headers) are masked (for example `Authorization: Bearer
<redacted>`), and a `Referer` URL keeps its path and query parameter names while
hiding query values. URLs keep scheme, host, port, path and query parameter names
while dropping userinfo and fragment and hiding query values as `<redacted>` — so a
presigned `X-Amz-Signature` value never reaches a log. An opaque or hostless URL
(for example `user:password@host:port`, which parses as a URL with an opaque
scheme) is rendered as `<redacted>` as a whole, since there is no userinfo field
the URL API could clear. `FastDownPuller`'s proxy
field applies that same URL redaction (after normalizing a scheme-less proxy to
`http://`, so its userinfo is dropped); the `Proxy` enum's own `Debug` is
stricter and prints `Custom(<redacted>)`. Use `FastDownPuller::headers()`
(`&self -> &HeaderMap`) when you need the exact configured headers
programmatically; `Debug` deliberately does not expose their sensitive values.
`accept_invalid_certs` and `accept_invalid_hostnames` are honoured only when the
`reqwest-tls` feature is enabled; otherwise client construction returns an
error.

## Example

Download a file concurrently to disk. This requires the `fast-puller` feature
(which also enables `reqwest` and `http`), the `file` feature, and — because the
URL below is `https` — the `reqwest-tls` feature, plus a network connection, so
the block is marked `no_run` to compile it without making a real network request.
The fallback `main` keeps the example compilable when rustdoc checks a feature
combination that does not provide those APIs:

```rust,no_run
#[cfg(all(feature = "fast-puller", feature = "file"))]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::Duration;
    use url::Url;

    use fast_down::http::{Prefetch, PrefetchOptions};
    use fast_down::multi::{DownloadOptions, download_multi};
    use fast_down::single::{self, download_single};
    use fast_down::{
        Event, Proxy, StdFilePusher,
        fast_puller::{CookieStore, FastDownPuller, FastDownPullerOptions, build_client},
    };

    let url = Url::parse("https://example.com/large.bin")?;
    // Resolve the size and range support before splitting the file into
    // chunks: `0..u64::MAX` is not "the rest of the file" to the engine, it is
    // a chunk the server keeps answering with 416.
    let client = build_client(
        Default::default(),
        Proxy::System,
        false,
        false,
        &CookieStore::default(),
        None,
        10,
        Duration::from_secs(10),
    )?;
    let (info, response) = client
        .prefetch(
            url.clone(),
            PrefetchOptions::new(
                Duration::from_secs(10),
                Duration::from_secs(60),
                3,
                Duration::from_millis(200),
            ),
        )
        .await
        // The pull result carries the optional `Retry-After`; the error is what
        // the caller acts on.
        .map_err(|(error, _retry_after)| error)?;
    // The prefetched response is passed to the download entry point instead of
    // being stored in the puller: only the pull that starts at byte 0 consumes
    // it, so a resumed download starting later drops it without pinning the
    // connection.

    let file = tokio::fs::File::create("large.bin").await?;
    // Pre-size the file when the size is known; `0` lets it grow otherwise.
    // The last argument fsyncs on flush.
    let pusher = StdFilePusher::new(file, info.size, /* sync_all */ false).await?;

    let puller = FastDownPuller::new(FastDownPullerOptions {
        url: info.final_url.clone(),
        headers: Arc::new(Default::default()),
        proxy: Proxy::System,
        accept_invalid_certs: false,
        accept_invalid_hostnames: false,
        cookie_store: Default::default(),
        file_id: info.file_id.clone(),
        available_ips: Arc::from(Vec::<std::net::IpAddr>::new()),
        max_redirects: 10,
        connect_timeout: Duration::from_secs(10),
    })?
    // The credentials configured for `url` belong to its origin, not to the
    // possibly cross-origin `final_url` the download starts from.
    .with_credential_origin(&url)?;

    // A known size plus range support is the multi-stream path; a server that
    // refuses ranges (or never declared a size) needs the single-stream one.
    let result = if info.fast_download {
        download_multi(
            puller,
            Some(response),
            pusher,
            DownloadOptions {
                download_chunks: vec![0..info.size],
                concurrent: 8,
                retry_gap: Duration::from_secs(1),
                pull_timeout: Duration::from_secs(30),
                stall_timeout: Duration::from_secs(60),
                push_queue_cap: 1024,
                min_chunk_size: 1 << 20,
                max_speculative: 3,
                max_unproductive_pushes: 3,
            },
        )
    } else {
        download_single(
            puller,
            Some(response),
            pusher,
            single::DownloadOptions {
                retry_gap: Duration::from_secs(1),
                push_queue_cap: 1024,
                stall_timeout: Duration::from_secs(60),
                max_unproductive_attempts: 3,
                max_unproductive_pushes: 3,
            },
        )
    };

    // The event stream is how a failure surfaces. Draining it without looking,
    // or dropping `result`, silently turns a failed download into a clean exit.
    // A pull, push or flush error is usually a single failed attempt: the engine
    // retries it, so seeing one does not mean the download failed. A sink can
    // mark an error as permanent (`fast_down::PushError::is_irrecoverable`):
    // such a push or flush error is reported once and ends the session at once,
    // skipping the final flush. The session reports failure by being cancelled
    // instead — `is_aborted()` is what turns a terminal outcome (after
    // `Stalled` or a permanent error, for example) into an error.
    //
    // One case escapes both signals: a single-stream download whose length was
    // never declared stops at EOF, so a body that was cut short looks exactly
    // like a complete one and `is_aborted()` stays false. That is why the size
    // is checked below whenever the prefetch knew it.
    while let Ok(event) = result.recv().await {
        match event {
            Event::PullError(_, error) => eprintln!("pull attempt failed: {error}"),
            Event::PushError(_, _, error) => eprintln!("push attempt failed: {error}"),
            Event::FlushError(error) => eprintln!("flush attempt failed: {error}"),
            Event::Stalled(timeout) => eprintln!("no progress for {timeout:?}"),
            _ => {}
        }
    }
    if result.is_aborted() {
        return Err(std::io::Error::other("download was aborted").into());
    }
    if info.size > 0 {
        let written = tokio::fs::metadata("large.bin").await?.len();
        if written != info.size {
            return Err(std::io::Error::other(format!(
                "the download ended after {written} of {} bytes",
                info.size
            ))
            .into());
        }
    }
    Ok(())
}

#[cfg(not(all(feature = "fast-puller", feature = "file")))]
fn main() {}
```

A sequential, single-threaded download uses
`fast_down::single::download_single` and `fast_down::single::DownloadOptions`
(which has `retry_gap`, `push_queue_cap`, `stall_timeout`,
`max_unproductive_attempts` for source restarts, and
`max_unproductive_pushes` for rejected pushes). The example above switches to it
whenever the
resource's size or range support is unknown, because the multi-stream entry
point needs the chunk list it can only build from both.

A custom `Pusher` error type must implement `fast_down::PushError`. Its
`is_irrecoverable` defaults to `false` (retry, bounded by
`max_unproductive_pushes` and `stall_timeout`); override it to `true` for a
failure the same sink can never recover from, such as a dead handle or a range
the destination cannot address. The engine then reports the error once, cancels
the session and skips the final flush.
