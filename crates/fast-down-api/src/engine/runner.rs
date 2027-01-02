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
    shutdown::CtlShutdown,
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
    reqwest::Response,
    single::download_single,
};
use inherit_config::ConfigLayer;
use parking_lot::Mutex;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    fs,
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::MissedTickBehavior,
};

/// How often the `.fd` state is persisted while a run is in flight.
const PERSIST_GAP: Duration = Duration::from_secs(1);

/// The resolved decision for a single run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
            // The URL changed: the recorded progress belongs to a different
            // resource even if the size happens to match, so a forced resume
            // (which only accepts an identity change at the same size) must not
            // continue it. A `FileChanged` that was not force-safe (size or
            // recorded progress mismatch) is handled the same way: only a fresh
            // download or a refusal are sound.
            StateError::UrlChanged { .. } | StateError::FileChanged { .. } => {
                match policy.size_changed {
                    Recovery::Fresh => Fate::Fresh,
                    Recovery::Fail => Fate::Fail,
                }
            }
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

/// Live control for a run: owns the run's spawned tasks and a handle to resize
/// the worker pool while the download is in flight.
///
/// One `Ctx` controls one run at a time: starting a second run with the same
/// handle replaces the first run's session for the control methods, and the
/// first run clears only the session it attached.
///
/// Cancellation is ownership-based: [`cancel`](Self::cancel) claims the private
/// shutdown flag and drops the `JoinSet` holding the run's spawned future,
/// aborting it directly. Cancellation is permanent: once cancelled this handle
/// cannot start a later run, only observe the cancellation. Start each run from
/// a fresh [`Ctx::new`] instead of reusing a cancelled handle.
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
    shutdown: CtlShutdown,
    slot: Arc<Mutex<Slot>>,
}

#[derive(Debug, Default)]
struct Slot {
    session: Option<Session>,
    /// The spawned run future(s). Dropping this `JoinSet` aborts them directly.
    runs: JoinSet<TerminationReason>,
    /// An explicit minimum chunk size requested before the session existed;
    /// `None` means the run's configured value is used.
    pending_min: Option<u64>,
    /// A pool size requested before the session existed.
    pending_threads: Option<usize>,
    /// Bumped on every attach, so a finishing run only clears its own session.
    generation: u64,
}

