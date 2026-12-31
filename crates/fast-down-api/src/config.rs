use fast_down::{Merge, ProgressEntry, Proxy};
use inherit_config::InheritConfig;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt,
    net::IpAddr,
    ops::{Deref, DerefMut},
    path::PathBuf,
    time::Duration,
};

/// Request headers with a redacting [`fmt::Debug`].
///
/// The type is a transparent wrapper around a [`HashMap`] (serde treats it as
/// the same map), so it can be built with [`Headers::from`] or `.into()`:
///
/// ```
/// use fast_down_api::Headers;
/// use std::collections::HashMap;
///
/// let headers = Headers::from(HashMap::from([(
///     "Authorization".to_string(),
///     "Bearer secret".to_string(),
/// )]));
/// let debug = format!("{headers:?}");
/// assert!(debug.contains("Bearer <redacted>"));
/// assert!(!debug.contains("secret"));
/// ```
///
/// Its `Debug` output lists every header name and non-sensitive value, while
/// values of credential headers (`Authorization`, `Proxy-Authorization`,
/// `Cookie`, `Set-Cookie`, `X-Api-Key`, `X-Auth-Token`, `X-JFrog-Art-Api`, a
/// header named exactly `api` or ending in `-api`, and names containing
/// `cookie`, `token`, `secret`, `auth`, `key`, `signature`, `session`,
/// `password`, `passwd`, `pwd`, `credential`, `jwt`, `api-key` or `apikey`)
/// are masked. `Authorization` keeps its scheme prefix (`Bearer <redacted>`)
/// when the first token is all ASCII letters.
/// A `Referer` URL keeps its scheme, host, path and query parameter names but
/// hides query values as `<redacted>`; a query segment without a plain
/// parameter name is replaced as a whole.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Headers(pub HashMap<String, String>);

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut entries: Vec<_> = self.0.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let mut map = f.debug_map();
        for (name, value) in entries {
            let shown = debug_header_value(name, value);
            map.entry(name, &shown);
        }
        map.finish()
    }
}

impl Deref for Headers {
    type Target = HashMap<String, String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Headers {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<HashMap<String, String>> for Headers {
    fn from(value: HashMap<String, String>) -> Self {
        Self(value)
    }
}

impl<S: std::hash::BuildHasher + Default> From<Headers> for HashMap<String, String, S> {
    fn from(value: Headers) -> Self {
        value.0.into_iter().collect()
    }
}

impl FromIterator<(String, String)> for Headers {
    fn from_iter<T: IntoIterator<Item = (String, String)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

/// Render a sensitive header value with its credential masked.
///
/// Mirrors `fast-down`'s rule: only `Authorization` may keep its scheme, and
/// only when the first token is non-empty and entirely ASCII letters. Any other
/// sensitive header — including a malformed `Authorization` whose first token
/// is not a scheme — is rendered as `<redacted>` as a whole, so no part of a
/// credential value can leak.
fn redacted_header_value(name: &str, value: &str) -> String {
    if name.eq_ignore_ascii_case("authorization")
        && let Some(index) = value.find(char::is_whitespace)
    {
        let scheme = &value[..index];
        if !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphabetic()) {
            return format!("{scheme} <redacted>");
        }
    }
    "<redacted>".to_string()
}

/// Render one header value for [`Headers`]'s `Debug`.
///
/// Credential-shaped headers are masked using the shared predicate from
/// `fast-down`, so the redaction and cross-origin stripping rules cannot drift.
/// A `Referer` URL keeps scheme, host and path but hides its query values (a
/// page URL can carry a signed query). Other values stay verbatim so a
/// misconfigured non-sensitive header is diagnosable.
fn debug_header_value(name: &str, value: &str) -> String {
    if fast_down::reqwest::is_sensitive_header(name) {
        return redacted_header_value(name, value);
    }
    if name.eq_ignore_ascii_case("referer") {
        return redacted_referer_value(value);
    }
    value.to_string()
}

/// Hide the query values of a `Referer` header while keeping parameter names.
///
/// Matches `fast-down`'s `redacted_url`: segments are split on `&` and `;`, a
/// segment with a plain parameter name keeps `name=<redacted>`, and anything
/// else (a bare token, or a name with URL/whitespace delimiters) is replaced as
/// a whole so no part of it leaks as a name.
fn redacted_referer_value(value: &str) -> String {
    let Ok(url) = url::Url::parse(value) else {
        return "<redacted>".to_string();
    };
    let mut cleaned = url.clone();
    let _ = cleaned.set_username("");
    let _ = cleaned.set_password(None);
    cleaned.set_query(None);
    cleaned.set_fragment(None);
    let base = cleaned.to_string();
    let Some(query) = url.query().filter(|query| !query.is_empty()) else {
        return base;
    };
    let redacted = query
        .split(['&', ';'])
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) if is_query_param_name(name) => format!("{name}=<redacted>"),
            _ => "<redacted>".to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    if redacted.is_empty() {
        base
    } else {
        format!("{base}?{redacted}")
    }
}

/// Whether `name` looks like a plain query parameter name worth keeping in a
/// redacted URL. Mirrors `fast-down`'s predicate.
fn is_query_param_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~[]%".contains(&byte))
}

/// File write method for downloaded data.
///
/// - `Mmap`: memory-mapped I/O (fastest, default)
/// - `Std`: buffered standard file I/O
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WriteMethod {
    /// Memory-mapped I/O (fastest, default).
    #[default]
    Mmap,
    /// Buffered standard file I/O.
    Std,
}

