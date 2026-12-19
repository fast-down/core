//! Single-owner run loop: claims the `.fd`/`.part` pair, drives the engine, and
//! periodically persists the state.
//!
//! The loop owns the [`Record`] outright, so nothing has to be shared behind a
//! mutex. Persisting is handed to a background task that only ever sees a cloned
//! snapshot; the bounded snapshot channel makes a slow disk skip a tick instead
//! of stalling the event loop, and the worker reports save failures straight to
//! the public event channel.

use super::{
    build_pipeline,
    claim::{self, Claim},
    open_create, open_create_new, paths,
    policy::{IdentityRecovery, Recovery, StartPolicy},
    stats::StatsTracker,
};
use crate::{
    Config, Event, PartialConfig, TaskError, TerminationReason, Tx,
    state::{PartState, Record, RecordedName, ResumeOutcome, StateError},
};
use fast_down::{
    BoxPusher, UrlInfo,
    fast_puller::{CookieStore, FastDownPuller},
    invert,
    multi::download_multi,
    single::download_single,
};
use inherit_config::ConfigLayer;
use parking_lot::Mutex;
use reqwest::Response;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{fs, sync::mpsc, task::JoinHandle, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;

/// How often the `.fd` state is persisted while a run is in flight.
const PERSIST_GAP: Duration = Duration::from_secs(1);

/// The resolved decision for a single run.
enum Fate {
    /// Continue from the recorded state.
    Resume,
    /// Ignore the recorded state and download the whole file.
    Fresh,
    /// Report the mismatch and stop.
    Fail,
}

/// Resolve a [`StartPolicy`] against the probed [`ResumeOutcome`].
const fn decide(policy: StartPolicy, outcome: &ResumeOutcome) -> Fate {
    if !policy.use_recorded {
        return Fate::Fresh;
    }
    match outcome {
        ResumeOutcome::Resumable => Fate::Resume,
        ResumeOutcome::Fresh => match policy.no_state {
            Recovery::Fresh => Fate::Fresh,
            Recovery::Fail => Fate::Fail,
        },
        ResumeOutcome::Mismatch(error) => match error {
            StateError::Truncated { .. } => match policy.truncated {
                Recovery::Fresh => Fate::Fresh,
                Recovery::Fail => Fate::Fail,
            },
            StateError::NotResumable => match policy.not_resumable {
                Recovery::Fresh => Fate::Fresh,
                Recovery::Fail => Fate::Fail,
            },
            // Neither can be turned into a fresh download by a policy.
            //
            // `PartUnreadable`: the `.part` could not be measured, so whether the
            // recorded progress is still there is unknown. Replacing the pair
            // would overwrite a `.fd` whose progress is probably fine, and the
            // failure is usually transient — refuse and keep the state for a
            // later retry to resume from.
            //
            // `PartGrew`: only finalisation raises it; the run is already complete,
            // so there is nothing to resume.
            StateError::PartUnreadable { .. } | StateError::PartGrew { .. } => Fate::Fail,
            // The probe never answered, so the state may still be resumable. The
            // default keeps it and refuses; `Fresh` replaces it with a whole-file
            // download.
            StateError::RangeProbeUnknown => match policy.probe_unknown {
                Recovery::Fresh => Fate::Fresh,
                Recovery::Fail => Fate::Fail,
            },
            // The size still matches, so the recorded ranges still describe
            // these bytes whatever the identity headers say.
            StateError::FileChanged { .. } if error.force_safe() => match policy.identity_changed {
                IdentityRecovery::Fresh => Fate::Fresh,
                IdentityRecovery::Fail => Fate::Fail,
                IdentityRecovery::Force => Fate::Resume,
            },
            StateError::FileChanged { .. } => match policy.size_changed {
                Recovery::Fresh => Fate::Fresh,
                Recovery::Fail => Fate::Fail,
            },
            // The `.fd` could not be read or decoded. The write-side variants
            // cannot reach a probe outcome today, but the match stays exhaustive
            // so a new `StateError` is a compile error instead of silently
            // becoming "unreadable".
            StateError::NotFound(_)
            | StateError::Open(_)
            | StateError::Save(_)
            | StateError::Remove(_)
            | StateError::Decode(_)
            | StateError::Encode(_) => match policy.unreadable {
                Recovery::Fresh => Fate::Fresh,
                Recovery::Fail => Fate::Fail,
            },
        },
    }
}

/// Live control for a run: the cancellation token plus a handle to resize the
/// worker pool while the download is in flight.
///
/// One `Ctx` controls one run at a time: starting a second run with the same
/// handle replaces the first run's session for the control methods, and the
/// first run clears only the session it attached.
///
/// The cancellation token is permanent: once [`cancel`](Self::cancel) fires, the
/// handle stays cancelled for every later run built on it. Start each run from a
/// fresh [`Ctx::new`] (or a fresh token via [`Ctx::with_token`]) instead of
/// reusing a cancelled handle.
///
/// The engine session does not exist until the pipeline is built, so a
/// [`set_threads`](Self::set_threads) or [`set_min_chunk_size`](Self::set_min_chunk_size)
/// made before then is remembered and applied as soon as it does. [`RunHandle`]
/// wraps a `Ctx`, so the two share one state.
///
/// The worker count and the minimum chunk size are deliberately separate:
/// [`set_threads`](Self::set_threads) only changes the pool size, and
/// [`set_min_chunk_size`](Self::set_min_chunk_size) only changes the chunk
/// granularity. The granularity bounds how finely a range may be split to hand a
/// worker its share, and takes effect on the next steal.
#[derive(Debug, Clone)]
pub struct Ctx {
    token: CancellationToken,
    slot: Arc<Mutex<Slot>>,
}

#[derive(Debug, Default)]
struct Slot {
    session: Option<Session>,
    /// An explicit minimum chunk size requested before the session existed;
    /// `None` means the run's configured value is used.
    pending_min: Option<u64>,
    /// A pool size requested before the session existed.
    pending_threads: Option<usize>,
    /// Bumped on every attach, so a finishing run only clears its own session.
    generation: u64,
}

impl Ctx {
    /// Create a control handle with a fresh cancellation token.
    #[must_use]
    pub fn new() -> Self {
        Self::with_token(CancellationToken::new())
    }

    /// Create a control handle around an existing cancellation token.
    #[must_use]
    pub fn with_token(token: CancellationToken) -> Self {
        Self {
            token,
            slot: Arc::new(Mutex::new(Slot::default())),
        }
    }

    /// The cancellation token this run observes.
    #[must_use]
    pub const fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// Cancel the run. A run that has not recorded any byte yet drops the empty
    /// `.part`/`.fd` pair it created; otherwise both files stay on disk for a
    /// later resume. The token is cancelled permanently: this handle cannot
    /// start a later run, only observe the cancellation.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Resize the worker pool, keeping the current minimum chunk size (the run's
    /// configured value unless [`set_min_chunk_size`](Self::set_min_chunk_size)
    /// changed it).
    ///
    /// A no-op for single-threaded runs (unresumable or non-ranged downloads),
    /// which have no worker pool. A request made before the pipeline is built is
    /// remembered and applied as soon as it is.
    ///
    /// Once the session exists, call this from inside a tokio runtime: the
    /// engine hands the resize to `task::spawn`, which panics without a current
    /// runtime context (a GUI thread calling `RunHandle::set_threads` directly is
    /// the common case). A request made before `start`, or from a thread wrapped
    /// in `Handle::enter`, is applied safely.
    pub fn set_threads(&self, threads: usize) {
        let mut slot = self.slot.lock();
        if let Some(session) = &slot.session {
            session.set_threads(threads);
        } else {
            slot.pending_threads = Some(threads);
        }
    }

    /// Set the minimum chunk size (in bytes) used when a worker next steals.
    ///
    /// Bounds how finely a range may be split to hand a worker its share: a range
    /// is only halved when at least `min_chunk_size * 2` bytes remain. Applied to
    /// the live pool immediately; a request made before the pipeline is built is
    /// remembered and applied as soon as it is. A `0` is normalized to `1` by the
    /// engine, so no clamping is needed here.
    pub fn set_min_chunk_size(&self, bytes: u64) {
        let mut slot = self.slot.lock();
        if let Some(session) = &slot.session {
            session.set_min_chunk_size(bytes);
        } else {
            slot.pending_min = Some(bytes);
        }
    }

    /// Publish the freshly-built session: apply any granularity and pool size
    /// requested before the session existed.
    ///
    /// A pending minimum is applied to the live pool; without one the session
    /// already carries the run's configured granularity, so nothing is needed.
    fn attach(&self, session: &Session) -> AttachGuard<'_> {
        let mut slot = self.slot.lock();
        if let Some(min) = slot.pending_min.take() {
            session.set_min_chunk_size(min);
        }
        if let Some(threads) = slot.pending_threads.take() {
            session.set_threads(threads);
        }
        slot.generation = slot.generation.wrapping_add(1);
        slot.session = Some(session.clone());
        AttachGuard {
            ctx: self,
            generation: slot.generation,
        }
    }

    /// Forget the finished session, unless another run attached since.
    ///
    /// A later [`set_threads`](Self::set_threads) or
    /// [`set_min_chunk_size`](Self::set_min_chunk_size) is then remembered for
    /// the next run on this handle instead of being applied to a dead session
    /// and silently dropped.
    fn detach(&self, generation: u64) {
        let mut slot = self.slot.lock();
        if slot.generation == generation {
            slot.session = None;
        }
    }
}

