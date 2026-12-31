use crate::{
    PartialConfig, StateError, Tx,
    engine::{Ctx, RunHandle, StartPolicy},
    state::Record,
};
use fast_down::fast_puller::CookieStore;
use fast_down::reqwest::Response;
use fast_down::{ProgressEntry, UrlInfo};
use std::{fmt, path::PathBuf};

use super::RecordedName;

/// What a resolved download will do when started, reported by [`crate::State::build`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ResumeOutcome {
    /// Nothing to continue from: `start` downloads the whole file, reusing a
    /// known pair location (a `.fd`, or a lone `.part`) when there is one and
    /// claiming a free `.fd`/`.part` pair otherwise.
    ///
    /// This reports what the probe found, not what the directory holds: the
    /// search stops a few stems past the last hit, so a pair on a much later stem
    /// is still possible.
    Fresh,
    /// A validated `.fd` with a usable `.part`: `start` continues from the
    /// recorded progress.
    Resumable,
    /// State exists but cannot be continued (the remote changed, or the
    /// `.part` is truncated). What `start` does is up to the caller's mode.
    ///
    /// [`record`](Ready::record) keeps the recorded progress for every mismatch
    /// except [`StateError::NotResumable`]: a server without range support cannot
    /// resume at all, so that plan carries the caller's configuration and no
    /// ranges, while the others stay inspectable (and continuable, when the policy
    /// forces it). Read [`progress`](Ready::progress) instead of assuming either.
    Mismatch(StateError),
}

/// A download resolved against the remote, ready to start.
///
/// Produced by [`crate::State::build`]. Holds the live prefetch [`Response`] so
/// `start` can seed its first range request without another round trip; that
/// field is never persisted. Inspect the public [`outcome`](Ready::outcome) (and
/// [`progress`](Ready::progress)) before committing, then call `start`.
pub struct Ready {
    /// The caller's original overrides, kept so a fresh start can rebuild a
    /// clean configuration with any recorded progress cleared.
    pub origin_config: PartialConfig,
    /// The record to persist: identity refreshed, config merged.
    ///
    /// The `.fd` on disk is the single authority for the persisted run. On a
    /// resuming start, [`start`](Ready::start) re-reads it and overwrites this
    /// record's progress, `size`, `etag`, `last_modified` and `elapsed` with
    /// what the file records, so edits to those public fields between planning
    /// and starting are not trusted and cannot influence the run. If the `.fd`
    /// was modified or removed in that window, the adopted state is re-validated
    /// and the start policy decides what happens (for example `Auto` may fall
    /// back to a fresh download when the `.fd` is gone). A fresh start or a
    /// fresh fallback does not re-read the old `.fd`: it rebuilds the record
    /// from `origin_config` and the current prefetch.
    ///
    /// Its `url` is the requested URL when it identifies the recorded resource,
    /// or the recorded URL when [`ResumeOutcome::Mismatch`] carries
    /// [`StateError::UrlChanged`], so the mismatch stays visible here.
    pub record: Record,
    /// The URL the caller asked to resolve. Kept apart from `record.url`, which
    /// may intentionally still hold the recorded URL on a `UrlChanged` mismatch:
    /// a fresh fallback and the download pipeline must use the requested URL for
    /// the new `.fd` and for cross-origin header scoping.
    pub(crate) requested_url: url::Url,
    /// `Some` when a known pair's location should be reused (resuming, a `.fd`
    /// whose `.part` is gone, a lone `.part` left by an interrupted run, or a
    /// pair found while resume was disabled); `None` when `start` must claim a
    /// free `.fd`/`.part` pair.
    pub fd_path: Option<PathBuf>,
    /// The base output path from `gen_path`, **before** the final-name
    /// uniquification that [`Ready::start`] performs when `overwrite` is off.
    ///
    /// With `overwrite` on this is where the file lands. With `overwrite` off
    /// and the target already occupied, the run renames the `.part` to a
    /// uniquified sibling (`xxx (1).bin`, …) instead; only the terminal
    /// [`Event::Renamed`](crate::Event::Renamed) then carries the real path. Use
    /// this field to tell the caller *what* is being downloaded, not to predict
    /// the exact file the run will leave behind.
    pub final_path: PathBuf,
    /// Prefetch metadata for the remote file.
    pub info: UrlInfo,
    /// The prefetch response, handed to the download entry point so the one
    /// pull that starts at byte 0 can reuse it.
    ///
    /// Read it through [`resp`](Self::resp). Its concrete type is
    /// [`fast_down::reqwest::Response`]; the crate re-exports it so the
    /// accessor's return type is nameable without adding a `reqwest`
    /// dependency whose version must match this crate's exactly.
    ///
    /// `pub(super)` rather than private only so [`crate::State::build`] can
    /// assemble the struct; it stays invisible outside this module tree and is
    /// not part of the public API.
    pub(super) resp: Response,
    /// What `start` would do.
    pub outcome: ResumeOutcome,
    /// The output-name fields that resolved [`final_path`](Self::final_path),
    /// when a record was read. Kept apart from `record.config` so a fresh
    /// fallback can keep resolving the same name after it drops the record's
    /// configuration.
    pub(crate) name: Option<RecordedName>,
    /// The progress the `.fd` held when [`build`](crate::State::build) read it,
    /// and nothing else: `None` for a fresh plan or a pair `start` will claim, so
    /// a whole-file download never inherits ranges.
    /// [`start`](Ready::start) installs this into [`record`](Self::record), and a
    /// resuming start then re-reads the `.fd` on disk, which remains the sole
    /// authority for progress as well as identity, size and elapsed time.
    /// Together this keeps the public field from being a way to inject progress
    /// no state file agrees with.
    pub(crate) recorded_progress: Option<Vec<ProgressEntry>>,
    /// The cookie store the probe used, handed on to the run so a session the
    /// prefetch established survives into the download.
    pub(crate) cookie_store: CookieStore,
    /// Header names the prefetch already rejected and reported via
    /// [`Event::InvalidHeader`](crate::Event::InvalidHeader), so the pipeline
    /// skips reporting the same name again from the merged configuration.
    pub(crate) prefetch_invalid: Vec<String>,
}

