mod error;
mod ready;
mod record;

pub use error::*;
pub use ready::*;
pub use record::*;

use crate::utils::gen_path;
use crate::utils::path_key;
use crate::{PartialConfig, Tx, engine::prefetch};
use fast_down::fast_puller::CookieStore;
use inherit_config::ConfigLayer;
use path_helper::IterStemExt;
use std::path::{Path, PathBuf};
use url::Url;

/// The `filename` / `parse_filename` pair a record contributed to the plan.
///
/// A record's name wins over the caller's and the caller's only fills fields the
/// record left unset; [`State::build`] resolves the output with that precedence,
/// so the same layer has to reach the persisted record. `build` passes it to
/// [`Ready`] and `start` hands it to the run, which applies it whenever a
/// `Fresh` fate rebuilds the record.
#[derive(Debug, Clone)]
pub(crate) struct RecordedName {
    pub(crate) filename: Option<String>,
    pub(crate) parse_filename: Option<bool>,
}

impl RecordedName {
    /// Make `config` resolve the same output as this layer.
    pub(crate) fn apply(&self, config: &mut PartialConfig) {
        config.filename.clone_from(&self.filename);
        config.parse_filename = self.parse_filename;
    }
}

/// Coordinate the probe's cookie store with the run's final configuration.
///
/// * Final cookies disabled: return a disabled store, discarding any temporary
///   jar the probe filled (including cookies collected on redirects and the
///   range probe).
/// * Final cookies enabled and the existing store enabled: keep it (and its
///   jar, with every cookie collected across the redirect chain, metadata and
///   range probe).
/// * Final cookies enabled but the probe ran with cookies disabled: create an
///   enabled store and seed it from the prefetch response's `Set-Cookie`
///   headers, so a session established by the unprefetched/disabled probe is
///   not lost before the download starts.
pub(crate) fn reconcile_cookie_store(
    store: CookieStore,
    enabled: bool,
    resp: &fast_down::reqwest::Response,
) -> CookieStore {
    if !enabled {
        return CookieStore::new(false);
    }
    if store.is_enabled() {
        return store;
    }
    let enabled_store = CookieStore::new(true);
    enabled_store.store_response_cookies(resp.url(), resp.headers());
    enabled_store
}

/// A download that has not been resolved against the remote yet.
///
/// This is the single input phase: it holds the URL and configuration and,
/// optionally, where the `.fd` lives. `fd_path = None` means "no state file
/// picked yet" — [`State::build`] probes the base `<final>.fd` and keeps that
/// path when a `.fd` is there; with no file to keep, [`Ready`] carries `None`
/// through so `start` claims a free name. `fd_path = Some` pins the location,
/// either because the caller located an existing `.fd` or chose one explicitly.
///
/// **`State` never reads the disk.** Reading is the whole job of
/// [`State::build`], which reads the candidate (pinned or default) `.fd` at
/// most once — a pinned `.fd` is read once before the prefetch and that same
/// record is reused when classifying — and compares it against the freshly
/// prefetched remote. [`Ready::start`] re-reads the `.fd` before running so its
/// progress, identity, size and elapsed time edited on disk between planning
/// and starting are re-adopted; the disk file is the authority and edited
/// public `Ready::record` fields are not trusted. To
/// *inspect* an existing `.fd` offline — list what is resumable, or validate a
/// file you located yourself — use [`Record::load`], which decodes it without
/// any network access.
#[derive(Debug, Clone)]
pub struct State {
    /// The persisted record. Until [`State::build`] runs it only carries the
    /// URL and the caller's configuration; the identity and progress are read
    /// from the `.fd` by `build`.
    pub record: Record,
    /// The `.fd` location pinned by [`State::at_path`]; `None` until resolved.
    pub fd_path: Option<PathBuf>,
}

impl State {
    /// Start from a URL with no persisted state yet.
    #[must_use]
    pub const fn new(url: Url, config: PartialConfig) -> Self {
        Self {
            record: Record::new(url, config),
            fd_path: None,
        }
    }

    /// Start from a URL, pinning the exact `.fd` to probe during [`build`].
    ///
    /// Nothing is read here: `build` reads that one file and classifies it
    /// against the remote. Use this when the caller already knows the URL and
    /// wants to resume from a specific state file it located itself.
    ///
    /// When the pinned `.fd` exists and records the same resource URL, its
    /// configuration (headers, proxy, TLS acceptance, cookie store, timeouts,
    /// ...) is merged into the prefetch configuration too, with caller
    /// overrides winning and an empty caller `headers` map treated as unset.
    /// This lets a pinned resume send the credentials the recorded run used
    /// before the probe. An empty path or a path without a file name is refused
    /// by [`build`] as [`PlanError::BadStatePath`].
    ///
    /// The pinned path also decides where the finished file lands: the `.part`
    /// lives next to the `.fd` and is renamed from there, so [`build`] resolves
    /// the destination under the `.fd`'s own directory and ignores `save_dir`.
    /// A bare relative name (`out.fd`) names the current directory. A `filename`
    /// template still applies, resolved relative to that directory.
    ///
    /// [`build`]: Self::build
    #[must_use]
    pub const fn at_path(url: Url, fd_path: PathBuf, config: PartialConfig) -> Self {
        Self {
            record: Record::new(url, config),
            fd_path: Some(fd_path),
        }
    }