/// Detaches a run's session when it ends, including on an early return.
struct AttachGuard<'a> {
    ctx: &'a Ctx,
    generation: u64,
}

impl Drop for AttachGuard<'_> {
    fn drop(&mut self) {
        self.ctx.detach(self.generation);
    }
}

impl Default for Ctx {
    fn default() -> Self {
        Self::new()
    }
}

/// A handle to a running download, returned by [`crate::Ready::start`].
///
/// It owns the cancellation token and session slot through its [`Ctx`], so
/// [`set_threads`](Self::set_threads) and [`abort`](Self::abort) delegate to it.
/// Await it (it is a [`Future`](std::future::Future)) to get the
/// [`TerminationReason`]; the run also reports on the event channel and ends with
/// exactly one [`Event::Terminated`] (unless the run panics, in which case the
/// channel closes without one and this handle resolves to `Failed`).
///
/// Dropping the handle **detaches** the run: it keeps downloading until it
/// finishes or is cancelled, and its events keep flowing while `tx` is alive.
/// Call [`abort`](Self::abort) (or cancel the `Ctx`) to stop it.
#[derive(Debug)]
pub struct RunHandle {
    join: JoinHandle<TerminationReason>,
    ctx: Ctx,
}

impl RunHandle {
    /// The control handle, for e.g. sharing with another task.
    #[must_use]
    pub const fn ctx(&self) -> &Ctx {
        &self.ctx
    }

    /// Resize the worker pool. Delegates to [`Ctx::set_threads`].
    pub fn set_threads(&self, threads: usize) {
        self.ctx.set_threads(threads);
    }

    /// Set the minimum chunk size used when a worker next steals. Delegates to
    /// [`Ctx::set_min_chunk_size`].
    pub fn set_min_chunk_size(&self, bytes: u64) {
        self.ctx.set_min_chunk_size(bytes);
    }

    /// Cancel the run. Delegates to [`Ctx::cancel`].
    pub fn abort(&self) {
        self.ctx.cancel();
    }
}

impl std::future::Future for RunHandle {
    type Output = TerminationReason;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        // `JoinHandle` is `Unpin`, so we can poll it through `Pin::get_mut`. The
        // run always emits [`Event::Terminated`], but a panic (or abort) drops
        // `tx` and closes the channel without one; report `Failed` for that case
        // rather than propagating the foreign `JoinError` type.
        std::pin::Pin::new(&mut self.get_mut().join)
            .poll(cx)
            .map(|res| res.unwrap_or(TerminationReason::Failed))
    }
}

/// Spawn a resolved download on the ambient tokio runtime and return a
/// [`RunHandle`] immediately.
///
/// `tx` is owned by the spawned run: sending on it reports events, and dropping
/// it when the run ends disconnects the receiver. `ctx` carries the cancellation
/// token and live worker-pool control, shared with the returned handle. Requires
/// an active tokio runtime; panics otherwise.
pub fn run(prepared: PreparedRun, policy: impl Into<StartPolicy>, tx: Tx, ctx: &Ctx) -> RunHandle {
    let policy = policy.into();
    let join = {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let reason = drive(prepared, policy, &tx, &ctx).await;
            let _ = tx.send(Event::Terminated(reason));
            reason
        })
    };
    RunHandle {
        join,
        ctx: ctx.clone(),
    }
}

/// Everything a resolved run needs before it starts. Currently assembled field
/// by field in [`Ready::start`](crate::Ready::start); named here so the run entry
/// points take one argument instead of ten.
///
/// The fields are crate-private: [`Ready`](crate::Ready) is the only place that
/// builds one, so the record, its configuration and the name layer that resolved
/// the output always come from the same plan.
pub struct PreparedRun {
    pub(crate) record: Record,
    pub(crate) origin_config: PartialConfig,
    pub(crate) fd_path: Option<PathBuf>,
    pub(crate) final_path: PathBuf,
    pub(crate) info: UrlInfo,
    pub(crate) resp: Response,
    pub(crate) outcome: ResumeOutcome,
    /// The name layer that resolved `final_path`, kept so a fresh fallback still
    /// writes the same output name into the `.fd`.
    pub(crate) name: Option<RecordedName>,
    /// The store the probe used, shared with every client the run builds.
    pub(crate) cookie_store: CookieStore,
}