/// Configuration for a download task.
///
/// Every field except [`Config::save_dir`] has a sensible default; see
/// [`Config::default`] for values. `save_dir` is required for a new download;
/// resuming a pinned `.fd` takes the directory from that file instead.
#[derive(Debug, Clone, Serialize, Deserialize, InheritConfig)]
#[config(partial_attr(
    doc = "Layered, optional configuration for a download.\n\nUnset fields fall back to [`Config::default`]."
))]
#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    /// Directory the output file is saved to.
    ///
    /// Required for a new download. Resuming a pinned `.fd` ignores it: the pair's
    /// own directory is the destination (see [`crate::State::at_path`]).
    pub save_dir: PathBuf,

    /// Derive the output file name from the response's name and content type.
    pub parse_filename: bool,

    /// Output file name. Used as the output name after the platform's file-name
    /// rules are applied — invalid characters are replaced and the name is
    /// capped at 248 characters — unless [`Config::parse_filename`] also treats
    /// it as a template.
    ///
    /// With [`Config::parse_filename`] enabled, the template is expanded in two
    /// passes:
    ///
    /// 1. chrono `strftime` `%`-sequences against the **local** time, so
    ///    `%Y-%m-%d` becomes the current date.
    /// 2. The `{host}`, `{parent_path}`, `{file_name}`, `{file_stem}` and
    ///    `{file_ext}` placeholders, in a single pass over the already
    ///    time-expanded string. A placeholder that arrives *inside* a
    ///    substituted value (for example a remote file name containing
    ///    `{file_ext}`) is left literal.
    ///
    /// Time expansion is all-or-nothing: if any `%`-sequence is invalid (`%Q`,
    /// a lone trailing `%`), the time pass is skipped and the template is kept
    /// verbatim, while the `{...}` placeholders still expand. A `%` inside a
    /// placeholder's value is never re-expanded, because placeholders are
    /// substituted after the time pass.
    ///
    /// # Time-dependent names and resume
    ///
    /// The default state file is `<final>.fd`, derived from the resolved output
    /// path. A `%`-bearing template therefore makes that location depend on the
    /// moment the path is resolved: state written yesterday lands under
    /// yesterday's date, today's [`crate::State::new`] probes today's path,
    /// finds nothing, and silently restarts a full download. The same template
    /// also resolves differently in different time zones and on different days,
    /// so callers must not cache the resolved path across such a change.
    ///
    /// To resume a run that used a `%`-bearing template, pin the state file
    /// with [`crate::State::at_path`] instead of relying on the default
    /// `<final>.fd` location.
    pub filename: String,

    /// Number of threads. Recommended: `32` / `16` / `8`. More threads does not always mean faster.
    #[config(default = 32)]
    pub threads: usize,

    /// Proxy setting. Supports https, http, and socks5 proxies.
    ///
    /// A proxy URL can carry `user:password@`. This value belongs to the
    /// configuration a run persists in its `.fd` state file (see
    /// [`Record`](crate::Record)), so those credentials are written to disk in
    /// plain text next to the output for as long as that file exists.
    pub proxy: Proxy<String>,

    /// Custom request headers.
    ///
    /// These are part of the configuration persisted in the `.fd` state file
    /// (see [`Record`](crate::Record)): a credential header such as
    /// `Authorization` or `Cookie` is written there in plain text, and a later
    /// run that passes no headers of its own resumes with the recorded ones.
    ///
    /// In [`PartialConfig`], pass `None` (or an empty [`Headers`] map, which is
    /// treated as not provided) to inherit the headers recorded in a resumed
    /// `.fd`. The map is replaced as a whole when a non-empty map is passed;
    /// individual header names are not merged.
    ///
    /// The field uses [`Headers`], a transparent wrapper around
    /// [`HashMap<String, String>`] with a redacting `Debug` implementation:
    /// build it with `Headers::from(map)` or `map.into()`.
    ///
    /// When resuming a pinned `.fd` ([`State::at_path`](crate::State::at_path)),
    /// the recorded headers are also merged into the prefetch probe. Without a
    /// pin the `.fd` location is not known until after the probe, so the probe
    /// uses only the caller's headers and the recorded ones apply to the
    /// download itself; pass headers needed just to probe, or pin the state
    /// file.
    pub headers: Headers,

    /// Minimum chunk size in bytes. Recommended: `1024 * 1024`
    ///
    /// - Chunks that are too small may cause heavy contention.
    /// - When chunking is no longer possible, speculative mode is used.
    #[config(default = 1024 * 1024)]
    pub min_chunk_size: u64,

    /// Whether to ensure data is fully flushed to disk. Recommended: `false`
    ///
    /// Set to `true` only if you need to power off immediately after download.
    pub sync_all: bool,

    /// Require the whole file size to be reserved on disk before downloading.
    /// Recommended: `false`
    ///
    /// `true` reserves the space up front: the file stays in fewer fragments,
    /// and a full disk is reported before any bytes are fetched instead of
    /// halfway through. The cost depends on the platform: `fallocate` on Unix
    /// and `SetFileValidData` on Windows reserve the space instantly, but
    /// without them the fallback writes zeros across the whole file, which
    /// takes as long as a full-size write pass. A failed reservation is
    /// reported as [`crate::Event::AllocError`] and does not stop the download.
    ///
    /// `false` reserves only through a platform fast path (`fallocate` /
    /// `SetFileValidData`) when one is available, and reserves nothing at all
    /// otherwise: the file grows on demand and is never zero-filled. That keeps
    /// a sparse file sparse, but a full disk then surfaces mid-download.
    ///
    /// `SetFileValidData` needs the `SeManageVolumePrivilege`, which is
    /// enabled automatically when available; without it Windows falls back to
    /// the zero-fill path described above when `pre_alloc` is `true`.
    pub pre_alloc: bool,

    /// Write buffer size in bytes. Recommended: `16 * 1024 * 1024`
    ///
    /// - Only effective for [`WriteMethod::Std`], and also used and validated
    ///   when [`WriteMethod::Mmap`] is configured but falls back to `Std` (a
    ///   non-ranged or unknown-size download, or a 32-bit target). Ignored only
    ///   when `Mmap` is actually chosen. Reduces the number of `write` syscalls
    ///   by batching small writes into larger ones via `BufWriter`.
    /// - Must be at least `1`; an unusable value fails the build with
    ///   [`crate::Event::BuildPusherError`] instead of silently disabling buffering.
    #[config(default = 16 * 1024 * 1024)]
    pub write_buffer_size: usize,

    /// Cache high watermark in bytes. Recommended: `16 * 1024 * 1024`
    ///
    /// When the byte merge buffer reaches this size, a merge flush is triggered
    /// to reduce the buffer to `cache_low_watermark` or below.
    ///
    /// - Only effective for [`WriteMethod::Std`], and also used and validated
    ///   when [`WriteMethod::Mmap`] is configured but falls back to `Std` (a
    ///   non-ranged or unknown-size download, or a 32-bit target). Ignored only
    ///   when `Mmap` is actually chosen.
    /// - Must be at least `1` and no smaller than `cache_low_watermark`; an
    ///   unusable value fails the build instead of silently disabling eviction.
    #[config(default = 16 * 1024 * 1024)]
    pub cache_high_watermark: usize,

    /// Cache low watermark in bytes. Recommended: `8 * 1024 * 1024`
    ///
    /// After a merge flush, the byte merge buffer size is reduced to this level or below.
    ///
    /// - Only effective for [`WriteMethod::Std`], and also used and validated
    ///   when [`WriteMethod::Mmap`] is configured but falls back to `Std` (a
    ///   non-ranged or unknown-size download, or a 32-bit target). Ignored only
    ///   when `Mmap` is actually chosen.
    /// - Must not exceed `cache_high_watermark`.
    #[config(default = 8 * 1024 * 1024)]
    pub cache_low_watermark: usize,

    /// Write queue capacity, counted in **chunks** (queue slots), not bytes.
    /// Recommended: `10240`
    ///
    /// When the download threads fill the write queue, backpressure slows the
    /// downloads down instead of letting the queue grow without bound. The bytes
    /// held are not bounded by this value: each slot carries one chunk handed
    /// over by the puller, and a chunk may pin the whole buffer it was sliced
    /// from, so the in-flight memory is roughly `write_queue_cap × chunk size`.
    /// The queue also preallocates every slot when the run starts, so a huge
    /// value is an upfront allocation rather than a hint; values are clamped to
    /// `1..=1048576` and `0` is treated as `1`.
    #[config(default = 10240)]
    pub write_queue_cap: usize,

    /// Default retry interval after a request failure. Recommended: `500ms`
    ///
    /// This gap is the caller's own choice and is the baseline whenever the
    /// server gives no `Retry-After`, and the minimum when it does. How a
    /// server-provided value is applied depends on the phase:
    ///
    /// - **Prefetch** ([`crate::State::build`]): the header is clamped to one
    ///   minute and the wait is the longer of that value and this gap. The
    ///   header is untrusted, and the attempt it delays cannot be cancelled, so
    ///   an unclamped `503 + Retry-After: 3600` would park the build — and, in
    ///   a [`crate::Queue`], the slot — for an hour. A server value below this
    ///   gap (including `Retry-After: 0`) cannot shorten the wait.
    /// - **Download** (the `fast-pull` engines): the header is clamped to the
    ///   same one-minute ceiling by the HTTP layer, and the engine sleeps the
    ///   longer of that clamped value and this gap; `Retry-After: 0` therefore
    ///   still waits this gap. A wait longer than [`Config::stall_timeout`] is
    ///   simply a period with no accepted chunk, so such a run ends as
    ///   [`Event::Stalled`](crate::Event::Stalled) rather than sleeping
    ///   indefinitely; set `stall_timeout` (or `Duration::ZERO` to disable that
    ///   guard) with this in mind.
    #[config(default = Duration::from_millis(500))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub retry_gap: Duration,

    /// Maximum time for one pull attempt to produce its stream, and for each
    /// subsequent wait for the next chunk. Recommended: `5s`
    ///
    /// The request timer starts when the request is issued and includes DNS
    /// resolution, the TCP connect, the TLS handshake and waiting for the
    /// response headers; it ends only once the pull has a stream. It is per
    /// attempt and does not include any backoff before the retry.
    ///
    /// This is independent of [`Config::connect_timeout`]. If `pull_timeout` is
    /// shorter, a connection that is merely slow is cut by it first. A timeout is
    /// not followed by [`Config::retry_gap`]: the wait already consumed this
    /// budget, so the worker rebuilds and re-requests the range without an extra
    /// backoff (`retry_gap` paces request failures and stream errors, not this
    /// stall). That is faster failure, at the cost of never finishing against a
    /// source whose handshake legitimately exceeds it. `ZERO` disables the guard,
    /// so a source that accepts the connection but never sends a response head
    /// has no upper bound; [`Config::stall_timeout`] or cancellation is then the
    /// only way out.
    ///
    /// Only the ranged (multi-threaded) path applies this. The single-stream
    /// fallback has no per-request timeout and relies on
    /// [`Config::stall_timeout`] alone.
    #[config(default = Duration::from_secs(5))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub pull_timeout: Duration,

    /// Give up once the run has made no progress for this long. Recommended: `60s`
    ///
    /// Counted from the last progress — an accepted chunk, a completed write, or
    /// the prefix a failed write already persisted — not from the last failure: a
    /// burst of retries inside the window keeps the download alive, while a
    /// source that has stopped producing bytes ends the run with
    /// [`Event::Stalled`](crate::Event::Stalled). Like every engine give-up, the
    /// run terminates as
    /// [`TerminationReason::Failed`](crate::TerminationReason::Failed) when every
    /// byte was already recorded (there is nothing left to resume) and as
    /// [`TerminationReason::Incomplete`](crate::TerminationReason::Incomplete)
    /// otherwise.
    ///
    /// The same window also bounds retrying a final flush, but it starts at the
    /// first failure after the last beat rather than at the last progress
    /// itself, and it restarts on every beat of the progress clock (for a leaf
    /// sink, every byte its flush reports as written): a flush that keeps
    /// reporting a prefix is never cut off, and one that reports nothing is
    /// abandoned after `stall_timeout`, reporting [`Event::Stalled`](crate::Event::Stalled)
    /// like the stall timer. When this window is disabled, a flush that keeps
    /// failing without moving anything is still bounded by
    /// [`Config::max_unproductive_pushes`]. A flush ended by that bound ends with
    /// [`TerminationReason::Failed`](crate::TerminationReason::Failed) when
    /// every byte was already written and with
    /// [`TerminationReason::Incomplete`](crate::TerminationReason::Incomplete)
    /// otherwise (the unflushed tail is re-fetched on resume); with both bounds
    /// disabled only the caller's cancellation ends it, as
    /// [`TerminationReason::Cancelled`](crate::TerminationReason::Cancelled).
    /// The `.part`/`.fd` pair is left on disk either way, so a later resume
    /// continues from the accepted bytes; a pair this run created that holds no
    /// recorded progress is removed on cancellation or engine give-up.
    /// [`Duration::ZERO`] disables the guard.
    #[config(default = Duration::from_secs(60))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub stall_timeout: Duration,

    /// How many consecutive single-stream restarts may fail to make progress
    /// before the run is abandoned. Recommended: `3`
    ///
    /// A pull error that leaves the stream unusable restarts the attempt from
    /// byte 0 (a server without range support has no cursor to resume from). A
    /// source that keeps delivering the same prefix and failing would otherwise
    /// restart forever, and every delivered chunk keeps
    /// [`Config::stall_timeout`] from firing. Every attempt that ends without
    /// getting past the furthest byte reached so far counts here — a failed
    /// request, an irrecoverable stream error, or a stream that ends early — and
    /// after this many pile up the run makes one more attempt; when that one also
    /// makes no progress the run is cancelled, ending as
    /// [`TerminationReason::Incomplete`](crate::TerminationReason::Incomplete)
    /// when the record is incomplete and as
    /// [`TerminationReason::Failed`](crate::TerminationReason::Failed) when every
    /// byte was already recorded. `1` therefore means a single retry.
    ///
    /// Only the single-stream path uses this counter for pull restarts. A ranged
    /// (`fast_download`) download has its own sink-side bound,
    /// [`Config::max_unproductive_pushes`]; its workers have no per-range
    /// attempt limit, so a source that delivers nothing is stopped by
    /// [`Config::stall_timeout`], while a delivered prefix advances the range's
    /// cursor and the range still completes.
    ///
    /// `0` disables the bound, leaving [`Config::stall_timeout`] as the only
    /// limit.
    #[config(default = 3)]
    pub max_unproductive_attempts: u32,

    /// How many consecutive zero-progress writes a download tolerates before it
    /// is abandoned. Recommended: `3`
    ///
    /// Both engines use this for the sink side. It counts pushes the sink
    /// rejected without persisting a single byte; a push that writes a prefix
    /// counts as progress and resets the count, and so does a write the sink
    /// reports through its progress listener. After this many consecutive
    /// failures the run makes one more attempt; when that one also persists
    /// nothing it is cancelled, the final flush is skipped and the run ends as
    /// [`TerminationReason::Incomplete`](crate::TerminationReason::Incomplete)
    /// when the record is incomplete and as
    /// [`TerminationReason::Failed`](crate::TerminationReason::Failed) when every
    /// byte was already recorded (there is nothing left to resume). The same
    /// counter also bounds a final flush that keeps failing without a listener
    /// report, with the same `Failed`/`Incomplete` split, so disabling
    /// [`Config::stall_timeout`] does not leave the flush unbounded unless this
    /// is `0` too.
    ///
    /// A sink can also mark an error as permanent through
    /// [`PushError::is_irrecoverable`](fast_down::PushError::is_irrecoverable); such
    /// an error ends the run immediately without spending this budget, and again
    /// ends as `Failed` when every byte was already recorded and as `Incomplete`
    /// otherwise.
    ///
    /// [`Config::max_unproductive_attempts`] is a different counter: it bounds
    /// only the sequential path's **source restarts**, not rejected pushes.
    ///
    /// `0` disables the bound, leaving [`Config::stall_timeout`] (or a caller's
    /// cancellation) as the only limit for a sink that never accepts anything.
    /// The default of three is a new bound: before this option existed neither
    /// engine bounded rejected pushes, so a sink that rejected everything was
    /// retried until `stall_timeout` or a caller's abort. A caller that tuned
    /// [`Config::max_unproductive_attempts`] for the sink side now follows this
    /// key instead: that option bounds only the sequential source restarts.
    #[config(default = 3)]
    pub max_unproductive_pushes: u32,

    /// Connect timeout. Recommended: `10s`
    ///
    /// Bounds one TCP connect, including DNS resolution, the proxy tunnel, and
    /// the TLS handshake. Kept separate from [`Config::pull_timeout`] because
    /// establishing a connection can legitimately take far longer than a read
    /// stall: a distant CDN behind a proxy can need several seconds to hand
    /// shake while still streaming at full speed afterwards. Capping connects
    /// with the much shorter pull timeout would fail those requests outright.
    ///
    /// `ZERO` disables the bound.
    #[config(default = Duration::from_secs(10))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub connect_timeout: Duration,

    /// Minimum interval between [`crate::Event::Progress`] emissions. Recommended: `500ms`
    ///
    /// The run loop's progress timer ticks on this interval, so the cadence is
    /// not tied to bytes arriving; the event channel is unbounded, so a slow
    /// consumer does not hold it up either. Event forwarding and `.fd`
    /// persistence share the loop, however, so one long iteration can delay a
    /// snapshot. Set it smaller for a smoother progress bar, larger to cut
    /// channel traffic. `Duration::ZERO` disables periodic `Progress` events
    /// entirely; the terminal snapshot of a run that reached the engine session
    /// is still sent.
    #[config(default = Duration::from_millis(500))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub progress_emit_gap: Duration,

    /// Whether to accept invalid certificates (dangerous). Recommended: `false`
    ///
    /// Requires the `reqwest-tls` feature of `fast-down` (enabled by this
    /// crate's dependency on it). Without that feature the HTTP client cannot
    /// be built and the run fails with [`crate::PlanError::BuildClient`] /
    /// [`crate::Event::BuildClientError`] instead of silently validating the
    /// certificates this option asks to skip.
    pub accept_invalid_certs: bool,

    /// Whether to accept invalid hostnames (dangerous). Recommended: `false`
    ///
    /// Requires the `reqwest-tls` feature of `fast-down` (enabled by this
    /// crate's dependency on it). Without that feature the HTTP client cannot
    /// be built and the run fails with [`crate::PlanError::BuildClient`] /
    /// [`crate::Event::BuildClientError`] instead of silently validating the
    /// hostnames this option asks to skip.
    pub accept_invalid_hostnames: bool,

    /// Write method. Recommended: [`WriteMethod::Mmap`]
    ///
    /// - [`WriteMethod::Mmap`] is fastest — it delegates writes to the OS, but:
    ///     1. On 32-bit targets it is never used: the maximum file size is 4 GB,
    ///        so every download goes through the buffered `CacheFilePusher`
    ///        ([`WriteMethod::Std`]) instead.
    ///     2. Mmap requires the file size to be known and byte-range support from
    ///        the server; when the `fast_download` flag (set during prefetch) is false,
    ///        it falls back to [`WriteMethod::Std`].
    ///     3. Dirty pages are handed to the OS to write back lazily; only
    ///        [`Config::sync_all`] forces them out at the end of the download.
    ///     4. A full disk **cannot be reported through mmap**: the mapping is
    ///        created before its blocks are allocated, so on Unix a write to an
    ///        unbacked page raises `SIGBUS` (killing the process) and on Windows
    ///        the failure surfaces later during writeback, without an error the
    ///        pusher can return. Prefer [`WriteMethod::Std`] when the file size
    ///        cannot be trusted, or when the volume may fill: its writes return
    ///        `ENOSPC` as an ordinary error.
    /// - [`WriteMethod::Std`] has the best compatibility. Out-of-order chunks are
    ///   re-ordered into sequential order by the cache layer before being written.
    pub write_method: WriteMethod,

    /// Number of metadata prefetch attempts, the first one included.
    /// Recommended: `10`. Not the retry count during the download itself.
    ///
    /// A prefetch always asks the server at least once, so `0` behaves like `1`
    /// rather than skipping the request the download cannot start without.
    ///
    /// Deterministic client errors (any 4xx except `408` and `429`) fail after
    /// the first attempt and do not consume this budget; `408`, `429`, 5xx and
    /// transport failures are retried up to `retry_times`, honouring
    /// `Retry-After` when present.
    #[config(default = 10)]
    pub retry_times: usize,

    /// Upper bound on the metadata prefetch request, including its response head.
    /// Recommended: `60s`
    ///
    /// `ZERO` disables the bound. A server that accepts the connection and then
    /// never answers would otherwise park [`State::build`](crate::State::build)
    /// on a dead socket. Every attempt gets this budget; `retry_times` applies on
    /// top of it.
    #[config(default = Duration::from_secs(60))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub prefetch_timeout: Duration,

    /// Upper bound on the range probe as a whole, retries included.
    /// Recommended: `10s`
    ///
    /// The probe only decides whether the multi-chunk fast path may be used; it
    /// is retried a few times while this budget lasts and degrades to a single
    /// stream when it keeps failing, so a hanging probe cannot multiply the wait
    /// by [`Config::probe_attempts`]. `ZERO` disables the bound.
    #[config(default = Duration::from_secs(10))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub probe_timeout: Duration,

    /// Number of range-probe attempts, the first one included. Recommended: `3`
    ///
    /// `0` skips the probe, which keeps the download on the single-stream path
    /// without asking the server whether it supports ranges. The engine reads
    /// "no probe" as "no range support", so any recorded `.fd` state then counts
    /// as [`StateError::NotResumable`](crate::StateError::NotResumable): the
    /// default [`StartMode::Auto`](crate::StartMode::Auto) silently replaces it
    /// with a whole-file download. Keep at least `1` to preserve resume.
    /// Attempts stop early once [`Config::probe_timeout`] is spent, so a hanging
    /// probe is not retried forever within the attempt cap.
    #[config(default = 3)]
    pub probe_attempts: usize,

    /// Wait between range-probe attempts. Recommended: `200ms`
    #[config(default = Duration::from_millis(200))]
    #[config(partial_attr(serde(with = "humantime_serde::option")))]
    #[config(partial_attr(serde(default)))]
    pub probe_gap: Duration,

    /// Local IP addresses to bind for outgoing requests. Recommended: `Vec::new()`
    ///
    /// If you have multiple network interfaces, you can provide their IP addresses;
    /// each time the puller is cloned (e.g. on retry or work-stealing) the next
    /// address in the list is used. This may not always improve speed.
    pub local_address: Vec<IpAddr>,

    /// Maximum number of speculative workers. Recommended: `3`
    ///
    /// When the remaining chunk is smaller than `min_chunk_size` and cannot be split,
    /// speculative mode is used. Up to `max_speculative` workers compete on the same
    /// chunk to prevent the download from stalling near 99%.
    #[config(default = 3)]
    pub max_speculative: usize,

    /// Already downloaded chunks (resume progress), stored as an HTTP `Range`-style
    /// list, e.g. `downloaded_chunk = "1-3,4-9"`. Ends are *inclusive*, matching the
    /// HTTP `Range` header (`bytes=1-3` covers bytes 1,2,3); the internal half-open
    /// `start..end` is mapped to `start-(end-1)` on disk. Absent when nothing has
    /// been downloaded yet.
    ///
    /// Both the complete [`Config`] and the layered [`PartialConfig`] use this
    /// same string representation on disk.
    #[serde(with = "range_list::vec")]
    #[config(partial_attr(serde(with = "range_list")))]
    #[config(partial_attr(serde(default)))]
    pub downloaded_chunk: Vec<ProgressEntry>,

    /// Smoothing window for already downloaded ranges in bytes. Recommended: `8 * 1024`
    ///
    /// A recorded range shorter than `chunk_window` is treated as missing and
    /// folded into the surrounding gap, so a resume re-downloads it in one piece
    /// instead of trusting (and requesting around) every tiny leftover fragment.
    /// The exception is any short entry that starts exactly where the last kept
    /// range ends (no gap immediately before it): it is kept whatever the window
    /// says, because it continues a run already on disk and there is no adjacent
    /// gap it could be merged into. The window therefore applies only to entries
    /// preceded by a gap. Ranges at or above the window are kept as downloaded;
    /// gaps themselves are never filtered by this value.
    #[config(default = 8 * 1024)]
    pub chunk_window: u64,

    /// Maximum number of redirects. Recommended value: `20`
    #[config(default = 20)]
    pub max_redirects: usize,

    /// Enable cookie store. When `true`, the client will automatically save
    /// `Set-Cookie` headers from responses and send matching cookies in
    /// subsequent requests (including across redirects).
    pub cookie_store: bool,

    /// Whether to resume from recorded progress. Recommended: `true`.
    #[config(default = true)]
    pub resume: bool,

    /// Whether to overwrite an existing output file. Recommended: `false`.
    pub overwrite: bool,
}

