use crate::{PartialConfig, StateError};
use fast_down::{FileId, ProgressEntry, Total, UrlInfo};
use inherit_config::ConfigLayer;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use url::Url;

/// Counter making temporary `.fd` names unique within this process.
static TEMP_FD_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The on-disk `.fd` state of one download: the remote identity it was written
/// for, the byte ranges already fetched, and the accumulated active time.
///
/// The `.part` file it describes is **not** recorded here — it is always the
/// `.fd` path with its extension swapped to `.part`. Keeping the pairing
/// implicit lets the two files be renamed or moved together, and removes a
/// hand-editable path from the file.
///
/// # Version compatibility
///
/// The file is TOML and its optional fields are `#[serde(default)]`, so a `.fd`
/// written by an older version loads with the current defaults. The reverse is
/// not guaranteed: an older version ignores fields it does not know (for
/// example `max_unproductive_pushes`) and runs with its own behaviour. There is
/// no schema-version field.
#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    /// The durable initial URL (never a transient redirect target).
    pub url: Url,
    /// The merged configuration, including the recorded progress.
    #[serde(default)]
    pub config: PartialConfig,
    /// The remote file size recorded at the time of writing.
    #[serde(default)]
    pub size: u64,
    /// The `ETag` recorded at the time of writing, if any.
    pub etag: Option<Arc<str>>,
    /// The `Last-Modified` recorded at the time of writing, if any.
    pub last_modified: Option<Arc<str>>,
    /// Active download time accumulated across runs.
    #[serde(default, with = "humantime_serde")]
    pub elapsed: Duration,
}

impl fmt::Debug for Record {
    /// Redacts the URL (no userinfo or query) while printing the remaining
    /// fields normally. The configuration's `Debug` already redacts headers and
    /// proxies.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record")
            .field("url", &super::error::redacted_url(&self.url))
            .field("config", &self.config)
            .field("size", &self.size)
            .field("etag", &self.etag)
            .field("last_modified", &self.last_modified)
            .field("elapsed", &self.elapsed)
            .finish()
    }
}

impl Record {
    /// A brand-new record for an unfetched URL: no identity, no progress.
    #[must_use]
    pub const fn new(url: Url, config: PartialConfig) -> Self {
        Self {
            url,
            config,
            size: 0,
            etag: None,
            last_modified: None,
            elapsed: Duration::ZERO,
        }
    }