async fn drive(
    prepared: PreparedRun,
    policy: StartPolicy,
    tx: &Tx,
    ctx: &Ctx,
) -> TerminationReason {
    let PreparedRun {
        mut record,
        origin_config,
        fd_path,
        final_path,
        info,
        resp,
        outcome,
        name,
        cookie_store,
    } = prepared;
    let token = ctx.token();

    // A cancel that arrived before the run was spawned must win over the start
    // policy: report Cancelled, not a policy failure.
    if token.is_cancelled() {
        return TerminationReason::Cancelled;
    }

    // Resolve the fate once: whether to resume, fresh-download, or fail.
    let mut resuming = match decide(policy, &outcome) {
        Fate::Resume => true,
        Fate::Fresh => false,
        Fate::Fail => {
            report_refusal(outcome, fd_path, &final_path, tx);
            return TerminationReason::Failed;
        }
    };

    // A `Ready` can be held long before `start`; re-read the pair so progress the
    // caller wrote into the public `record` is not trusted and a `.part` removed
    // or truncated in between is not resumed over. The caller's policy still
    // decides what a changed verdict means.
    if resuming {
        match redecide_start(policy, &mut record, fd_path.as_deref(), &final_path, tx).await {
            Ok(Some(redecided)) => resuming = redecided,
            Ok(None) => {}
            Err(reason) => return reason,
        }
    }

    // 1. Provision the `.fd`/`.part` pair and persist the starting state.
    // A cancel that arrived while the policy was being resolved must not create
    // a pair it will immediately abandon.
    if token.is_cancelled() {
        return TerminationReason::Cancelled;
    }
    let Target {
        record,
        fd_path,
        tmp_path,
        _claim,
        fresh,
    } = match resolve_target(
        record,
        &origin_config,
        fd_path,
        &final_path,
        &info,
        name.as_ref(),
        resuming,
        tx,
    )
    .await
    {
        Ok(target) => target,
        Err(reason) => return reason,
    };

    // 2. Announce a resumed run.
    announce_resumed(resuming, &fd_path, &record, &info, tx);

    // 3. Build the run config and the pull/push pipeline.
    let config = record.config.clone().build();
    let (puller, pusher) = match build_pipeline(
        &config,
        &info,
        &record.url,
        &tmp_path,
        tx,
        token,
        cookie_store,
    )
    .await
    {
        // `None` means the run was cancelled mid-build; a cancel must report
        // as such, not as a build failure. The pair this run just created holds
        // no bytes, so drop it rather than leave a 0% "resumable" task behind.
        None => {
            discard_unused_pair(fresh, &record, &fd_path, &tmp_path, tx).await;
            return TerminationReason::Cancelled;
        }
        Some(Err(event)) => {
            let _ = tx.send(event);
            // A pair this run just created and never wrote to would otherwise
            // stay on disk as a permanent 0-byte "resumable" task.
            discard_unused_pair(fresh, &record, &fd_path, &tmp_path, tx).await;
            return TerminationReason::Failed;
        }
        Some(Ok(built)) => built,
    };
    announce_start(&tmp_path, &fd_path, &record, tx);

    // 4. Drive the engine session to completion.
    let session = start_session(&config, &info, puller, Some(resp), pusher);
    let _attachment = ctx.attach(&session);
    let (record, engine_aborted) =
        drive_session(record, &fd_path, &info, &config, session, tx, token).await;

    if token.is_cancelled() {
        // A cancel that arrived before any byte was recorded leaves nothing to
        // resume, so drop the empty pair instead of a permanent 0% task.
        discard_unused_pair(fresh, &record, &fd_path, &tmp_path, tx).await;
        return TerminationReason::Cancelled;
    }
    if let Some(reason) = give_up_reason(record.is_complete(info.size), engine_aborted) {
        discard_unused_pair(fresh, &record, &fd_path, &tmp_path, tx).await;
        return reason;
    }

    // 5. Rename the finished `.part` into place and drop the `.fd`.
    finalize(&config, &record, &final_path, &tmp_path, &fd_path, tx).await
}

/// Classify a session that ended without completing the file.
///
/// An incomplete record is resumable: [`TerminationReason::Incomplete`]. A
/// complete record means every byte was already recorded and the engine gave up
/// — on the final flush (a permanent flush error, or the zero-progress bound),
/// on a permanent push error or the zero-progress push bound, or because the
/// stall watchdog fired after the record was complete — which is
/// [`TerminationReason::Failed`]: there is nothing left to resume.
/// `None` means the run completed normally and may be renamed.
const fn give_up_reason(record_complete: bool, engine_aborted: bool) -> Option<TerminationReason> {
    if !record_complete {
        Some(TerminationReason::Incomplete)
    } else if engine_aborted {
        Some(TerminationReason::Failed)
    } else {
        None
    }
}

/// Report why a failing start policy refuses to run.
///
/// A [`ResumeOutcome::Mismatch`] carries its own reason. A
/// [`ResumeOutcome::Fresh`] under a failing policy means the probe found no
/// `.fd` at all, so the report names the path it looked for — the pinned one, or
/// the default `<final>.fd` — instead of leaving the caller with only
/// [`Event::Terminated`]. [`ResumeOutcome::Resumable`] never fails a policy and
/// reports nothing.
fn report_refusal(outcome: ResumeOutcome, fd_path: Option<PathBuf>, final_path: &Path, tx: &Tx) {
    match outcome {
        ResumeOutcome::Mismatch(e) => {
            let _ = tx.send(Event::ResumeError(e));
        }
        ResumeOutcome::Fresh => {
            let probe = fd_path.unwrap_or_else(|| final_path.with_added_extension("fd"));
            let _ = tx.send(Event::ResumeError(StateError::NotFound(probe)));
        }
        ResumeOutcome::Resumable => {}
    }
}

/// Re-measure the `.part` right before the pair is provisioned.
///
/// Returns the verdict only when it is no longer [`PartState::Ready`] — i.e. the
/// file changed between [`State::build`](crate::State::build) and
/// [`Ready::start`](crate::Ready::start). `None` means the recorded state is
/// still safe to continue and the run keeps its original `resuming` decision.
async fn reprobe_part(record: &Record, fd_path: Option<&Path>) -> Option<ResumeOutcome> {
    let fd_path = fd_path?;
    let tmp = crate::utils::part_path(fd_path);
    let part = match record.part_state(&tmp).await {
        Ok(part) => part,
        // The file cannot be measured, so its progress cannot be verified.
        // Reading that as "nothing left to continue" would start over and
        // overwrite a `.fd` whose progress is probably still valid.
        Err(error) => {
            return Some(ResumeOutcome::Mismatch(StateError::PartUnreadable {
                path: tmp,
                error,
            }));
        }
    };
    match part {
        PartState::Ready => None,
        PartState::Short { actual, recorded } => {
            Some(ResumeOutcome::Mismatch(StateError::Truncated {
                actual_size: actual,
                recorded_size: recorded,
            }))
        }
        // A resumed run has recorded progress, so this is the `.part` removed in
        // between: there is nothing left to continue.
        PartState::Missing | PartState::Empty => Some(ResumeOutcome::Fresh),
    }
}

/// Announce a resumed run before its pipeline is built.
fn announce_resumed(resuming: bool, fd_path: &Path, record: &Record, info: &UrlInfo, tx: &Tx) {
    if !resuming {
        return;
    }
    let _ = tx.send(Event::Resumed {
        fd_path: fd_path.to_path_buf(),
        progress: record.progress().to_vec(),
        size: info.size,
    });
}

/// Announce that a run reached the pipeline and is about to write.
fn announce_start(tmp_path: &Path, fd_path: &Path, record: &Record, tx: &Tx) {
    let _ = tx.send(Event::Start {
        tmp_path: tmp_path.to_path_buf(),
        fd_path: fd_path.to_path_buf(),
        parsed_config: Box::new(record.config.clone()),
    });
}

/// Re-measure the pair and re-apply `policy` to the verdict.
///
/// [`State::build`](crate::State::build) read the `.fd` and measured the
/// `.part` when it ran, but a [`Ready`](crate::Ready) can be held for a long
/// time before [`Ready::start`](crate::Ready::start). Two things can change in
/// between, and both are re-derived here:
///
/// * The recorded progress. [`Ready::record`](crate::Ready::record) is public, so
///   a caller can write ranges into it; the progress actually adopted is the one
///   in the `.fd` on disk (see [`adopt_recorded_progress`]).
/// * The `.part` on disk. Resuming one that was removed or truncated would let
///   the sink extend it with zeros over the missing span and still report
///   completion.
///
/// The re-measure is best effort: it runs before the sink is built, and the
/// sink (`MmapFilePusher` / `StdFilePusher`) extends the `.part` to the remote
/// size when it opens it. A truncation landing between the two is still
/// zero-filled by that extension, so this narrows the window rather than closing
/// it.
///
/// `Ok(None)` keeps the fate `decide` produced from `build`'s outcome;
/// `Ok(Some(resuming))` replaces it; `Err` means the run must stop (the refusal
/// has been reported the same way `drive` reports the original one).
async fn redecide_start(
    policy: StartPolicy,
    record: &mut Record,
    fd_path: Option<&Path>,
    final_path: &Path,
    tx: &Tx,
) -> Result<Option<bool>, TerminationReason> {
    let outcome = match adopt_recorded_progress(record, fd_path).await {
        Some(outcome) => Some(outcome),
        None => reprobe_part(record, fd_path).await,
    };
    let Some(outcome) = outcome else {
        return Ok(None);
    };
    let resuming = match decide(policy, &outcome) {
        Fate::Resume => true,
        Fate::Fresh => false,
        Fate::Fail => {
            report_refusal(outcome, fd_path.map(Path::to_path_buf), final_path, tx);
            return Err(TerminationReason::Failed);
        }
    };
    Ok(Some(resuming))
}