impl PartialConfig {
    /// Merge a freshly-written byte range into this partial config's progress.
    ///
    /// The range is folded into `downloaded_chunk` (created if absent), keeping
    /// it normalized and de-duplicated.
    ///
    /// A hand-built `downloaded_chunk` must already be canonical: sorted by
    /// `start`, ordered, with no touching neighbours. [`Record::load`](crate::Record::load)
    /// and [`Record::set_progress`](crate::Record::set_progress) normalize a
    /// stored list; this method does not repair one.
    ///
    /// This only edits the value it is called on: [`State::build`](crate::State)
    /// strips caller-supplied progress, so it cannot seed a download. Progress is
    /// adopted from a `.fd` alone; use it to merge ranges into a config you keep
    /// yourself, or [`Record::merge_progress`](crate::Record::merge_progress) for
    /// a record.
    pub fn merge_progress(&mut self, progress: ProgressEntry) {
        self.downloaded_chunk
            .get_or_insert_default()
            .merge_progress(progress);
    }
}

/// HTTP `Range`-style (de)serialization for [`Config::downloaded_chunk`].
///
/// The internal [`ProgressEntry`] is a half-open `start..end` range, while the
/// HTTP `Range` header uses an *inclusive* end (`bytes=1-3` covers bytes 1,2,3).
/// We follow that on-disk convention, so `start..end` is written as
/// `"{start}-{end-1}"` and parsed back as `{start}..{end+1}`. The round-trip is
/// lossless for any `u64` range and stays a single TOML string, e.g.
/// `downloaded_chunk = "1-3,4-9"`.
mod range_list {
    use fast_down::ProgressEntry;
    use serde::{Deserialize, Deserializer, Serializer};