    /// Resolve this download against the remote: prefetch, probe for resumable
    /// state, and compute the output path.
    ///
    /// Nothing is written to disk. The returned [`Ready`] keeps the live
    /// prefetch response for `start` to reuse, and reports what starting would
    /// do:
    ///
    /// * [`ResumeOutcome::Resumable`] — a valid `.fd` with a usable `.part`. A
    ///   pair that holds no bytes and records no progress is *not* resumable:
    ///   there is nothing to continue, so it is reported as fresh.
    /// * [`ResumeOutcome::Mismatch`] — state exists but cannot be continued. A
    ///   `.fd` that exists but cannot be read or decoded lands here too
    ///   ([`StateError::Open`] / [`StateError::Decode`]): it is reported rather
    ///   than silently replaced, and the start policy decides what happens —
    ///   the default [`StartMode::Auto`](crate::StartMode::Auto) replaces it
    ///   with a whole-file download, while
    ///   [`StartMode::Resume`](crate::StartMode::Resume) refuses.
    /// * [`ResumeOutcome::Fresh`] — nothing to continue from; `start` reuses the
    ///   known `.fd` location, or claims a free `.fd`/`.part` pair when there is
    ///   none.
    ///
    /// A pinned `fd_path` is probed exactly; otherwise the stems
    /// `claim_pair` would walk are tried (`<final>.fd`,
    /// `name (1).fd`, …), so a pair an interrupted run claimed on a later stem is
    /// found again instead of being left behind. Only regular files count as an
    /// existing `.fd` or `.part`; a directory or special file is skipped. The
    /// walk stops after a few empty
    /// stems past the last hit (`PROBE_GAP_STEMS`), so it is a prefix search, not
    /// an exhaustive one: a `.fd` further out than that gap is not found, and
    /// [`ResumeOutcome::Fresh`] only says nothing was found, not that the
    /// directory holds no state. When a `.fd` is found, its
    /// recorded `filename` and `parse_filename` decide the output name; the
    /// caller's values only fill fields the record left unset. The directory
    /// always comes from the `.fd`'s own location, so the pair can never be
    /// split. Resume is skipped entirely when the server does not support ranged
    /// requests or the caller disabled it.
    ///
    /// A pinned `.fd` is read before the prefetch so its recorded configuration
    /// (headers, proxy, TLS acceptance, cookie store, timeouts, ...) can drive
    /// the probe too, with caller overrides winning and progress excluded.
    /// Recorded credentials are only adopted when the recorded URL identifies
    /// the same resource. Without a pin the `.fd` location may depend on the
    /// response-derived output name, so the probe uses only the caller's
    /// configuration; the recorded configuration is merged once the `.fd` is
    /// read for the download. Because the recorded `cookie_store` is not known
    /// yet in that unpinned case, an unpinned resume probe temporarily runs
    /// with an enabled cookie jar (see [`State::build`]'s cookie handling): it
    /// is kept only if the final merged configuration enables cookies, and is
    /// discarded otherwise.
    ///
    /// A read record is also checked against the requested URL: scheme, host,
    /// effective port and path must match, while fragment and query are ignored
    /// (so a refreshed presigned URL can resume). A mismatch is reported as
    /// [`StateError::UrlChanged`] before any part or range-probe fallback, never
    /// silently overwrites the recorded URL, and is not force-resumable.
    /// Recorded progress that reaches past the remote size is rejected by
    /// validation (a damaged `.fd` is never resumed), while
    /// [`Record::set_progress`] clips new ranges to the recorded size.
    ///
    /// # Errors
    /// Returns [`PlanError`] when the HTTP client cannot be built, the prefetch
    /// exhausts its retries, or the output path cannot be computed. An empty
    /// `save_dir` on a new download and a `.fd` that names its own `.part` are
    /// local mistakes and are reported before any request is sent. A `.fd` path
    /// that collides with its `.part` or with the output — for example a pinned
    /// `out.part` — is refused as [`PlanError::BadStatePath`]. The output is
    /// checked against the name the record itself carries, so a caller `filename`
    /// that equals the `.fd`'s name only collides when no state file overrides
    /// it; otherwise the record's name decides and the plan is accepted. An
    /// unanswered range probe in front of an
    /// existing `.fd` becomes a [`ResumeOutcome::Mismatch`] carrying
    /// [`StateError::RangeProbeUnknown`], which the start policy decides on:
    /// nothing is replaced unless the caller asks for it.
    ///
    /// # Events
    /// `build` publishes on `tx` as it resolves the remote: an
    /// [`Event::InvalidHeader`](crate::Event::InvalidHeader) for each configured
    /// header the prefetch configuration rejects (sent before the first request
    /// attempt), an [`Event::Prefetch`](crate::Event::Prefetch) on success, and
    /// one [`Event::PrefetchError`](crate::Event::PrefetchError) per
    /// **retryable** prefetch attempt (the attempt that exhausts the budget is
    /// returned as [`PlanError::Prefetch`] instead, since the error cannot be
    /// cloned into both places). Deterministic 4xx responses (except `408` and
    /// `429`) are returned as `PlanError::Prefetch` on the first attempt
    /// without emitting an event. These are sent while `build` is still running,
    /// so a caller that wants to observe them should drain `tx` concurrently; a
    /// caller that only inspects the returned [`PlanError`] sees just the final
    /// failure. Nothing else is published until `start`.
    #[allow(clippy::result_large_err, clippy::too_many_lines)]
    pub async fn build(self, tx: &Tx) -> Result<Ready, PlanError> {
        let Self { record, fd_path } = self;
        let url = &record.url;
        // `origin_config` is the caller's configuration with any *recorded
        // progress* stripped: a fresh start rebuilds from it, so leaking the
        // `.fd`'s `downloaded_chunk` here would make a "fresh" download skip the
        // bytes it believes are already on disk (leaving zeros) instead of
        // refetching everything. Progress is re-adopted only on the resume path,
        // via `Record::merge_config`.
        let mut partial = record.config.clone();
        partial.downloaded_chunk = None;
        let mut config = partial.clone().build();

        // An empty path or a path without a file name is not a usable `.fd`,
        // even when there is no `save_dir` either: reject it before anything
        // else.
        if let Some(fd) = fd_path.as_deref()
            && (fd.as_os_str().is_empty() || fd.file_name().is_none())
        {
            return Err(PlanError::BadStatePath(fd.to_path_buf()));
        }

        // The output has to be reachable from the pair: the `.part` sits next to
        // the `.fd` and `finalize` renames it there, so a destination elsewhere
        // would move the file behind the caller's back or make the rename fail
        // across volumes. A pinned `.fd` therefore owns the directory, and
        // `save_dir` applies only to a fresh download; a name template still
        // applies, resolved under that directory.
        //
        // This and the other local checks run before the probe: a configuration
        // mistake must not cost a network round-trip.
        pin_save_dir(fd_path.as_deref(), &mut config)?;
        // A pinned `.fd` owns the destination directory, so the fixed directory
        // must also override the caller layer that fresh fallbacks and the
        // persisted record are rebuilt from. Without this the record (and
        // `Event::Start.parsed_config`) could keep a different `save_dir` than
        // the directory the output actually landed in.
        if fd_path.is_some() {
            partial.save_dir = Some(config.save_dir.clone());
        }

        // The `.fd`, its `.part` and the output must be three different files:
        // `part_path` only swaps the extension, so an `.fd` already ending in
        // `.part` names its own partial file (the sink would overwrite the
        // state). That is visible without the remote, so it is refused here; the
        // output collision needs the resolved name and is checked below.
        if let Some(fd) = fd_path.as_deref() {
            let tmp = crate::utils::part_path(fd);
            // The pair is fixed here, so the easy half of the collision check — a
            // state file naming its own partial file — needs no response.
            if path_key(fd) == path_key(&tmp) {
                return Err(PlanError::BadStatePath(fd.to_path_buf()));
            }
            // An explicit, non-template `filename` fixes the output as well, but
            // only while no `.fd` can override it: a record's name wins over the
            // caller's, so a caller filename equal to the `.fd` may still resolve
            // a different output and be perfectly legal. `plan_output` re-checks
            // the triple once the name layer is known; the pre-probe check is kept
            // for the common case where no state file exists at all, so a plain
            // configuration mistake still costs no round trip.
            if tokio::fs::metadata(fd).await.is_err()
                && let Some(Ok(resolved)) = crate::utils::gen_path_from_name(url, &config)
                && !crate::utils::paths_are_distinct(fd, &tmp, &resolved)
            {
                return Err(PlanError::BadStatePath(fd.to_path_buf()));
            }
        }

        // A pinned `.fd` is known before the probe, so read its recorded
        // configuration and use it for the prefetch too (caller overrides win,
        // progress excluded, and recorded credentials are only adopted when the
        // recorded URL still identifies this same resource). Without a pin the
        // `.fd` location depends on the response-derived output name, so the
        // probe uses the caller's configuration; see the README for this
        // limitation.
        let mut preloaded_record = None;
        let prefetch_config = if config.resume {
            match fd_path.as_deref() {
                Some(fd) => {
                    let loaded = Record::load(fd).await;
                    let prefetch_config = match &loaded {
                        Ok(recorded) if recorded.validate_url(url).is_ok() => {
                            let mut merged = recorded.merged_config(&partial);
                            merged.downloaded_chunk = None;
                            merged.build()
                        }
                        _ => config.clone(),
                    };
                    // Reuse this very read for classification below instead of
                    // opening the pinned `.fd` a second time, closing the window
                    // for it to change between the two reads.
                    preloaded_record = Some(loaded);
                    prefetch_config
                }
                None => config.clone(),
            }
        } else {
            config.clone()
        };
        // The prefetch reports these names as `InvalidHeader` before its first
        // attempt; carry the exact list so the pipeline can skip them without
        // hiding a recorded header the unprefetched layer only adds later.
        let prefetch_invalid = crate::utils::build_header(&prefetch_config.headers).1;
        // An unpinned `.fd` may record `cookie_store = true`, but its location
        // is only discovered after the prefetch. Run the probe with a temporary
        // enabled jar so reqwest's cookie provider saves and replays `Set-Cookie`
        // across the whole prefetch: intermediate redirect responses, the final
        // metadata response and the range probe all share this jar. If the final
        // merged configuration disables cookies, `reconcile_cookie_store` returns
        // a disabled store and drops the temporary jar. Pinned paths already know
        // the recorded setting from the pre-read, so they keep using it.
        let unpinned_resume_probe = fd_path.is_none() && config.resume;
        let cookie_store = if unpinned_resume_probe {
            CookieStore::new(true)
        } else {
            CookieStore::new(prefetch_config.cookie_store)
        };
        let (info, resp) = prefetch(url, &prefetch_config, &cookie_store, tx).await?;

        // Whether the caller pinned a specific `.fd` (via [`State::at_path`]). A
        // `Fresh` outcome keeps that pin, and a `.fd` whose `.part` is missing
        // keeps its own location even unpinned; otherwise `start` claims a free
        // pair.
        let caller_pinned = fd_path.is_some();
        // The `.fd` to probe: the pinned one, or the pair on the stems
        // `claim_pair` would walk next to the output the caller's configuration
        // resolves to. A record found there may still move the output
        // afterwards, but the state that was read stays this file.
        //
        // `pair_found` also covers a stem with only a `.part`: no state can be
        // read from it, but its location is still known and reusing it keeps the
        // next start from orphaning that file on yet another stem.
        let (probe_fd_path, pair_found) = if let Some(fd) = fd_path {
            (fd, false)
        } else {
            let base = gen_path(url, &info, &config).map_err(PlanError::GenPath)?;
            probe_pair_fd(&base)
                .await
                .map_or_else(|| (base.with_added_extension("fd"), false), |fd| (fd, true))
        };

        let (state, plan) = plan_output(
            url,
            &info,
            &config,
            &partial,
            &probe_fd_path,
            preloaded_record,
        )
        .await?;
        let PlannedOutput { final_path, name } = plan;

        // A clean, caller-configured record carrying the current identity but no
        // progress: what every `Fresh` path falls back to. Built lazily, so a
        // resume that never falls back pays for no copy of the configuration.
        let fresh_record = || {
            let mut fresh_partial = partial.clone();
            // `name` is the layer that resolved `final_path` (the record's name
            // wins over the caller's), so a fresh start must keep resolving the
            // same output. It can set the fields back to `None` when neither
            // side named the file: the auto-derived name then comes from the
            // same response.
            if let Some(name) = &name {
                name.apply(&mut fresh_partial);
            }
            let mut fresh = Record::new(url.clone(), fresh_partial);
            fresh.refresh_identity(&info);
            fresh
        };
        // Where the `.fd`/`.part` pair lives is decided here, once: a `.fd` that
        // was read keeps its location whatever its content turns out to mean,
        // while a run that read nothing may still claim a free pair.
        let (record, outcome, fd_path) = match state {
            ResumeState::Loaded(old) => {
                let (record, outcome) = classify(
                    *old,
                    url,
                    &info,
                    &partial,
                    name.as_ref(),
                    &probe_fd_path,
                    &fresh_record,
                )
                .await;
                (record, outcome, Some(probe_fd_path))
            }
            // Resume was disabled, so no state was read, or no `.fd` was found.
            // Either way the pair the probe found still names where an
            // interrupted run left its files, and reusing it keeps the next
            // start from orphaning that `.part` on a later stem. With neither a
            // pin nor a found pair, `start` claims a free one.
            ResumeState::Disabled | ResumeState::Missing => (
                fresh_record(),
                ResumeOutcome::Fresh,
                known_pair_location(caller_pinned, pair_found, probe_fd_path),
            ),
            // The `.fd` cannot be used, but it is still there and still names the
            // pair: keep it so the next start finds it again.
            ResumeState::Broken(e) => (
                fresh_record(),
                ResumeOutcome::Mismatch(e),
                Some(probe_fd_path),
            ),
        };

        // The progress this run may adopt, snapshotted from the `.fd` it read:
        // `Ready::start` puts it back into `record`, so a caller editing the
        // public record cannot inject ranges. A `Fresh` plan and a pair `start`
        // will claim carry none — a new pair is empty by definition, whatever the
        // record still remembers from a `.fd` it is not reusing.
        let recorded_progress = match (&fd_path, &outcome) {
            (Some(_), ResumeOutcome::Resumable | ResumeOutcome::Mismatch(_)) => {
                let progress = record.progress().to_vec();
                (!progress.is_empty()).then_some(progress)
            }
            _ => None,
        };

        // The cookie store must agree with the final merged configuration, not
        // with the prefetch one: the record may inherit an enabled store from a
        // `.fd` the unpinned probe never saw, or a fresh fallback may drop a
        // recorded `true` the pinned probe used. Keep the probe's jar when both
        // enable it (including every cookie saved on redirect responses and the
        // range probe), seed a new enabled store from the final prefetch
        // response when the probe ran with cookies disabled, or discard the
        // temporary/unwanted jar and switch to a disabled store.
        let final_cookie_enabled = record.config.clone().build().cookie_store;
        let cookie_store = reconcile_cookie_store(cookie_store, final_cookie_enabled, &resp);

        Ok(Ready {
            origin_config: partial,
            record,
            requested_url: url.clone(),
            fd_path,
            final_path,
            info,
            resp,
            outcome,
            name,
            recorded_progress,
            cookie_store,
            prefetch_invalid,
        })
    }
}