/// Replace `record`'s progress with the ranges the `.fd` on disk records.
///
/// The `.fd` is the only authority for progress: [`Ready::record`] is public and
/// `build` hands it to the caller before `start`, so ranges written into it in
/// between would make the engine skip bytes nothing on disk holds — the sink
/// would leave them as zeros and [`Record::is_complete`] would still call the
/// result done. Re-reading the file closes that gap instead of trusting the
/// in-memory copy, which normally holds the very same ranges.
///
/// Returns the verdict when the `.fd` can no longer be trusted: [`ResumeOutcome::Fresh`]
/// when it is gone (nothing is recorded any more, so the pair starts over), or a
/// [`ResumeOutcome::Mismatch`] when it exists but cannot be decoded.
async fn adopt_recorded_progress(
    record: &mut Record,
    fd_path: Option<&Path>,
) -> Option<ResumeOutcome> {
    let fd_path = fd_path?;
    match Record::load(fd_path).await {
        Ok(on_disk) => {
            record.config.downloaded_chunk = on_disk.config.downloaded_chunk;
            None
        }
        Err(StateError::NotFound(_)) => Some(ResumeOutcome::Fresh),
        Err(e) => Some(ResumeOutcome::Mismatch(e)),
    }
}

/// The `.fd`/`.part` pair a run will use, plus the record to persist.
struct Target {
    record: Record,
    fd_path: PathBuf,
    tmp_path: PathBuf,
    /// Published for the whole run: dropping it releases the pair for the next
    /// run (or process).
    _claim: Claim,
    /// Whether this run created the pair, so a failed start may discard it.
    fresh: bool,
}

/// Provision the output directory and the `.fd`/`.part` pair and persist the
/// starting `.fd`. Reports failures as the matching [`Event`] and returns
/// [`TerminationReason::Failed`].
#[allow(clippy::too_many_arguments)]
async fn resolve_target(
    mut record: Record,
    origin_config: &PartialConfig,
    fd_path: Option<PathBuf>,
    final_path: &Path,
    info: &UrlInfo,
    name: Option<&RecordedName>,
    resuming: bool,
    tx: &Tx,
) -> Result<Target, TerminationReason> {
    // The `.fd` must not be its own `.part`, nor the output: `State::build`
    // refuses that plan, and this keeps the invariant at the point the pair is
    // used, so a future change to its derivation cannot quietly collide them.
    // Checked before the output directory or any pair is touched, so a rejected
    // run leaves nothing behind.
    if let Some(fd_path) = fd_path.as_deref() {
        ensure_distinct_paths(fd_path, &crate::utils::part_path(fd_path), final_path, tx)?;
    }

    // Ensure the output directory exists before claiming a scratch pair (the
    // `.fd`/`.part` sit next to `final_path`, so `create_new` there would
    // otherwise fail when `final_path`'s parent — e.g. a template subdir — has
    // not been created yet).
    if !paths::ensure_parent(final_path, tx).await {
        return Err(TerminationReason::Failed);
    }

    // Resolve the `.fd`/`.part` pair. The claim for it is taken before either
    // file is created (here, or inside `claim_pair` for a new stem): a losing
    // run must not have touched anything, let alone delete a pair the winner may
    // already be writing to.
    let (claim, fd_path, tmp_path, fresh) = if resuming {
        // A resumable/mismatched state always carries its location.
        let Some(fd_path) = fd_path else {
            let _ = tx.send(Event::ResumeError(StateError::NotResumable));
            return Err(TerminationReason::Failed);
        };
        let tmp = crate::utils::part_path(&fd_path);
        let claim = claim_or_report(&fd_path, tx)?;
        (claim, fd_path, tmp, false)
    } else if let Some(fd_path) = fd_path {
        // Fresh over an existing pair: reuse the location and the `.part`, but
        // start from byte zero. This is how a pinned `.fd` (from `State::at_path`)
        // is reused even when its `.part` is missing.
        let claim = claim_or_report(&fd_path, tx)?;
        let tmp = crate::utils::part_path(&fd_path);
        // A pinned location is only where the state would live, not necessarily
        // an existing pair. Creating the `.part` exclusively answers "is this
        // pair new?" in one call instead of stat-then-open, so nothing can add a
        // file in between; the `.fd` half of that question is cheaper to read
        // than to create, and the claim above already keeps another run of this
        // library out.
        let part_is_new = match open_create_new().open(&tmp).await {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if let Err(e) = open_create().open(&tmp).await {
                    let _ = tx.send(Event::BuildPusherError(e));
                    return Err(TerminationReason::Failed);
                }
                false
            }
            Err(e) => {
                let _ = tx.send(Event::BuildPusherError(e));
                return Err(TerminationReason::Failed);
            }
        };
        let fresh = part_is_new && tokio::fs::metadata(&fd_path).await.is_err();
        record = fresh_over(&record, origin_config, name, info);
        (claim, fd_path, tmp, fresh)
    } else {
        let (claim, fd_path, tmp_path) = paths::claim_pair(final_path, tx).await?;
        (claim, fd_path, tmp_path, true)
    };

    // The resolved triple is distinct by construction (`claim_pair` appends
    // `.fd`/`.part` to the output stem); pin the invariant where the pair is
    // used, so a future change to that derivation cannot quietly collide them.
    debug_assert!(
        crate::utils::paths_are_distinct(&fd_path, &tmp_path, final_path),
        "the .fd, its .part and the output must be distinct paths"
    );

    // Fold the configuration into a difference against the crate defaults before
    // the first write: `build` restores those defaults on load, so the `.fd`
    // keeps only the fields that differ from them. Done here once so the
    // periodic saves in `drive_session` — which re-serialize this same record —
    // stay lean too. `build` is unaffected: it maps every `None` back to the
    // very default the field was compared against.
    record.simplify_from(&PartialConfig::default());

    if let Err(e) = record.store(&fd_path).await {
        // The pair was just created and holds no bytes; do not leave it behind
        // as a 0% "resumable" task.
        discard_unused_pair(fresh, &record, &fd_path, &tmp_path, tx).await;
        let _ = tx.send(Event::StateSaveError(e));
        return Err(TerminationReason::Failed);
    }

    Ok(Target {
        record,
        fd_path,
        tmp_path,
        _claim: claim,
        fresh,
    })
}

/// Take the claim for `fd_path`, reporting why it failed.
///
/// [`Event::AlreadyRunning`] means a live run owns the pair;
/// [`Event::ClaimUnavailable`] means the lock itself could not be set up.
/// Neither leaves anything for the caller to clean up: nothing has been created
/// under that path yet.
fn claim_or_report(fd_path: &Path, tx: &Tx) -> Result<Claim, TerminationReason> {
    match claim::claim(fd_path) {
        Ok(Some(claim)) => Ok(claim),
        Ok(None) => {
            let _ = tx.send(Event::AlreadyRunning(fd_path.to_path_buf()));
            Err(TerminationReason::Failed)
        }
        Err(e) => {
            let _ = tx.send(Event::ClaimUnavailable(e));
            Err(TerminationReason::Failed)
        }
    }
}