impl Ctx {
    /// Create a control handle with a fresh shutdown flag and task scope.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shutdown: CtlShutdown::new(),
            slot: Arc::new(Mutex::new(Slot::default())),
        }
    }

    /// The private shutdown signal for this handle's scope.
    #[must_use]
    pub(crate) const fn shutdown(&self) -> &CtlShutdown {
        &self.shutdown
    }

    /// Whether this handle has been cancelled.
    #[must_use]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.shutdown.is_triggered()
    }

    /// Cancel the run. A run that has not recorded any byte yet drops the empty
    /// `.part`/`.fd` pair it created; otherwise both files stay on disk for a
    /// later resume. The cancellation is permanent: this handle cannot start a
    /// later run, only observe the cancellation.
    ///
    /// The run is cancelled cooperatively: the private shutdown flag is
    /// triggered and the run drains its engine, persists the final `.fd` and
    /// emits its terminal event. Dropping the [`RunHandle`] instead aborts the
    /// spawned run future directly through the task scope.
    pub fn cancel(&self) {
        self.shutdown.trigger();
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
/// It owns the run's task scope and session slot through its [`Ctx`], so
/// [`set_threads`](Self::set_threads) and [`abort`](Self::abort) delegate to it.
/// Await it (it is a [`Future`](std::future::Future)) to get the
/// [`TerminationReason`]; the run also reports on the event channel and ends with
/// exactly one [`Event::Terminated`] (unless the run is aborted or panics, in
/// which case the channel closes without one and this handle resolves to
/// `Failed`).
///
/// Dropping the handle **aborts** the run: the `JoinSet` it shares with `Ctx`
/// is dropped, aborting the spawned future directly. Call [`abort`](Self::abort)
/// (or cancel the `Ctx`) to stop it explicitly while keeping the handle alive.
#[derive(Debug)]
pub struct RunHandle {
    join: JoinHandle<TerminationReason>,
    ctx: Ctx,
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        // `join` is a detached `JoinHandle`, not the `JoinSet` entry: abort it
        // and the task scope directly, and trigger the private shutdown flag so
        // the engine's blocking sides wind down promptly.
        self.join.abort();
        self.ctx.shutdown.trigger();
        self.ctx.slot.lock().runs.abort_all();
    }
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
/// it when the run ends disconnects the receiver. `ctx` owns the run's `JoinSet`
/// and live worker-pool control, shared with the returned handle. Requires an
/// active tokio runtime; panics otherwise.
pub fn run(prepared: PreparedRun, policy: impl Into<StartPolicy>, tx: Tx, ctx: &Ctx) -> RunHandle {
    let policy = policy.into();
    let join = {
        let ctx = ctx.clone();
        let ctx_for_task = ctx.clone();
        let (result_tx, mut result_rx) = mpsc::channel::<TerminationReason>(1);
        {
            let mut runs = ctx.slot.lock();
            runs.runs.spawn(async move {
                let reason = drive(prepared, policy, &tx, &ctx_for_task).await;
                let _ = tx.send(Event::Terminated(reason));
                let _ = result_tx.send(reason).await;
                reason
            });
        }
        // `JoinSet` owns the run future; this helper future resolves to its
        // `TerminationReason` for `RunHandle`'s `Future` impl and is aborted on
        // `RunHandle::drop`.
        tokio::spawn(async move { result_rx.recv().await.unwrap_or(TerminationReason::Failed) })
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
    /// The URL the caller asked to resolve, kept apart from `record.url` (which
    /// can still hold the recorded URL on a `UrlChanged` mismatch): a fresh
    /// fallback persists this URL and the pipeline scopes credentials to it.
    pub(crate) requested_url: url::Url,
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
    /// Header names the prefetch already reported as invalid, so the pipeline
    /// does not emit a duplicate `InvalidHeader` event.
    pub(crate) prefetch_invalid: Vec<String>,
}

#[allow(clippy::too_many_lines)]
async fn drive(
    prepared: PreparedRun,
    policy: StartPolicy,
    tx: &Tx,
    ctx: &Ctx,
) -> TerminationReason {
    let PreparedRun {
        mut record,
        requested_url,
        origin_config,
        fd_path,
        final_path,
        info,
        resp,
        outcome,
        name,
        cookie_store,
        prefetch_invalid,
    } = prepared;
    let shutdown = &ctx.shutdown;

    // A cancel that arrived before the run was spawned must win over the start
    // policy: report Cancelled, not a policy failure.
    if shutdown.is_triggered() {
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
        match redecide_start(
            policy,
            &mut record,
            fd_path.as_deref(),
            &final_path,
            &info,
            tx,
        )
        .await
        {
            Ok(Some(redecided)) => resuming = redecided,
            Ok(None) => {}
            Err(reason) => return reason,
        }
    }

    // 1. Provision the `.fd`/`.part` pair and persist the starting state.
    // A cancel that arrived while the policy was being resolved must not create
    // a pair it will immediately abandon.
    if shutdown.is_triggered() {
        return TerminationReason::Cancelled;
    }
    let Target {
        mut record,
        fd_path,
        tmp_path,
        _claim,
        mut created,
    } = match resolve_target(
        record,
        &requested_url,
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

    // Re-check the `.part` after `record.store` and before the sink opens it.
    // The sink (`MmapFilePusher` / `StdFilePusher`) extends the `.part` to the
    // remote size when it opens it, so a truncation that landed between
    // `redecide_start` and `record.store` would otherwise be zero-filled over
    // the missing span and still report completion.
    if let Err(reason) = revalidate_part_after_store(
        policy,
        &mut record,
        &requested_url,
        &origin_config,
        name.as_ref(),
        &info,
        &fd_path,
        &tmp_path,
        &final_path,
        &mut resuming,
        &mut created,
        tx,
    )
    .await
    {
        discard_unused_pair(created, &record, &fd_path, &tmp_path, tx).await;
        return reason;
    }

    // 2. Announce a resumed run.
    announce_resumed(resuming, &fd_path, &record, &info, tx);

    // 3. Build the run config and the pull/push pipeline.
    let config = record.config.clone().build();
    // A fresh fallback above can rebuild the record from `origin_config` and
    // change `cookie_store` after the probe's store was chosen; reconcile the
    // store with the final configuration so Event::Start and the `.fd` agree
    // with the client that actually runs (disabled means no cookie is sent).
    let cookie_store =
        crate::state::reconcile_cookie_store(cookie_store, config.cookie_store, &resp);
    let (puller, pusher) = match build_pipeline(
        &config,
        &info,
        &requested_url,
        &tmp_path,
        tx,
        shutdown,
        cookie_store,
        &prefetch_invalid,
    )
    .await
    {
        // `None` means the run was cancelled mid-build; a cancel must report
        // as such, not as a build failure. The pair this run just created holds
        // no bytes, so drop it rather than leave a 0% "resumable" task behind.
        None => {
            discard_unused_pair(created, &record, &fd_path, &tmp_path, tx).await;
            return TerminationReason::Cancelled;
        }
        Some(Err(event)) => {
            let _ = tx.send(event);
            // A pair this run just created and never wrote to would otherwise
            // stay on disk as a permanent 0-byte "resumable" task.
            discard_unused_pair(created, &record, &fd_path, &tmp_path, tx).await;
            return TerminationReason::Failed;
        }
        Some(Ok(built)) => built,
    };
    announce_start(&tmp_path, &fd_path, &record, tx);

    // 4. Drive the engine session to completion.
    let session = start_session(&config, &info, puller, Some(resp), pusher);
    let _attachment = ctx.attach(&session);
    let (record, session_end) =
        drive_session(record, &fd_path, &info, &config, session, tx, shutdown).await;

    let record_complete = session_completed(session_end, &record, &info);
    if let Some(reason) = session_ending(session_end, record_complete) {
        // A caller cancel that preempted the session, or an engine give-up,
        // leaves nothing to resume only when no byte was recorded; an empty
        // pair this run created is dropped instead of a permanent 0% task.
        discard_unused_pair(created, &record, &fd_path, &tmp_path, tx).await;
        return reason;
    }

    // 5. Rename the finished `.part` into place and drop the `.fd`.
    finalize(&config, &record, &final_path, &tmp_path, &fd_path, tx).await
}

/// How a session ended, distinguishing a caller cancellation that actually
/// preempted the engine from the engine ending on its own (including its own
/// give-up abort).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    /// The caller's shutdown fired while the session was still live and the
    /// loop aborted it.
    CallerCancelled,
    /// The session ended on its own; `aborted` says whether the engine aborted
    /// itself (a permanent flush/push error, a zero-progress bound, a stall).
    EngineEnded { aborted: bool },
}

/// Classify how a session ended into the terminal reason, or `None` when the
/// run completed normally and may be renamed.
///
/// A late caller cancel after the engine already ended must not turn an engine
/// give-up into `Cancelled`, and a cancel arriving after normal completion must
/// not skip the rename. Only [`SessionEnd::CallerCancelled`] reports
/// `Cancelled`; the caller's shutdown is deliberately not consulted here.
const fn session_ending(
    session_end: SessionEnd,
    record_complete: bool,
) -> Option<TerminationReason> {
    match session_end {
        SessionEnd::CallerCancelled => Some(TerminationReason::Cancelled),
        SessionEnd::EngineEnded { aborted } => give_up_reason(record_complete, aborted),
    }
}

/// Classify a session that ended without completing the file.
///
/// An incomplete record is resumable: [`TerminationReason::Incomplete`]. A
/// complete record means every byte was already recorded and the engine gave up
/// — on the final flush (a permanent flush error, or the zero-progress bound),
/// on a permanent push error or the zero-progress push bound, or because the
/// stall timer fired after the record was complete — which is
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

/// Whether the record accounts for the whole remote resource at the end of
/// `session_end`.
///
/// For a known size this is [`record_is_complete`]. For an unknown-size
/// response (`info.size == 0`) there is no declared length to compare against:
/// a session that ended on its own read the response body to EOF, so it
/// completed regardless of how many ranges were recorded. Only an engine
/// give-up can leave a partially written unknown-size stream; that stays
/// resumable (`Incomplete`) when any progress was recorded and complete
/// (`Failed`, nothing to resume) when no byte was.
fn session_completed(session_end: SessionEnd, record: &Record, info: &UrlInfo) -> bool {
    match session_end {
        SessionEnd::EngineEnded { aborted: false } if info.size == 0 => true,
        _ => record_is_complete(record, info),
    }
}

/// Whether `record` accounts for the whole remote file.
///
/// [`UrlInfo::size`] is `0` when the remote did not declare a length *or* for a
/// genuinely empty file. [`Record::is_complete`] treats `0` as complete, so an
/// interrupted unknown-size download that already recorded bytes would
/// otherwise be misclassified as `Failed` (nothing left to resume) instead of
/// `Incomplete`. With unknown size, any recorded progress means the file is not
/// known to be complete; a zero-byte file records no progress at all.
fn record_is_complete(record: &Record, info: &UrlInfo) -> bool {
    if info.size == 0 {
        record.progress().is_empty()
    } else {
        record.is_complete(info.size)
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
    info: &UrlInfo,
    tx: &Tx,
) -> Result<Option<bool>, TerminationReason> {
    let adopted = adopt_recorded_progress(record, fd_path, info).await;
    let outcome = match adopted {
        // A same-size identity change can be forced through, but the `.part`
        // still has to hold the recorded bytes: truncation is never force-safe,
        // so re-measure the part before the policy can choose `Resume`.
        Some(outcome)
            if matches!(
                outcome,
                ResumeOutcome::Mismatch(StateError::FileChanged { .. })
            ) =>
        {
            Some(reprobe_part(record, fd_path).await.unwrap_or(outcome))
        }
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

/// Replace `record`'s state with the complete state the `.fd` on disk records,
/// then re-validate it against the current URL and remote info.
///
/// The `.fd` is the only authority for progress and identity: [`Ready::record`]
/// is public and `build` hands it to the caller before `start`, so progress,
/// elapsed time, size or identity edited in between would mix two different
/// states (for example fresh progress with an old elapsed clock). Re-reading
/// the file closes that gap instead of trusting the in-memory copy, which
/// normally holds the very same values.
///
/// Returns the verdict when the `.fd` can no longer be trusted:
/// [`ResumeOutcome::Fresh`] when it is gone (nothing is recorded any more, so
/// the pair starts over), or a [`ResumeOutcome::Mismatch`] when it exists but
/// cannot be decoded or no longer describes the requested URL / remote info.
async fn adopt_recorded_progress(
    record: &mut Record,
    fd_path: Option<&Path>,
    info: &UrlInfo,
) -> Option<ResumeOutcome> {
    let fd_path = fd_path?;
    match Record::load(fd_path).await {
        Ok(on_disk) => {
            // Synchronize the full state from disk so every field describes the
            // same persisted run. `url` stays the requested URL (compared below)
            // and configuration keeps the already-merged caller/record layer.
            record
                .config
                .downloaded_chunk
                .clone_from(&on_disk.config.downloaded_chunk);
            record.elapsed = on_disk.elapsed;
            record.size = on_disk.size;
            record.etag.clone_from(&on_disk.etag);
            record.last_modified.clone_from(&on_disk.last_modified);
            if let Err(e) = on_disk.validate_url(&record.url) {
                return Some(ResumeOutcome::Mismatch(e));
            }
            if let Err(e) = on_disk.validate(info) {
                return Some(ResumeOutcome::Mismatch(e));
            }
            None
        }
        Err(StateError::NotFound(_)) => Some(ResumeOutcome::Fresh),
        Err(e) => Some(ResumeOutcome::Mismatch(e)),
    }
}

/// Re-measure the `.part` after the `.fd` was written and before the sink opens
/// it, and only then persist a forced identity refresh.
///
/// [`redecide_start`] runs before [`resolve_target`] claims the pair and stores
/// the starting `.fd`, and `record.store` is asynchronous; a `.part` truncated
/// during that window would let the sink extend it with zeros over the missing
/// span. Re-applying `policy` here catches that change before the sink exists.
/// Deferring [`Record::refresh_identity`] until the part passed this check also
/// keeps a refused run from rewriting the recorded identity on disk.
///
/// This narrows the window rather than closing it: the sink still opens the
/// `.part` after this check, and a truncation landing between the check and
/// that open is still zero-filled by the sink's extension. A later session
/// cannot see it either because the zero-filled file has the full length.
///
/// Returns `Ok(())` when the run may continue with `resuming`/`record`/`created`
/// as updated; `Err` means the run must stop (the refusal was already reported).
#[allow(clippy::too_many_arguments)]
async fn revalidate_part_after_store(
    policy: StartPolicy,
    record: &mut Record,
    requested_url: &url::Url,
    origin_config: &PartialConfig,
    name: Option<&RecordedName>,
    info: &UrlInfo,
    fd_path: &Path,
    tmp_path: &Path,
    final_path: &Path,
    resuming: &mut bool,
    created: &mut CreatedFiles,
    tx: &Tx,
) -> Result<(), TerminationReason> {
    if !*resuming {
        return Ok(());
    }
    let Some(outcome) = reprobe_part(record, Some(fd_path)).await else {
        // The part is still ready. Refresh the recorded identity to what this
        // prefetch saw, even when the old record validated: a recorded `.fd`
        // may lack an `ETag`/`Last-Modified` the new response carries, and
        // `FileId::matches` treats a header present on only one side as a match.
        // Adopting it here is what lets a later run use the stronger validator.
        // Persist the refreshed identity only now, after the check, so a run
        // rejected below leaves the old `.fd` identity in place; skip the disk
        // write when nothing changed.
        let previous_size = record.size;
        let previous_etag = record.etag.clone();
        let previous_last_modified = record.last_modified.clone();
        record.refresh_identity(info);
        let changed = record.size != previous_size
            || record.etag != previous_etag
            || record.last_modified != previous_last_modified;
        if changed && let Err(e) = record.store(fd_path).await {
            let _ = tx.send(Event::StateSaveError(e));
            return Err(TerminationReason::Failed);
        }
        return Ok(());
    };
    match decide(policy, &outcome) {
        Fate::Resume => Ok(()),
        Fate::Fail => {
            report_refusal(outcome, Some(fd_path.to_path_buf()), final_path, tx);
            Err(TerminationReason::Failed)
        }
        Fate::Fresh => {
            *resuming = false;
            *record = fresh_over(requested_url, origin_config, name, info);
            // If the `.part` disappeared in the window, recreate it before
            // `build_pipeline` opens it, and remember that this run owns it.
            let part_exists = match fs::metadata(tmp_path).await {
                Ok(meta) => meta.is_file(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(_) => true,
            };
            if !part_exists {
                match open_create_new().open(tmp_path).await {
                    Ok(_) => created.part = true,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        let _ = tx.send(Event::BuildPusherError(e));
                        return Err(TerminationReason::Failed);
                    }
                }
            }
            record.simplify_from(&PartialConfig::default());
            if let Err(e) = record.store(fd_path).await {
                let _ = tx.send(Event::StateSaveError(e));
                return Err(TerminationReason::Failed);
            }
            Ok(())
        }
    }
}

/// The `.fd`/`.part` files this run created (as opposed to files that already
/// existed at a pinned location). Cleanup must remove only these, never user
/// data that was already on disk before the run.
#[derive(Debug, Clone, Copy, Default)]
struct CreatedFiles {
    part: bool,
    fd: bool,
}

/// The `.fd`/`.part` pair a run will use, plus the record to persist.
struct Target {
    record: Record,
    fd_path: PathBuf,
    tmp_path: PathBuf,
    /// Published for the whole run: dropping it releases the pair for the next
    /// run (or process).
    _claim: Claim,
    /// Which files this run created, so a failed start may discard only those.
    created: CreatedFiles,
}

/// Provision the output directory and the `.fd`/`.part` pair and persist the
/// starting `.fd`. Reports failures as the matching [`Event`] and returns
/// [`TerminationReason::Failed`].
#[allow(clippy::too_many_arguments)]
async fn resolve_target(
    mut record: Record,
    requested_url: &url::Url,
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
    let (claim, fd_path, tmp_path, created) = if resuming {
        // A resumable/mismatched state always carries its location.
        let Some(fd_path) = fd_path else {
            let _ = tx.send(Event::ResumeError(StateError::NotResumable));
            return Err(TerminationReason::Failed);
        };
        let tmp = crate::utils::part_path(&fd_path);
        let claim = claim_or_report(&fd_path, tx)?;
        // The identity refresh for a forced resume is deliberately *not*
        // persisted here: `revalidate_part_after_store` re-measures the `.part`
        // first and only then refreshes the stored identity, so a rejected run
        // never rewrites the `.fd`.
        (claim, fd_path, tmp, CreatedFiles::default())
    } else if let Some(fd_path) = fd_path {
        // Fresh over an existing pair: reuse the location and the `.part`, but
        // start from byte zero. This is how a pinned `.fd` (from `State::at_path`)
        // is reused even when its `.part` is missing.
        let claim = claim_or_report(&fd_path, tx)?;
        let tmp = crate::utils::part_path(&fd_path);
        // A pinned location is only where the state would live, not necessarily
        // an existing pair. Creating the `.part` exclusively answers "is this
        // pair new?" in one call instead of stat-then-open, so nothing can add a
        // file in between. The `.fd` half is checked separately (only a missing
        // `.fd` is ours to clean up; an existing one, even if overwritten with
        // the fresh state, belongs to the user and must survive a discard).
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
        // Only `NotFound` proves the `.fd` was absent; an existing file or an
        // unreadable/unknown stat must never be marked for deletion.
        let fd_is_new = matches!(
            fs::metadata(&fd_path).await,
            Err(e) if e.kind() == io::ErrorKind::NotFound
        );
        let created = CreatedFiles {
            part: part_is_new,
            fd: fd_is_new,
        };
        record = fresh_over(requested_url, origin_config, name, info);
        (claim, fd_path, tmp, created)
    } else {
        let (claim, fd_path, tmp_path) = paths::claim_pair(final_path, tx).await?;
        (
            claim,
            fd_path,
            tmp_path,
            CreatedFiles {
                part: true,
                fd: true,
            },
        )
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
        discard_unused_pair(created, &record, &fd_path, &tmp_path, tx).await;
        let _ = tx.send(Event::StateSaveError(e));
        return Err(TerminationReason::Failed);
    }

    Ok(Target {
        record,
        fd_path,
        tmp_path,
        _claim: claim,
        created,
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
/// plus how the session ended ([`SessionEnd`]): only a caller cancellation that
/// actually preempted the session is reported as `CallerCancelled`, while an
/// engine-side give-up or a late cancel after the engine already ended is
/// reported as `EngineEnded`.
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
    shutdown: &CtlShutdown,
) -> (Record, SessionEnd) {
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
    // Set only when the caller's shutdown actually fires while the session is
    // live and this loop aborts it. A cancel that arrives after the engine
    // already aborted itself, or after the session ended naturally, must not
    // rewrite the outcome.
    let mut caller_cancelled = false;

    loop {
        tokio::select! {
            biased;
            // Cancel once, then let the loop fall through to draining
            // `res.recv()`. The guard is what makes this terminate: once fired,
            // `shutdown.notified()` is ready forever, and under `biased` an
            // unguarded arm would win every poll and never reach `recv`.
            () = shutdown.notified(), if !res.is_aborted() => {
                caller_cancelled = true;
                res.abort();
            },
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

    // Capture how the session ended before the final store: a cancel arriving
    // during the store (or later, before `finalize`) is a late cancel, not a
    // preemption of a session that already ended.
    let session_end = if caller_cancelled {
        SessionEnd::CallerCancelled
    } else {
        SessionEnd::EngineEnded {
            aborted: res.is_aborted(),
        }
    };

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

    (record, session_end)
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

/// Drop the files this run created when the record holds no progress.
///
/// Both conditions matter: `created` names only the `.part`/`.fd` this run
/// actually created (so a resumed pair, or a pinned location whose files were
/// already on disk, is left untouched), while the progress check keeps a
/// cancelled mid-download pair, whose recorded bytes are still worth resuming.
/// The removal lives here rather than in a standalone helper so there is no
/// unchecked way to delete a pair.
///
/// A removal that fails leaves exactly the 0% "resumable" pair this cleanup
/// exists to prevent, so it is reported as
/// [`StateSaveError`](Event::StateSaveError) instead of being swallowed. A file
/// that is already gone is not a failure.
async fn discard_unused_pair(
    created: CreatedFiles,
    record: &Record,
    fd_path: &Path,
    tmp_path: &Path,
    tx: &Tx,
) {
    if !record.progress().is_empty() {
        return;
    }
    for (was_created, path) in [(created.part, tmp_path), (created.fd, fd_path)] {
        if !was_created {
            continue;
        }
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
///
/// The persisted URL is `requested_url` (the URL this run resolved), never the
/// stale `record.url`: on a `UrlChanged` mismatch `record.url` intentionally
/// keeps the *recorded* URL for inspection, while the fresh `.fd` must name the
/// resource that was actually requested.
fn fresh_over(
    requested_url: &url::Url,
    origin_config: &PartialConfig,
    name: Option<&RecordedName>,
    info: &UrlInfo,
) -> Record {
    let mut fresh_partial = origin_config.clone();
    if let Some(name) = name {
        name.apply(&mut fresh_partial);
    }
    let mut fresh = Record::new(requested_url.clone(), fresh_partial);
    fresh.refresh_identity(info);
    fresh
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    #![allow(clippy::single_range_in_vec_init)]

    use super::*;
    use crate::{StartMode, create_channel};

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
            fast_down::ShutdownFlag::new(),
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

        let (record, session_end) = drive_session(
            record,
            &fd_path,
            &info,
            &config,
            res,
            &tx,
            &CtlShutdown::new(),
        )
        .await;
        drop(tx);
        let frames = collector.await.unwrap();

        assert_eq!(
            session_end,
            SessionEnd::EngineEnded { aborted: false },
            "the session was not aborted"
        );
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
            &download_url(),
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
        let both = CreatedFiles {
            part: true,
            fd: true,
        };
        discard_unused_pair(both, &record, &fd, &tmp, &tx).await;
        discard_unused_pair(
            both,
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
        let mut info = one_byte_info();
        info.size = 100;

        assert!(
            adopt_recorded_progress(&mut record, Some(&fd), &info)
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
                adopt_recorded_progress(&mut record, Some(&fd), &info).await,
                Some(ResumeOutcome::Fresh)
            ),
            "a removed `.fd` has nothing left to continue"
        );

        // An unreadable `.fd` is a mismatch, so the start policy decides.
        tokio::fs::write(&fd, b"not toml").await.unwrap();
        assert!(
            matches!(
                adopt_recorded_progress(&mut record, Some(&fd), &info).await,
                Some(ResumeOutcome::Mismatch(StateError::Decode(_)))
            ),
            "an undecodable `.fd` must be reported, not resumed over"
        );

        assert!(
            adopt_recorded_progress(&mut record, None, &info)
                .await
                .is_none(),
            "a run with no `.fd` to read has nothing to re-adopt"
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A remote of size 0 may be an empty file or an unknown-size response. Once
    /// progress was recorded it cannot be complete, so an engine give-up must
    /// stay `Incomplete` (resumable) instead of being misread as `Failed`.
    #[test]
    fn an_unknown_size_record_with_progress_is_not_complete() {
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.set_progress(vec![0..64]);
        let mut info = one_byte_info();
        info.size = 0;
        assert!(
            !record_is_complete(&record, &info),
            "recorded progress on an unknown-size remote is not a complete file"
        );
        let engine_give_up = SessionEnd::EngineEnded { aborted: true };
        assert_eq!(
            session_ending(
                engine_give_up,
                session_completed(engine_give_up, &record, &info),
            ),
            Some(TerminationReason::Incomplete),
            "an interrupted unknown-size download with progress is resumable"
        );
        let natural_end = SessionEnd::EngineEnded { aborted: false };
        assert_eq!(
            session_ending(natural_end, session_completed(natural_end, &record, &info)),
            None,
            "a naturally ended unknown-size download with progress is complete and must finalize"
        );
        let empty = Record::new(download_url(), PartialConfig::default());
        assert!(
            record_is_complete(&empty, &info),
            "a genuinely empty file records no progress and is complete"
        );
        assert_eq!(
            session_ending(
                engine_give_up,
                session_completed(engine_give_up, &empty, &info),
            ),
            Some(TerminationReason::Failed),
            "an engine give-up with no recorded progress has nothing left to resume"
        );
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
        let res: Session = fast_down::DownloadResult::new_for_tests(
            event_rx,
            None,
            fast_down::ShutdownFlag::new(),
            None,
        );
        res.abort();

        let (tx, _rx) = create_channel();
        let config = PartialConfig::default().build();
        let info = one_byte_info();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = info.size;
        record.etag = Some("e".into());
        record.set_progress(vec![0..info.size]);

        let (record, session_end) = drive_session(
            record,
            &fd_path,
            &info,
            &config,
            res,
            &tx,
            &CtlShutdown::new(),
        )
        .await;

        assert_eq!(
            session_end,
            SessionEnd::EngineEnded { aborted: true },
            "an engine-side give-up is not the caller's cancel"
        );
        assert!(record.is_complete(info.size));
        assert_eq!(
            session_ending(session_end, record.is_complete(info.size)),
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
        // trigger the session shutdown while the caller's stays live.
        let error: Box<dyn fast_down::AnyError> = Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "permanent push failure",
        ));
        let _ = event_tx.send(fast_down::Event::PushError(0, 0..1, error));
        drop(event_tx);
        let res: Session = fast_down::DownloadResult::new_for_tests(
            event_rx,
            None,
            fast_down::ShutdownFlag::new(),
            None,
        );
        res.abort();

        let (tx, rx) = create_channel();
        let config = PartialConfig::default().build();
        let info = one_byte_info();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = info.size;
        record.etag = Some("e".into());
        record.set_progress(vec![0..info.size]);

        let (record, session_end) = drive_session(
            record,
            &fd_path,
            &info,
            &config,
            res,
            &tx,
            &CtlShutdown::new(),
        )
        .await;
        drop(tx);

        assert_eq!(
            session_end,
            SessionEnd::EngineEnded { aborted: true },
            "a push-path give-up is engine-side, not the caller's cancel"
        );
        assert!(record.is_complete(info.size));
        assert_eq!(
            session_ending(session_end, record.is_complete(info.size)),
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

    /// A caller cancel that fires while the session is still live preempts it
    /// and reports `Cancelled`.
    #[tokio::test]
    async fn a_caller_cancel_that_preempts_the_session_is_reported() {
        let dir = std::env::temp_dir().join(format!("fd_runner_cancel_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");

        let (event_tx, event_rx) = crossfire::mpmc::unbounded_async();
        drop(event_tx);
        let res: Session = fast_down::DownloadResult::new_for_tests(
            event_rx,
            None,
            fast_down::ShutdownFlag::new(),
            None,
        );
        let (tx, _rx) = create_channel();
        let config = PartialConfig::default().build();
        let info = one_byte_info();
        let record = Record::new(download_url(), PartialConfig::default());
        let caller_shutdown = CtlShutdown::new();
        caller_shutdown.trigger();

        let (record, session_end) =
            drive_session(record, &fd_path, &info, &config, res, &tx, &caller_shutdown).await;

        assert_eq!(session_end, SessionEnd::CallerCancelled);
        assert_eq!(
            session_ending(session_end, record.is_complete(info.size)),
            Some(TerminationReason::Cancelled)
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A caller cancel arriving after the engine already aborted itself must
    /// not overwrite the engine's `Failed`/`Incomplete` classification.
    #[tokio::test]
    async fn a_late_cancel_does_not_override_an_engine_give_up() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_late_giveup_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");

        let (event_tx, event_rx) = crossfire::mpmc::unbounded_async();
        drop(event_tx);
        let res: Session = fast_down::DownloadResult::new_for_tests(
            event_rx,
            None,
            fast_down::ShutdownFlag::new(),
            None,
        );
        res.abort();
        let (tx, _rx) = create_channel();
        let config = PartialConfig::default().build();
        let info = one_byte_info();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = info.size;
        record.etag = Some("e".into());
        record.set_progress(vec![0..info.size]);
        let caller_shutdown = CtlShutdown::new();
        caller_shutdown.trigger();

        let (record, session_end) =
            drive_session(record, &fd_path, &info, &config, res, &tx, &caller_shutdown).await;

        assert_eq!(
            session_end,
            SessionEnd::EngineEnded { aborted: true },
            "the engine's own abort wins over the late caller cancel"
        );
        assert!(record.is_complete(info.size));
        assert_eq!(
            session_ending(session_end, true),
            Some(TerminationReason::Failed)
        );
        assert_eq!(
            session_ending(session_end, false),
            Some(TerminationReason::Incomplete)
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A cancel arriving after the session ended naturally must not skip the
    /// final rename or rewrite the result to `Cancelled`.
    #[tokio::test]
    async fn a_late_cancel_after_a_normal_session_still_finalizes() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_late_complete_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");
        let tmp_path = crate::utils::part_path(&fd_path);
        let final_path = dir.join("out.bin");
        tokio::fs::write(&tmp_path, [7u8]).await.unwrap();

        let (event_tx, event_rx) = crossfire::mpmc::unbounded_async();
        drop(event_tx);
        let res: Session = fast_down::DownloadResult::new_for_tests(
            event_rx,
            None,
            fast_down::ShutdownFlag::new(),
            None,
        );
        let (tx, rx) = create_channel();
        let config = Config {
            overwrite: true,
            ..PartialConfig::default().build()
        };
        let info = one_byte_info();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = info.size;
        record.etag = Some("e".into());
        record.set_progress(vec![0..info.size]);
        let caller_shutdown = CtlShutdown::new();

        let (record, session_end) =
            drive_session(record, &fd_path, &info, &config, res, &tx, &caller_shutdown).await;
        assert_eq!(session_end, SessionEnd::EngineEnded { aborted: false });
        // The caller cancels between the session ending and `finalize`.
        caller_shutdown.trigger();
        assert_eq!(
            session_ending(session_end, record.is_complete(info.size)),
            None,
            "a late cancel must leave the normal completion path intact"
        );
        let reason = finalize(&config, &record, &final_path, &tmp_path, &fd_path, &tx).await;
        drop(tx);

        assert_eq!(reason, TerminationReason::Completed);
        assert_eq!(tokio::fs::read(&final_path).await.unwrap(), [7u8]);
        let mut renamed = false;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::Renamed(_)) {
                renamed = true;
            }
        }
        assert!(renamed, "the completed file must still be renamed");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Cleanup removes only the halves this run created, never a file that was
    /// already on disk before it started.
    #[tokio::test]
    async fn discarding_only_removes_the_files_this_run_created() {
        let dir = std::env::temp_dir().join(format!("fd_runner_created_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (tx, _rx) = create_channel();
        let record = Record::new(download_url(), PartialConfig::default());

        // New part, existing fd: keep the fd.
        let part = dir.join("a.part");
        let fd = dir.join("a.fd");
        tokio::fs::write(&part, b"new").await.unwrap();
        tokio::fs::write(&fd, b"old").await.unwrap();
        discard_unused_pair(
            CreatedFiles {
                part: true,
                fd: false,
            },
            &record,
            &fd,
            &part,
            &tx,
        )
        .await;
        assert!(!part.exists(), "the newly created part is removed");
        assert!(fd.exists(), "the pre-existing fd must survive");

        // Existing part, new fd: keep the part.
        let part = dir.join("b.part");
        let fd = dir.join("b.fd");
        tokio::fs::write(&part, b"old").await.unwrap();
        tokio::fs::write(&fd, b"new").await.unwrap();
        discard_unused_pair(
            CreatedFiles {
                part: false,
                fd: true,
            },
            &record,
            &fd,
            &part,
            &tx,
        )
        .await;
        assert!(part.exists(), "the pre-existing part must survive");
        assert!(!fd.exists(), "the newly created fd is removed");

        // Neither created: nothing is removed.
        let part = dir.join("c.part");
        let fd = dir.join("c.fd");
        tokio::fs::write(&part, b"old").await.unwrap();
        tokio::fs::write(&fd, b"old").await.unwrap();
        discard_unused_pair(CreatedFiles::default(), &record, &fd, &part, &tx).await;
        assert!(
            part.exists() && fd.exists(),
            "no file was created by the run"
        );

        // Progress recorded: neither file is removed even if created.
        let part = dir.join("d.part");
        let fd = dir.join("d.fd");
        tokio::fs::write(&part, b"new").await.unwrap();
        tokio::fs::write(&fd, b"new").await.unwrap();
        let mut progress = record.clone();
        progress.set_progress(vec![0..1]);
        discard_unused_pair(
            CreatedFiles {
                part: true,
                fd: true,
            },
            &progress,
            &fd,
            &part,
            &tx,
        )
        .await;
        assert!(part.exists() && fd.exists(), "recorded progress is kept");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// `resolve_target` tracks the created halves separately for a pinned fresh
    /// start, so a cancellation before the first byte cleans up only what this
    /// run added.
    #[tokio::test]
    async fn a_pinned_fresh_start_tracks_each_created_half() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_pinned_halves_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (tx, _rx) = create_channel();
        let origin = PartialConfig {
            save_dir: Some(dir.clone()),
            ..PartialConfig::default()
        };
        let final_path = dir.join("out.bin");
        let info = one_byte_info();

        // Existing fd, missing part: only the part is created.
        let fd = dir.join("one.fd");
        tokio::fs::write(&fd, b"old state").await.unwrap();
        let part = crate::utils::part_path(&fd);
        let record = Record::new(download_url(), PartialConfig::default());
        let target = resolve_target(
            record.clone(),
            &download_url(),
            &origin,
            Some(fd.clone()),
            &final_path,
            &info,
            None,
            false,
            &tx,
        )
        .await
        .expect("fresh start over existing fd");
        assert_eq!(
            (target.created.part, target.created.fd),
            (true, false),
            "only the missing part is new"
        );
        let created = target.created;
        let stored = target.record.clone();
        let fd_path = target.fd_path.clone();
        let tmp_path = target.tmp_path.clone();
        drop(target);
        discard_unused_pair(created, &stored, &fd_path, &tmp_path, &tx).await;
        assert!(!part.exists(), "the created part is removed");
        assert!(fd.exists(), "the pre-existing fd is kept");

        // Missing fd, existing part: only the fd is created.
        let fd = dir.join("two.fd");
        let part = crate::utils::part_path(&fd);
        tokio::fs::write(&part, b"old part").await.unwrap();
        let target = resolve_target(
            record,
            &download_url(),
            &origin,
            Some(fd.clone()),
            &final_path,
            &info,
            None,
            false,
            &tx,
        )
        .await
        .expect("fresh start over existing part");
        assert_eq!(
            (target.created.part, target.created.fd),
            (false, true),
            "only the missing fd is new"
        );
        let created = target.created;
        let stored = target.record.clone();
        let fd_path = target.fd_path.clone();
        let tmp_path = target.tmp_path.clone();
        drop(target);
        discard_unused_pair(created, &stored, &fd_path, &tmp_path, &tx).await;
        assert!(part.exists(), "the pre-existing part is kept");
        assert!(!fd.exists(), "the created fd is removed");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// The second `.part` measurement after `record.store` catches a
    /// truncation that landed in the window before the sink opens it.
    #[tokio::test]
    async fn revalidation_after_store_refuses_a_truncated_part() {
        let dir = std::env::temp_dir().join(format!("fd_runner_revalidate_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");
        let tmp_path = crate::utils::part_path(&fd_path);
        let final_path = dir.join("out.bin");
        tokio::fs::write(&tmp_path, vec![0u8; 16]).await.unwrap();

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);
        record.store(&fd_path).await.unwrap();

        let mut info = one_byte_info();
        info.size = 100;
        let (tx, rx) = create_channel();
        let mut resuming = true;
        let mut created = CreatedFiles::default();
        let result = revalidate_part_after_store(
            StartPolicy::forced(),
            &mut record,
            &download_url(),
            &PartialConfig::default(),
            None,
            &info,
            &fd_path,
            &tmp_path,
            &final_path,
            &mut resuming,
            &mut created,
            &tx,
        )
        .await;
        drop(tx);
        assert_eq!(result, Err(TerminationReason::Failed));
        assert!(resuming, "a refused run does not switch to fresh");
        let mut truncated = false;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::ResumeError(StateError::Truncated { .. })) {
                truncated = true;
            }
        }
        assert!(truncated, "the truncation must be reported");
        assert_eq!(
            tokio::fs::metadata(&tmp_path).await.unwrap().len(),
            16,
            "the truncated part is left untouched for the refusal"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Under `Auto`, a `.part` truncated in the window falls back to fresh and
    /// the fresh state is stored; a `.part` removed in the window is recreated
    /// and marked as created by this run.
    #[tokio::test]
    #[allow(clippy::assert_is_empty)]
    async fn revalidation_after_store_falls_back_to_fresh() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_revalidate_fresh_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd_path = dir.join("out.bin.fd");
        let tmp_path = crate::utils::part_path(&fd_path);
        let final_path = dir.join("out.bin");
        tokio::fs::write(&tmp_path, vec![0u8; 16]).await.unwrap();

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);
        record.store(&fd_path).await.unwrap();

        let mut info = one_byte_info();
        info.size = 100;
        let (tx, _rx) = create_channel();
        let mut resuming = true;
        let mut created = CreatedFiles::default();
        revalidate_part_after_store(
            StartPolicy::auto(),
            &mut record,
            &download_url(),
            &PartialConfig::default(),
            None,
            &info,
            &fd_path,
            &tmp_path,
            &final_path,
            &mut resuming,
            &mut created,
            &tx,
        )
        .await
        .expect("Auto falls back to fresh");
        assert!(!resuming);
        assert!(record.progress().is_empty());
        assert!(
            Record::load(&fd_path).await.unwrap().progress().is_empty(),
            "the fresh state replaces the recorded progress on disk"
        );
        assert_eq!(
            tokio::fs::metadata(&tmp_path).await.unwrap().len(),
            16,
            "the existing truncated part is reused, not deleted"
        );

        // Now remove the part and re-run the check: the fresh fallback must
        // recreate it and record that this run created it.
        tokio::fs::remove_file(&tmp_path).await.unwrap();
        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("e".into());
        record.set_progress(vec![0..64]);
        record.store(&fd_path).await.unwrap();
        let mut resuming = true;
        let mut created = CreatedFiles::default();
        revalidate_part_after_store(
            StartPolicy::auto(),
            &mut record,
            &download_url(),
            &PartialConfig::default(),
            None,
            &info,
            &fd_path,
            &tmp_path,
            &final_path,
            &mut resuming,
            &mut created,
            &tx,
        )
        .await
        .expect("Auto falls back to fresh over a missing part");
        assert!(!resuming);
        assert!(created.part, "the recreated part belongs to this run");
        assert!(!created.fd, "the .fd existed before this run");
        assert!(tmp_path.exists(), "the missing part is recreated");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// Adopting the `.fd` syncs the full persisted state, not just progress,
    /// and re-validates the current URL and remote identity.
    #[tokio::test]
    async fn adopting_syncs_full_state_and_detects_url_and_identity_changes() {
        let dir = std::env::temp_dir().join(format!("fd_runner_adopt_full_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");

        let mut on_disk = Record::new(download_url(), PartialConfig::default());
        on_disk.size = 100;
        on_disk.etag = Some("old".into());
        on_disk.last_modified = Some("lm".into());
        on_disk.elapsed = Duration::from_secs(7);
        on_disk.set_progress(vec![0..64]);
        on_disk.store(&fd).await.unwrap();

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 999;
        record.etag = Some("stale".into());
        record.last_modified = Some("stale".into());
        record.elapsed = Duration::from_secs(99);
        record.set_progress(vec![0..100]);
        let mut info = one_byte_info();
        info.size = 100;
        info.file_id = fast_down::FileId::new(Some("old"), Some("lm"));

        assert!(
            adopt_recorded_progress(&mut record, Some(&fd), &info)
                .await
                .is_none()
        );
        assert_eq!(record.progress().to_vec(), vec![0..64]);
        assert_eq!(record.elapsed, Duration::from_secs(7));
        assert_eq!(record.size, 100);
        assert_eq!(record.etag.as_deref(), Some("old"));
        assert_eq!(record.last_modified.as_deref(), Some("lm"));

        // A different requested URL is a mismatch, not a resume.
        let other = url::Url::parse("https://example.com/other.mp4").unwrap();
        record.set_url(&other);
        let outcome = adopt_recorded_progress(&mut record, Some(&fd), &info).await;
        match outcome {
            Some(ResumeOutcome::Mismatch(StateError::UrlChanged {
                recorded,
                requested,
            })) => {
                assert_eq!(recorded, download_url());
                assert_eq!(requested, other);
            }
            other => panic!("expected UrlChanged, got {other:?}"),
        }
        assert_eq!(
            record.progress().to_vec(),
            vec![0..64],
            "the disk state was synced before the URL mismatch was reported"
        );

        // Matching URL but changed remote identity is a FileChanged mismatch.
        record.set_url(&download_url());
        let mut changed = info.clone();
        changed.file_id = fast_down::FileId::new(Some("new"), None);
        let outcome = adopt_recorded_progress(&mut record, Some(&fd), &changed).await;
        assert!(
            matches!(
                outcome,
                Some(ResumeOutcome::Mismatch(StateError::FileChanged { .. }))
            ),
            "expected FileChanged, got {outcome:?}"
        );
        assert_eq!(
            record.etag.as_deref(),
            Some("old"),
            "the synced record keeps the disk identity, not the stale in-memory one"
        );

        // Policy mapping: a URL change follows `size_changed`, so a `Forced`
        // policy refuses it rather than resuming across two resources.
        let url_changed = ResumeOutcome::Mismatch(StateError::UrlChanged {
            recorded: download_url(),
            requested: other,
        });
        assert_eq!(
            decide(StartPolicy::forced(), &url_changed),
            Fate::Fail,
            "Forced must not resume across a URL change"
        );
        assert_eq!(decide(StartPolicy::auto(), &url_changed), Fate::Fresh);
        assert_eq!(decide(StartPolicy::resume(), &url_changed), Fate::Fail);

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A forced resume must re-measure the part before the refreshed identity is
    /// persisted: a `.part` truncated between planning and starting is refused
    /// and the `.fd` keeps its old identity.
    #[tokio::test]
    async fn a_forced_resume_does_not_rewrite_identity_over_a_truncated_part() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_forced_truncated_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");
        let part = crate::utils::part_path(&fd);
        let final_path = dir.join("out.bin");

        let mut on_disk = Record::new(download_url(), PartialConfig::default());
        on_disk.size = 100;
        on_disk.etag = Some("old".into());
        on_disk.last_modified = Some("old-lm".into());
        on_disk.set_progress(vec![0..64]);
        on_disk.store(&fd).await.unwrap();
        tokio::fs::write(&part, vec![0u8; 16]).await.unwrap();

        let mut record = on_disk.clone();
        let mut info = one_byte_info();
        info.size = 100;
        info.file_id = fast_down::FileId::new(Some("new"), Some("new-lm"));
        let (tx, rx) = create_channel();
        let outcome = redecide_start(
            StartPolicy::forced(),
            &mut record,
            Some(&fd),
            &final_path,
            &info,
            &tx,
        )
        .await
        .expect_err("a truncated part must be refused even after an identity change");
        drop(tx);
        assert_eq!(outcome, TerminationReason::Failed);
        let mut truncated = false;
        while let Ok(event) = rx.recv().await {
            if matches!(event, Event::ResumeError(StateError::Truncated { .. })) {
                truncated = true;
            }
        }
        assert!(truncated, "the truncation must be reported");
        let stored = Record::load(&fd).await.unwrap();
        assert_eq!(stored.etag.as_deref(), Some("old"));
        assert_eq!(stored.last_modified.as_deref(), Some("old-lm"));
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A forced resume refreshes the stored identity to the current remote, so
    /// an interrupted forced run leaves a pair that a later `Auto` run treats as
    /// resumable instead of detecting the old identity again.
    #[tokio::test]
    async fn a_forced_resume_refreshes_the_stored_identity() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_forced_identity_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");
        let part = crate::utils::part_path(&fd);
        let final_path = dir.join("out.bin");
        tokio::fs::write(&part, vec![0u8; 64]).await.unwrap();

        let mut record = Record::new(download_url(), PartialConfig::default());
        record.size = 100;
        record.etag = Some("old".into());
        record.last_modified = Some("old-lm".into());
        record.set_progress(vec![0..64]);

        let mut info = one_byte_info();
        info.size = 100;
        info.file_id = fast_down::FileId::new(Some("new"), Some("new-lm"));
        let origin = PartialConfig {
            save_dir: Some(dir.clone()),
            ..PartialConfig::default()
        };
        let (tx, _rx) = create_channel();
        let mut target = resolve_target(
            record,
            &download_url(),
            &origin,
            Some(fd.clone()),
            &final_path,
            &info,
            None,
            true,
            &tx,
        )
        .await
        .expect("resuming target resolves");
        let mut resuming = true;
        let mut created = CreatedFiles::default();
        revalidate_part_after_store(
            StartPolicy::forced(),
            &mut target.record,
            &download_url(),
            &origin,
            None,
            &info,
            &target.fd_path.clone(),
            &target.tmp_path.clone(),
            &final_path,
            &mut resuming,
            &mut created,
            &tx,
        )
        .await
        .expect("the ready part passes revalidation");
        assert_eq!(target.record.etag.as_deref(), Some("new"));
        assert_eq!(target.record.last_modified.as_deref(), Some("new-lm"));
        let stored = Record::load(&fd).await.unwrap();
        assert_eq!(stored.etag.as_deref(), Some("new"));
        assert_eq!(stored.last_modified.as_deref(), Some("new-lm"));
        assert_eq!(stored.size, 100);
        drop(target);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A `Resumable` `.fd` that lacks an `ETag`/`Last-Modified` the current
    /// response carries still validates (`FileId::matches` skips a header only
    /// one side has). A ready part must still learn and persist those
    /// validators so a later run checks the stronger identity.
    #[tokio::test]
    async fn a_ready_resume_learns_and_persists_validators_missing_from_the_fd() {
        let dir =
            std::env::temp_dir().join(format!("fd_runner_learn_validators_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let fd = dir.join("out.fd");
        let part = crate::utils::part_path(&fd);
        let final_path = dir.join("out.bin");
        tokio::fs::write(&part, vec![0u8; 64]).await.unwrap();

        let mut on_disk = Record::new(download_url(), PartialConfig::default());
        on_disk.size = 100;
        assert!(on_disk.etag.is_none() && on_disk.last_modified.is_none());
        on_disk.set_progress(vec![0..64]);
        on_disk.store(&fd).await.unwrap();

        let mut record = on_disk.clone();
        let mut info = one_byte_info();
        info.size = 100;
        info.file_id = fast_down::FileId::new(Some("learned-etag"), Some("learned-lm"));
        let origin = PartialConfig {
            save_dir: Some(dir.clone()),
            ..PartialConfig::default()
        };
        let (tx, _rx) = create_channel();
        let mut resuming = true;
        let mut created = CreatedFiles::default();
        revalidate_part_after_store(
            StartPolicy::auto(),
            &mut record,
            &download_url(),
            &origin,
            None,
            &info,
            &fd,
            &part,
            &final_path,
            &mut resuming,
            &mut created,
            &tx,
        )
        .await
        .expect("the ready part keeps resuming");
        assert!(resuming);
        assert_eq!(record.etag.as_deref(), Some("learned-etag"));
        assert_eq!(record.last_modified.as_deref(), Some("learned-lm"));
        let stored = Record::load(&fd).await.unwrap();
        assert_eq!(stored.size, 100);
        assert_eq!(stored.etag.as_deref(), Some("learned-etag"));
        assert_eq!(stored.last_modified.as_deref(), Some("learned-lm"));
        assert_eq!(stored.progress().to_vec(), vec![0..64]);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A forced resume interrupted before it finishes refreshes the `.fd`
    /// identity, so the next `Auto` run sees the pair as resumable and
    /// continues from the recorded progress instead of re-downloading.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::too_many_lines)]
    async fn an_interrupted_forced_resume_is_continued_by_auto() {
        use bytes::Bytes;
        use http_body_util::{BodyExt, combinators::BoxBody};
        use hyper::{
            Request, Response, StatusCode,
            body::Incoming,
            header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE},
            server::conn::http1,
            service::service_fn,
        };
        use hyper_util::rt::TokioIo;
        use std::convert::Infallible;
        use std::sync::Arc;

        type RespBody = BoxBody<Bytes, Infallible>;
        const TOTAL: usize = 128 * 1024;
        const PARTIAL: usize = 32 * 1024;
        const ETAG_V2: &str = "v2";
        const LM_V2: &str = "Wed, 21 Oct 2026 07:28:00 GMT";

        fn body_of(data: Vec<u8>) -> RespBody {
            const CHUNK: usize = 8 * 1024;
            let stream = futures::stream::unfold((0usize, data), |(pos, data)| async move {
                if pos >= data.len() {
                    return None;
                }
                // Slow enough that the cancel on `Start` lands before the
                // forced run can finish, while a full Auto run still completes
                // in a bounded time.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let end = (pos + CHUNK).min(data.len());
                Some((
                    Ok::<_, Infallible>(hyper::body::Frame::data(Bytes::copy_from_slice(
                        &data[pos..end],
                    ))),
                    (end, data),
                ))
            });
            BodyExt::boxed(http_body_util::StreamBody::new(stream))
        }

        let payload: Arc<Vec<u8>> = Arc::new(
            (0..TOTAL)
                .map(|i| u8::try_from(i % 251).expect("modulo fits in u8"))
                .collect(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = payload.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let payload = served.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let payload = payload.clone();
                        async move {
                            let total = payload.len();
                            let range = req
                                .headers()
                                .get(RANGE)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|v| v.strip_prefix("bytes="))
                                .and_then(|v| v.split_once('-'));
                            if let Some((start_s, end_s)) = range {
                                let start = start_s.parse::<usize>().unwrap_or(0);
                                let end = if end_s.is_empty() {
                                    total
                                } else {
                                    end_s.parse::<usize>().map_or(total, |e| (e + 1).min(total))
                                };
                                if start < end && start < total {
                                    let chunk = payload[start..end].to_vec();
                                    return Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::PARTIAL_CONTENT)
                                            .header(
                                                CONTENT_RANGE,
                                                format!("bytes {start}-{}/{total}", end - 1),
                                            )
                                            .header(ACCEPT_RANGES, "bytes")
                                            .header(CONTENT_LENGTH, chunk.len().to_string())
                                            .header(ETAG, ETAG_V2)
                                            .header(LAST_MODIFIED, LM_V2)
                                            .body(body_of(chunk))
                                            .unwrap(),
                                    );
                                }
                            }
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header(ACCEPT_RANGES, "bytes")
                                .header(CONTENT_LENGTH, total.to_string())
                                .header(ETAG, ETAG_V2)
                                .header(LAST_MODIFIED, LM_V2)
                                .body(body_of((*payload).clone()))
                                .unwrap())
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let dir =
            std::env::temp_dir().join(format!("fd_runner_forced_auto_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let url = url::Url::parse(&format!("http://{addr}/out.bin")).unwrap();
        let config = PartialConfig {
            save_dir: Some(dir.clone()),
            filename: Some("out.bin".into()),
            parse_filename: Some(false),
            overwrite: Some(true),
            threads: Some(2),
            proxy: Some(crate::fast_down::Proxy::No),
            retry_times: Some(1),
            retry_gap: Some(Duration::ZERO),
            ..PartialConfig::default()
        };
        let fd = dir.join("out.bin.fd");
        let part = crate::utils::part_path(&fd);
        tokio::fs::write(&part, &payload[..PARTIAL]).await.unwrap();
        let mut record = Record::new(url.clone(), PartialConfig::default());
        record.size = TOTAL as u64;
        record.etag = Some("v1".into());
        record.last_modified = Some("Tue, 01 Jan 2019 00:00:00 GMT".into());
        record.set_progress(vec![0..PARTIAL as u64]);
        record.store(&fd).await.unwrap();

        // First run: forced resume over the changed identity, interrupted right
        // after it starts.
        let (tx, rx) = create_channel();
        let ctx = Ctx::new();
        let ready = crate::State::new(url.clone(), config.clone())
            .build(&tx)
            .await
            .expect("build forced run");
        assert!(
            matches!(
                ready.outcome,
                ResumeOutcome::Mismatch(StateError::FileChanged { .. })
            ),
            "precondition: changed identity must be a mismatch, got {:?}",
            ready.outcome
        );
        let handle = ready.start(StartMode::Forced, tx, &ctx);
        loop {
            match rx.recv().await {
                Ok(Event::Start { .. }) => {
                    ctx.cancel();
                    break;
                }
                Ok(_) => {}
                Err(e) => panic!("the forced run ended before it started: {e:?}"),
            }
        }
        while rx.recv().await.is_ok() {}
        assert_eq!(handle.await, TerminationReason::Cancelled);
        let stored = Record::load(&fd).await.expect("the .fd survives");
        assert_eq!(
            stored.etag.as_deref(),
            Some(ETAG_V2),
            "the forced resume must refresh the stored ETag"
        );
        assert_eq!(stored.last_modified.as_deref(), Some(LM_V2));
        assert_eq!(stored.progress().to_vec(), vec![0..PARTIAL as u64]);

        // Second run: Auto sees a matching identity and continues from the
        // recorded progress to completion.
        let (tx, rx) = create_channel();
        let ctx = Ctx::new();
        let ready = crate::State::new(url, config)
            .build(&tx)
            .await
            .expect("build auto run");
        assert!(
            matches!(ready.outcome, ResumeOutcome::Resumable),
            "Auto must resume after the refreshed identity, got {:?}",
            ready.outcome
        );
        let final_path = ready.final_path.clone();
        let handle = ready.start(StartMode::Auto, tx, &ctx);
        tokio::time::timeout(Duration::from_secs(20), async {
            while rx.recv().await.is_ok() {}
        })
        .await
        .expect("the Auto run must finish");
        assert_eq!(handle.await, TerminationReason::Completed);
        assert_eq!(
            tokio::fs::read(&final_path).await.unwrap(),
            payload.as_slice(),
            "Auto must continue from the recorded prefix and produce the full file"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