impl fmt::Debug for Ready {
    /// Redacts the live response to its status and redacted URL (no headers
    /// values, no query/userinfo) and relies on the safe `Debug` implementations
    /// of [`PartialConfig`], [`Record`] and [`UrlInfo`] for the rest.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let resp = format!(
            "{} {}",
            self.resp.status(),
            super::error::redacted_url(self.resp.url())
        );
        f.debug_struct("Ready")
            .field("origin_config", &self.origin_config)
            .field("record", &self.record)
            .field(
                "requested_url",
                &super::error::redacted_url(&self.requested_url),
            )
            .field("fd_path", &self.fd_path)
            .field("final_path", &self.final_path)
            .field("info", &self.info)
            .field("resp", &resp)
            .field("outcome", &self.outcome)
            .field("name", &self.name)
            .field("recorded_progress", &self.recorded_progress)
            .field("cookie_store", &self.cookie_store)
            .field("prefetch_invalid", &self.prefetch_invalid)
            .finish()
    }
}

impl Ready {
    /// Start this download on the ambient tokio runtime and return a
    /// [`RunHandle`] immediately.
    ///
    /// Accepts either a [`StartMode`](crate::StartMode) preset or a
    /// fully-specified [`StartPolicy`] (both convert into `StartPolicy`), and
    /// consumes the plan. `tx` is owned by the run: events (including exactly one
    /// [`crate::Event::Terminated`] as the last) flow on it, and it is dropped
    /// when the run ends, disconnecting the receiver. `ctx` carries the
    /// cancellation token and the live worker-pool control, and is shared with
    /// the returned handle.
    ///
    /// Cancelling the token stops fetching. A run cancelled before it recorded
    /// any byte removes the empty `.part`/`.fd` pair it had just created;
    /// otherwise both files are left in place for a later resume.
    /// Requires an active tokio runtime; panics otherwise.
    #[must_use]
    pub fn start(mut self, policy: impl Into<StartPolicy>, tx: Tx, ctx: &Ctx) -> RunHandle {
        // Progress comes from a `.fd` alone, and `build` snapshotted it into
        // `recorded_progress`. Putting it back here keeps a caller that edits the
        // public [`record`](Self::record) between planning and starting from
        // seeding the run with ranges nothing on disk holds: the engine skips
        // whatever ranges it is given, so the sink would leave those bytes as
        // zeros while the run still reported completion. A pair `start` still has
        // to claim is empty by definition, so it never inherits any.
        self.record.config.downloaded_chunk = if self.fd_path.is_none() {
            None
        } else {
            self.recorded_progress
        };
        crate::engine::run(
            crate::engine::PreparedRun {
                record: self.record,
                requested_url: self.requested_url,
                origin_config: self.origin_config,
                fd_path: self.fd_path,
                final_path: self.final_path,
                info: self.info,
                resp: self.resp,
                outcome: self.outcome,
                name: self.name,
                cookie_store: self.cookie_store,
                prefetch_invalid: self.prefetch_invalid,
            },
            policy,
            tx,
            ctx,
        )
    }

    /// The `.part` file this run writes to, derived from the `.fd` path.
    /// `None` when the `.fd` location is not decided yet.
    #[must_use]
    pub fn tmp_path(&self) -> Option<PathBuf> {
        self.fd_path.as_deref().map(crate::utils::part_path)
    }

    /// Byte ranges recorded so far (empty for a fresh download).
    ///
    /// This mirrors [`record`](Self::record) as it stands, including any edit a
    /// caller made after [`build`](crate::State::build); [`start`](Ready::start)
    /// does not trust those edits: it runs with the ranges the `.fd` holds,
    /// re-reading it on a resuming start.
    #[must_use]
    pub fn progress(&self) -> &[ProgressEntry] {
        self.record
            .config
            .downloaded_chunk
            .as_deref()
            .map_or(&[], |v| v)
    }

    /// The live prefetch [`Response`] for this connection.
    ///
    /// This is the response [`build`](crate::State::build) opened for the
    /// probe: passing it back to [`start`](Self::start) lets the one pull that
    /// begins at byte 0 reuse it without another round trip. It is never
    /// persisted.
    #[must_use]
    pub const fn resp(&self) -> &Response {
        &self.resp
    }
}