/// Refuse a `.fd`/`.part`/output triple that is not three distinct paths.
///
/// [`crate::State::build`] already rejects such a plan; this repeats the check
/// where the pair is actually provisioned, so a future change to the derivation
/// cannot quietly collide them. An `.fd` that is also its own `.part` would let
/// the sink overwrite the state, and an output equal to the `.fd` would make
/// `finalize`'s rename replace the state with the finished file. The invariant is
/// a debug assertion; a release build reports [`Event::BuildPusherError`] and
/// fails instead of corrupting either file.
fn ensure_distinct_paths(
    fd_path: &Path,
    tmp_path: &Path,
    final_path: &Path,
    tx: &Tx,
) -> Result<(), TerminationReason> {
    let distinct = crate::utils::paths_are_distinct(fd_path, tmp_path, final_path);
    debug_assert!(
        distinct,
        "the .fd path {} collides with its .part ({}) or the output ({})",
        fd_path.display(),
        tmp_path.display(),
        final_path.display()
    );
    if distinct {
        return Ok(());
    }
    let _ = tx.send(Event::BuildPusherError(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "the .fd path {} collides with its .part ({}) or the output ({})",
            fd_path.display(),
            tmp_path.display(),
            final_path.display()
        ),
    )));
    Err(TerminationReason::Failed)
}

/// The concrete engine session both `download_single` and `download_multi`
/// return (they share one type, so the `if/else` in [`start_session`] needs no
/// boxing).
type Session = fast_down::DownloadResult<
    fast_down::multi::TokioExecutor<FastDownPuller, Box<dyn fast_down::AnyError>>,
    <FastDownPuller as fast_down::Puller>::Error,
    Box<dyn fast_down::AnyError>,
>;

/// Construct the engine session: multi-threaded when the server supports ranges,
/// single-threaded otherwise.
fn start_session(
    config: &Config,
    info: &UrlInfo,
    puller: FastDownPuller,
    prefetched: Option<Response>,
    pusher: BoxPusher,
) -> Session {
    if info.fast_download {
        download_multi(
            puller,
            prefetched,
            pusher,
            fast_down::multi::DownloadOptions {
                download_chunks: invert(
                    config.downloaded_chunk.iter().cloned(),
                    info.size,
                    config.chunk_window,
                )
                .collect(),
                concurrent: config.threads,
                retry_gap: config.retry_gap,
                pull_timeout: config.pull_timeout,
                push_queue_cap: config.write_queue_cap,
                stall_timeout: config.stall_timeout,
                min_chunk_size: config.min_chunk_size,
                max_speculative: config.max_speculative,
                max_unproductive_pushes: config.max_unproductive_pushes,
            },
        )
    } else {
        download_single(
            puller,
            prefetched,
            pusher,
            fast_down::single::DownloadOptions {
                retry_gap: config.retry_gap,
                push_queue_cap: config.write_queue_cap,
                stall_timeout: config.stall_timeout,
                max_unproductive_attempts: config.max_unproductive_attempts,
                max_unproductive_pushes: config.max_unproductive_pushes,
            },
        )
    }
}

/// Run the session to end: forward events, persist the state periodically, emit
/// progress, and—once the engine stops—flush the final `.fd` and one terminal
/// [`Event::Progress`]. Returns the record with its `elapsed` clock advanced,
/// plus whether the engine aborted itself (for example a final flush that kept
/// failing) rather than the caller cancelling.
///
/// On a cancel the loop does not break: it stops aborting and keeps draining
/// events until `recv` sees the channel close, which happens only once every
/// worker and the push thread have dropped their senders, i.e. once the sink
/// (and any memory mapping or file handle it holds) is released. Only then does
/// the run persist the final `.fd` and report `Terminated`, so a caller that
/// immediately reopens the `.part` (to truncate it, or resume it) cannot race a
/// still-live mapping — which on Windows fails with `ERROR_USER_MAPPED_FILE`.
async fn drive_session(
    mut record: Record,
    fd_path: &Path,
    info: &UrlInfo,
    config: &Config,
    res: Session,
    tx: &Tx,
    token: &CancellationToken,
) -> (Record, bool) {
    let loaded_elapsed = record.elapsed;
    let start = Instant::now();
    let mut tracker = StatsTracker::new(info.size, loaded_elapsed, record.progress());

    let (snap_tx, snap_rx) = mpsc::channel::<Record>(1);
    let writer = tokio::spawn(persist_worker(snap_rx, fd_path.to_path_buf(), tx.clone()));

    let mut persist_tick = tokio::time::interval(PERSIST_GAP);
    persist_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // `progress_emit_gap == 0` disables periodic progress frames. The interval is
    // still created (with a harmless placeholder period) so the `select!` guard
    // can stay uniform, but its branch never runs while disabled.
    let progress_enabled = !config.progress_emit_gap.is_zero();
    let mut progress_tick = tokio::time::interval(if progress_enabled {
        config.progress_emit_gap
    } else {
        PERSIST_GAP
    });
    progress_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // A writer that died (panicked, or its task was dropped) closes the snapshot
    // channel: without this flag the loop would keep "persisting" nothing and
    // report success at the end.
    let mut writer_failure_reported = false;

    loop {
        tokio::select! {
            biased;
            // Cancel once, then let the loop fall through to draining
            // `res.recv()`. The guard is what makes this terminate: once fired,
            // `token.cancelled()` is ready forever, and under `biased` an
            // unguarded arm would win every poll and never reach `recv`.
            () = token.cancelled(), if !res.is_aborted() => res.abort(),
            // Both timers sit before `recv` on purpose. The engine emits an
            // event per chunk, so during a transfer `recv` is ready on nearly
            // every poll; under `biased` a later tick would then never run until
            // the download ended, starving the 1s `.fd` snapshot and
            // `Event::Progress` — which are promised to fire on their own
            // cadence, independent of how busy the stream is.
            _ = persist_tick.tick() => {
                if snap_tx.is_closed() {
                    // Reporting every tick would flood the channel; one notice is
                    // enough — the state is no longer being persisted either way.
                    report_writer_stopped(tx, &mut writer_failure_reported);
                } else if snap_tx.capacity() > 0 {
                    // Bounded to one snapshot: a slower-than-one-second disk
                    // skips a tick instead of piling up snapshots. Check capacity
                    // first so a full channel costs no throwaway `Record` clone.
                    // A full channel is a skipped tick, not a failure.
                    //
                    // Stamp the snapshot with the live elapsed, so a run that is
                    // killed (not gracefully cancelled) still persists its active
                    // time instead of the value from before it started.
                    record.elapsed = loaded_elapsed.saturating_add(start.elapsed());
                    let _ = snap_tx.try_send(record.clone());
                }
            },
            _ = progress_tick.tick(), if progress_enabled => {
                let _ = tx.send(Event::Progress(
                    tracker.snapshot(Instant::now(), record.progress()),
                ));
            }
            event = res.recv() => match event {
                Ok(event) => {
                    tracker.observe(&event);
                    if let fast_down::Event::PushProgress(range) = &event {
                        record.merge_progress(range.clone());
                        tracker.set_written(record.downloaded());
                    }
                    forward(tx, event);
                }
                Err(_) => break,
            },
        }
    }

    // Stop the writer, flush the final state, emit one terminal sample.
    drop(snap_tx);
    // The final store below still runs, so a failed snapshot task does not lose
    // the last state; it only means no intermediate snapshot was written.
    if writer.await.is_err() {
        report_writer_stopped(tx, &mut writer_failure_reported);
    }
    let elapsed = loaded_elapsed.saturating_add(start.elapsed());
    record.elapsed = elapsed;
    if let Err(e) = record.store(fd_path).await {
        let _ = tx.send(Event::StateSaveError(e));
    }
    let sample = tracker.snapshot_terminal(elapsed, record.progress());
    let _ = tx.send(Event::Progress(sample));

    let engine_aborted = res.is_aborted() && !token.is_cancelled();
    (record, engine_aborted)
}