    fn encode(ranges: &[ProgressEntry]) -> Result<String, String> {
        let mut parts = Vec::with_capacity(ranges.len());
        for r in ranges {
            let end_inclusive = r.end.checked_sub(1).ok_or_else(|| {
                format!("downloaded_chunk range must be non-empty (end > 0), got {r:?}")
            })?;
            if r.start > end_inclusive {
                return Err(format!(
                    "downloaded_chunk range must be non-empty (start <= end), got {r:?}"
                ));
            }
            parts.push(format!("{}-{}", r.start, end_inclusive));
        }
        Ok(parts.join(","))
    }

    fn decode(text: &str) -> Result<Vec<ProgressEntry>, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut ranges = Vec::new();
        for part in trimmed.split(',') {
            let (start_repr, end_repr) = part.split_once('-').ok_or_else(|| {
                "invalid range in downloaded_chunk: expected start-end".to_string()
            })?;
            let start: u64 = start_repr.trim().parse().map_err(|e| {
                // Never interpolate the raw field text: a damaged `.fd` can hold
                // credentials, and this message ends up in `StateError::Decode`.
                format!("invalid range start in downloaded_chunk: {e}")
            })?;
            let end_inclusive: u64 = end_repr
                .trim()
                .parse()
                .map_err(|e| format!("invalid range end in downloaded_chunk: {e}"))?;
            if end_inclusive == u64::MAX {
                return Err(
                    "invalid range in downloaded_chunk: end is a malformed (wrapping) value"
                        .to_string(),
                );
            }
            if end_inclusive < start {
                return Err("invalid range in downloaded_chunk: end is before start".to_string());
            }
            ranges.push(start..end_inclusive.saturating_add(1));
        }
        // Normalize to ascending `start` order on load so downstream
        // consumers (resume gap computation, `part_shortfall`, ...) can
        // rely on the sorted invariant even when the `.fd` was hand-edited
        // or written by an older build that stored chunks out of order.
        ranges.sort_by_key(|r| r.start);
        // Those consumers also assume the ranges are disjoint: `invert`
        // partitions the complement and `Record::is_complete` looks for a
        // single `0..total`. A hand-edited `.fd` can repeat or overlap
        // entries, so fold each run into its union here rather than
        // failing (or double-counting) further down.
        let mut merged: Vec<ProgressEntry> = Vec::with_capacity(ranges.len());
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => {
                    last.end = last.end.max(range.end);
                }
                _ => merged.push(range),
            }
        }
        Ok(merged)
    }

    #[allow(clippy::ref_option)]
    pub fn serialize<S: Serializer>(
        value: &Option<Vec<ProgressEntry>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            None => serializer.serialize_none(),
            Some(ranges) => {
                serializer.serialize_str(&encode(ranges).map_err(serde::ser::Error::custom)?)
            }
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<ProgressEntry>>, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        match raw {
            None => Ok(None),
            Some(text) => Ok(Some(decode(&text).map_err(serde::de::Error::custom)?)),
        }
    }

    /// The same range-string representation for the complete [`Config`]
    /// struct, whose field is a plain `Vec` rather than an `Option`.
    pub mod vec {
        use fast_down::ProgressEntry;
        use serde::{Deserialize, Deserializer, Serializer};

        pub fn serialize<S: Serializer>(
            value: &[ProgressEntry],
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(&super::encode(value).map_err(serde::ser::Error::custom)?)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Vec<ProgressEntry>, D::Error> {
            let text = String::deserialize(deserializer)?;
            super::decode(&text).map_err(serde::de::Error::custom)
        }
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use inherit_config::ConfigLayer;

    #[test]
    fn merge_progress_none_to_some() {
        let mut c = PartialConfig::default();
        assert_eq!(c.downloaded_chunk, None);
        c.merge_progress(1u64..5);
        assert_eq!(c.downloaded_chunk, Some(vec![1u64..5]));
    }

    #[test]
    fn merge_progress_coalesces() {
        let mut c = PartialConfig::default();
        c.merge_progress(1u64..5);
        c.merge_progress(5u64..10);
        c.merge_progress(10u64..20);
        assert_eq!(c.downloaded_chunk, Some(vec![1u64..20]));
    }

    #[test]
    fn merge_progress_empty_is_noop() {
        let mut c = PartialConfig::default();
        c.merge_progress(1u64..5);
        c.merge_progress(3u64..3);
        assert_eq!(c.downloaded_chunk, Some(vec![1u64..5]));
    }

    #[test]
    fn merge_progress_disjoint() {
        let mut c = PartialConfig::default();
        c.merge_progress(1u64..5);
        c.merge_progress(10u64..20);
        assert_eq!(c.downloaded_chunk, Some(vec![1u64..5, 10u64..20]));
    }

    #[test]
    fn downloaded_chunk_round_trips_as_http_range_string() {
        let pc = PartialConfig {
            downloaded_chunk: Some(vec![1..4, 5..10, 100..101]),
            ..Default::default()
        };
        let toml = toml::to_string(&pc).unwrap();
        assert!(
            toml.contains("downloaded_chunk = \"1-3,5-9,100-100\""),
            "downloaded_chunk should be stored as an HTTP Range string, got:\n{toml}"
        );
        let back: PartialConfig = toml::from_str(&toml).unwrap();
        assert_eq!(back.downloaded_chunk, Some(vec![1..4, 5..10, 100..101]));
    }

    #[test]
    fn downloaded_chunk_absent_when_none() {
        let pc = PartialConfig::default();
        let toml = toml::to_string(&pc).unwrap();
        assert!(
            !toml.contains("downloaded_chunk"),
            "absent downloaded_chunk must not be serialized, got:\n{toml}"
        );
        let back: PartialConfig = toml::from_str(&toml).unwrap();
        assert_eq!(back.downloaded_chunk, None);
    }

    #[test]
    fn downloaded_chunk_empty_string_round_trips_to_empty_vec() {
        let pc = PartialConfig {
            downloaded_chunk: Some(Vec::new()),
            ..Default::default()
        };
        let toml = toml::to_string(&pc).unwrap();
        assert!(
            toml.contains("downloaded_chunk = \"\""),
            "an empty downloaded_chunk should serialize as an empty string, got:\n{toml}"
        );
        let back: PartialConfig = toml::from_str(&toml).unwrap();
        assert_eq!(back.downloaded_chunk, Some(Vec::new()));
    }

    #[test]
    fn downloaded_chunk_rejects_reversed_range() {
        let toml = "downloaded_chunk = \"3-1\"\n";
        let err = toml::from_str::<PartialConfig>(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("downloaded_chunk") && msg.contains("end is before start"),
            "reversed range must be rejected with a clear error, got: {msg}"
        );
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn downloaded_chunk_single_byte_range_round_trips() {
        // HTTP Range `5-5` is a single byte (offset 5), i.e. the half-open `5..6`.
        let pc = PartialConfig {
            downloaded_chunk: Some(vec![5..6]),
            ..Default::default()
        };
        let toml = toml::to_string(&pc).unwrap();
        assert!(
            toml.contains("downloaded_chunk = \"5-5\""),
            "single-byte range should keep its inclusive end, got:\n{toml}"
        );
        let back: PartialConfig = toml::from_str(&toml).unwrap();
        assert_eq!(back.downloaded_chunk, Some(vec![5..6]));
    }

    #[test]
    fn downloaded_chunk_rejects_range_without_dash() {
        // No '-' separator: `split_once('-')` fails.
        let toml = "downloaded_chunk = \"5\"\n";
        let err = toml::from_str::<PartialConfig>(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("downloaded_chunk"),
            "missing-dash range must be rejected with a clear error, got: {msg}"
        );
    }

    #[test]
    fn downloaded_chunk_rejects_bad_start() {
        // Non-numeric start: `start_repr.parse()` fails.
        let toml = "downloaded_chunk = \"x-10\"\n";
        let err = toml::from_str::<PartialConfig>(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("downloaded_chunk") && msg.contains("invalid range start"),
            "invalid start must be rejected with a clear error, got: {msg}"
        );
    }

    #[test]
    fn downloaded_chunk_rejects_bad_end() {
        // Non-numeric end: `end_repr.parse()` fails.
        let toml = "downloaded_chunk = \"5-y\"\n";
        let err = toml::from_str::<PartialConfig>(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("downloaded_chunk") && msg.contains("invalid range end"),
            "invalid end must be rejected with a clear error, got: {msg}"
        );
    }

    /// Covers the `None` arm of `range_list::serialize`.
    ///
    /// `PartialConfig` can never reach it: `inherit-config` injects
    /// `#[serde(skip_serializing_if = "Option::is_none")]` on every partial
    /// field, so serde skips the field entirely instead of calling the helper.
    /// A local wrapper without that attribute exercises the arm directly.
    #[test]
    fn range_list_serialize_none_emits_nothing() {
        #[derive(Serialize)]
        struct Wrapper {
            #[serde(with = "super::range_list")]
            downloaded_chunk: Option<Vec<ProgressEntry>>,
        }

        let toml = toml::to_string(&Wrapper {
            downloaded_chunk: None,
        })
        .unwrap();
        assert!(
            toml.is_empty(),
            "a `None` chunk list must serialize to nothing, got:\n{toml}"
        );
    }

    /// Covers the `None` arm of `range_list::deserialize`.
    ///
    /// TOML has no `null` and the partial field carries `serde(default)`, so a
    /// missing key never calls the helper; the arm is only reachable by feeding
    /// the helper a deserializer that yields `None` directly.
    #[test]
    fn range_list_deserialize_none_yields_none() {
        let de = serde::de::value::UnitDeserializer::<serde::de::value::Error>::new();
        let parsed = range_list::deserialize(de).unwrap();
        assert_eq!(parsed, None);
    }

    /// Serialize must reject an empty range (start == end) with an error instead
    /// of relying on a `debug_assert!` that release builds compile out (R3).
    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn downloaded_chunk_serialization_rejects_empty_range() {
        let pc = PartialConfig {
            downloaded_chunk: Some(vec![1..1]),
            ..Default::default()
        };
        let result = toml::to_string(&pc);
        assert!(
            result.is_err(),
            "an empty downloaded_chunk range must fail to serialize, got: {result:?}"
        );
    }

    /// Deserialize must reject the `u64::MAX` inclusive end that a wrapping
    /// underflow would produce, symmetrically to the serialize-side guard (R3).
    #[test]
    fn downloaded_chunk_deserialization_rejects_wrapping_end() {
        let toml = "downloaded_chunk = \"0-18446744073709551615\"\n";
        let err = toml::from_str::<PartialConfig>(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("downloaded_chunk"),
            "wrapping end must be rejected with a clear error, got: {msg}"
        );
    }

    /// Deserialize must normalize chunks to ascending `start` order so downstream
    /// consumers can rely on the sorted invariant even for hand-edited `.fd` files.
    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn downloaded_chunk_deserialize_normalizes_order() {
        let toml = "downloaded_chunk = \"5-9,1-3,100-100\"\n";
        let pc: PartialConfig = toml::from_str(toml).unwrap();
        assert_eq!(pc.downloaded_chunk, Some(vec![1..4, 5..10, 100..101]));
    }

    /// Overlapping and adjacent entries must fold into their union: `invert` and
    /// `Record::is_complete` assume disjoint ranges, so a hand-edited overlap
    /// would otherwise yield a reversed gap range and a never-complete task.
    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn downloaded_chunk_deserialize_merges_overlaps() {
        let toml = "downloaded_chunk = \"0-9,5-19,20-30,31-31\"\n";
        let pc: PartialConfig = toml::from_str(toml).unwrap();
        assert_eq!(pc.downloaded_chunk, Some(vec![0..32]));
    }

    /// Every field documents a recommended value next to its default; pin them
    /// so changing one without the other cannot go unnoticed.
    #[test]
    fn defaults_match_the_documented_values() {
        let config = Config::default();
        assert_eq!(config.threads, 32);
        assert_eq!(config.min_chunk_size, 1024 * 1024);
        assert_eq!(config.write_buffer_size, 16 * 1024 * 1024);
        assert_eq!(config.cache_high_watermark, 16 * 1024 * 1024);
        assert_eq!(config.cache_low_watermark, 8 * 1024 * 1024);
        assert_eq!(config.write_queue_cap, 10240);
        assert_eq!(config.retry_gap, Duration::from_millis(500));
        assert_eq!(config.pull_timeout, Duration::from_secs(5));
        assert_eq!(config.stall_timeout, Duration::from_secs(60));
        assert_eq!(config.max_unproductive_attempts, 3);
        assert_eq!(config.max_unproductive_pushes, 3);
        assert_eq!(config.connect_timeout, Duration::from_secs(10));
        assert_eq!(config.progress_emit_gap, Duration::from_millis(500));
        assert_eq!(config.retry_times, 10);
        assert_eq!(config.prefetch_timeout, Duration::from_secs(60));
        assert_eq!(config.probe_timeout, Duration::from_secs(10));
        assert_eq!(config.probe_attempts, 3);
        assert_eq!(config.probe_gap, Duration::from_millis(200));
        assert_eq!(config.max_speculative, 3);
        assert_eq!(config.chunk_window, 8 * 1024);
        assert_eq!(config.max_redirects, 20);
        assert!(config.resume, "resume is on by default");
        assert!(!config.pre_alloc, "pre-allocation is off by default");
        assert!(!config.sync_all);
        assert!(!config.cookie_store);
        assert!(!config.overwrite);
        assert_eq!(config.write_method, WriteMethod::Mmap);
    }

    #[test]
    fn max_unproductive_pushes_defaults_when_absent_from_toml() {
        // The `.fd` stores a `PartialConfig`, and every key there is optional, so
        // a `.fd` written before the option existed still loads. (A complete
        // `Config` is a different type: it requires every field.)
        let partial: PartialConfig = toml::from_str("").unwrap();
        assert_eq!(partial.max_unproductive_pushes, None);
        assert_eq!(partial.build().max_unproductive_pushes, 3);
    }

    #[test]
    fn max_unproductive_pushes_accepts_an_explicit_zero_from_toml() {
        // `0` is the documented "no bound" value, so it must survive parsing
        // instead of being treated as unset.
        let partial: PartialConfig = toml::from_str("max_unproductive_pushes = 0\n").unwrap();
        assert_eq!(partial.max_unproductive_pushes, Some(0));
        assert_eq!(partial.build().max_unproductive_pushes, 0);
    }

    #[test]
    fn simplify_from_drops_the_default_push_bound_but_keeps_zero() {
        // The `.fd` stores only differences from the defaults. The default of
        // three must be stripped, while an explicit `0` (unbounded) is a
        // meaningful difference and must survive.
        let mut partial = PartialConfig {
            max_unproductive_pushes: Some(3),
            ..Default::default()
        };
        partial.simplify_from(&PartialConfig::default());
        assert_eq!(partial.max_unproductive_pushes, None);

        let mut partial = PartialConfig {
            max_unproductive_pushes: Some(0),
            ..Default::default()
        };
        partial.simplify_from(&PartialConfig::default());
        assert_eq!(partial.max_unproductive_pushes, Some(0));
    }

    #[test]
    fn headers_debug_redacts_credentials_but_keeps_names_and_plain_values() {
        let headers = Headers::from(HashMap::from([
            (
                "Authorization".to_string(),
                "Bearer super-secret".to_string(),
            ),
            (
                "Proxy-Authorization".to_string(),
                "Basic dXNlcjpwYXNz".to_string(),
            ),
            ("Cookie".to_string(), "session=abc123".to_string()),
            ("X-Api-Key".to_string(), "key-value".to_string()),
            ("X-Custom-Token".to_string(), "tok-value".to_string()),
            ("X-Password".to_string(), "pw-value".to_string()),
            ("X-Credential".to_string(), "credential-secret".to_string()),
            ("X-Jwt".to_string(), "jwt-secret".to_string()),
            ("X-Pwd".to_string(), "pwd-secret".to_string()),
            ("X-JFrog-Art-Api".to_string(), "jfrog-secret".to_string()),
            ("X-Foo-Api".to_string(), "foo-api-secret".to_string()),
            ("X-Cookie".to_string(), "cookie-secret".to_string()),
            (
                "Referer".to_string(),
                "https://example.com/page?signature=referer-secret".to_string(),
            ),
            ("X-Plain".to_string(), "visible".to_string()),
            ("X-Request-Id".to_string(), "request-id-visible".to_string()),
            (
                "X-Api-Version".to_string(),
                "api-version-visible".to_string(),
            ),
        ]));
        let debug = format!("{headers:?}");
        for secret in [
            "super-secret",
            "dXNlcjpwYXNz",
            "abc123",
            "key-value",
            "tok-value",
            "pw-value",
            "credential-secret",
            "jwt-secret",
            "pwd-secret",
            "jfrog-secret",
            "foo-api-secret",
            "cookie-secret",
            "referer-secret",
        ] {
            assert!(!debug.contains(secret), "Debug leaked {secret}: {debug}");
        }
        assert!(debug.contains("Authorization"));
        assert!(debug.contains("Bearer <redacted>"), "scheme kept: {debug}");
        assert!(
            debug.contains("https://example.com/page?signature=<redacted>"),
            "a Referer keeps its path and query parameter name while hiding the value: {debug}"
        );
        assert!(debug.contains("X-Plain"));
        assert!(debug.contains("visible"));
        assert!(
            debug.contains("request-id-visible"),
            "X-Request-Id is diagnostic, not a credential: {debug}"
        );
        assert!(
            debug.contains("api-version-visible"),
            "X-Api-Version is not an API credential header: {debug}"
        );
    }

    /// The sensitive-header predicate is shared with `fast-down`, so the new
    /// credential-shaped names are masked here too, and a malformed
    /// `Authorization` does not leak its first token as if it were a scheme.
    #[test]
    fn headers_debug_matches_fast_down_redaction_rules() {
        assert!(fast_down::reqwest::is_sensitive_header("X-Credential"));
        assert!(fast_down::reqwest::is_sensitive_header("X-Jwt"));
        assert!(fast_down::reqwest::is_sensitive_header("X-Pwd"));
        assert!(fast_down::reqwest::is_sensitive_header("X-JFrog-Art-Api"));
        assert!(fast_down::reqwest::is_sensitive_header("X-Foo-Api"));
        assert!(fast_down::reqwest::is_sensitive_header("X-Cookie"));
        assert!(!fast_down::reqwest::is_sensitive_header("X-Request-Id"));
        assert!(!fast_down::reqwest::is_sensitive_header("X-Api-Version"));

        let headers = Headers::from(HashMap::from([(
            "Authorization".to_string(),
            "topsecret123 value".to_string(),
        )]));
        let debug = format!("{headers:?}");
        assert!(
            !debug.contains("topsecret"),
            "a token that is not an ASCII-letter scheme must not leak: {debug}"
        );
        assert!(
            debug.contains("\"<redacted>\""),
            "whole value masked: {debug}"
        );

        let headers = Headers::from(HashMap::from([(
            "Authorization".to_string(),
            "B3arer secret".to_string(),
        )]));
        let debug = format!("{headers:?}");
        assert!(
            !debug.contains("secret") && !debug.contains("B3arer"),
            "a non-alphabetic scheme is not kept: {debug}"
        );
        assert!(debug.contains("\"<redacted>\""), "{debug}");

        let headers = Headers::from(HashMap::from([(
            "Proxy-Authorization".to_string(),
            "Basic hidden-creds".to_string(),
        )]));
        let debug = format!("{headers:?}");
        assert!(!debug.contains("hidden-creds"), "{debug}");
        assert!(!debug.contains("Basic"), "scheme is not kept: {debug}");
    }

    /// `Referer` redaction follows `fast-down`'s `redacted_url`: a bare query
    /// token (no `=`) or a segment whose "name" is not a plain parameter name is
    /// replaced as a whole instead of being echoed back.
    #[test]
    fn referer_debug_hides_bare_tokens_and_odd_names() {
        let cases = [
            (
                "https://x/y?SECRET_TOKEN",
                "https://x/y?<redacted>",
                "SECRET_TOKEN",
            ),
            (
                "https://x/y?token=secret&BARE_TOKEN",
                "https://x/y?token=<redacted>&<redacted>",
                "secret",
            ),
            (
                "https://x/y?SECRET_TOKEN;foo=bar",
                "https://x/y?<redacted>&foo=<redacted>",
                "SECRET_TOKEN",
            ),
            (
                "https://x/y?SECRET_TOKEN?x=1",
                "https://x/y?<redacted>",
                "SECRET_TOKEN",
            ),
            (
                "https://x/y?bad/name=secret&ok=value",
                "https://x/y?<redacted>&ok=<redacted>",
                "secret",
            ),
            (
                "https://x/y?token=secret&x=1;y=2",
                "https://x/y?token=<redacted>&x=<redacted>&y=<redacted>",
                "secret",
            ),
        ];
        for (input, expected, secret) in cases {
            let headers =
                Headers::from(HashMap::from([("Referer".to_string(), input.to_string())]));
            let debug = format!("{headers:?}");
            assert!(
                !debug.contains(secret),
                "Referer debug leaked {secret}: {debug}"
            );
            assert!(
                debug.contains(expected),
                "expected {expected} in {debug} for {input}"
            );
        }
    }

    #[test]
    fn headers_are_transparent_in_toml() {
        let headers = Headers::from(HashMap::from([
            ("Authorization".to_string(), "Bearer token".to_string()),
            ("X-Plain".to_string(), "ok".to_string()),
        ]));
        let partial = PartialConfig {
            headers: Some(headers.clone()),
            ..Default::default()
        };
        let text = toml::to_string(&partial).unwrap();
        assert!(text.contains("X-Plain = \"ok\""), "got:\n{text}");
        assert!(
            text.contains("Authorization = \"Bearer token\""),
            "headers must stay a plain TOML table, got:\n{text}"
        );
        let back: PartialConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.headers, Some(headers));
    }

    #[test]
    fn full_config_uses_the_range_string_for_downloaded_chunk() {
        let config = Config {
            downloaded_chunk: vec![1..4, 5..10],
            ..Config::default()
        };
        let text = toml::to_string(&config).unwrap();
        assert!(
            text.contains("downloaded_chunk = \"1-3,5-9\""),
            "the complete Config must use the same HTTP Range string as the partial, got:\n{text}"
        );
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.downloaded_chunk, vec![1..4, 5..10]);
    }
}
