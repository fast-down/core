//! Shared session wiring used by both download engines.
//!
//! Single- and multi-threaded sessions differ in how chunks are pulled and
//! queued, but the event channel, progress clock, end-state control, write
//! driver task and supervisor are identical. This module builds those once so
//! both entry points share one lifecycle and one drop-order contract.

use crate::engine::wait;
use crate::engine::write::{self, Received};
use crate::session::clock::ProgressClock;
use crate::session::control::SessionControl;
use crate::session::panic::{ArmedFuture, CatchUnwindDrop, CompletionGuard};
use crate::{Event, PushError, Pusher};
use crossfire::{MAsyncRx, MTx, mpmc};
use std::sync::{Arc, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

/// Session-wide pieces built before the engine-specific queues and tasks.
pub struct SessionParts<RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    /// End-state control shared with the write driver, supervisor and handle.
    pub control: Arc<SessionControl<RE, WE>>,
    /// Receiver side of the event channel; moved into the returned handle.
    pub event_chain: MAsyncRx<mpmc::List<Event<RE, WE>>>,
    /// The root cancellation token (also held by `control`).
    pub token: CancellationToken,
    /// Strong event sender. The engines move it into their long-lived owners
    /// (the pull state, the write driver, and the sink's progress listener);
    /// `control` itself only holds a weak reference.
    pub tx: MTx<mpmc::List<Event<RE, WE>>>,
    /// Shared progress clock (also held by `control`).
    pub clock: Arc<ProgressClock>,
}

/// Create the shared session state, channel, clock and end-state control, and
/// install the progress listener on `pusher`.
pub fn session_parts<RE, WE, W>(pusher: &mut W, stall_timeout: Duration) -> SessionParts<RE, WE>
where
    RE: Send + Unpin + 'static,
    WE: PushError,
    W: Pusher<Error = WE>,
{
    let token = CancellationToken::new();
    let (tx, event_chain) = mpmc::unbounded_async();
    let clock = Arc::new(ProgressClock::new());
    let control = Arc::new(SessionControl::new(
        &tx,
        token.clone(),
        clock.clone(),
        stall_timeout,
    ));
    pusher.set_listener({
        let tx = tx.clone();
        let clock = clock.clone();
        Box::new(move |p| {
            let _ = tx.send(Event::PushProgress(p));
            // A slow-but-moving sink must not trip the stall timer, and the
            // write driver reads the separate push stamp to tell this report
            // from a pull-side beat.
            clock.push_beat();
        })
    });
    SessionParts {
        control,
        event_chain,
        token,
        tx,
        clock,
    }
}

/// Spawn the blocking write driver for a session.
///
/// `make_release` runs inside the blocking task on entry and returns a value
/// kept alive until the driver exits (used by the multi engine to release an
/// unused prefetched response on both the normal and panic paths). It is
/// declared before the driver's event sender, so the sender drops and closes
/// the channel before a slow/blocking user destructor runs.
///
/// The pusher is wrapped in a [`CatchUnwindDrop`] before the blocking task is
/// spawned, so a panic in the spawn itself (for example, no runtime) cannot
/// turn a panicking sink destructor into a process abort.
///
/// Returns the join handle and the cell holding the blocking thread handle so
/// the supervisor can `unpark` a driver waiting in the retry gap.
pub fn spawn_write_driver<RE, WE, W, F, R, M>(
    control: Arc<SessionControl<RE, WE>>,
    tx: MTx<mpmc::List<Event<RE, WE>>>,
    pusher: W,
    recv: F,
    retry_gap: Duration,
    max_unproductive_pushes: u32,
    make_release: M,
) -> (JoinHandle<()>, Arc<OnceLock<Thread>>)
where
    RE: Send + Unpin + 'static,
    WE: PushError,
    W: Pusher<Error = WE>,
    F: FnMut() -> Received + Send + 'static,
    R: Send + 'static,
    M: FnOnce(&CancellationToken) -> R + Send + 'static,
{
    let push_thread = Arc::new(OnceLock::new());
    let pusher = CatchUnwindDrop::with_cancel(pusher, control.clone());
    let handle = tokio::task::spawn_blocking({
        let push_thread = push_thread.clone();
        move || {
            let _ = push_thread.set(std::thread::current());
            let token = control.token();
            // Declared before the event sender below so it drops after the
            // channel has already closed on every exit path.
            let _release = make_release(token);
            // Move the captured sender into a body local declared *after* the
            // release guard: locals drop in reverse declaration order, so on
            // both the normal path and during an unwind this sender — the last
            // strong one once every worker is gone — is dropped before the
            // release guard runs its user-state destructor.
            let _driver_tx = tx;
            // The write driver's own unwind guard. A panic here must abort the
            // session *before* the event sender drops: once the final flush
            // runs every worker is gone and the event channel closes during
            // this unwind, while the supervisor only sees the `JoinHandle`
            // error after the blocking task completes. Declared after the
            // sender so it is dropped first during the unwind; on a normal
            // return it is a no-op, because `CatchUnwindDrop` only notifies
            // while unwinding (its unit value cannot panic).
            let _unwind_guard = CatchUnwindDrop::with_cancel((), control.clone());
            let pusher = pusher.disarm();
            write::Ctx {
                control: control.as_ref(),
                retry_gap,
                max_unproductive_pushes,
            }
            .run(pusher, recv);
        }
    });
    (handle, push_thread)
}