/// Rename the finished `.part` into place and drop the `.fd`, honouring
/// `overwrite` (uniquify the final name when it is `false`).
///
/// Before the rename the `.part` is measured once more against
/// [`Record::recorded_end`]. The sink wrote through its own handle, which this
/// layer cannot reach, so a `.part` truncated, grown or replaced while the
/// session was open would otherwise be renamed (or a zero-filled replacement
/// renamed) as if the download were complete. A shorter file is reported as the
/// same [`StateError::Truncated`] a resume probe would raise; a longer one, which
/// holds bytes no chunk accounts for, as [`StateError::PartGrew`]. Neither is
/// renamed. The check is length-only: `MmapFilePusher` keeps no descriptor unless
/// `sync_all` was requested, so the inode cannot be compared here, and a
/// same-length corruption (an mmap write that could not allocate) is invisible.
async fn finalize(
    config: &Config,
    record: &Record,
    final_path: &Path,
    tmp_path: &Path,
    fd_path: &Path,
    tx: &Tx,
) -> TerminationReason {
    let recorded_end = record.recorded_end();
    match fs::metadata(tmp_path).await {
        Ok(meta) if meta.len() == recorded_end => {}
        Ok(meta) if meta.len() < recorded_end => {
            let _ = tx.send(Event::ResumeError(StateError::Truncated {
                actual_size: meta.len(),
                recorded_size: recorded_end,
            }));
            return TerminationReason::Failed;
        }
        Ok(meta) => {
            let _ = tx.send(Event::ResumeError(StateError::PartGrew {
                actual_size: meta.len(),
                recorded_size: recorded_end,
            }));
            return TerminationReason::Failed;
        }
        Err(error) => {
            let _ = tx.send(Event::ResumeError(StateError::PartUnreadable {
                path: tmp_path.to_path_buf(),
                error,
            }));
            return TerminationReason::Failed;
        }
    }
    let target = if config.overwrite {
        final_path.to_path_buf()
    } else {
        match path_helper::tokio::gen_unique_path(final_path).await {
            Ok(path) => path,
            Err(e) => {
                let _ = tx.send(Event::GenPathError(e));
                return TerminationReason::Failed;
            }
        }
    };
    if let Err(e) = fs::rename(tmp_path, &target).await {
        if !config.overwrite {
            // `gen_unique_path` reserved this name by creating an empty file;
            // drop that placeholder so a later retry can still use the intended
            // name instead of falling back to `name (1)`.
            let _ = fs::remove_file(&target).await;
        }
        let _ = tx.send(Event::RenameFailed(e));
        return TerminationReason::Failed;
    }
    if let Err(e) = fs::remove_file(fd_path).await {
        // The download completed, but the stale `.fd` makes the next run see a
        // finished pair whose `.part` is gone, so it downloads the file again
        // under a unique name. Report the cleanup failure; the bytes are safe.
        let _ = tx.send(Event::StateSaveError(StateError::Remove(e)));
    }
    let _ = tx.send(Event::Renamed(target));
    TerminationReason::Completed
}

/// Drop a pair this run created when it holds no recorded progress.
///
/// Both conditions matter: `fresh` keeps a pair this run did not create (a
/// resumed pair, or a pinned location whose files were already on disk), while
/// the progress check keeps a cancelled mid-download pair, whose recorded bytes
/// are still worth resuming. The removal lives here rather than in a standalone
/// helper so there is no unchecked way to delete a pair.
///
/// A removal that fails leaves exactly the 0% "resumable" pair this cleanup
/// exists to prevent, so it is reported as
/// [`StateSaveError`](Event::StateSaveError) instead of being swallowed. A file
/// that is already gone is not a failure.
async fn discard_unused_pair(
    fresh: bool,
    record: &Record,
    fd_path: &Path,
    tmp_path: &Path,
    tx: &Tx,
) {
    if !fresh || !record.progress().is_empty() {
        return;
    }
    for path in [tmp_path, fd_path] {
        match fs::remove_file(path).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                let _ = tx.send(Event::StateSaveError(StateError::Remove(e)));
            }
        }
    }
}

/// Report (once) that the background `.fd` writer is gone.
///
/// The run's own final flush still happens; what is lost is every intermediate
/// snapshot, so a crash between now and the end cannot be resumed from.
fn report_writer_stopped(tx: &Tx, reported: &mut bool) {
    if *reported {
        return;
    }
    *reported = true;
    let _ = tx.send(Event::StateSaveError(StateError::Save(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the .fd snapshot writer stopped; progress is no longer persisted between flushes",
    ))));
}

/// Persist snapshots until the sender is dropped. Reports save failures straight
/// to the public event channel.
async fn persist_worker(mut rx: mpsc::Receiver<Record>, fd_path: PathBuf, tx: Tx) {
    while let Some(record) = rx.recv().await {
        if let Err(e) = record.store(&fd_path).await {
            let _ = tx.send(Event::StateSaveError(e));
        }
    }
}

/// Forward one engine event as the matching public event.
///
/// The push-side error is already type-erased as `fast_down`'s `AnyError`, so it
/// is moved into [`TaskError`] as-is (via [`TaskError::from_boxed`]) instead of
/// being boxed a second time.
fn forward<PE>(tx: &Tx, event: fast_down::Event<PE, Box<dyn fast_down::AnyError>>)
where
    PE: std::error::Error + Send + Sync + 'static,
{
    let _ = match event {
        fast_down::Event::Pulling(id) => tx.send(Event::Pulling(id)),
        fast_down::Event::PullError(id, e) => tx.send(Event::PullError(id, TaskError::new(e))),
        fast_down::Event::PullTimeout(id) => tx.send(Event::PullTimeout(id)),
        fast_down::Event::Stalled(timeout) => tx.send(Event::Stalled(timeout)),
        fast_down::Event::PullProgress(id, range) => tx.send(Event::PullProgress(id, range)),
        fast_down::Event::Pushing(id, range) => tx.send(Event::Pushing(id, range)),
        fast_down::Event::PushError(id, range, e) => {
            tx.send(Event::PushError(id, range, TaskError::from_boxed(e)))
        }
        fast_down::Event::PushProgress(range) => tx.send(Event::PushProgress(range)),
        fast_down::Event::Flushing => tx.send(Event::Flushing),
        fast_down::Event::FlushError(e) => tx.send(Event::FlushError(TaskError::from_boxed(e))),
        fast_down::Event::Finished(id) => tx.send(Event::Finished(id)),
    };
}