/// The `.fd` location a fresh start reuses.
///
/// A caller pin always decides it; otherwise a pair the probe found does. With
/// neither there is nothing to reuse, and `start` claims a free pair.
fn known_pair_location(
    caller_pinned: bool,
    pair_found: bool,
    probe_fd_path: PathBuf,
) -> Option<PathBuf> {
    if caller_pinned || pair_found {
        Some(probe_fd_path)
    } else {
        None
    }
}

/// Fill in the output directory a pinned `.fd` owns.
///
/// The `.part` lives next to the `.fd` and `finalize` renames from there, so a
/// pinned state file decides the destination directory. A bare relative name
/// (`out.fd`) has an empty parent, which names the current directory rather than
/// "no directory"; leaving `save_dir` empty would skip the local
/// [`PlanError::MissingSaveDir`] check and only fail later, after the prefetch.
#[allow(clippy::result_large_err)]
fn pin_save_dir(fd_path: Option<&Path>, config: &mut crate::Config) -> Result<(), PlanError> {
    match fd_path.and_then(Path::parent) {
        Some(dir) if dir.as_os_str().is_empty() => config.save_dir = PathBuf::from("."),
        Some(dir) => config.save_dir = dir.to_path_buf(),
        None if config.save_dir.as_os_str().is_empty() => return Err(PlanError::MissingSaveDir),
        None => {}
    }
    Ok(())
}

/// How many empty stems the probe looks past before it stops walking.
///
/// Occupied stems form a prefix in practice, but a user (or a cleanup tool) can
/// remove the first pair while a later stem still holds a resumable `.part`.
/// Stopping at the first gap would report "nothing to reuse" and let the next
/// start claim the empty stem, orphaning the later pair forever.
const PROBE_GAP_STEMS: usize = 3;

/// The `.fd` location to probe when the caller pinned none.
///
/// `claim_pair` walks the output stems (`name`, `name (1)`, …)
/// and takes the first one with no `.fd` or `.part`, so a run that started while
/// a lower stem was occupied leaves its pair on a later one. Probing only the
/// base path would miss that pair forever and make every next start claim yet
/// another stem. Occupied stems form a prefix in practice, so this walks that
/// prefix — looking a few stems past a gap so a removed earlier pair cannot hide
/// a later one — and returns the pair it found. `None` means no stem holds
/// either file and the caller should probe the base.
///
/// A stem holding a `.fd` beats one holding only a `.part`: progress lives in the
/// `.fd`, so a stray partial file left on a later stem must not shadow the state
/// an earlier one recorded. The two are otherwise indistinguishable without
/// reading every candidate, so among stems of the same kind the last hit wins —
/// the one claimed most recently.
async fn probe_pair_fd(base: &Path) -> Option<PathBuf> {
    let mut with_state = None;
    let mut with_part = None;
    let mut gaps = 0usize;
    for stem in base.iter_stem() {
        let fd = stem.with_added_extension("fd");
        let part = crate::utils::part_path(&fd);
        let has_state = is_regular_file(&fd).await;
        if has_state || is_regular_file(&part).await {
            if has_state {
                with_state = Some(fd);
            } else {
                with_part = Some(fd);
            }
            gaps = 0;
        } else {
            gaps += 1;
            if gaps > PROBE_GAP_STEMS {
                break;
            }
        }
    }
    with_state.or(with_part)
}

/// Whether `path` is an existing regular file (following symlinks to one).
///
/// A directory or special file named like a `.fd`/`.part` is not a pair this
/// probe can reuse; treating it as one would pin the run to an unusable path
/// instead of letting a fresh start continue searching or claim a stem.
async fn is_regular_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|meta| meta.is_file())
}

/// What the probed `.fd` means for this run.
enum ResumeState {
    /// The caller disabled resume, so no state was read.
    Disabled,
    /// A `.fd` was read successfully. Boxed because a `Record` carries the whole
    /// persisted configuration, which dwarfs the other variants.
    Loaded(Box<Record>),
    /// There is no `.fd` at the probed path.
    Missing,
    /// A `.fd` exists but cannot be read or decoded.
    Broken(StateError),
}

/// What output-path resolution hands on to the rest of `build`.
struct PlannedOutput {
    /// The file this run will rename the `.part` to.
    final_path: PathBuf,
    /// The record's name fields, when a record was read. A `Fresh` fallback must
    /// keep them so it keeps resolving the same output.
    name: Option<RecordedName>,
}

