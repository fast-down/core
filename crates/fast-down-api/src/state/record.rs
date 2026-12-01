use crate::{PartialConfig, StateError};
use fast_down::{FileId, ProgressEntry, Total, UrlInfo};
use inherit_config::ConfigLayer;
use path_helper::tokio::safe_replace;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc, time::Duration};
use url::Url;

/// The on-disk `.fd` state of one download: the remote identity it was written
/// for, the byte ranges already fetched, and the accumulated active time.
///
/// The `.part` file it describes is **not** recorded here — it is always the
/// `.fd` path with its extension swapped to `.part`. Keeping the pairing
/// implicit lets the two files be renamed or moved together, and removes a
/// hand-editable path from the file.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
        // once at the boundary instead of repairing it on every merge.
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
    /// Returns [`StateError::FileChanged`] when the size or identity differs.
    pub fn validate(&self, info: &UrlInfo) -> Result<(), StateError> {
        let local_file_id = self.file_id();
        if self.size == info.size && local_file_id.matches(&info.file_id) {
            Ok(())
        } else {
            Err(StateError::FileChanged {
                local_file_id,
                local_file_size: self.size,
                remote_file_id: info.file_id.clone(),
                remote_file_size: info.size,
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
    /// and overwrite the `.fd`'s progress. Those failures are
    /// [`PartState::Unreadable`] instead, which callers must treat as "cannot be
    /// verified" rather than "nothing to continue".
    ///
    /// [`PartState::Empty`] is "nothing recorded": either the file holds no
    /// bytes, or the record claims none. Bytes in the file are not progress —
    /// without a recorded range a resume would keep a 0% task alive — so a
    /// non-empty `.part` with an empty record is `Empty` too, and the download
    /// starts clean over it.
    pub async fn part_state(&self, tmp_path: &Path) -> PartState {
        let meta = match tokio::fs::metadata(tmp_path).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PartState::Missing,
            Err(e) => {
                return PartState::Unreadable { kind: e.kind() };
            }
        };
        // A directory (or another non-regular file) is a definite answer, not a
        // measurement failure: there is no `.part` to continue.
        if !meta.is_file() {
            return PartState::Missing;
        }
        let actual = meta.len();
        let recorded = self.recorded_end();
        if recorded == 0 {
            // Nothing was persisted, so no byte in the `.part` is accounted for.
            PartState::Empty
        } else if actual < recorded {
            PartState::Short { actual, recorded }
        } else {
            PartState::Ready
        }
    }

    /// The `.fd` state of a freshly-started download, written before any bytes
    /// flow so an interruption can be resumed.
    ///
    /// # Errors
    /// Returns [`StateError::Encode`] when the record cannot be serialized, or
    /// [`StateError::Save`] when the file cannot be written.
    pub async fn store(&self, fd_path: &Path) -> Result<(), StateError> {
        let text = toml::to_string_pretty(self)?;
        safe_replace(fd_path, text.as_bytes())
            .await
            .map_err(StateError::Save)?;
        Ok(())
    }

    /// Merge a freshly-written byte range into the recorded progress.
    pub fn merge_progress(&mut self, range: ProgressEntry) {
        self.config.merge_progress(range);
    }

    /// Replace the recorded progress with `progress`.
    pub fn set_progress(&mut self, progress: Vec<ProgressEntry>) {
        self.config.downloaded_chunk = Some(progress);
        self.canonicalize_progress();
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
    #[must_use]
    pub fn is_complete(&self, total: u64) -> bool {
        total == 0
            || matches!(
                self.config.downloaded_chunk.as_deref(),
                Some([entry]) if entry == &(0..total)
            )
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
    pub fn merge_config(&mut self, caller: &PartialConfig) {
        let mut merged = caller.clone();
        merged.downloaded_chunk = None;
        merged.inherit_from(&self.config);
        self.config = merged;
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
    /// The file could not be measured, so whether its progress is safe to
    /// continue cannot be decided.
    ///
    /// Unlike [`PartState::Missing`] this says nothing about the file: it may be
    /// there with every recorded byte (a permission problem, a network share
    /// that went away, a transient sharing violation). Replacing the pair on it
    /// would discard progress that is probably still valid, so nothing is
    /// cleared until the state can be measured.
    Unreadable {
        /// Why the metadata call failed; never [`std::io::ErrorKind::NotFound`].
        kind: std::io::ErrorKind,
    },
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

        assert_eq!(record.part_state(&part).await, PartState::Missing);

        // Zero bytes with zero recorded progress is the leftover of a run that
        // stopped before its first byte, not a resumable pair.
        tokio::fs::write(&part, Vec::new()).await.unwrap();
        record.config.downloaded_chunk = None;
        assert_eq!(
            record.part_state(&part).await,
            PartState::Empty,
            "an empty .part has nothing to continue"
        );
        record.config.downloaded_chunk = Some(vec![0..50]);

        tokio::fs::write(&part, vec![0u8; 10]).await.unwrap();
        assert_eq!(
            record.part_state(&part).await,
            PartState::Short {
                actual: 10,
                recorded: 50
            }
        );

        tokio::fs::write(&part, vec![0u8; 50]).await.unwrap();
        assert_eq!(record.part_state(&part).await, PartState::Ready);

        tokio::fs::write(&part, vec![0u8; 80]).await.unwrap();
        assert_eq!(record.part_state(&part).await, PartState::Ready);

        tokio::fs::remove_file(&part).await.unwrap();
        tokio::fs::create_dir_all(&part).await.unwrap();
        assert_eq!(
            record.part_state(&part).await,
            PartState::Missing,
            "a directory is not a usable .part"
        );

        // A stat that fails for any reason other than "not there" must not read
        // as `Missing`: the file may hold every recorded byte, and replacing the
        // pair would overwrite the `.fd` with an empty record. A name the OS
        // refuses to look up is a portable way to produce such a failure.
        let unreadable = dir.join("bad\u{0}name.part");
        match record.part_state(&unreadable).await {
            PartState::Unreadable { kind } => assert_ne!(
                kind,
                std::io::ErrorKind::NotFound,
                "`NotFound` alone means the file is really gone"
            ),
            other => panic!("a failed stat must not be read as {other:?}"),
        }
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
}