/// A clean record at the caller's configuration, carrying `info`'s identity and
/// no progress.
///
/// The name layer is applied on top: it is what resolved `final_path`, so the
/// `.fd` this run persists must resolve the same output when it is read back,
/// instead of falling back to the caller's (possibly different, or unset) name.
fn fresh_over(
    record: &Record,
    origin_config: &PartialConfig,
    name: Option<&RecordedName>,
    info: &UrlInfo,
) -> Record {
    let mut fresh_partial = origin_config.clone();
    if let Some(name) = name {
        name.apply(&mut fresh_partial);
    }
    let mut fresh = Record::new(record.url.clone(), fresh_partial);
    fresh.refresh_identity(info);
    fresh
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    #![allow(clippy::single_range_in_vec_init)]

    use super::*;
    use crate::create_channel;

    /// The two timers must be polled before `recv`. With `recv` first, a single
    /// flood of engine events keeps `biased` on the first ready arm and starves
    /// both `Event::Progress` and the periodic `.fd` snapshot until the download
    /// ends — the opposite of what the config documents.
    ///
    /// Driven through `drive_session` directly (it is the loop under test), with
    /// the flood queued up front so the ordering, not the runtime's scheduling,
    /// decides which arm wins.
    ///
    /// The clock is paused and moved forward before the loop starts: the timer
    /// driver's cached "now" is then current, so a freshly created interval's
    /// first tick is due immediately. Auto-advance cannot rescue the old order
    /// here either, because the queued flood keeps the runtime busy.
    #[tokio::test(start_paused = true)]
    async fn a_flood_of_events_does_not_starve_the_progress_timer() {
        tokio::time::advance(Duration::from_secs(1)).await;

        let dir = std::env::temp_dir().join(format!("fd_runner_ticks_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");

        let (event_tx, event_rx) = crossfire::mpmc::unbounded_async();
        let res: Session = fast_down::DownloadResult::new_for_tests(
            event_rx,
            None,
            CancellationToken::new(),
            None,
        );
        // Queue the flood before the loop starts: the stream is non-empty (and
        // therefore always ready) for the whole run.
        for _ in 0..10_000 {
            let _ = event_tx.send(fast_down::Event::PushProgress(0..1));
        }
        drop(event_tx);

        let (tx, rx) = create_channel();
        let collector = tokio::spawn(async move {
            let mut frames = 0usize;
            while let Ok(event) = rx.recv().await {
                if matches!(event, Event::Progress(_)) {
                    frames += 1;
                }
            }
            frames
        });

        let config = PartialConfig {
            progress_emit_gap: Some(Duration::from_millis(50)),
            ..PartialConfig::default()
        }
        .build();
        let info = UrlInfo {
            size: 1,
            raw_name: "out.bin".to_string(),
            range_probe: fast_down::RangeProbe::Supported,
            fast_download: true,
            final_url: url::Url::parse("https://example.com/out.bin").unwrap(),
            file_id: fast_down::FileId::default(),
            content_type: None,
        };
        let record = Record::new(info.final_url.clone(), PartialConfig::default());

        let (record, aborted) = drive_session(
            record,
            &fd_path,
            &info,
            &config,
            res,
            &tx,
            &CancellationToken::new(),
        )
        .await;
        drop(tx);
        let frames = collector.await.unwrap();

        assert!(!aborted, "the session was not aborted");
        assert_eq!(
            record.downloaded(),
            1,
            "the loop must still consume the flooded events"
        );
        assert!(
            frames >= 2,
            "expected a periodic Progress before the terminal one, got {frames} \
             frame(s): the timer was starved by the ready event stream"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    fn download_url() -> url::Url {
        url::Url::parse("https://example.com/video.mp4").unwrap()
    }

    fn one_byte_info() -> UrlInfo {
        UrlInfo {
            size: 1,
            raw_name: "video.mp4".to_string(),
            range_probe: fast_down::RangeProbe::Supported,
            fast_download: true,
            final_url: download_url(),
            file_id: fast_down::FileId::new(Some("e"), None),
            content_type: None,
        }
    }

    /// A fresh fallback over an existing pair must keep the name that resolved
    /// `final_path`, or the next resolve reads the `.fd` and looks for a
    /// different output.
    #[tokio::test]
    async fn a_fresh_start_keeps_the_name_that_resolved_the_output() {
        let dir = std::env::temp_dir().join(format!("fd_runner_name_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");
        let final_path = dir.join("named.bin");

        let mut record = Record::new(
            download_url(),
            PartialConfig {
                filename: Some("named.bin".into()),
                ..PartialConfig::default()
            },
        );
        record.size = 1;
        record.etag = Some("e".into());
        let origin = PartialConfig {
            save_dir: Some(dir.clone()),
            ..PartialConfig::default()
        };
        let name = RecordedName {
            filename: Some("named.bin".into()),
            parse_filename: None,
        };
        let (tx, _rx) = create_channel();
        let target = resolve_target(
            record,
            &origin,
            Some(fd.clone()),
            &final_path,
            &one_byte_info(),
            Some(&name),
            false,
            &tx,
        )
        .await
        .expect("resolve a fresh start over the pinned pair");

        assert_eq!(
            target.record.config.filename.as_deref(),
            Some("named.bin"),
            "the in-memory record keeps the resolved name"
        );
        let stored = Record::load(&fd).await.expect("the starting .fd is stored");
        assert_eq!(
            stored.config.filename.as_deref(),
            Some("named.bin"),
            "a later resolve must still find the same output"
        );

        drop(target);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A pair this run created and never wrote to is removed; a removal failure
    /// is reported (a silent one leaves exactly the 0% pair this cleanup exists
    /// to prevent), while an already-missing file is not an error.
    #[tokio::test]
    async fn discarding_a_pair_reports_removal_failures() {
        let dir = std::env::temp_dir().join(format!("fd_runner_discard_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let tmp = dir.join("p.part");
        let fd = dir.join("p.fd");
        // `remove_file` on a directory fails on every platform.
        tokio::fs::create_dir(&tmp).await.unwrap();
        tokio::fs::create_dir(&fd).await.unwrap();
        let record = Record::new(download_url(), PartialConfig::default());

        let (tx, rx) = create_channel();
        discard_unused_pair(true, &record, &fd, &tmp, &tx).await;
        discard_unused_pair(
            true,
            &record,
            &dir.join("gone.fd"),
            &dir.join("gone.part"),
            &tx,
        )
        .await;
        drop(tx);

        let mut removal_errors = 0;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::StateSaveError(StateError::Remove(_))) {
                removal_errors += 1;
            }
        }
        assert_eq!(
            removal_errors, 2,
            "each path whose removal failed must be reported, and a missing one must not"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A dead snapshot writer closes the channel; the run must report it once
    /// rather than keep pretending progress is being persisted.
    #[tokio::test]
    async fn a_dead_snapshot_writer_is_reported_once() {
        let (tx, rx) = create_channel();
        let mut reported = false;
        report_writer_stopped(&tx, &mut reported);
        report_writer_stopped(&tx, &mut reported);
        drop(tx);

        let mut errors = 0;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::StateSaveError(_)) {
                errors += 1;
            }
        }
        assert_eq!(errors, 1, "one notice per run, not one per tick");
    }

    /// A `Ready` may be held for a long time before `start`. A `.part` truncated
    /// in between must be re-measured: the sink would otherwise extend it with
    /// zeros over the missing span and the run would still report completion.
    #[tokio::test]
    async fn reprobe_detects_a_part_that_changed_after_build() {
        let dir = std::env::temp_dir().join(format!("fd_runner_reprobe_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");
        let part = crate::utils::part_path(&fd);

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);

        tokio::fs::write(&part, vec![0u8; 64]).await.unwrap();
        assert!(
            reprobe_part(&record, Some(&fd)).await.is_none(),
            "an unchanged `.part` keeps the original resume decision"
        );

        tokio::fs::write(&part, vec![0u8; 16]).await.unwrap();
        assert!(
            matches!(
                reprobe_part(&record, Some(&fd)).await,
                Some(ResumeOutcome::Mismatch(StateError::Truncated {
                    actual_size: 16,
                    recorded_size: 64
                }))
            ),
            "a shrunken `.part` must be reported, not resumed over"
        );

        tokio::fs::remove_file(&part).await.unwrap();
        assert!(
            matches!(
                reprobe_part(&record, Some(&fd)).await,
                Some(ResumeOutcome::Fresh)
            ),
            "a removed `.part` has nothing left to continue"
        );

        assert!(
            reprobe_part(&record, None).await.is_none(),
            "a run with no `.fd` to resume has nothing to re-measure"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A `.part` truncated while the session was open must not be renamed as a
    /// completed download. The sink has already dropped its handle by the time
    /// `finalize` runs, so this last measurement is the only guard the API layer
    /// has (the pusher exposes no path for an inode check).
    #[tokio::test]
    async fn finalize_refuses_to_rename_a_truncated_part() {
        let dir = std::env::temp_dir().join(format!("fd_runner_finalize_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let final_path = dir.join("out.bin");
        let tmp_path = dir.join("out.bin.part");
        let fd_path = dir.join("out.bin.fd");
        tokio::fs::write(&tmp_path, vec![0u8; 16]).await.unwrap();

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 64;
        record.set_progress(vec![0..64]);

        let config = Config {
            overwrite: true,
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let reason = finalize(&config, &record, &final_path, &tmp_path, &fd_path, &tx).await;
        drop(tx);

        assert_eq!(
            reason,
            TerminationReason::Failed,
            "a short .part must not be reported as a completed download"
        );
        assert!(!final_path.exists(), "the short .part must not be renamed");
        assert!(
            tmp_path.exists(),
            "the bytes stay under the .part name for a later retry or inspection"
        );

        let mut truncated = None;
        while let Ok(event) = rx.recv().await {
            if let Event::ResumeError(StateError::Truncated {
                actual_size,
                recorded_size,
            }) = event
            {
                truncated = Some((actual_size, recorded_size));
            }
        }
        assert_eq!(
            truncated,
            Some((16, 64)),
            "the refusal must carry the same Truncated verdict a resume probe reports"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A `.part` that grew while the session was open must not be renamed
    /// either: the extra bytes are not part of the recorded download.
    #[tokio::test]
    async fn finalize_refuses_to_rename_a_grown_part() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_finalize_grown_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let final_path = dir.join("out.bin");
        let tmp_path = dir.join("out.bin.part");
        let fd_path = dir.join("out.bin.fd");
        tokio::fs::write(&tmp_path, vec![0u8; 80]).await.unwrap();

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 64;
        record.set_progress(vec![0..64]);

        let config = Config {
            overwrite: true,
            ..Config::default()
        };
        let (tx, rx) = create_channel();
        let reason = finalize(&config, &record, &final_path, &tmp_path, &fd_path, &tx).await;
        drop(tx);

        assert_eq!(
            reason,
            TerminationReason::Failed,
            "a grown .part must not be reported as a completed download"
        );
        assert!(!final_path.exists(), "the grown .part must not be renamed");

        let mut grew = None;
        while let Ok(event) = rx.recv().await {
            if let Event::ResumeError(StateError::PartGrew {
                actual_size,
                recorded_size,
            }) = event
            {
                grew = Some((actual_size, recorded_size));
            }
        }
        assert_eq!(
            grew,
            Some((80, 64)),
            "the refusal must name the extra bytes instead of claiming truncation"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Progress comes from the `.fd` alone. [`Ready::record`](crate::Ready::record)
    /// is public, so a caller can write ranges into it after `build`; those must
    /// not survive into the run, or the engine would skip bytes the `.part` never
    /// held — leaving zeros that `Record::is_complete` still reports as done.
    #[tokio::test]
    async fn progress_is_re_adopted_from_the_fd_not_the_callers_record() {
        let dir = std::env::temp_dir().join(format!("fd_runner_progress_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");

        let mut on_disk = Record::new(download_url(), PartialConfig::default());
        on_disk.size = 100;
        on_disk.etag = Some("e".into());
        on_disk.set_progress(vec![0..64]);
        on_disk.store(&fd).await.unwrap();

        let mut record = on_disk.clone();
        // The caller rewrites the plan between `build` and `start`.
        record.set_progress(vec![0..100]);

        assert!(
            adopt_recorded_progress(&mut record, Some(&fd))
                .await
                .is_none(),
            "an intact `.fd` keeps the resume decision"
        );
        assert_eq!(
            record.progress().to_vec(),
            vec![0..64],
            "the caller's progress must be replaced by what the `.fd` records"
        );

        // The `.fd` removed in between: nothing is recorded any more.
        tokio::fs::remove_file(&fd).await.unwrap();
        assert!(
            matches!(
                adopt_recorded_progress(&mut record, Some(&fd)).await,
                Some(ResumeOutcome::Fresh)
            ),
            "a removed `.fd` has nothing left to continue"
        );

        // An unreadable `.fd` is a mismatch, so the start policy decides.
        tokio::fs::write(&fd, b"not toml").await.unwrap();
        assert!(
            matches!(
                adopt_recorded_progress(&mut record, Some(&fd)).await,
                Some(ResumeOutcome::Mismatch(StateError::Decode(_)))
            ),
            "an undecodable `.fd` must be reported, not resumed over"
        );

        assert!(
            adopt_recorded_progress(&mut record, None).await.is_none(),
            "a run with no `.fd` to read has nothing to re-adopt"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn a_give_up_is_classified_by_whether_the_record_is_complete() {
        assert_eq!(
            give_up_reason(false, true),
            Some(TerminationReason::Incomplete),
            "an incomplete record is resumable"
        );
        assert_eq!(
            give_up_reason(true, true),
            Some(TerminationReason::Failed),
            "a complete record has nothing left to resume: the engine gave up"
        );
        assert_eq!(
            give_up_reason(false, false),
            Some(TerminationReason::Incomplete),
            "a session that ended without completing is resumable even without an engine abort"
        );
        assert_eq!(give_up_reason(true, false), None, "the run completed");
    }

    /// The engine can end a session without the caller cancelling (a permanent
    /// push or flush error, or the zero-progress bound). `drive_session` must
    /// report that as `engine_aborted`, which is what turns a complete record
    /// into `Failed` instead of a success.
    #[tokio::test]
    async fn an_engine_side_give_up_is_reported_as_aborted() {
        let dir = std::env::temp_dir().join(format!("fd_runner_giveup_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");

        let (event_tx, event_rx) = crossfire::mpmc::unbounded_async();
        drop(event_tx);
        let session_token = CancellationToken::new();
        session_token.cancel();
        let res: Session =
            fast_down::DownloadResult::new_for_tests(event_rx, None, session_token, None);

        let (tx, _rx) = create_channel();
        let config = PartialConfig::default().build();
        let info = one_byte_info();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = info.size;
        record.etag = Some("e".into());
        record.set_progress(vec![0..info.size]);

        let (record, engine_aborted) = drive_session(
            record,
            &fd_path,
            &info,
            &config,
            res,
            &tx,
            &CancellationToken::new(),
        )
        .await;

        assert!(
            engine_aborted,
            "an engine-side give-up is not the caller's cancel"
        );
        assert!(record.is_complete(info.size));
        assert_eq!(
            give_up_reason(record.is_complete(info.size), engine_aborted),
            Some(TerminationReason::Failed),
            "a complete record whose engine gave up is Failed, not Incomplete"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A complete record ended by the push path (a permanent push error or the
    /// zero-progress push bound), not by the final flush, is still `Failed`:
    /// `give_up_reason` keys on the record being complete and the engine having
    /// given up, regardless of which engine phase gave up.
    #[tokio::test]
    async fn a_complete_record_after_a_push_give_up_is_failed() {
        let dir = std::env::temp_dir().join(format!("fd_runner_pushgiveup_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");

        let (event_tx, event_rx) = crossfire::mpmc::unbounded_async();
        // Model the engine's push give-up: report a permanent PushError and
        // cancel the session token while the caller's token stays live.
        let error: Box<dyn fast_down::AnyError> = Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "permanent push failure",
        ));
        let _ = event_tx.send(fast_down::Event::PushError(0, 0..1, error));
        drop(event_tx);
        let session_token = CancellationToken::new();
        session_token.cancel();
        let res: Session =
            fast_down::DownloadResult::new_for_tests(event_rx, None, session_token, None);

        let (tx, rx) = create_channel();
        let config = PartialConfig::default().build();
        let info = one_byte_info();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = info.size;
        record.etag = Some("e".into());
        record.set_progress(vec![0..info.size]);

        let (record, engine_aborted) = drive_session(
            record,
            &fd_path,
            &info,
            &config,
            res,
            &tx,
            &CancellationToken::new(),
        )
        .await;
        drop(tx);

        assert!(
            engine_aborted,
            "a push-path give-up is engine-side, not the caller's cancel"
        );
        assert!(record.is_complete(info.size));
        assert_eq!(
            give_up_reason(record.is_complete(info.size), engine_aborted),
            Some(TerminationReason::Failed),
            "a complete record whose engine gave up on the push path is Failed"
        );
        let mut saw_push_error = false;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::PushError(..)) {
                saw_push_error = true;
            }
        }
        assert!(
            saw_push_error,
            "the engine's PushError must be forwarded to the public channel"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
