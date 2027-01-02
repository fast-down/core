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
use crate::session::shutdown::ShutdownFlag;
use crate::{Event, PushError, Pusher};
use crossfire::{MAsyncRx, MTx, mpmc};
use std::sync::{Arc, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant};
use tokio::task::{JoinError, JoinHandle};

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
    /// The private shutdown signal (also held by `control`).
    pub shutdown: ShutdownFlag,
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
    let shutdown = ShutdownFlag::new();
    let (tx, event_chain) = mpmc::unbounded_async();
    let clock = Arc::new(ProgressClock::new());
    let control = Arc::new(SessionControl::new(
        &tx,
        shutdown.clone(),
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
        shutdown,
        tx,
        clock,
    }
}

/// Spawn the blocking write driver for a session.
///
/// `make_release` runs inside the blocking task on entry and returns a value
/// kept alive until the driver exits (used by the multi engine to release an
/// unused prefetched response on both the normal and panic paths). It receives
/// the session control so a panicking user destructor can claim the aborted
/// end state. The release value is declared before the driver's event sender,
/// so the sender drops and closes the channel before a slow/blocking user
/// destructor runs.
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
    M: FnOnce(&Arc<SessionControl<RE, WE>>) -> R + Send + 'static,
{
    let push_thread = Arc::new(OnceLock::new());
    let pusher = CatchUnwindDrop::with_cancel(pusher, control.clone());
    let handle = tokio::task::spawn_blocking({
        let push_thread = push_thread.clone();
        move || {
            let _ = push_thread.set(std::thread::current());
            // Declared before the event sender below so it drops after the
            // channel has already closed on every exit path.
            let _release = make_release(&control);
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

impl Drop for OptionalTask {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Unparks the write driver when the supervisor exits, including by unwinding.
struct UnparkDriver(Arc<OnceLock<Thread>>);

impl Drop for UnparkDriver {
    fn drop(&mut self) {
        if let Some(thread) = self.0.get() {
            thread.unpark();
        }
    }
}

/// Spawn the session supervisor.
///
/// Watches the push driver (and the sequential pull task when one is passed),
/// cancels the session when either dies, observes the private shutdown signal,
/// and owns the stall timer: when [`SessionControl::stall_deadline`] fires it
/// asks the control to judge the timeout. The single engine's `biased` order
/// keeps a panicking pull or push ahead of shutdown/stall handling; the multi
/// engine passes `None` for the pull task. On exit the pull task is aborted and
/// a parked push driver is unparked.
///
/// The supervisor's completion guard claims `aborted`/cancels if the supervisor
/// future is dropped before finishing, unless the write driver already marked
/// the session complete.
pub fn spawn_supervisor<RE, WE>(
    control: Arc<SessionControl<RE, WE>>,
    pull_handle: Option<JoinHandle<()>>,
    push_handle: JoinHandle<()>,
    push_thread: Arc<OnceLock<Thread>>,
) -> JoinHandle<()>
where
    RE: Send + Unpin + 'static,
    WE: Send + Unpin + 'static,
{
    // The clock starts when the supervisor starts watching, not before the
    // engine has finished building its worker pool and spawning tasks.
    control.clock().beat();
    // Build both cleanup guards *before* spawning: if the task is dropped
    // before its first poll (a runtime shutdown or an immediate abort), its
    // body never runs, so only values captured by the `async move` block drop.
    // Capturing the guards keeps the pull task aborted and the write driver
    // woken on every drop path.
    let pull = OptionalTask(pull_handle);
    let unpark = UnparkDriver(push_thread);
    let guard = CompletionGuard::new(control.clone());
    let shutdown = control.shutdown().clone();
    tokio::spawn(ArmedFuture::new(guard, async move {
        // Move the captured guards into body locals in the original order:
        // `pull` drops before the unpark guard, so an aborted pull task lands
        // before a parked driver is woken. The captured values cover a drop
        // before the first poll.
        let _unpark = unpark;
        let mut push_handle = push_handle;
        let mut pull = pull;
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
                () = shutdown.notified() => {
                    // A direct shutdown trigger (for example from a guard)
                    // still claims `aborted` here.
                    control.abort();
                    break false;
                }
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
            control.abort();
        }
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::session::control::SessionState;

    struct DropFlag(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_supervisor_claims_aborted_and_aborts_the_pull_task() {
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let shutdown = ShutdownFlag::new();
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown.clone(),
            clock,
            Duration::from_secs(60),
        ));

        let (pull_dropped_tx, pull_dropped_rx) = tokio::sync::oneshot::channel();
        // Build the flag before spawning and move it into the task so it drops
        // even if the task is aborted before its first poll.
        let pull_flag = DropFlag(Some(pull_dropped_tx));
        let pull_handle = tokio::spawn(async move {
            let _flag = pull_flag;
            std::future::pending::<()>().await;
        });
        let push_handle = tokio::spawn(std::future::pending::<()>());
        let supervisor = spawn_supervisor(
            control.clone(),
            Some(pull_handle),
            push_handle,
            Arc::new(OnceLock::new()),
        );
        // Let the supervisor enter its watch loop before dropping it.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        supervisor.abort();
        let joined = supervisor.await;
        assert!(joined.is_err(), "the supervisor task was aborted");

        assert_eq!(control.state(), SessionState::ABORTED);
        assert!(
            shutdown.is_triggered(),
            "a dropped supervisor must shut down the session"
        );
        tokio::time::timeout(Duration::from_secs(30), pull_dropped_rx)
            .await
            .expect("a dropped supervisor must abort the pull task")
            .expect("the pull task's drop flag must signal");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spawning_the_supervisor_restarts_the_stall_window() {
        let stall_timeout = Duration::from_millis(500);
        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let shutdown = ShutdownFlag::new();
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown.clone(),
            clock.clone(),
            stall_timeout,
        ));

        // Setup took longer than the whole stall window.
        std::thread::sleep(stall_timeout + Duration::from_millis(20));
        assert!(
            clock.idle_at(Instant::now()) >= stall_timeout,
            "the clock must look idle before the supervisor starts"
        );

        let push_handle = tokio::spawn(std::future::pending::<()>());
        let supervisor = spawn_supervisor(
            control.clone(),
            None,
            push_handle,
            Arc::new(OnceLock::new()),
        );
        let deadline = control
            .stall_deadline()
            .expect("a running session with a timeout has a deadline");
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            remaining > stall_timeout / 2,
            "setup time must not count against the stall window: remaining {remaining:?}"
        );
        assert!(
            remaining <= stall_timeout,
            "the restarted window must not exceed the configured stall timeout: \
             remaining {remaining:?}"
        );
        assert_eq!(control.state(), SessionState::RUNNING);
        assert!(!shutdown.is_triggered());

        supervisor.abort();
        let _ = supervisor.await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_supervisor_unparks_a_driver_thread() {
        let push_thread = Arc::new(OnceLock::new());
        let cell = push_thread.clone();
        let (set_tx, set_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = cell.set(std::thread::current());
            set_tx.send(()).unwrap();
            std::thread::park();
            done_tx.send(()).unwrap();
        });
        set_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the driver thread must publish its handle");

        let (tx, _rx) = mpmc::unbounded_async::<Event<(), std::io::Error>>();
        let shutdown = ShutdownFlag::new();
        let clock = Arc::new(ProgressClock::new());
        let control = Arc::new(SessionControl::new(
            &tx,
            shutdown,
            clock,
            Duration::from_secs(60),
        ));
        let push_handle = tokio::spawn(std::future::pending::<()>());
        let supervisor = spawn_supervisor(control, None, push_handle, push_thread);
        supervisor.abort();
        let _ = supervisor.await;

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("a dropped supervisor must unpark the write driver");
    }
}