    /// Read and decode a `.fd` file.
    ///
    /// A missing file is reported as [`StateError::NotFound`] rather than a
    /// generic I/O error, so callers can tell "this download never ran" (fine)
    /// apart from "the state exists but cannot be read" (not fine).
    ///
    /// # Errors
    /// Returns [`StateError::NotFound`] when there is no `.fd` at `fd_path`,
    /// [`StateError::Open`] for any other read failure, or
    /// [`StateError::Decode`] when the contents are not valid TOML.
    #[allow(clippy::result_large_err)]
    pub async fn load(fd_path: impl AsRef<Path>) -> Result<Self, StateError> {
        let fd_path = fd_path.as_ref();
        let bytes = tokio::fs::read(fd_path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                StateError::NotFound(fd_path.to_path_buf())
            } else {
                StateError::Open(e)
            }
        })?;
        let mut record: Self = toml::from_slice(&bytes)?;
        // A `.fd` written by this crate is already canonical; a hand-edited or
        // older one may hold touching or unsorted ranges. Every in-memory
        // `merge_progress` afterwards assumes the canonical shape, so normalize
        // once at the boundary instead of repairing it on every merge. Out-of-range
        // progress is deliberately kept here: clipping it would hide a damaged or
        // hand-edited `.fd`, while `validate` rejects it as `FileChanged` (not
        // force-safe) so the run falls back to a fresh download instead of
        // publishing a mismatched `.part`.
        record.canonicalize_progress();
        Ok(record)
    }

    /// The identity headers this record was saved with.
    ///
    /// `etag`/`last_modified` are already `Option<Arc<str>>`, so they map
    /// straight onto [`FileId`] without unwrapping.
    #[must_use]
    pub fn file_id(&self) -> FileId {
        FileId {
            etag: self.etag.clone(),
            last_modified: self.last_modified.clone(),
        }
    }

    /// Check this record still describes `info`, so its progress can be resumed.
    ///
    /// A resume is only safe when the recorded size and identity headers match
    /// the freshly prefetched ones. The identity is compared field by field: a
    /// header counts only when both sides carry it, so a server that omits
    /// `Last-Modified` on one of the two answers does not make an unchanged file
    /// look different. When *neither* side carries either header the identity
    /// cannot be checked at all, and a matching size is treated as unchanged.
    ///
    /// # Errors
    /// Returns [`StateError::FileChanged`] when the size or identity differs,
    /// or when the recorded progress reaches past the remote size (a damaged
    /// `.fd` cannot be resumed; `force_safe` is false for such a mismatch).
    ///
    /// The reported `local_file_size` is the recorded size when it differs
    /// from the remote size. When the sizes match it is
    /// `max(recorded_size, recorded_end)`, so a same-size record whose progress
    /// runs past the remote size reports that larger end and is not force-safe
    /// either. [`StateError::force_safe`] is therefore true only for a
    /// same-size identity change with progress within bounds.
    #[allow(clippy::result_large_err)]
    pub fn validate(&self, info: &UrlInfo) -> Result<(), StateError> {
        let local_file_id = self.file_id();
        let recorded_end = self.recorded_end();
        // A remote size of 0 cannot say how large the resource is: it is either
        // a real empty file or a response that declared no length. Rejecting
        // recorded progress on that reading would make an interrupted
        // unknown-size download permanently unvalidatable, so only a known
        // positive size bounds the recorded ranges.
        let progress_fits = info.size == 0 || recorded_end <= info.size;
        if self.size == info.size && local_file_id.matches(&info.file_id) && progress_fits {
            Ok(())
        } else {
            let local_file_size = if self.size == info.size {
                // A same-size mismatch is either an identity change (the recorded
                // size bounds the progress) or progress past the remote size (the
                // recorded end is the oversized local extent). Report the larger
                // value so that out-of-range progress can never look force-safe.
                self.size.max(recorded_end)
            } else {
                // The recorded size itself differs from the remote: report it
                // unchanged so `force_safe` (which requires equal sizes) is false,
                // even when the progress happens to end at the remote size.
                self.size
            };
            Err(StateError::FileChanged {
                local_file_id,
                local_file_size,
                remote_file_id: info.file_id.clone(),
                remote_file_size: info.size,
            })
        }
    }

    /// Check that the recorded URL identifies the same resource as `requested`.
    ///
    /// Scheme, host, port and path must match; the fragment is ignored, and the
    /// query is ignored too so a refreshed presigned URL can still resume. A
    /// different path, host, port or scheme is reported as
    /// [`StateError::UrlChanged`], even when size and identity headers match.
    ///
    /// # Errors
    /// Returns [`StateError::UrlChanged`] when the resource identity differs.
    #[allow(clippy::result_large_err)]
    pub fn validate_url(&self, requested: &Url) -> Result<(), StateError> {
        if same_resource(&self.url, requested) {
            Ok(())
        } else {
            Err(StateError::UrlChanged {
                recorded: self.url.clone(),
                requested: requested.clone(),
            })
        }
    }

    /// Highest exclusive offset the recorded progress reaches; `0` when nothing
    /// has been downloaded.
    #[must_use]
    pub fn recorded_end(&self) -> u64 {
        self.config
            .downloaded_chunk
            .as_ref()
            .and_then(|ranges| ranges.iter().map(|r| r.end).max())
            .unwrap_or(0)
    }

    /// Classify the `.part` file at `tmp_path` against the recorded progress.
    ///
    /// [`PartState::Short`] is the dangerous case: continuing would let the sink
    /// extend the file with zeros over the missing span and never fetch it,
    /// corrupting the output.
    ///
    /// Only a genuinely absent file is [`PartState::Missing`]. A stat that fails
    /// for any other reason (permissions, a network share that went away, a
    /// transient sharing violation) says nothing about the file: it may still
    /// hold every recorded byte, so reporting `Missing` would replace the pair
    /// and overwrite the `.fd`'s progress. Those failures are returned as the
    /// underlying [`std::io::Error`], which callers must treat as "cannot be
    /// verified" rather than "nothing to continue".
    ///
    /// [`PartState::Empty`] is "nothing recorded": either the file holds no
    /// bytes, or the record claims none. Bytes in the file are not progress —
    /// without a recorded range a resume would keep a 0% task alive — so a
    /// non-empty `.part` with an empty record is `Empty` too, and the download
    /// starts clean over it.
    ///
    /// # Errors
    /// Returns the metadata failure when the path cannot be inspected for a
    /// reason other than absence.
    pub async fn part_state(&self, tmp_path: &Path) -> std::io::Result<PartState> {
        let meta = match tokio::fs::metadata(tmp_path).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PartState::Missing),
            Err(e) => return Err(e),
        };
        // A directory (or another non-regular file) is a definite answer, not a
        // measurement failure: there is no `.part` to continue.
        if !meta.is_file() {
            return Ok(PartState::Missing);
        }
        let actual = meta.len();
        let recorded = self.recorded_end();
        Ok(if recorded == 0 {
            // Nothing was persisted, so no byte in the `.part` is accounted for.
            PartState::Empty
        } else if actual < recorded {
            PartState::Short { actual, recorded }
        } else {
            PartState::Ready
        })
    }

    /// The `.fd` state of a freshly-started download, written before any bytes
    /// flow so an interruption can be resumed.
    ///
    /// The blocking write runs on `spawn_blocking`, which keeps running after
    /// the future is dropped (for example by a caller `timeout`/`select`). A
    /// drop guard marks the write cancelled in that case, and the blocking
    /// closure checks the mark under a lock before renaming its temporary file:
    /// a cancelled store cleans the temporary file up and leaves the target
    /// `.fd` untouched, so a stale snapshot cannot overwrite newer state.
    ///
    /// # Errors
    /// Returns [`StateError::Encode`] when the record cannot be serialized, or
    /// [`StateError::Save`] when the file cannot be written.
    #[allow(clippy::result_large_err)]
    pub async fn store(&self, fd_path: &Path) -> Result<(), StateError> {
        self.store_with_hook(fd_path, || {}).await
    }

    /// [`store`](Self::store) with a hook invoked by the blocking writer after
    /// the temporary file is written and before the commit/rename check.
    ///
    /// Only used by tests to hold a store at the commit point while the future
    /// is cancelled; production calls pass a no-op.
    #[allow(clippy::result_large_err)]
    async fn store_with_hook(
        &self,
        fd_path: &Path,
        before_commit: impl FnOnce() + Send + 'static,
    ) -> Result<(), StateError> {
        let bytes = toml::to_string_pretty(self)?.into_bytes();
        let path = fd_path.to_path_buf();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let state = Arc::new(Mutex::new(StoreStateKind::Pending));
                // Dropped when the future completes or is cancelled. On drop
                // while still pending it flips the state to `Cancelled`, which
                // the blocking writer observes before renaming.
                let guard = StoreCancelGuard(Arc::clone(&state));
                let worker_state = Arc::clone(&state);
                let outcome = handle
                    .spawn_blocking(move || {
                        atomic_replace_with_hook(&path, &bytes, Some(&worker_state), before_commit)
                    })
                    .await
                    .map_err(|error| StateError::Save(std::io::Error::other(error)))?;
                drop(guard);
                outcome.map_err(StateError::Save)?;
            }
            // No tokio runtime (for example a caller polling the future on a
            // plain executor): fall back to the synchronous path so the public
            // method never panics outside a runtime.
            Err(_) => {
                atomic_replace_with_hook(fd_path, &bytes, None, before_commit)
                    .map_err(StateError::Save)?;
            }
        }
        Ok(())
    }

    /// Merge a freshly-written byte range into the recorded progress.
    pub fn merge_progress(&mut self, range: ProgressEntry) {
        self.config.merge_progress(range);
    }

    /// Replace the recorded progress with `progress`.
    ///
    /// The ranges are canonicalized (sorted, coalesced) and clipped to the
    /// record's known `size` when one is recorded.
    pub fn set_progress(&mut self, progress: Vec<ProgressEntry>) {
        self.config.downloaded_chunk = Some(progress);
        self.canonicalize_progress();
        if self.size > 0 {
            self.clamp_progress_to(self.size);
        }
    }

    /// Coalesce the recorded ranges into the canonical shape
    /// [`Merge::merge_progress`](fast_down::Merge::merge_progress) requires:
    /// sorted by `start`, ordered, and with no touching neighbours.
    ///
    /// A `.fd` written by this crate already has that shape. Hand-edited or
    /// older files may not; every later in-memory merge assumes it, so the
    /// conversion happens once at the boundary (`load`, `set_progress`).
    fn canonicalize_progress(&mut self) {
        let Some(mut ranges) = self.config.downloaded_chunk.take() else {
            return;
        };
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        let mut merged: Vec<ProgressEntry> = Vec::with_capacity(ranges.len());
        for range in ranges {
            if range.start >= range.end {
                continue;
            }
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        self.config.downloaded_chunk = (!merged.is_empty()).then_some(merged);
    }

    /// Clip recorded ranges to `total` bytes and re-canonicalize.
    ///
    /// Used by `set_progress` and after a successful validation so a
    /// hand-edited record claiming bytes past the remote size cannot leave the
    /// run permanently incomplete. `total == 0` means unknown and leaves the
    /// ranges untouched.
    pub(crate) fn clamp_progress_to(&mut self, total: u64) {
        if total == 0 {
            return;
        }
        let Some(ranges) = self.config.downloaded_chunk.as_mut() else {
            return;
        };
        for range in ranges.iter_mut() {
            if range.start >= total {
                range.end = range.start;
            } else if range.end > total {
                range.end = total;
            }
        }
        self.canonicalize_progress();
    }

    /// Drop any recorded progress: the download will start from byte zero.
    pub fn clear_progress(&mut self) {
        if let Some(config) = self.config.downloaded_chunk.as_mut() {
            config.clear();
        }
    }

    /// Total bytes recorded as written.
    #[must_use]
    pub fn downloaded(&self) -> u64 {
        self.config
            .downloaded_chunk
            .as_ref()
            .map_or(0, Total::total)
    }

    /// The recorded progress ranges. Empty when nothing has been downloaded.
    #[must_use]
    pub fn progress(&self) -> &[ProgressEntry] {
        self.config.downloaded_chunk.as_deref().map_or(&[], |v| v)
    }

    /// Whether every byte of a `total`-byte file has been recorded. A zero-size
    /// file counts as complete.
    ///
    /// The check is coverage-based rather than looking for a single `0..total`
    /// entry, so an equivalent split or unsorted list still counts and a
    /// malformed list can never be mistaken for complete.
    #[must_use]
    pub fn is_complete(&self, total: u64) -> bool {
        if total == 0 {
            return true;
        }
        let mut ranges: Vec<ProgressEntry> = self.progress().to_vec();
        if ranges.is_empty() {
            return false;
        }
        ranges.sort_unstable_by_key(|range| (range.start, range.end));
        let mut covered = 0u64;
        for range in ranges {
            if range.start > covered {
                return false;
            }
            if range.end > covered {
                covered = range.end;
            }
            if covered >= total {
                return true;
            }
        }
        covered >= total
    }

    /// Point the record at the URL this run resolved, keeping the initial URL
    /// semantics (`url` is what a later resolve will re-resolve).
    pub fn set_url(&mut self, url: &Url) {
        self.url = url.clone();
    }

    /// Refresh the recorded identity to the values the current prefetch saw.
    ///
    /// Only call this once the record is known to still describe `info` (see
    /// [`Record::validate`]): overwriting the identity first would make a later
    /// validation compare a value with itself and always pass.
    ///
    /// A header is adopted only when the remote carries it. An omitted
    /// `ETag`/`Last-Modified` says nothing about the resource, so erasing the
    /// recorded value would discard the only validator the next run still has.
    pub(crate) fn refresh_identity(&mut self, info: &UrlInfo) {
        self.size = info.size;
        if let Some(etag) = info.file_id.etag.as_ref() {
            self.etag = Some(etag.clone());
        }
        if let Some(last_modified) = info.file_id.last_modified.as_ref() {
            self.last_modified = Some(last_modified.clone());
        }
    }

    /// Layer the caller's fresh overrides over the persisted configuration,
    /// keeping the recorded download progress.
    ///
    /// Progress lives in `config.downloaded_chunk`. It is dropped from the
    /// caller's layer before `inherit_from` (which only fills *empty* fields)
    /// so the persisted progress survives instead of being shadowed by the
    /// caller's (usually empty) copy.
    ///
    /// An empty `headers` map on the caller's side is treated as "not
    /// provided", so it inherits the recorded headers rather than clearing
    /// them.
    pub fn merge_config(&mut self, caller: &PartialConfig) {
        self.config = self.merged_config(caller);
    }

    /// The merged configuration `merge_config` installs: caller overrides win
    /// over recorded values, except that progress always comes from this record
    /// and an empty caller `headers` map counts as unset.
    pub(crate) fn merged_config(&self, caller: &PartialConfig) -> PartialConfig {
        let mut merged = caller.clone();
        merged.downloaded_chunk = None;
        if merged
            .headers
            .as_ref()
            .is_some_and(|headers| headers.is_empty())
        {
            merged.headers = None;
        }
        merged.inherit_from(&self.config);
        merged
    }

    /// Fold this record's configuration into a difference against `parent`,
    /// turning any field equal to `parent`'s value into `None`.
    ///
    /// `parent` must be the layer [`ConfigLayer::build`] falls back to — the
    /// crate defaults ([`PartialConfig::default`]) — so the stripped fields are
    /// exactly the ones `build` restores. This keeps the `.fd` lean: a caller
    /// that hands in a fully-populated [`PartialConfig`] (the common case)
    /// persists only the fields that differ from the defaults.
    ///
    /// Only `config` is touched: `url`, the identity headers, `size` and
    /// `elapsed` stay as-is.
    pub fn simplify_from(&mut self, parent: &PartialConfig) {
        self.config.simplify_from(parent);
    }
}

