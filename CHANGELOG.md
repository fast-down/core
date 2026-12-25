# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The workspace publishes four crates that are versioned independently:

- [`fast-steal`](crates/fast-steal)
- [`fast-pull`](crates/fast-pull)
- [`fast-down`](crates/fast-down)
- [`fast-down-api`](crates/fast-down-api)

Earlier history predates this changelog; see the
[commit history](https://github.com/fast-down/core/commits/main) for changes
made before it was introduced.

## [Unreleased]

### Added

- **`fast-down-api`**: a `getifaddrs` feature that passes through to `fast-down`,
  for a caller that enumerates local interfaces itself. Nothing in the crate
  calls it, so it stays off by default.
- **`fast-pull`**: `PushError`, a `Pusher` error supertrait that separates a
  permanent failure from a possibly transient one. A sink can now end a session
  on a deterministic error (a dead handle, an unaddressable range) instead of
  leaving the driver to retry it forever. This is a breaking change for a
  custom `Pusher::Error`: it must implement `PushError` (the default answers
  "transient").
- **`fast-pull`**: `max_unproductive_pushes` on both
  `single::DownloadOptions` and `multi::DownloadOptions`, and the matching
  `fast-down-api` `Config::max_unproductive_pushes`. It bounds consecutive
  pushes that persist nothing, and also a final flush that keeps failing. `0`
  keeps the old unbounded behaviour. Both `DownloadOptions` structs are not
  `#[non_exhaustive]`, so a literal construction must name the new field.
- **`fast-pull`**: `BufWriterPusher::try_new`, which reports an unallocatable
  buffer as an error, and `BoxPusher::from_boxed`, which composes an
  already-type-erased pusher without adding a second error box.
- **`fast-pull`**: `MemPusher::try_with_capacity`, a fallible counterpart to
  `with_capacity` for a size that may come from untrusted metadata. `push`
  already grows with `try_reserve`.
- **`fast-down`**: `reqwest::Response` is re-exported, so the return type of
  `fast-down-api`'s `Ready::resp()` accessor can be named without adding a
  `reqwest` dependency whose version must match exactly.

### Changed

- **`fast-pull`**: `multi::DownloadOptions` is no longer generic over its
  `download_chunks` iterator, and `download_multi` no longer carries the
  iterator type parameter. `download_chunks` is now a `Vec<ProgressEntry>`, so
  callers that passed an iterator must collect it first (`vec![..]`,
  `Vec::new()`, or `.collect()`). This is a breaking change for code that named
  `DownloadOptions<I>` or passed a non-`Vec` iterator.
- **`fast-down-api`**: `Ready`'s `resp` field is now private; a new `resp()`
  accessor returns the same live prefetch `reqwest::Response`. This is a
  breaking change for code that read or moved the field directly.
- **`fast-pull`**: `Pusher::Error` is now bounded by `PushError` (see Added). The
  cache decorators keep their `debug_assert_eq!` check of the content-length
  contract (debug builds only); the engine itself now also rejects an over-long
  or non-suffix remainder instead of forwarding it as the next payload.
- **`fast-pull`**: `CacheFilePusher::new` rejects a write buffer that cannot be
  allocated with `InvalidInput` instead of aborting the process.
- **`fast-down-api`**: `Config` gained `max_unproductive_pushes`. The `.fd`
  state stores a `PartialConfig`, whose keys all carry `serde(default)`, so a
  `.fd` written before the field existed still loads and `build()` fills it with
  the default of `3`. Deserializing a complete `Config` is unchanged: it still
  requires every field.

- **`fast-pull`**: `PullerError::is_irrecoverable` defaults to `true`. An
  implementor that leaves the default now abandons the stream after any error,
  because an error it does not recognise may have left the stream broken;
  override it to return `false` for an error that leaves the stream usable.
- **`fast-pull`**: `CacheFilePusher::new` refuses a tuning value that cannot
  work — a zero or oversized write buffer or high watermark, or a low watermark
  above the high one — with `InvalidInput` instead of degrading silently or
  panicking.
- **`fast-pull`**: a `StdFilePusher` built for a fixed size refuses a push past
  it, as `MmapFilePusher` already did, instead of growing the file.
- **`fast-pull`**: a failed `pull` request and a stream that ends before the
  furthest byte reached count toward `max_unproductive_attempts`, so a source
  that never yields a usable stream ends the session instead of retrying it
  forever when `stall_timeout` is off.
- **`fast-pull`**: eviction drains runs of equal length in offset order, so
  which run goes first no longer depends on the sort's tie-breaking.
- **`fast-pull`**: `Event::Finished` now means "the worker exited", not "the
  range is complete". A cancellation that races the end of a worker's pull loop
  no longer suppresses it, so an aborted session can carry one; drain the events
  and read `is_aborted()` to tell a complete download from an interrupted one.
- **`fast-down`**: `PrefetchOptions::probe_timeout` bounds the range probe as a
  whole, retries included, instead of each attempt; attempts stop once it is
  spent.
- **`fast-down`**: the metadata request goes out before the range probe, so a
  URL that serves a single request is not spent on the probe.
- **`fast-down`**: `HttpError` gained `UnexpectedContentRange` and
  `SizeMismatch`; the enum is `#[non_exhaustive]`, so a caller's `match` needs
  no change.
- **`fast-down`**: `build_client` treats a `ZERO` `connect_timeout` as unbounded;
  passing it to `reqwest` made every connect time out at once.
- **`fast-down`**: interface enumeration is compiled only off wasm targets; the
  wasm stub that always returned an empty list is gone.
- **`fast-down-api`**: `ResumeOutcome` and `PartState` are `#[non_exhaustive]`,
  so new variants can be added without a breaking change. A downstream `match`
  over either needs a wildcard arm.
- **`fast-down-api`**: a resolve that pins no `.fd` looks at the stems
  `claim_pair` walks, so a pair an interrupted run claimed on `out (1).fd` is
  found again, and a lone `.part` keeps its location instead of claiming yet
  another stem.
- **`fast-down-api`**: the claim's lock directory is per user —
  `<temp>/fast-down-locks-<uid>` on Unix, created `0700` and refused when
  another user owns it — so a shared temp cannot break or pre-own the locks.
- **`fast-down-api`**: a `.fd` that records no progress is `PartState::Empty`
  even when its `.part` holds bytes, so the file is downloaded whole instead of
  keeping a 0% task alive.

### Fixed

- **`fast-pull`**: a server `Retry-After` can only extend, never shorten, the
  configured `retry_gap`; `Retry-After: 0` no longer removes a configured
  backoff and turns retries into a hot loop. `fast-down-api`'s prefetch retry
  applies the same lower bound.
- **`fast-pull`**: the write driver's push and flush retry waits observe
  cancellation at least every `PUSH_POLL`, and each supervisor cancels the
  session when the runtime drops it. Shutting down a runtime no longer waits
  out a long `retry_gap` or hangs on a retrying final flush.
- **`fast-pull`**: a panicking `Prefetched` destructor in the multi engine is
  caught by its release guard: the session is cancelled before the panic
  escapes, the panic is re-raised on a normal return, and swallowed when the
  thread is already unwinding so it cannot abort the process.
- **`fast-pull`**: an irrecoverable stream error that exhausts the attempt
  budget ends the session immediately instead of sleeping the whole
  `retry_gap` first.
- **`fast-steal`**: the liveness sweep no longer leaves a worker that died
  between its two reads registered as a zombie. It repeats until one snapshot
  finds no dead entry, so the pool count it feeds is right and the reclaimed
  ranges do not wait for the next call.
- **`fast-steal`**: `steal` now tries every cursor that can take another
  speculative sharer, not just the fattest one. A full cursor no longer reports
  `NoWork` while a smaller one was shareable — which deregistered the worker for
  good and shrank the pool permanently.
- **`fast-steal`**: growth no longer classifies spawns: every spawn is
  registered unconditionally; a dead registration is skipped by victim search
  and still counted toward the target until a later sweep removes it and
  reclaims its unclaimed range. Growth stops only at the target or when
  `waiting` is empty and no live cursor can be split.
- **`fast-pull`**: a failing flush stops when the stall window expires instead of
  sleeping a longer `retry_gap` past it.
- **`fast-pull`**: a source that keeps delivering empty chunks no longer pins the
  sequential pull task inside one poll. The empty-chunk branch yields and a
  long run of ready non-empty chunks yields periodically, so the supervisor can
  abort the pull task and `abort()` or the stall timer end the session; the
  shared engine's pull loops yield on the same schedule so they cannot starve
  a single-threaded runtime.
- **`fast-pull`**: the sequential engine stops pulling once the push queue
  disconnects (the write driver exited) instead of reading the rest of the source
  into a queue nobody drains.
- **`fast-pull`**: the stall timer and the final flush can no longer both
  decide the end of a session. A stall timer that loses to a flush already
  running no longer cancels it, and a flush that lost to the stall timer does not
  run.
- **`fast-pull`**: a shared worker whose range a twin already drained stops at
  the first chunk instead of reading the rest of the body only to catch up with a
  cursor that has nothing left to claim.
- **`fast-pull`**: `InvertIter` clamps entries that run past the resource size,
  so no worker asks for a range beyond the end of the file.
- **`fast-pull`**: `Box<dyn AnyError>` forwards `source()`, so a type-erased
  pusher error no longer hides its cause.
- **`fast-down`**: an empty `filename*` in `Content-Disposition` no longer
  discards a valid `filename` beside it.
- **`fast-down`**: `Debug` for `SmartRedirectClient` and `CookieStore` redacts
  the `Authorization`/`Cookie` values and the jar's contents.
- **`fast-down`**: a metadata response that carries `Content-Range`, or declares
  a size the range probe contradicts, is refused instead of adopting a slice
  length that would truncate the download.
- **`fast-down`**: a body that stops short is detected when `Content-Length` is
  the only bound, not just when `Content-Range` names the complete length.
- **`fast-down`**: `HttpError::MismatchedBody`'s message names the identity the
  server reported instead of calling it the expected one.
- **`fast-down-api`**: a pair a run created but never wrote a byte to is removed
  when the run ends early, and a failing save or removal is reported as
  `Event::StateSaveError` instead of being dropped; a writer that dies no longer
  lets the run report success.
- **`fast-down-api`**: a pinned relative `.fd` (`out.fd`) resolves against the
  current directory instead of leaving the output directory empty and failing
  after the prefetch.
- **`fast-down-api`**: `PlanError::BadStatePath` and the `GenPathError` it emits
  share one message.
- **`fast-pull`**: a final flush that keeps failing without moving anything is
  now bounded by `max_unproductive_pushes`, so a non-permanent error (a full
  disk, `EIO`, a read-only mount reported as an unclassified platform error)
  can no longer retry forever when `stall_timeout` is `0`.
- **`fast-pull`**: the `io::Error` classification treats `ReadOnlyFilesystem`,
  `BrokenPipe` and `NotConnected` as permanent, and no longer treats
  `OutOfMemory` as permanent. Platform errors that cannot be classified
  (`EBADF`, `EIO`) are not guessed: the zero-progress bound ends them.
- **`fast-pull`**: `BufWriterPusher::flush_buf` clips an over-long remainder to
  the run it came from, so it can no longer grow past its capacity and overwrite
  the bytes that follow.
- **`fast-pull`**: a cache decorator re-buffers the original chunk when an inner
  sink returns a remainder that is not its suffix, instead of storing the bogus
  bytes over the chunk's own range.
- **`fast-pull`**: the write driver keeps the original chunk when a sink returns
  an over-long remainder, instead of pushing the longer buffer with the old
  range.
- **`fast-pull`**: a listener report counts as progress for the zero-progress
  bound, so a cache decorator that persists a prefix of another cached chunk is
  no longer mistaken for a dead sink.
- **`fast-pull`**: a multi-threaded worker future that is dropped without
  unwinding (a runtime shutdown) cancels the session, instead of letting the
  truncated download end as a clean one.
- **`fast-pull`**: an `abort()` claims the flush/stall decision, so a flush or
  stall timer that is about to report `Stalled` no longer attributes the caller's
  end to the engine.
- **`fast-pull`**: `StdFilePusher` and `MmapFilePusher` validate the range of an
  empty payload instead of accepting a reversed or over-long one.
- **`fast-pull`**: the stall timer wakes at the exact stall deadline instead of
  polling on a fixed tick, so a very short `stall_timeout` is not delayed by the
  tick interval.

## [fast-down 9.0.0] - 2026-11-19

### Added

- **`fast-down`**: `Proxy::System` now honours the operating system's proxy
  settings. The `fast-puller` feature enables `reqwest`'s `system-proxy`, so the
  default proxy mode no longer reads only the environment variables.

### Changed

- **`fast-down`**: every request is pinned to `Accept-Encoding: identity`. A
  content coding would make the body bytes something other than the resource's
  bytes at the offsets `Content-Range` names, so a caller-supplied
  `Accept-Encoding` is overwritten rather than honoured — even when another crate
  enables `reqwest`'s decompression features.
- **`fast-down`**: `accept_invalid_certs` / `accept_invalid_hostnames` without
  the `reqwest-tls` feature now fail with `BuildClientError::MissingFeature`
  instead of being silently ignored.
- **`fast-down`**: `reqwest` error types are wrapped behind crate-owned types
  (`BuildClientError`, `RequestError`, `StatusCodeError`, `ReqwestResponseError`)
  instead of leaking `reqwest::Error` from the public API.
- **`fast-down`**: `BuildClientError` and `ReqwestResponseError` are
  `#[non_exhaustive]`, so new variants can be added without a breaking change.
- **`fast-down`**: file identity is compared with `FileId::matches`, which checks
  a validator only when both sides carry one. A `206` reply that omits
  `Last-Modified` no longer reads as changed content. `FileId` and `UrlInfo` no
  longer implement `PartialEq`/`Eq`, so equality cannot be used by accident.
- **`fast-down`**: a response body that stops before the requested range now
  reports `HttpError::Irrecoverable` instead of ending as a clean EOF. For a
  chunked `206` reply the complete length in `Content-Range` is the expected end,
  so a short body is re-pulled from the cursor the engine already accepted.
- **`fast-down`**: `UrlInfo::supports_range` is replaced by `UrlInfo::range_probe`
  (`Supported` / `Unsupported` / `Unknown`). A range probe that never answered is
  no longer read as a server without range support, which used to let a resume
  overwrite a `.fd` that was still usable.

### Documentation

- `missing_docs` is enforced workspace-wide, and every public item is documented.
- Each crate enables `all-features` for its docs.rs build so feature-gated API is
  visible in the rendered documentation.

## [fast-pull 8.0.0] - 2026-11-19

### Changed

- The write queue is bounded by what the channel accepts, instead of a queue
  depth that multiplied with the average chunk size.
- A push must match the range it claims, so a body that does not cover the
  requested span is refused instead of written at the wrong offset.
- A pull task that panics cancels the session and reports the panic, instead of
  leaving the download running with one worker gone.
- A single-stream pull gives up after a configurable number of unproductive
  attempts (`max_unproductive_attempts`; `0` disables the guard), so a server
  that keeps truncating no longer restarts from zero forever.
- The progress stamp only moves forward.
- `InvertIter` stays exhausted once its scan ends, so a fused inner iterator no
  longer produces a fabricated gap.

## [fast-steal 8.0.0] - 2026-11-19

### Changed

- Registered tasks are held by value and `WeakTask` is gone; the public surface is
  narrower and a range snapshot is exposed in one place.
- A sweep reclaims a dead worker's range instead of leaving it unassigned.
- Growth slots are spent on real work rather than on tasks that will not run.
- `std` and `spin` are mutually exclusive lock backends: `std` builds use
  `parking_lot::Mutex`, `no_std` builds select `spin::Mutex`, and exactly one must
  be chosen. The crate compiles for genuine `no_std` targets (for example
  `thumbv7em-none-eabi`).

## [fast-down-api 0.2.0] - 2026-11-19

### Added

- Multi-range progress recording for resumed downloads, so an interruption that
  leaves several written ranges in the `.part` file is preserved across a later
  resume.

### Changed

- The `State` → `Ready` → `Run` three-stage model: `State::build` resolves a
  download without writing anything, the returned `Ready` is inspected and then
  started, and a `StartPolicy` decides what happens to an existing `.fd`/`.part`.
- `StateError`, `PlanError`, `Event`, `QueueEvent`, `QueueError`,
  `TerminationReason`, and `WorkerState` are `#[non_exhaustive]`, so new variants
  can be added without a breaking change.
- Resume validation compares the recorded identity with `FileId::matches`, field
  by field, so a `.fd` that recorded `Last-Modified` while the new `200` omits it
  resumes instead of being refused as a changed file.
- Asking for `accept_invalid_certs` / `accept_invalid_hostnames` in a build
  without `reqwest-tls` now surfaces as
  `PlanError::BuildClient(BuildClientError::MissingFeature)` (and the matching
  `Event::BuildClientError`) instead of being silently ignored.
- An unanswered range probe is no longer treated as `NotResumable`:
  `ResumeOutcome::Mismatch(StateError::RangeProbeUnknown)` reports it, and
  `StartPolicy::probe_unknown` decides between keeping the state (`Fail`, the
  `Auto`/`Resume` default) and downloading the file again (`Fresh`, the `Forced`
  default).
- A `.fd` with no recorded progress next to a `.part` that holds no bytes now
  resolves as `Fresh` over the same pair instead of a 0% `Resumable`;
  `PartState::Empty` names that leftover and `PartState::Ready` means there are
  bytes to continue.

### Removed

- `create_cancellation_token`. `CancellationToken` is re-exported, so callers can
  use `CancellationToken::new()` directly.
- The `brotli`, `deflate`, `gzip`, and `zstd` features on the `reqwest`
  dependency, removing transparent decompression (and its dependencies) from the
  dependency graph. The engine needs the raw resource bytes.