/// A supervised task handle; `None` keeps the optional branch permanently
/// pending so the shared supervisor can serve both engines.
struct OptionalTask(Option<JoinHandle<()>>);

impl OptionalTask {
    async fn wait(&mut self) -> Result<(), JoinError> {
        match self.0.as_mut() {
            Some(handle) => handle.await,
            None => std::future::pending().await,
        }
    }

    fn abort(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Spawn the session supervisor.
///
/// Watches the push driver (and the sequential pull task when one is passed),
/// cancels the session when either dies, observes the shared token, and owns
/// the stall timer: when [`SessionControl::stall_deadline`] fires it asks the
/// control to judge the timeout. The single engine's `biased` order keeps a
/// panicking pull or push ahead of token/stall handling; the multi engine passes
/// `None` for the pull task. On exit the pull task is aborted and a parked push
/// driver is unparked.
///
/// The supervisor's completion guard cancels the token if the supervisor future
/// is dropped before finishing, unless the write driver already marked the
/// session complete.
pub fn spawn_supervisor<RE, WE>(
    control: Arc<SessionControl<RE, WE>>,
    pull_handle: Option<JoinHandle<()>>,
    mut push_handle: JoinHandle<()>,
    push_thread: Arc<OnceLock<Thread>>,
) -> JoinHandle<()>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    let guard = CompletionGuard::new(control.clone());
    let token = control.token().clone();
    tokio::spawn(ArmedFuture::new(guard, async move {
        let mut pull = OptionalTask(pull_handle);
        let mut pull_done = pull.0.is_none();
        let mut push_done = false;
        // Watch both sides. The push driver is the only sink for pulled
        // bytes, and a panicking pull task drops its queue sender on the
        // way out: the driver would then flush and report a clean end for
        // a download that never finished. Either death must cancel the
        // session instead, which `is_aborted()` exposes to the caller.
        // The loop keeps waiting for the push side after a clean pull so a
        // later push panic is still caught; `biased` reports a simultaneous
        // pull panic before the driver's clean return can mask it.
        let failed = loop {
            tokio::select! {
                biased;
                res = pull.wait(), if !pull_done => {
                    pull_done = true;
                    if res.is_err() {
                        break true;
                    }
                }
                res = &mut push_handle, if !push_done => {
                    push_done = true;
                    if res.is_err() {
                        break true;
                    }
                }
                () = token.cancelled() => break false,
                () = wait::sleep_until_or_pending(control.stall_deadline()) => {
                    if control.on_stall_timeout(Instant::now()) {
                        break false;
                    }
                }
            }
            if pull_done && push_done {
                break false;
            }
        };
        if failed {
            token.cancel();
        }
        // Always drop the pull task. The push driver may win the race above by
        // returning as soon as it sees the cancelled token, and the pull task
        // owns the event sender: leaving it detached would keep the stream open
        // and hang the caller's drain loop. Aborting an already finished task
        // is a no-op.
        pull.abort();
        if let Some(t) = push_thread.get() {
            t.unpark();
        }
    }))
}