/// Read any recorded state and resolve the output path against it.
///
/// The record remembers where its download was heading, so its configuration
/// wins and the caller's only fills what the record left unset. A `Fresh`
/// fallback keeps the record's name fields for the same reason: a run
/// interrupted before completion must resolve the same output when it resumes.
///
/// Reading the record here rather than in `build` is what keeps the output name
/// stable: the path is computed from the state that is about to be continued.
#[allow(clippy::result_large_err)]
async fn plan_output(
    url: &Url,
    info: &fast_down::UrlInfo,
    config: &crate::Config,
    partial: &PartialConfig,
    probe_fd_path: &std::path::Path,
    preloaded_record: Option<Result<Record, StateError>>,
) -> Result<(ResumeState, PlannedOutput), PlanError> {
    let state = if config.resume {
        let loaded = match preloaded_record {
            Some(loaded) => loaded,
            None => Record::load(probe_fd_path).await,
        };
        match loaded {
            Ok(record) => ResumeState::Loaded(Box::new(record)),
            Err(StateError::NotFound(_)) => ResumeState::Missing,
            Err(e) => ResumeState::Broken(e),
        }
    } else {
        ResumeState::Disabled
    };
    let recorded = match &state {
        ResumeState::Loaded(record) => Some(record.as_ref()),
        ResumeState::Disabled | ResumeState::Missing | ResumeState::Broken(_) => None,
    };

    let path_partial = recorded.map_or_else(
        || partial.clone(),
        |old| {
            let mut recorded = old.config.clone();
            recorded.inherit_from(partial);
            recorded
        },
    );
    let mut path_config = path_partial.build();
    // The directory always comes from this run: a pinned `.fd` owns it, and a
    // new download uses the caller's `save_dir`.
    path_config.save_dir.clone_from(&config.save_dir);
    let final_path = gen_path(url, info, &path_config).map_err(PlanError::GenPath)?;

    // The name layer that just resolved the output: the record's values win and
    // the caller's fill the fields the record left unset. It is passed on so the
    // persisted record resolves the same output next time instead of picking the
    // caller's (possibly different) name.
    let name = recorded.map(|old| RecordedName {
        filename: old
            .config
            .filename
            .clone()
            .or_else(|| partial.filename.clone()),
        parse_filename: old.config.parse_filename.or(partial.parse_filename),
    });

    // With the name resolved, the last collision is visible: an output named
    // like the `.fd` makes `finalize`'s rename replace the state with the
    // finished file.
    if !crate::utils::paths_are_distinct(
        probe_fd_path,
        &crate::utils::part_path(probe_fd_path),
        &final_path,
    ) {
        return Err(PlanError::BadStatePath(probe_fd_path.to_path_buf()));
    }
    Ok((state, PlannedOutput { final_path, name }))
}