/// Whether two URLs name the same downloadable resource.
///
/// Compares scheme, host, effective port and path. The fragment is ignored,
/// and the query is ignored deliberately: presigned URLs refresh their query
/// between runs while still naming the same resource. Userinfo is not part of
/// the resource identity either.
pub(super) fn same_resource(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && a.port_or_known_default() == b.port_or_known_default()
        && a.path() == b.path()
}

/// State of one [`Record::store`] operation shared between the future's drop
/// guard and the blocking writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreStateKind {
    /// The future is still alive and the writer may commit.
    Pending,
    /// The writer has atomically committed to renaming its temporary file.
    Committed,
    /// The future was dropped before the commit; the writer must not rename.
    Cancelled,
}

fn lock_store_state(state: &Mutex<StoreStateKind>) -> MutexGuard<'_, StoreStateKind> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Flips a still-pending store to `Cancelled` when the future is dropped.
struct StoreCancelGuard(Arc<Mutex<StoreStateKind>>);

impl Drop for StoreCancelGuard {
    fn drop(&mut self) {
        let mut state = lock_store_state(&self.0);
        if *state == StoreStateKind::Pending {
            *state = StoreStateKind::Cancelled;
        }
    }
}

/// The error a cancelled blocking store reports; the dropped future never
/// observes it, but it must not rename the temporary file.
fn cancelled_store_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "store cancelled")
}