/// Decide what a read `.fd` means for this run.
///
/// Every judgement reads the OLD record and runs before any mutation: `validate`
/// compares the recorded identity, and `part_state` measures the file against
/// the recorded progress, while `merge_config` overwrites the progress.
///
/// The pair's location is not this function's to decide: a record that was read
/// stays where it was found, whatever the verdict.
async fn classify(
    mut old: Record,
    url: &Url,
    info: &fast_down::UrlInfo,
    partial: &PartialConfig,
    name: Option<&RecordedName>,
    probe_fd_path: &Path,
    fresh_record: impl Fn() -> Record,
) -> (Record, ResumeOutcome) {
    let tmp = crate::utils::part_path(probe_fd_path);
    let validation = old.validate(info);
    let url_validation = old.validate_url(url);
    let part = old.part_state(&tmp).await;

    // Every judgement above reads the old record; only after it is collected is
    // the record updated. The update must run before *any* return that hands
    // `old` back: `Ready.record` promises the refreshed identity, the merged
    // configuration, and the name layer that resolved the output, and a `Short`
    // record is still handed back to be inspected (or replaced by the policy).
    // The `Fresh` returns below hand back a new record instead, so the update is
    // wasted there but harmless.
    //
    // The caller's URL replaces the recorded one only when it identifies the
    // same resource. On a URL change the recorded URL is kept so the mismatch
    // remains visible in `Ready.record`; identity is refreshed only when both
    // the URL and the file identity still match.
    if url_validation.is_ok() {
        old.set_url(url);
    }
    let identity_matches = validation.is_ok() && url_validation.is_ok();
    if identity_matches {
        old.refresh_identity(info);
    }
    old.merge_config(partial);
    // The plan resolved the output with the record's name winning over the
    // caller's; keep that choice on the record too, or the next resolve would
    // read a different name and land on a different file.
    if let Some(name) = name {
        name.apply(&mut old.config);
    }
    // Keep the recorded progress bounded by the remote size on a validated
    // resume; a hand-edited record cannot leave the run permanently incomplete.
    if identity_matches && info.size > 0 {
        old.clamp_progress_to(info.size);
    }

    // A different resource URL wins over every part or range-probe fallback:
    // the recorded progress belongs to another resource, so even a missing,
    // empty or short `.part` (or an unanswered probe) must report the URL
    // change instead of silently turning into a fresh download or a probe
    // refusal. This also keeps a `Forced`/`Resume` policy from overwriting the
    // recorded URL. The old record has already been updated above so the
    // mismatch remains inspectable on `Ready.record`.
    if let Err(error) = url_validation {
        return (old, ResumeOutcome::Mismatch(error));
    }

    match part {
        // A `.part` shorter than the recorded progress is unsafe to continue
        // whatever the identity verdict says: the sink would extend it with
        // zeros over the missing span and the run would still report completion.
        // Report the truncation (over a possible identity change) so a `Forced`
        // policy, which accepts a same-size identity change, cannot force a
        // resume over the missing bytes.
        Ok(PartState::Short { actual, recorded }) => {
            return (
                old,
                ResumeOutcome::Mismatch(StateError::Truncated {
                    actual_size: actual,
                    recorded_size: recorded,
                }),
            );
        }
        // The file could not be measured, so its progress cannot be verified.
        // Treating that as "nothing to continue" would replace the pair and
        // overwrite the `.fd`, discarding progress that is probably still valid
        // after a transient failure; the run keeps the old record instead and
        // lets the start policy decide.
        Err(error) => {
            return (
                old,
                ResumeOutcome::Mismatch(StateError::PartUnreadable { path: tmp, error }),
            );
        }
        // Nothing to continue: the `.part` is gone, or no progress is recorded
        // (whatever the file holds). There is no byte to splice, so downloading
        // the whole file over the same location is safe whatever the identity or
        // the range probe says. Answered before both verdicts: an identity
        // change or an unanswered probe must not turn "nothing to resume" into a
        // refusal, and a `Forced` resume of a missing `.part` would otherwise
        // reach a sink that never creates the file.
        Ok(PartState::Missing | PartState::Empty) => {
            return (fresh_record(), ResumeOutcome::Fresh);
        }
        Ok(PartState::Ready) => {}
    }

    // The probe never answered, so whether this server can resume is unknown: it
    // may well serve ranges. Report that instead of reading it as "no ranges",
    // and keep the recorded progress — a policy that forces the resume needs it.
    match info.range_probe {
        fast_down::RangeProbe::Supported | fast_down::RangeProbe::Unsupported => {}
        // `Unknown`, and any state a newer `fast-down` adds: range support is not
        // established, so the recorded state may still be resumable.
        _ => {
            return (old, ResumeOutcome::Mismatch(StateError::RangeProbeUnknown));
        }
    }

    // A `.fd` exists, but the server cannot serve ranges: resume is impossible
    // whatever the `.part` looks like.
    if !info.fast_download {
        return (
            fresh_record(),
            ResumeOutcome::Mismatch(StateError::NotResumable),
        );
    }

    match validation {
        // The `.part` is ready and the identity still matches: continue from it.
        Ok(()) => (old, ResumeOutcome::Resumable),
        Err(e) => (old, ResumeOutcome::Mismatch(e)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    #![allow(clippy::single_range_in_vec_init)]

    use super::*;
    use bytes::Bytes;
    use fast_down::{FileId, RangeProbe, UrlInfo};
    use http_body_util::Full;
    use hyper::{
        Request, Response, StatusCode,
        body::Incoming,
        header::{
            ACCEPT_RANGES, AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, RANGE,
            SET_COOKIE,
        },
        server::conn::http1,
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use std::{
        collections::HashMap,
        convert::Infallible,
        sync::{Arc, Mutex},
    };

    fn url() -> Url {
        Url::parse("https://example.com/video.mp4").unwrap()
    }

    fn info(size: u64) -> UrlInfo {
        UrlInfo {
            size,
            raw_name: "video.mp4".to_string(),
            range_probe: RangeProbe::Supported,
            fast_download: true,
            final_url: url(),
            file_id: FileId::new(Some("e"), None),
            content_type: None,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fd_state_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fresh_record() -> Record {
        Record::new(url(), PartialConfig::default())
    }

    /// A bare relative `.fd` has an empty parent. Leaving `save_dir` empty would
    /// skip the local `MissingSaveDir` check and only fail after the prefetch.
    #[test]
    fn a_bare_relative_fd_resolves_against_the_current_directory() {
        let mut config = PartialConfig {
            save_dir: Some(PathBuf::from("elsewhere")),
            ..PartialConfig::default()
        }
        .build();
        pin_save_dir(Some(Path::new("out.fd")), &mut config).unwrap();
        assert_eq!(
            config.save_dir,
            PathBuf::from("."),
            "the pinned pair owns the directory, and an empty parent is '.'"
        );

        let mut config = PartialConfig::default().build();
        let err = pin_save_dir(None, &mut config).expect_err("a new download needs a directory");
        assert!(matches!(err, PlanError::MissingSaveDir), "got {err:?}");
    }

    /// Claimed pairs live on the stem `claim_pair` picked,
    /// which is a later one when the base stem was occupied. Probing only the
    /// base would never find them again.
    #[tokio::test]
    async fn probing_walks_the_claimed_pair_stems() {
        let dir = temp_dir("probe_stems");
        let base = dir.join("out.bin");
        assert_eq!(
            probe_pair_fd(&base).await,
            None,
            "an empty base has no pair to reuse"
        );

        // A `.part` alone still names an interrupted pair on that stem.
        std::fs::write(dir.join("out.bin.part"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            Some(dir.join("out.bin.fd")),
            "a lone .part names the pair's location"
        );

        // A stem claimed while the first was occupied is found as well.
        std::fs::write(dir.join("out.bin.fd"), []).unwrap();
        std::fs::write(dir.join("out (1).bin.fd"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            Some(dir.join("out (1).bin.fd")),
            "the newest claimed stem is the pair to probe"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Removing the first pair must not hide a later stem that still holds a
    /// resumable `.part`: the probe is allowed to look past a gap.
    #[tokio::test]
    async fn probing_finds_a_pair_past_a_removed_stem() {
        let dir = temp_dir("probe_gap");
        let base = dir.join("out.bin");

        std::fs::write(dir.join("out (1).bin.part"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            Some(dir.join("out (1).bin.fd")),
            "a pair behind an empty stem must still be found"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.part` left on a later stem carries no progress: only a `.fd` does. It
    /// must not shadow the state an earlier stem recorded, or the next run starts
    /// over and leaves the resumable pair orphaned for good.
    #[tokio::test]
    async fn probing_prefers_a_state_file_over_a_lone_part() {
        let dir = temp_dir("probe_prefer_state");
        let base = dir.join("out.bin");

        // The resumable pair sits on the base stem…
        std::fs::write(dir.join("out.bin.fd"), []).unwrap();
        std::fs::write(dir.join("out.bin.part"), []).unwrap();
        // …while a stray `.part` the interrupted run never recorded sits later.
        std::fs::write(dir.join("out (1).bin.part"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            Some(dir.join("out.bin.fd")),
            "a lone `.part` must not hide the state that can carry progress"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The walk past a gap is bounded: `PROBE_GAP_STEMS` empty stems are walked,
    /// one more ends the search. Pinning the bound keeps `build`'s statement about
    /// the search honest — it is a prefix walk, not "every stem `claim_pair`
    /// would use".
    #[tokio::test]
    async fn probing_stops_after_the_gap_limit() {
        let dir = temp_dir("probe_gap_limit");

        // One empty stem more than `PROBE_GAP_STEMS` and the pair is out of reach.
        let far = dir.join("far");
        std::fs::create_dir_all(&far).unwrap();
        std::fs::write(far.join("wide (4).bin.part"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&far.join("wide.bin")).await,
            None,
            "a pair past {} empty stems must not be probed",
            PROBE_GAP_STEMS + 1
        );

        // Exactly `PROBE_GAP_STEMS` empty stems out, and it is still found.
        let near = dir.join("near");
        std::fs::create_dir_all(&near).unwrap();
        std::fs::write(near.join("wide (3).bin.part"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&near.join("wide.bin")).await,
            Some(near.join("wide (3).bin.fd")),
            "a pair exactly {PROBE_GAP_STEMS} empty stems out is still found"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The record's name wins over the caller's when resolving the output, and
    /// the same layer has to reach the stored record or the next resolve reads a
    /// different name.
    #[tokio::test]
    async fn the_record_name_wins_and_is_kept_for_the_next_resolve() {
        let dir = temp_dir("record_name");
        let fd = dir.join("video.mp4.fd");
        let mut on_disk = Record::new(
            url(),
            PartialConfig {
                filename: Some("named.bin".into()),
                ..PartialConfig::default()
            },
        );
        on_disk.size = 100;
        on_disk.etag = Some("e".into());
        on_disk.store(&fd).await.unwrap();

        let caller = PartialConfig {
            filename: Some("caller.bin".into()),
            ..PartialConfig::default()
        };
        let config = PartialConfig {
            save_dir: Some(dir.clone()),
            ..PartialConfig::default()
        }
        .build();
        let (state, plan) = plan_output(&url(), &info(100), &config, &caller, &fd, None)
            .await
            .unwrap();
        assert!(matches!(state, ResumeState::Loaded(_)));
        assert!(
            plan.final_path.ends_with("named.bin"),
            "the record's name decides the output, got {:?}",
            plan.final_path
        );
        let name = plan.name.expect("a read record contributes its name layer");
        assert_eq!(name.filename.as_deref(), Some("named.bin"));
        assert_eq!(
            name.parse_filename, None,
            "unset fields come from the caller, which left it unset too"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A resumable record must keep the name that resolved its output instead of
    /// silently adopting the caller's different one, which would make the next
    /// resolve look at another file.
    #[tokio::test]
    async fn classify_keeps_the_record_name_over_a_caller_rename() {
        let dir = temp_dir("classify_name");
        let fd = dir.join("video.mp4.fd");
        let part = crate::utils::part_path(&fd);
        std::fs::write(&part, vec![0u8; 64]).unwrap();

        let mut record = Record::new(
            url(),
            PartialConfig {
                filename: Some("named.bin".into()),
                ..PartialConfig::default()
            },
        );
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);

        let name = RecordedName {
            filename: Some("named.bin".into()),
            parse_filename: None,
        };
        let caller = PartialConfig {
            filename: Some("caller.bin".into()),
            ..PartialConfig::default()
        };
        let (record, outcome) = classify(
            record,
            &url(),
            &info(100),
            &caller,
            Some(&name),
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(outcome, ResumeOutcome::Resumable),
            "got {outcome:?}"
        );
        assert_eq!(
            record.config.filename.as_deref(),
            Some("named.bin"),
            "the persisted record must keep resolving the same output"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.part` that is gone, or a record claiming no progress, leaves nothing
    /// to splice, so it decides before the probe and identity checks: those say
    /// nothing about bytes that were never written. Decided after them, a
    /// `Forced` policy would resume into a missing `.part` and an unanswered
    /// probe would block a download that has nothing to lose.
    #[tokio::test]
    async fn a_missing_or_empty_part_is_fresh_whatever_the_remote_says() {
        let dir = temp_dir("no_part_order");
        let fd = dir.join("video.mp4.fd");
        let part = crate::utils::part_path(&fd);

        // Same size, different identity, and no `.part`: a mismatch the old
        // order returned before ever looking at the `.part`.
        let mut record = Record::new(url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("old".into());
        record.set_progress(vec![0..64]);
        let (fresh, outcome) = classify(
            record,
            &url(),
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(outcome, ResumeOutcome::Fresh),
            "nothing to continue must be fresh whatever the identity says, got {outcome:?}"
        );
        assert!(
            fresh.progress().is_empty(),
            "a fresh record must not keep progress no `.part` holds"
        );

        // Bytes in the `.part` without recorded progress are `Empty`: neither an
        // unanswered probe nor a server without ranges has anything to protect.
        // Both verdicts are checked separately so moving the `Empty` check after
        // either one fails here.
        std::fs::write(&part, vec![0u8; 32]).unwrap();
        let mut unknown_probe = info(100);
        unknown_probe.range_probe = RangeProbe::Unknown;
        let mut no_ranges = info(100);
        no_ranges.fast_download = false;
        for remote in [unknown_probe, no_ranges] {
            let mut record = Record::new(url(), PartialConfig::default());
            record.size = 100;
            record.etag = Some("e".into());
            let (fresh, outcome) = classify(
                record,
                &url(),
                &remote,
                &PartialConfig::default(),
                None,
                &fd,
                fresh_record,
            )
            .await;
            assert!(
                matches!(outcome, ResumeOutcome::Fresh),
                "unrecorded bytes must stay fresh (probe={:?}, fast_download={}), got {outcome:?}",
                remote.range_probe,
                remote.fast_download
            );
            assert!(
                fresh.progress().is_empty(),
                "a fresh record must not keep progress the `.part` does not account for"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bytes in the `.part` are not progress: without a recorded range a resume
    /// would be a 0% task, so the pair is fresh even when the file is not empty.
    #[tokio::test]
    async fn a_non_empty_part_without_recorded_progress_is_fresh() {
        let dir = temp_dir("zero_progress");
        let fd = dir.join("video.mp4.fd");
        std::fs::write(crate::utils::part_path(&fd), vec![0u8; 32]).unwrap();

        let mut record = Record::new(url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());

        let (record, outcome) = classify(
            record,
            &url(),
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(outcome, ResumeOutcome::Fresh),
            "unrecorded bytes must not become a 0% resume, got {outcome:?}"
        );
        assert_eq!(
            record.progress().len(),
            0,
            "unrecorded bytes must not count as progress"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.part` that cannot be measured is not a missing `.part`: reporting it
    /// as one would make `build` replace the pair and overwrite the `.fd`,
    /// discarding progress that a transient failure left intact.
    #[tokio::test]
    async fn an_unmeasurable_part_is_a_mismatch_and_keeps_the_progress() {
        let dir = temp_dir("unreadable_part");
        // A name the OS refuses to look up: the stat fails without `NotFound`.
        let fd = dir.join("bad\u{0}name.fd");

        let mut record = Record::new(url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);

        let (kept, outcome) = classify(
            record,
            &url(),
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        match outcome {
            ResumeOutcome::Mismatch(StateError::PartUnreadable { error, .. }) => assert_ne!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "`NotFound` alone is `Missing`, not `PartUnreadable`"
            ),
            other => panic!("an unmeasurable .part must be its own mismatch, got {other:?}"),
        }
        assert_eq!(
            kept.progress(),
            [0..64],
            "an unmeasurable .part must not clear the recorded progress"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `.fd` whose `.part` is missing still names the pair, and a caller pin
    /// names it too; `resume = false` must keep reusing that location instead of
    /// orphaning the files on a later stem. With neither there is nothing to
    /// reuse and `start` claims a fresh pair.
    #[test]
    fn a_known_pair_location_survives_a_disabled_resume() {
        let fd = PathBuf::from("out.bin.fd");
        assert_eq!(
            known_pair_location(false, true, fd.clone()),
            Some(fd.clone()),
            "a pair the probe found is reused"
        );
        assert_eq!(
            known_pair_location(true, false, fd.clone()),
            Some(fd.clone()),
            "a caller pin is reused"
        );
        assert_eq!(
            known_pair_location(false, false, fd),
            None,
            "with nothing found, `start` claims a free pair"
        );
    }

    /// A `.fd` whose `.part` is gone has nothing to splice: the identity change
    /// and an unanswered probe are both irrelevant, and refusing on them used to
    /// send a `Forced` resume at a sink that never creates the `.part`.
    #[tokio::test]
    async fn a_missing_part_is_fresh_whatever_the_identity_and_probe_say() {
        let dir = temp_dir("missing_part_verdicts");
        let fd = dir.join("video.mp4.fd");

        let mut record = Record::new(url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("old".into());
        record.set_progress(vec![0..64]);

        // Same size, different ETag: a `Forced` resume would accept this.
        let mut changed = info(100);
        changed.file_id = FileId::new(Some("new"), None);
        let (fresh, outcome) = classify(
            record.clone(),
            &url(),
            &changed,
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(outcome, ResumeOutcome::Fresh),
            "a `.part` that does not exist has nothing to resume, got {outcome:?}"
        );
        assert_eq!(
            fresh.progress().len(),
            0,
            "a fresh plan must not keep the old progress"
        );

        // An unanswered probe is the other verdict that used to win.
        let mut unknown = info(100);
        unknown.range_probe = RangeProbe::Unknown;
        let (_, outcome) = classify(
            record,
            &url(),
            &unknown,
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(outcome, ResumeOutcome::Fresh),
            "an unanswered probe must not block a pair with no `.part`, got {outcome:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Truncation stays a mismatch even when the identity changed: the sink
    /// would zero-fill the missing span and the run would still report success.
    #[tokio::test]
    async fn a_short_part_is_truncated_over_an_identity_change() {
        let dir = temp_dir("short_part_identity");
        let fd = dir.join("video.mp4.fd");
        std::fs::write(crate::utils::part_path(&fd), vec![0u8; 16]).unwrap();

        let mut record = Record::new(url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("old".into());
        record.set_progress(vec![0..64]);

        let mut changed = info(100);
        changed.file_id = FileId::new(Some("new"), None);
        let (_, outcome) = classify(
            record,
            &url(),
            &changed,
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(
                outcome,
                ResumeOutcome::Mismatch(StateError::Truncated {
                    actual_size: 16,
                    recorded_size: 64
                })
            ),
            "got {outcome:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn probing_ignores_directories_and_special_files() {
        let dir = temp_dir("probe_non_files");
        let base = dir.join("out.bin");
        std::fs::create_dir_all(dir.join("out.bin.fd")).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            None,
            "a directory named like a .fd is not a state file"
        );
        std::fs::create_dir_all(dir.join("out (1).bin.part")).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            None,
            "a directory named like a .part is not a partial file"
        );
        std::fs::write(dir.join("out (2).bin.part"), []).unwrap();
        assert_eq!(
            probe_pair_fd(&base).await,
            Some(dir.join("out (2).bin.fd")),
            "a real regular file on a later stem is still found"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn classify_reports_url_changed_even_when_size_and_identity_match() {
        let dir = temp_dir("classify_url_changed");
        let fd = dir.join("video.mp4.fd");
        std::fs::write(crate::utils::part_path(&fd), vec![0u8; 64]).unwrap();
        let recorded_url = Url::parse("https://example.com/old.mp4").unwrap();
        let requested_url = Url::parse("https://example.com/new.mp4").unwrap();
        let mut record = Record::new(recorded_url.clone(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);

        let (record, outcome) = classify(
            record,
            &requested_url,
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        match outcome {
            ResumeOutcome::Mismatch(StateError::UrlChanged {
                recorded,
                requested,
            }) => {
                assert_eq!(recorded, recorded_url);
                assert_eq!(requested, requested_url);
            }
            other => {
                panic!("same size/identity with another URL must be UrlChanged, got {other:?}")
            }
        }
        assert_eq!(
            record.url, recorded_url,
            "a URL mismatch must not be silently overwritten with the requested URL"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn classify_resumes_when_only_the_presigned_query_changed() {
        let dir = temp_dir("classify_query_refresh");
        let fd = dir.join("video.mp4.fd");
        std::fs::write(crate::utils::part_path(&fd), vec![0u8; 64]).unwrap();
        let recorded_url = Url::parse("https://example.com/video.mp4?signature=old").unwrap();
        let requested_url = Url::parse("https://example.com/video.mp4?signature=new").unwrap();
        let mut record = Record::new(recorded_url, PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);

        let (record, outcome) = classify(
            record,
            &requested_url,
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert!(
            matches!(outcome, ResumeOutcome::Resumable),
            "a refreshed query still names the same resource, got {outcome:?}"
        );
        assert_eq!(
            record.url, requested_url,
            "a matching requested URL replaces the recorded one"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn at_path_refuses_an_empty_or_nameless_fd_before_prefetch() {
        let (tx, _rx) = crate::create_channel();
        let url = Url::parse("http://127.0.0.1:1/never").unwrap();
        for bad in [
            PathBuf::new(),
            PathBuf::from("."),
            PathBuf::from(".."),
            PathBuf::from("/"),
        ] {
            let err = State::at_path(url.clone(), bad.clone(), PartialConfig::default())
                .build(&tx)
                .await
                .expect_err("an unusable pinned .fd path must be refused");
            assert!(
                matches!(&err, PlanError::BadStatePath(path) if path == &bad),
                "got {err:?} for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn build_records_the_headers_prefetch_reported_as_invalid() {
        let dir = temp_dir("prefetch_invalid_recorded");
        let (addr, _hits) = capture_server().await;
        let url = Url::parse(&format!("http://{addr}/file.bin")).unwrap();
        let caller = PartialConfig {
            save_dir: Some(dir.clone()),
            proxy: Some(fast_down::Proxy::No),
            headers: Some(crate::Headers::from(HashMap::from([(
                "Invalid Name".to_string(),
                "x".to_string(),
            )]))),
            ..PartialConfig::default()
        };
        let (tx, _rx) = crate::create_channel();
        let ready = State::new(url, caller).build(&tx).await.unwrap();
        assert_eq!(
            ready.prefetch_invalid,
            vec!["Invalid Name".to_string()],
            "the pipeline gets the exact list the prefetch reported"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[derive(Debug, Clone)]
    struct CapturedRequest {
        headers: Vec<(String, String)>,
    }

    fn captured_header<'a>(request: &'a CapturedRequest, name: &str) -> Option<&'a str> {
        request
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    async fn capture_server() -> (std::net::SocketAddr, Arc<Mutex<Vec<CapturedRequest>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
        let served = hits.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let hits = served.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let hits = hits.clone();
                        async move {
                            let headers = req
                                .headers()
                                .iter()
                                .map(|(name, value)| {
                                    (
                                        name.as_str().to_string(),
                                        value.to_str().unwrap_or("").to_string(),
                                    )
                                })
                                .collect::<Vec<_>>();
                            hits.lock().unwrap().push(CapturedRequest { headers });
                            let is_range = req.headers().contains_key(RANGE);
                            let mut builder = Response::builder()
                                .status(if is_range {
                                    StatusCode::PARTIAL_CONTENT
                                } else {
                                    StatusCode::OK
                                })
                                .header(CONTENT_LENGTH, if is_range { "1" } else { "1024" })
                                .header(ACCEPT_RANGES, "bytes")
                                .header(ETAG, "etag-test")
                                .header(CONTENT_TYPE, "application/octet-stream");
                            if is_range {
                                builder = builder.header(CONTENT_RANGE, "bytes 0-0/1024");
                            } else {
                                builder = builder.header(SET_COOKIE, "sid=recorded; Path=/");
                            }
                            let body_bytes: Bytes = if is_range {
                                Bytes::from_static(&[0])
                            } else {
                                Bytes::from(vec![0u8; 1024])
                            };
                            Ok::<_, Infallible>(builder.body(Full::new(body_bytes)).unwrap())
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

    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn pinned_resume_prefetch_restores_recorded_config() {
        let dir = temp_dir("pinned_prefetch_config");
        let (addr, hits) = capture_server().await;
        let url = Url::parse("http://example.invalid/video.bin?token=presign-secret").unwrap();
        let fd = dir.join("video.bin.fd");
        let part = crate::utils::part_path(&fd);
        tokio::fs::write(&part, vec![0u8; 512]).await.unwrap();

        let mut recorded = Record::new(
            url.clone(),
            PartialConfig {
                headers: Some(crate::Headers::from(HashMap::from([
                    (
                        "Authorization".to_string(),
                        "Bearer recorded-token".to_string(),
                    ),
                    ("X-Custom".to_string(), "recorded-value".to_string()),
                ]))),
                proxy: Some(fast_down::Proxy::Custom(format!(
                    "http://user:proxy-secret@127.0.0.1:{}",
                    addr.port()
                ))),
                cookie_store: Some(true),
                ..PartialConfig::default()
            },
        );
        recorded.size = 1024;
        recorded.etag = Some("etag-test".into());
        recorded.set_progress(vec![0..512]);
        recorded.store(&fd).await.unwrap();

        // An explicit empty header map must inherit the recorded headers.
        let caller = PartialConfig {
            headers: Some(crate::Headers::default()),
            ..PartialConfig::default()
        };
        let (tx, _rx) = crate::create_channel();
        let ready = State::at_path(url.clone(), fd.clone(), caller)
            .build(&tx)
            .await
            .unwrap();
        assert!(
            matches!(ready.outcome, ResumeOutcome::Resumable),
            "the pinned pair should resume, got {:?}",
            ready.outcome
        );

        {
            let hits = hits.lock().unwrap();
            assert!(hits.len() >= 2, "metadata + range probe expected: {hits:?}");
            let metadata = &hits[0];
            assert_eq!(
                captured_header(metadata, "authorization"),
                Some("Bearer recorded-token"),
                "recorded Authorization must reach the prefetch"
            );
            assert_eq!(
                captured_header(metadata, "x-custom"),
                Some("recorded-value"),
                "recorded custom headers must reach the prefetch"
            );
            assert!(
                hits.iter()
                    .skip(1)
                    .any(|request| captured_header(request, "cookie")
                        .is_some_and(|cookie| cookie.contains("sid=recorded"))),
                "the recorded cookie_store must keep the session cookie for the probe: {hits:?}"
            );
        }

        let debug = format!("{ready:?}");
        for secret in ["recorded-token", "proxy-secret", "presign-secret"] {
            assert!(
                !debug.contains(secret),
                "Ready Debug leaked {secret}: {debug}"
            );
        }
        assert!(
            debug.contains("recorded-value"),
            "non-sensitive header values stay visible: {debug}"
        );
        assert!(
            debug.contains("200 OK"),
            "response status is shown: {debug}"
        );
        assert!(debug.contains("example.invalid/video.bin"), "{debug}");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    #[allow(clippy::significant_drop_tightening)]
    async fn pinned_url_change_does_not_send_recorded_credentials() {
        let dir = temp_dir("pinned_url_change_credentials");
        let (addr, hits) = capture_server().await;
        let requested = Url::parse(&format!("http://{addr}/requested.bin")).unwrap();
        let recorded_url = Url::parse(&format!("http://{addr}/recorded.bin")).unwrap();
        let fd = dir.join("requested.bin.fd");
        let part = crate::utils::part_path(&fd);
        tokio::fs::write(&part, vec![0u8; 64]).await.unwrap();

        let mut recorded = Record::new(
            recorded_url.clone(),
            PartialConfig {
                headers: Some(crate::Headers::from(HashMap::from([(
                    "Authorization".to_string(),
                    "Bearer recorded-token".to_string(),
                )]))),
                ..PartialConfig::default()
            },
        );
        recorded.size = 1024;
        recorded.etag = Some("etag-test".into());
        recorded.set_progress(vec![0..64]);
        recorded.store(&fd).await.unwrap();

        let caller = PartialConfig {
            proxy: Some(fast_down::Proxy::No),
            ..PartialConfig::default()
        };
        let (tx, _rx) = crate::create_channel();
        let ready = State::at_path(requested.clone(), fd.clone(), caller)
            .build(&tx)
            .await
            .unwrap();
        assert!(
            matches!(
                ready.outcome,
                ResumeOutcome::Mismatch(StateError::UrlChanged { .. })
            ),
            "a different path must be UrlChanged, got {:?}",
            ready.outcome
        );
        assert_eq!(
            ready.record.url, recorded_url,
            "the recorded URL stays visible on mismatch"
        );
        {
            let hits = hits.lock().unwrap();
            assert!(
                hits.iter()
                    .all(|request| captured_header(request, AUTHORIZATION.as_str()).is_none()),
                "recorded credentials must not be sent to a different URL: {hits:?}"
            );
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A URL mismatch must win over every part or range-probe fallback: the
    /// recorded progress belongs to another resource, so even a missing, empty
    /// or short `.part` or an unanswered probe reports `UrlChanged` (never
    /// `Fresh`/`Truncated`/`RangeProbeUnknown`).
    #[tokio::test]
    async fn classify_reports_url_changed_over_part_and_probe_fallbacks() {
        let dir = temp_dir("url_changed_priority");
        let fd = dir.join("video.mp4.fd");
        let part = crate::utils::part_path(&fd);
        let recorded_url = Url::parse("https://example.com/old.mp4").unwrap();
        let requested_url = Url::parse("https://example.com/new.mp4").unwrap();
        let base_record = || {
            let mut record = Record::new(recorded_url.clone(), PartialConfig::default());
            record.size = 100;
            record.etag = Some("e".into());
            record
        };
        let assert_url_changed = |outcome: ResumeOutcome, case: &str| match outcome {
            ResumeOutcome::Mismatch(StateError::UrlChanged {
                recorded,
                requested,
            }) => {
                assert_eq!(recorded, recorded_url, "{case}: recorded URL");
                assert_eq!(requested, requested_url, "{case}: requested URL");
            }
            other => panic!("{case}: expected UrlChanged, got {other:?}"),
        };

        // Missing `.part`.
        let mut record = base_record();
        record.set_progress(vec![0..64]);
        let (kept, outcome) = classify(
            record,
            &requested_url,
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert_url_changed(outcome, "missing part");
        assert_eq!(kept.url, recorded_url);

        // Empty (`.part` holds bytes but the record claims no progress).
        std::fs::write(&part, vec![0u8; 32]).unwrap();
        let record = base_record();
        let (kept, outcome) = classify(
            record,
            &requested_url,
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert_url_changed(outcome, "empty record progress");
        assert_eq!(kept.url, recorded_url);

        // Short `.part` (truncated).
        std::fs::write(&part, vec![0u8; 16]).unwrap();
        let mut record = base_record();
        record.set_progress(vec![0..64]);
        let (kept, outcome) = classify(
            record,
            &requested_url,
            &info(100),
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert_url_changed(outcome, "short part");
        assert_eq!(kept.url, recorded_url);

        // Unanswered range probe.
        std::fs::write(&part, vec![0u8; 64]).unwrap();
        let mut unknown = info(100);
        unknown.range_probe = RangeProbe::Unknown;
        let mut record = base_record();
        record.set_progress(vec![0..64]);
        let (kept, outcome) = classify(
            record,
            &requested_url,
            &unknown,
            &PartialConfig::default(),
            None,
            &fd,
            fresh_record,
        )
        .await;
        assert_url_changed(outcome, "unknown probe");
        assert_eq!(kept.url, recorded_url);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `Forced` and `Resume` must both refuse a URL change without rewriting
    /// the recorded URL in the `.fd`, whatever the `.part`/probe state.
    #[tokio::test]
    async fn url_changed_is_not_overwritten_by_forced_or_resume_start() {
        let dir = temp_dir("url_changed_refuse");
        let (addr, _hits) = capture_server().await;
        let requested = Url::parse(&format!("http://{addr}/requested.bin")).unwrap();
        let recorded_url = Url::parse(&format!("http://{addr}/recorded.bin")).unwrap();
        let fd = dir.join("requested.bin.fd");
        let part = crate::utils::part_path(&fd);
        std::fs::write(&part, vec![0u8; 64]).unwrap();

        let mut recorded = Record::new(recorded_url.clone(), PartialConfig::default());
        recorded.size = 1024;
        recorded.etag = Some("etag-test".into());
        recorded.set_progress(vec![0..64]);
        recorded.store(&fd).await.unwrap();

        for mode in [crate::StartMode::Forced, crate::StartMode::Resume] {
            let caller = PartialConfig {
                proxy: Some(fast_down::Proxy::No),
                ..PartialConfig::default()
            };
            let (tx, rx) = crate::create_channel();
            let ready = State::at_path(requested.clone(), fd.clone(), caller)
                .build(&tx)
                .await
                .unwrap();
            assert!(
                matches!(
                    ready.outcome,
                    ResumeOutcome::Mismatch(StateError::UrlChanged { .. })
                ),
                "precondition: URL change must be reported, got {:?}",
                ready.outcome
            );
            assert_eq!(ready.record.url, recorded_url);
            let ctx = crate::Ctx::new();
            let handle = ready.start(mode, tx, &ctx);
            let mut resume_error = false;
            let mut terminal = None;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Ok(event) = rx.recv().await {
                    match event {
                        crate::Event::ResumeError(StateError::UrlChanged { .. }) => {
                            resume_error = true;
                        }
                        crate::Event::Terminated(reason) => {
                            terminal = Some(reason);
                            break;
                        }
                        _ => {}
                    }
                }
            })
            .await
            .expect("a refused start must terminate");
            assert!(resume_error, "{mode:?} must report UrlChanged");
            assert_eq!(
                terminal,
                Some(crate::TerminationReason::Failed),
                "{mode:?} must fail rather than overwrite the state"
            );
            assert_eq!(
                Record::load(&fd).await.unwrap().url,
                recorded_url,
                "{mode:?} must leave the recorded URL on disk"
            );
            handle.await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unpinned resume reads the record after the prefetch; the recorded
    /// `cookie_store = true` must still produce an enabled store for the
    /// download even though the prefetch ran with the caller's disabled one.
    #[tokio::test]
    async fn unpinned_resume_enables_the_cookie_store_the_final_config_asks_for() {
        let dir = temp_dir("unpinned_cookie_enable");
        let (addr, _hits) = capture_server().await;
        let url = Url::parse(&format!("http://{addr}/video.bin")).unwrap();
        let fd = dir.join("out.bin.fd");
        let part = crate::utils::part_path(&fd);
        std::fs::write(&part, vec![0u8; 64]).unwrap();

        let mut recorded = Record::new(
            url.clone(),
            PartialConfig {
                filename: Some("out.bin".into()),
                parse_filename: Some(false),
                cookie_store: Some(true),
                ..PartialConfig::default()
            },
        );
        recorded.size = 1024;
        recorded.etag = Some("etag-test".into());
        recorded.set_progress(vec![0..64]);
        recorded.store(&fd).await.unwrap();

        let caller = PartialConfig {
            save_dir: Some(dir.clone()),
            filename: Some("out.bin".into()),
            parse_filename: Some(false),
            proxy: Some(fast_down::Proxy::No),
            ..PartialConfig::default()
        };
        let (tx, _rx) = crate::create_channel();
        let ready = State::new(url, caller).build(&tx).await.unwrap();
        assert!(
            matches!(ready.outcome, ResumeOutcome::Resumable),
            "precondition: the seeded pair should be resumable, got {:?}",
            ready.outcome
        );
        assert_eq!(ready.record.config.cookie_store, Some(true));
        assert!(
            ready.cookie_store.is_enabled(),
            "the download must enable the cookie jar the final config asks for"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// An unpinned resume probe temporarily enables a cookie jar so a recorded
    /// `cookie_store = true` can benefit from cookies collected before the
    /// `.fd` is read. When the final configuration leaves cookies disabled, that
    /// temporary jar (and every cookie it collected) must be discarded.
    #[tokio::test]
    async fn unpinned_probe_discards_temporary_cookie_jar_when_final_config_disables_cookies() {
        let dir = temp_dir("unpinned_cookie_discard");
        let (addr, _hits) = capture_server().await;
        let url = Url::parse(&format!("http://{addr}/video.bin")).unwrap();
        let caller = PartialConfig {
            save_dir: Some(dir.clone()),
            filename: Some("out.bin".into()),
            parse_filename: Some(false),
            proxy: Some(fast_down::Proxy::No),
            ..PartialConfig::default()
        };
        assert!(
            !caller.clone().build().cookie_store,
            "the caller leaves cookies disabled by default"
        );
        let (tx, _rx) = crate::create_channel();
        let ready = State::new(url, caller).build(&tx).await.unwrap();
        assert!(
            matches!(ready.outcome, ResumeOutcome::Fresh),
            "precondition: no .fd exists, got {:?}",
            ready.outcome
        );
        assert!(
            !ready.cookie_store.is_enabled(),
            "the temporary probe jar must be discarded when the final config disables cookies"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A pinned probe may use the recorded `cookie_store = true`, but a fresh
    /// fallback rebuilds the final config from the caller's layer (disabled):
    /// the download must then receive a disabled store, not the probe's jar.
    #[tokio::test]
    async fn pinned_fresh_fallback_disables_the_cookie_store_when_the_final_config_does() {
        let dir = temp_dir("pinned_cookie_fresh_disable");
        let (addr, _hits) = capture_server().await;
        let url = Url::parse(&format!("http://{addr}/video.bin")).unwrap();
        let fd = dir.join("video.bin.fd");

        let mut recorded = Record::new(
            url.clone(),
            PartialConfig {
                cookie_store: Some(true),
                ..PartialConfig::default()
            },
        );
        recorded.size = 1024;
        recorded.etag = Some("etag-test".into());
        recorded.set_progress(vec![0..64]);
        recorded.store(&fd).await.unwrap();

        let caller = PartialConfig {
            proxy: Some(fast_down::Proxy::No),
            ..PartialConfig::default()
        };
        let (tx, _rx) = crate::create_channel();
        let ready = State::at_path(url, fd, caller).build(&tx).await.unwrap();
        assert!(
            matches!(ready.outcome, ResumeOutcome::Fresh),
            "precondition: a missing part must fall back to fresh, got {:?}",
            ready.outcome
        );
        assert_ne!(
            ready.record.config.cookie_store,
            Some(true),
            "the fresh record comes from the caller layer, which disables cookies"
        );
        assert!(
            !ready.cookie_store.is_enabled(),
            "the final disabled config must not hand the download the probe's jar"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A pinned `.fd` owns the destination directory, and that directory must
    /// reach `origin_config`, the persisted record and `Event::Start` too.
    #[tokio::test]
    async fn pinned_fd_directory_is_recorded_in_the_final_config_and_start_event() {
        let dir = temp_dir("pinned_save_dir");
        let (addr, _hits) = capture_server().await;
        let url = Url::parse(&format!("http://{addr}/video.bin")).unwrap();
        let fd = dir.join("out.fd");
        let elsewhere = dir.join("elsewhere");
        let caller = PartialConfig {
            save_dir: Some(elsewhere),
            filename: Some("out.bin".into()),
            parse_filename: Some(false),
            proxy: Some(fast_down::Proxy::No),
            ..PartialConfig::default()
        };
        let (tx, rx) = crate::create_channel();
        let ready = State::at_path(url, fd.clone(), caller)
            .build(&tx)
            .await
            .unwrap();
        assert_eq!(
            ready.origin_config.save_dir.as_deref(),
            Some(dir.as_path()),
            "origin_config must carry the pinned directory"
        );
        assert_eq!(
            ready.record.config.save_dir.as_deref(),
            Some(dir.as_path()),
            "the final record must carry the pinned directory"
        );

        let ctx = crate::Ctx::new();
        let handle = ready.start(crate::StartMode::Auto, tx, &ctx);
        let mut start_save_dir = None;
        let mut stored_save_dir = None;
        let mut terminal = None;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Ok(event) = rx.recv().await {
                match event {
                    crate::Event::Start { parsed_config, .. } => {
                        start_save_dir = parsed_config.save_dir.clone();
                        stored_save_dir = Some(
                            Record::load(&fd)
                                .await
                                .expect("the starting .fd is persisted")
                                .config
                                .save_dir,
                        );
                        ctx.cancel();
                    }
                    crate::Event::Terminated(reason) => {
                        terminal = Some(reason);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the started run must terminate after cancellation");
        assert_eq!(
            start_save_dir.as_deref(),
            Some(dir.as_path()),
            "Event::Start must report the actual output directory"
        );
        assert_eq!(
            stored_save_dir.as_ref().and_then(Option::as_deref),
            Some(dir.as_path()),
            "the persisted record must keep the pinned directory"
        );
        assert!(
            matches!(
                handle.await,
                crate::TerminationReason::Cancelled | crate::TerminationReason::Completed
            ),
            "the started run must terminate cleanly"
        );
        assert!(terminal.is_some());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