/// Shared implementation for [`Record::store`] and its synchronous fallback.
///
/// When `cancellation` is given, the writer checks it before creating the
/// temporary file and, under the same lock the drop guard takes, before
/// renaming: a cancelled store removes the temporary file and leaves `path`
/// untouched. `before_commit` is a test hook run after the temporary file is
/// written and before that check.
fn atomic_replace_with_hook(
    path: &Path,
    bytes: &[u8],
    cancellation: Option<&Mutex<StoreStateKind>>,
    before_commit: impl FnOnce(),
) -> std::io::Result<()> {
    use std::io::Write;

    if let Some(state) = cancellation
        && *lock_store_state(state) == StoreStateKind::Cancelled
    {
        return Err(cancelled_store_error());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // The temporary name must stay short regardless of the target file name:
    // the output name is capped at 248 characters, and embedding it here would
    // push the temporary component past the 255-byte limit on Unix and Windows.
    // `create_new` below still guards against collisions.
    let mut last_collision = None;
    for _ in 0..16 {
        let unique = TEMP_FD_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".fd-{}.{unique}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&tmp) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_collision = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let written = (|| -> std::io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        before_commit();
        if let Some(state) = cancellation {
            let mut guard = lock_store_state(state);
            if *guard == StoreStateKind::Cancelled {
                drop(guard);
                let _ = std::fs::remove_file(&tmp);
                return Err(cancelled_store_error());
            }
            // Commit while holding the lock: a concurrent future drop waits for
            // this lock and then sees `Committed`, so it cannot cancel a rename
            // that has already begun.
            *guard = StoreStateKind::Committed;
            let result = std::fs::rename(&tmp, path);
            drop(guard);
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return result;
        }
        let result = std::fs::rename(&tmp, path);
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        return result;
    }
    Err(last_collision.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary .fd path",
        )
    }))
}

/// What the `.part` paired with a [`Record`] looks like on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PartState {
    /// No regular file at the derived path: nothing safe to continue from.
    Missing,
    /// The file exists but is shorter than the recorded progress.
    Short {
        /// Actual `.part` size on disk.
        actual: u64,
        /// Size implied by the recorded progress.
        recorded: u64,
    },
    /// The file exists and is at least as long as the recorded progress.
    Ready,
    /// The record claims no progress, so there is nothing to continue — even
    /// when the file itself holds bytes (a run that stopped before recording
    /// its first range left them behind, unaccounted for).
    Empty,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::single_range_in_vec_init)]
    use super::*;
    use fast_down::ProgressEntry;

    fn url() -> Url {
        Url::parse("https://example.com/video.mp4").unwrap()
    }

    fn info(size: u64, etag: &str) -> UrlInfo {
        UrlInfo {
            size,
            raw_name: "video.mp4".to_string(),
            range_probe: fast_down::RangeProbe::Supported,
            fast_download: true,
            final_url: url(),
            file_id: FileId::new(Some(etag), None),
            content_type: None,
        }
    }

    fn record_with(size: u64, etag: &str) -> Record {
        Record {
            url: url(),
            config: PartialConfig::default(),
            size,
            etag: Some(etag.into()),
            last_modified: None,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn record_round_trips_through_toml() {
        let mut record = record_with(1000, "abc");
        record.elapsed = Duration::from_secs(3723);
        record.config.downloaded_chunk = Some(vec![0..500]);

        let text = toml::to_string(&record).unwrap();
        assert!(
            text.contains(r#"elapsed = "1h 2m 3s""#),
            "elapsed must be stored human-readably, got:\n{text}"
        );
        assert!(
            !text.contains("tmp_path"),
            "the .part path must not be persisted, got:\n{text}"
        );

        let back: Record = toml::from_slice(text.as_bytes()).unwrap();
        assert_eq!(back.size, 1000);
        assert_eq!(back.file_id().etag.as_deref(), Some("abc"));
        assert_eq!(back.elapsed, Duration::from_secs(3723));
        assert_eq!(back.config.downloaded_chunk, Some(vec![0..500]));
    }

    #[test]
    fn record_requires_url() {
        let err = toml::from_slice::<Record>(b"size = 1\n").unwrap_err();
        assert!(
            err.to_string().contains("url"),
            "a .fd without a url must be rejected, got: {err}"
        );
    }

    #[test]
    fn record_tolerates_missing_optional_fields() {
        let record: Record = toml::from_slice(b"url = \"https://e.com/f\"\n").unwrap();
        assert_eq!(record.size, 0);
        assert_eq!(record.etag, None);
        assert_eq!(record.last_modified, None);
        assert_eq!(record.elapsed, Duration::ZERO);
    }

    #[test]
    fn validate_matches_size_and_identity() {
        assert!(record_with(100, "e").validate(&info(100, "e")).is_ok());
    }

    #[test]
    fn validate_reports_both_sides_on_mismatch() {
        let err = record_with(100, "old")
            .validate(&info(200, "new"))
            .unwrap_err();
        match err {
            StateError::FileChanged {
                local_file_size,
                remote_file_size,
                local_file_id,
                remote_file_id,
            } => {
                assert_eq!((local_file_size, remote_file_size), (100, 200));
                assert_eq!(local_file_id.etag.as_deref(), Some("old"));
                assert_eq!(remote_file_id.etag.as_deref(), Some("new"));
            }
            other => panic!("expected FileChanged, got {other:?}"),
        }
    }

    #[test]
    fn validate_treats_absent_headers_on_both_sides_as_match() {
        let record = Record {
            url: url(),
            config: PartialConfig::default(),
            size: 100,
            etag: None,
            last_modified: None,
            elapsed: Duration::ZERO,
        };
        let info = UrlInfo {
            file_id: FileId::default(),
            ..info(100, "")
        };
        assert!(record.validate(&info).is_ok());
    }

    #[test]
    fn validate_skips_a_header_only_one_side_carries() {
        // A 200 that carries `Last-Modified` and a later one that omits it still
        // describe the same file; the identity must not be called changed just
        // because one answer was less complete.
        let mut record = record_with(100, "e");
        record.last_modified = Some("Mon, 01 Jan 2024 00:00:00 GMT".into());
        let remote = info(100, "e");
        assert!(record.validate(&remote).is_ok());

        let record = record_with(100, "e");
        let mut remote = info(100, "e");
        remote.file_id.last_modified = Some("Tue, 02 Jan 2024 00:00:00 GMT".into());
        assert!(record.validate(&remote).is_ok());
    }

    #[test]
    fn validate_still_fails_when_both_sides_carry_the_header() {
        let mut record = record_with(100, "e");
        record.last_modified = Some("Mon, 01 Jan 2024 00:00:00 GMT".into());
        let mut remote = info(100, "e");
        remote.file_id.last_modified = Some("Tue, 02 Jan 2024 00:00:00 GMT".into());
        assert!(
            record.validate(&remote).is_err(),
            "a value present on both sides and different means the file changed"
        );
    }

    /// Guards the ordering bug `build` must avoid: refreshing the identity
    /// before validating makes the comparison compare a value with itself, so
    /// `validate` can never fail afterwards.
    #[test]
    fn validate_is_vacuous_after_refresh_identity() {
        let mut record = record_with(100, "old");
        let remote = info(200, "new");
        assert!(record.validate(&remote).is_err(), "precondition: stale");
        record.refresh_identity(&remote);
        assert!(
            record.validate(&remote).is_ok(),
            "after refresh the record trivially matches: callers must validate first"
        );
    }

    #[test]
    fn refresh_identity_keeps_headers_the_remote_omits() {
        // A response that repeats the `ETag` but omits `Last-Modified` must not
        // erase the recorded validator: the omitted header says nothing about the
        // resource, and dropping it would weaken the next run's check.
        let mut record = record_with(100, "e");
        record.last_modified = Some("Mon, 01 Jan 2024 00:00:00 GMT".into());

        record.refresh_identity(&info(100, "e"));

        assert_eq!(record.etag.as_deref(), Some("e"));
        assert_eq!(
            record.last_modified.as_deref(),
            Some("Mon, 01 Jan 2024 00:00:00 GMT"),
            "an omitted header must keep its recorded value"
        );
    }

    #[test]
    fn refresh_identity_adopts_headers_the_remote_carries() {
        let mut record = record_with(100, "old");
        record.last_modified = Some("old".into());
        let mut remote = info(100, "new");
        remote.file_id.last_modified = Some("new".into());

        record.refresh_identity(&remote);

        assert_eq!(record.etag.as_deref(), Some("new"));
        assert_eq!(record.last_modified.as_deref(), Some("new"));
        assert_eq!(record.size, 100);
    }

    #[test]
    fn merge_config_keeps_recorded_progress() {
        let mut record = record_with(100, "e");
        record.config.downloaded_chunk = Some(vec![0..50]);

        let caller = PartialConfig {
            threads: Some(7),
            downloaded_chunk: Some(Vec::<ProgressEntry>::new()),
            ..Default::default()
        };
        record.merge_config(&caller);

        assert_eq!(record.config.downloaded_chunk, Some(vec![0..50]));
        assert_eq!(record.config.threads, Some(7));
    }

    #[test]
    fn merge_config_prefers_caller_overrides() {
        let mut record = record_with(100, "e");
        record.config.threads = Some(4);

        let caller = PartialConfig {
            threads: Some(9),
            ..Default::default()
        };
        record.merge_config(&caller);

        assert_eq!(record.config.threads, Some(9), "caller overrides must win");
    }

    #[test]
    fn simplify_from_strips_defaults_and_keeps_differences() {
        // A fully-populated caller config: only the fields that differ from the
        // crate defaults must survive into the `.fd`.
        let mut record = record_with(100, "e");
        record.config = PartialConfig {
            parse_filename: Some(false),         // == default -> stripped
            filename: Some("custom.bin".into()), // differs    -> kept
            ..Default::default()
        };

        record.simplify_from(&PartialConfig::default());

        assert_eq!(
            record.config.parse_filename, None,
            "a field equal to the default must be dropped"
        );
        assert_eq!(
            record.config.filename.as_deref(),
            Some("custom.bin"),
            "a field differing from the default must be kept"
        );
    }

    #[tokio::test]
    async fn part_state_classifies_against_recorded_progress() {
        let dir = std::env::temp_dir().join(format!("fd_part_state_{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let part = dir.join("video.mp4.part");

        let mut record = record_with(100, "e");
        record.config.downloaded_chunk = Some(vec![0..50]);

        assert_eq!(record.part_state(&part).await.unwrap(), PartState::Missing);

        // Zero bytes with zero recorded progress is the leftover of a run that
        // stopped before its first byte, not a resumable pair.
        tokio::fs::write(&part, Vec::new()).await.unwrap();
        record.config.downloaded_chunk = None;
        assert_eq!(
            record.part_state(&part).await.unwrap(),
            PartState::Empty,
            "an empty .part has nothing to continue"
        );
        record.config.downloaded_chunk = Some(vec![0..50]);

        tokio::fs::write(&part, vec![0u8; 10]).await.unwrap();
        assert_eq!(
            record.part_state(&part).await.unwrap(),
            PartState::Short {
                actual: 10,
                recorded: 50
            }
        );

        tokio::fs::write(&part, vec![0u8; 50]).await.unwrap();
        assert_eq!(record.part_state(&part).await.unwrap(), PartState::Ready);

        tokio::fs::write(&part, vec![0u8; 80]).await.unwrap();
        assert_eq!(record.part_state(&part).await.unwrap(), PartState::Ready);

        tokio::fs::remove_file(&part).await.unwrap();
        tokio::fs::create_dir_all(&part).await.unwrap();
        assert_eq!(
            record.part_state(&part).await.unwrap(),
            PartState::Missing,
            "a directory is not a usable .part"
        );

        // A stat that fails for any reason other than "not there" must not read
        // as `Missing`: the file may hold every recorded byte, and replacing the
        // pair would overwrite the `.fd` with an empty record. A name the OS
        // refuses to look up is a portable way to produce such a failure.
        let unreadable = dir.join("bad\u{0}name.part");
        let error = record
            .part_state(&unreadable)
            .await
            .expect_err("a failed stat must not be read as a state");
        assert_ne!(
            error.kind(),
            std::io::ErrorKind::NotFound,
            "`NotFound` alone means the file is really gone"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn load_coalesces_touching_and_unsorted_ranges() {
        let dir = std::env::temp_dir().join(format!("fd_record_canon_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fd = dir.join("x.fd");

        let mut record = Record::new(url(), PartialConfig::default());
        // A hand-edited file: unsorted and touching.
        record.config.downloaded_chunk = Some(vec![50..100, 0..50]);
        let text = toml::to_string(&record).unwrap();
        tokio::fs::write(&fd, text).await.unwrap();

        let loaded = Record::load(&fd).await.unwrap();
        assert_eq!(
            loaded.progress().to_vec(),
            vec![0..100],
            "load must hand the rest of the crate a canonical list"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn set_progress_canonicalizes() {
        let mut record = Record::new(url(), PartialConfig::default());
        record.set_progress(vec![10..20, 0..10, 20..30, 40..40]);
        assert_eq!(
            record.progress().to_vec(),
            vec![0..30],
            "touching and empty ranges must collapse on the way in"
        );
    }

    #[test]
    fn validate_url_ignores_query_and_fragment_but_not_the_resource() {
        let record = record_with(100, "e");
        let recorded = Url::parse("https://example.com/a/video.mp4?sig=old#frag").unwrap();
        let record = Record {
            url: recorded,
            ..record
        };
        assert!(
            record
                .validate_url(&Url::parse("https://example.com/a/video.mp4?sig=new").unwrap())
                .is_ok(),
            "a refreshed presigned query still names the same resource"
        );
        assert!(
            record
                .validate_url(&Url::parse("https://example.com/a/video.mp4").unwrap())
                .is_ok(),
            "fragment is ignored"
        );
        for changed in [
            "https://example.com/b/video.mp4",
            "https://cdn.example.com/a/video.mp4",
            "https://example.com:8443/a/video.mp4",
            "http://example.com/a/video.mp4",
        ] {
            let err = record
                .validate_url(&Url::parse(changed).unwrap())
                .expect_err("a different resource must be refused");
            assert!(
                matches!(err, StateError::UrlChanged { .. }),
                "got {err:?} for {changed}"
            );
        }
    }

    #[test]
    fn validate_rejects_progress_past_the_remote_size() {
        let mut record = record_with(100, "e");
        record.config.downloaded_chunk = Some(vec![0..150]);
        let err = record
            .validate(&info(100, "e"))
            .expect_err("progress past the remote size must not validate");
        assert!(
            !err.force_safe(),
            "a corrupt record is not force-safe: {err:?}"
        );
        assert!(
            matches!(
                err,
                StateError::FileChanged {
                    local_file_size: 150,
                    remote_file_size: 100,
                    ..
                }
            ),
            "the recorded end is reported as the local size"
        );
    }

    #[test]
    fn validate_size_mismatch_is_not_force_safe_even_when_progress_matches_remote() {
        let mut record = record_with(100, "e");
        record.config.downloaded_chunk = Some(vec![0..150]);
        let err = record
            .validate(&info(150, "e"))
            .expect_err("a recorded size that differs from the remote must not validate");
        assert!(
            matches!(
                err,
                StateError::FileChanged {
                    local_file_size: 100,
                    remote_file_size: 150,
                    ..
                }
            ),
            "the recorded size is reported, not the progress end: {err:?}"
        );
        assert!(
            !err.force_safe(),
            "a changed size is not force-safe even when progress ends at the remote size"
        );
    }

    #[test]
    fn validate_unknown_recorded_size_against_a_known_remote_is_not_force_safe() {
        let mut record = record_with(0, "e");
        record.config.downloaded_chunk = Some(vec![0..64]);
        let err = record
            .validate(&info(64, "e"))
            .expect_err("an unknown recorded size against a known remote size must not validate");
        assert!(
            matches!(
                err,
                StateError::FileChanged {
                    local_file_size: 0,
                    remote_file_size: 64,
                    ..
                }
            ),
            "the recorded size 0 is reported: {err:?}"
        );
        assert!(
            !err.force_safe(),
            "size 0 is not a confirmed matching size, so a forced resume is unsafe"
        );
    }

    #[test]
    fn validate_same_size_identity_change_stays_force_safe() {
        let mut record = record_with(100, "old");
        record.last_modified = Some("old-lm".into());
        record.config.downloaded_chunk = Some(vec![0..64]);
        let mut remote = info(100, "new");
        remote.file_id.last_modified = Some("new-lm".into());
        let err = record
            .validate(&remote)
            .expect_err("a changed identity must be reported");
        assert!(
            matches!(
                err,
                StateError::FileChanged {
                    local_file_size: 100,
                    remote_file_size: 100,
                    ..
                }
            ),
            "a same-size, in-range identity change reports the matching sizes: {err:?}"
        );
        assert!(
            err.force_safe(),
            "a same-size identity change with progress in range stays force-safe"
        );
    }

    #[test]
    fn set_progress_clips_to_the_recorded_size() {
        let mut record = record_with(100, "e");
        record.set_progress(vec![0..150, 90..120]);
        assert_eq!(
            record.progress().to_vec(),
            vec![0..100],
            "out-of-range bytes must be clipped to the recorded size"
        );
    }

    #[tokio::test]
    async fn load_keeps_out_of_range_progress_for_validation_to_reject() {
        let dir = std::env::temp_dir().join(format!("fd_record_clip_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fd = dir.join("x.fd");

        let mut record = Record::new(url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.config.downloaded_chunk = Some(vec![0..150]);
        // Write the raw (unclipped) representation directly.
        std::fs::write(&fd, toml::to_string(&record).unwrap()).unwrap();

        let loaded = Record::load(&fd).await.unwrap();
        assert_eq!(
            loaded.progress().to_vec(),
            vec![0..150],
            "load must not silently clip a hand-edited out-of-range range"
        );
        let err = loaded
            .validate(&info(100, "e"))
            .expect_err("progress past the remote size must fail validation");
        assert!(
            matches!(
                err,
                StateError::FileChanged {
                    local_file_size: 150,
                    remote_file_size: 100,
                    ..
                }
            ),
            "the out-of-range progress must surface as FileChanged: {err:?}"
        );
        assert!(
            !err.force_safe(),
            "projecting past the remote size is not force-safe"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_accepts_progress_for_an_unknown_size_remote() {
        let mut record = record_with(0, "e");
        record.config.downloaded_chunk = Some(vec![0..64]);
        assert!(
            record.validate(&info(0, "e")).is_ok(),
            "a size of 0 means unknown here, so it must not reject recorded progress"
        );
    }

    #[test]
    fn is_complete_checks_coverage_of_zero_to_total() {
        let mut record = Record::new(url(), PartialConfig::default());
        record.config.downloaded_chunk = Some(vec![0..50, 50..100]);
        assert!(
            record.is_complete(100),
            "split touching ranges cover the whole file"
        );
        record.config.downloaded_chunk = Some(vec![50..100, 0..50]);
        assert!(record.is_complete(100), "order does not matter");
        record.config.downloaded_chunk = Some(vec![0..40, 50..100]);
        assert!(!record.is_complete(100), "a gap means incomplete");
        record.config.downloaded_chunk = Some(vec![0..100]);
        assert!(record.is_complete(100));
        assert!(record.is_complete(0), "zero-byte file is complete");
    }

    #[test]
    fn merge_config_treats_empty_caller_headers_as_unset() {
        let mut record = record_with(100, "e");
        record.config.headers = Some(crate::Headers::from(std::collections::HashMap::from([(
            "Authorization".to_string(),
            "Bearer recorded".to_string(),
        )])));
        let caller = PartialConfig {
            headers: Some(crate::Headers::default()),
            ..Default::default()
        };
        record.merge_config(&caller);
        assert_eq!(
            record
                .config
                .headers
                .as_ref()
                .and_then(|headers| headers.get("Authorization"))
                .map(String::as_str),
            Some("Bearer recorded"),
            "an empty caller header map inherits the recorded headers"
        );

        let caller = PartialConfig {
            headers: Some(crate::Headers::from(std::collections::HashMap::from([(
                "X-New".to_string(),
                "caller".to_string(),
            )]))),
            ..Default::default()
        };
        record.merge_config(&caller);
        let headers = record.config.headers.as_ref().unwrap();
        assert_eq!(headers.get("X-New").map(String::as_str), Some("caller"));
        assert!(
            !headers.contains_key("Authorization"),
            "a non-empty caller header map replaces the recorded one"
        );
    }

    #[test]
    fn debug_redacts_url_and_header_credentials() {
        let mut record = record_with(100, "e");
        record.url =
            Url::parse("https://user:pass@example.com/video.mp4?token=query-secret").unwrap();
        record.config.headers = Some(crate::Headers::from(std::collections::HashMap::from([(
            "Authorization".to_string(),
            "Bearer header-secret".to_string(),
        )])));
        let debug = format!("{record:?}");
        for secret in ["user", "pass", "query-secret", "header-secret"] {
            assert!(!debug.contains(secret), "Debug leaked {secret}: {debug}");
        }
        assert!(debug.contains("example.com/video.mp4"), "{debug}");
    }

    /// A file name near the platform's 255-byte component limit must still be
    /// stored and replaced; embedding the target name in the temporary name
    /// would make the temporary component overflow even though the target is
    /// legal.
    #[tokio::test]
    async fn store_supports_a_near_limit_file_name_and_replaces_it() {
        let dir = std::env::temp_dir().join(format!("fd_record_longname_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!("{}.fd", "a".repeat(248));
        let fd = dir.join(&name);

        let record = record_with(100, "e");
        record.store(&fd).await.unwrap();
        let mut updated = record_with(200, "e");
        updated.last_modified = Some("lm".into());
        updated.store(&fd).await.unwrap();

        let loaded = Record::load(&fd).await.unwrap();
        assert_eq!(loaded.size, 200, "the second store replaces the first");
        assert_eq!(loaded.last_modified.as_deref(), Some("lm"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancelling (dropping) a `store` future while its blocking write is in
    /// flight must not let the stale snapshot rename over the target after the
    /// caller moved on to a newer state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_store_does_not_overwrite_the_target() {
        let dir = std::env::temp_dir().join(format!("fd_record_cancel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fd = dir.join("x.fd");
        std::fs::write(&fd, b"newer state").unwrap();

        let record = record_with(100, "stale-snapshot");
        let path = fd.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = tokio::spawn(async move {
            record
                .store_with_hook(&path, move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                })
                .await
        });

        // Wait until the blocking writer has written its temporary file and is
        // paused at the commit point, then drop the future by aborting its task.
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the blocking writer must reach the commit point");
        handle.abort();
        let _ = handle.await;
        let _ = release_tx.send(());
        // Let the detached blocking closure observe the cancellation and clean up.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let leftovers: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name.to_string_lossy().ends_with(".tmp"))
                .collect();
            if leftovers.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the cancelled store left temporary files behind: {leftovers:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            std::fs::read(&fd).unwrap(),
            b"newer state",
            "the cancelled store must not overwrite the target file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Even with a near-limit target name, a failed replacement leaves no
    /// temporary file behind (the short temporary name is cleaned up).
    #[tokio::test]
    async fn store_cleans_up_a_long_name_temp_file_on_failure() {
        let dir =
            std::env::temp_dir().join(format!("fd_record_longname_fail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!("{}.fd", "b".repeat(248));
        let fd = dir.join(&name);
        // A non-empty directory at the target makes rename fail after the
        // temporary file has been written.
        std::fs::create_dir_all(fd.join("keep")).unwrap();
        let err = record_with(100, "e")
            .store(&fd)
            .await
            .expect_err("rename onto a directory fails");
        assert!(matches!(err, StateError::Save(_)), "got {err:?}");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn store_creates_fd_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("fd_record_perm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fd = dir.join("x.fd");
        let record = record_with(100, "e");
        record.store(&fd).await.unwrap();
        let mode = std::fs::metadata(&fd).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, ".fd must be readable only by its owner");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn store_cleans_up_the_temp_file_when_replacing_fails() {
        let dir = std::env::temp_dir().join(format!("fd_record_cleanup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A non-empty directory at the target path makes rename fail after the
        // temporary file has been written.
        let fd = dir.join("x.fd");
        std::fs::create_dir_all(fd.join("keep")).unwrap();
        let record = record_with(100, "e");
        let err = record
            .store(&fd)
            .await
            .expect_err("rename onto a directory fails");
        assert!(matches!(err, StateError::Save(_)), "got {err:?}");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
