//! A concurrency-limited download queue.
//!
//! [`Queue`] runs many [`State`] downloads while keeping at most a configured
//! number in flight. A task is a [`State`] plus a [`StartPolicy`]: the queue
//! resolves ([`State::build`]) and runs it, so a slot covers prefetching, path
//! probing, and the download itself.
//!
//! Tasks are identified by a caller-chosen key `K` (a download manager's own
//! task id, say), which every event carries, so the queue needs no id mapping of
//! its own. The queue only schedules: progress, speed and outcome come from each
//! task's own [`Event`]s, tagged with its key on the same stream.
//!
//! ```no_run
//! use fast_down_api::{
//!     Event, PartialConfig, Queue, QueueEvent, StartMode, State, create_queue_channel,
//! };
//! use std::path::PathBuf;
//! use url::Url;
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let (tx, rx) = create_queue_channel::<i32>();
//! let queue = Queue::<i32>::new(2, tx); // at most two downloads at a time
//!
//! // Every task here is a *new* download, so `save_dir` is required;
//! // only a pinned `.fd` (`State::at_path`) takes its directory from the
//! // state file instead.
//! let config = PartialConfig {
//!     save_dir: Some(PathBuf::from("./downloads")),
//!     ..Default::default()
//! };
//!
//! for (gid, url) in ["https://example.com/a.bin", "https://example.com/b.bin"]
//!     .into_iter()
//!     .enumerate()
//! {
//!     let state = State::new(Url::parse(url)?, config.clone());
//!     queue.push(gid as i32, state, StartMode::Auto)?;
//! }
//!
//! // One stream carries every task's events, tagged with its key.
//! drop(queue); // the stream closes once every task has ended
//! while let Ok(event) = rx.recv().await {
//!     if let QueueEvent::Task(_, Event::Terminated(reason)) = event {
//!         println!("task: {reason:?}");
//!     }
//! }
//! # Ok(())
//! # }
//! ```

// The queue's critical sections are short and synchronous, and slot
// bookkeeping is updated under the lock so the limit is never exceeded. Task
// spawning itself happens outside the lock (see `pump`) so a runtime that drops
// a spawned future synchronously cannot re-enter `finish` while the lock is
// held.
#![allow(clippy::significant_drop_tightening)]

mod event;

pub use event::QueueEvent;

use crate::engine::shutdown::CtlShutdown;
use crate::{Ctx, Event, StartPolicy, State, TerminationReason};
use crossfire::{MAsyncRx, MTx, mpmc::List};
use parking_lot::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    sync::Arc,
};
use tokio::{runtime::Handle, task::JoinSet};

/// Sending half of the queue event channel, for a queue keyed by `K`.
pub type QueueTx<K> = MTx<List<QueueEvent<K>>>;
/// Receiving half of the queue event channel, for a queue keyed by `K`.
pub type QueueRx<K> = MAsyncRx<List<QueueEvent<K>>>;

/// Create an unbounded async channel for a queue's [`QueueEvent`]s, keyed by `K`.
#[must_use]
pub fn create_queue_channel<K: 'static>() -> (QueueTx<K>, QueueRx<K>) {
    crossfire::mpmc::unbounded_async()
}

/// Why a [`Queue`] operation could not be carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum QueueError {
    /// The operation needs to spawn task work and was called from outside a
    /// tokio runtime. Call it from within a runtime (`#[tokio::main]`, or inside
    /// `Handle::enter`).
    #[error("the queue needs an active tokio runtime for this operation")]
    NoRuntime,
    /// A task with this key is still waiting or running. Keys must be unique
    /// among live tasks, so a re-used key cannot clobber one.
    #[error("a task with this key is still queued")]
    AlreadyQueued,
}

/// A queue that runs downloads with a bounded concurrency, keyed by `K`.
///
/// Construct one with [`Queue::new`], feed it [`State`]s with [`Queue::push`],
/// and watch the matching [`QueueRx`]. [`Queue::cancel`] stops a queued or
/// running task by key. Cloning a `Queue` shares the same tasks; dropping the
/// last caller-owned clone clears tasks still waiting for a slot (they never
/// start or touch the disk) and aborts all running task futures directly.
///
/// The queue never blocks on its event channel and does not report a closed one:
/// once the receiver is dropped every event becomes a no-op, while the tasks keep
/// running, downloading and renaming files that nobody observes. Keep the
/// receiver alive for as long as tasks may be pushed, or cancel the tasks a
/// closed receiver made pointless.
pub struct Queue<K: 'static> {
    state: Arc<Mutex<QueueState<K>>>,
    tx: QueueTx<K>,
    /// Whether this handle counts as a caller-owned handle. Internal clones held
    /// by slot guards and spawned drives must not keep the queue alive after
    /// every caller handle is dropped.
    external: bool,
}

struct QueueState<K> {
    /// How many tasks may download at once.
    limit: usize,
    /// Tasks waiting for a slot, in arrival order.
    pending: VecDeque<(K, PendingRun)>,
    /// Keys holding a slot, with the private shutdown flag for each task.
    running: HashMap<K, CtlShutdown>,
    /// Owned drive futures. Dropping the last caller handle aborts them all.
    runs: JoinSet<()>,
    /// Whether a thread is currently admitting tasks. Re-entrant pumps (a
    /// `SlotGuard::drop` caused by a closed runtime dropping a future inside
    /// `Handle::spawn`) return immediately and let the outer loop continue.
    pumping: bool,
    /// Number of caller-owned handles (clones of the original) still alive.
    handles: usize,
}

/// Everything needed to run a task, kept as plain data so a waiting task holds
/// no reference back to the queue.
struct PendingRun {
    ctx: Ctx,
    state: State,
    policy: StartPolicy,
}

/// Is there a tokio runtime to spawn onto?
fn has_runtime() -> bool {
    Handle::try_current().is_ok()
}

impl<K: 'static> Clone for Queue<K> {
    fn clone(&self) -> Self {
        if self.external {
            self.state.lock().handles += 1;
        }
        Self {
            state: Arc::clone(&self.state),
            tx: self.tx.clone(),
            external: self.external,
        }
    }
}

impl<K: 'static> Drop for Queue<K> {
    fn drop(&mut self) {
        if !self.external {
            return;
        }
        let mut state = self.state.lock();
        state.handles = state.handles.saturating_sub(1);
        if state.handles == 0 {
            // No caller can observe or cancel these any more: tasks that were
            // only queued must never start or touch the disk. Their `Queued`
            // notifications are already on the stream and stay there.
            // Running tasks are stopped by triggering their shutdown flags and
            // aborting the `JoinSet` that owns their drive futures.
            state.pending.clear();
            for shutdown in state.running.values() {
                shutdown.trigger();
            }
            state.runs.abort_all();
        }
    }
}

impl<K> Queue<K>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
{
    /// A clone that does not count as a caller-owned handle, used for work the
    /// queue itself spawns. Dropping every external handle therefore clears
    /// waiting tasks even while a running task still holds internal clones.
    fn internal_clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            tx: self.tx.clone(),
            external: false,
        }
    }

    /// Create a queue running at most `concurrency` tasks at once, reporting on
    /// `tx`.
    ///
    /// `concurrency` is clamped to at least `1`.
    #[must_use]
    pub fn new(concurrency: usize, tx: QueueTx<K>) -> Self {
        Self {
            state: Arc::new(Mutex::new(QueueState {
                limit: concurrency.max(1),
                pending: VecDeque::new(),
                running: HashMap::new(),
                runs: JoinSet::new(),
                pumping: false,
                handles: 1,
            })),
            tx,
            external: true,
        }
    }

    /// Add `state` to the queue under the caller's key `id`, to be resolved and
    /// run once a slot is free.
    ///
    /// `policy` decides how the probed state is started, exactly as in
    /// [`Ready::start`](crate::Ready::start).
    ///
    /// # Errors
    /// Returns [`QueueError::NoRuntime`] when called outside a tokio runtime,
    /// and [`QueueError::AlreadyQueued`] when `id` names a task that is still
    /// waiting or running.
    pub fn push(
        &self,
        id: K,
        state: State,
        policy: impl Into<StartPolicy>,
    ) -> Result<(), QueueError> {
        if !has_runtime() {
            return Err(QueueError::NoRuntime);
        }
        let run = PendingRun {
            ctx: Ctx::new(),
            state,
            policy: policy.into(),
        };
        {
            let mut guard = self.state.lock();
            if guard.running.contains_key(&id) || guard.pending.iter().any(|(key, _)| *key == id) {
                return Err(QueueError::AlreadyQueued);
            }
            let _ = self.tx.send(QueueEvent::Queued(id.clone()));
            guard.pending.push_back((id, run));
        }
        self.pump();
        Ok(())
    }

    /// Admit as many waiting tasks as the limit allows.
    ///
    /// Slot bookkeeping and `Started` happen under the lock, but spawning is
    /// done outside it: a runtime that is shutting down drops a spawned future
    /// synchronously, and its [`SlotGuard`] then calls [`finish`](Self::finish),
    /// which takes the queue lock. Holding the lock across `Handle::spawn`
    /// would deadlock on that re-entry. A `pumping` flag makes that re-entrant
    /// pump a no-op while this loop re-checks the freed slot itself.
    fn pump(&self) {
        let Ok(_handle) = Handle::try_current() else {
            // Nothing can run right now. Keep the tasks queued: the next
            // `push`/`finish` inside a runtime starts them.
            return;
        };
        {
            let mut state = self.state.lock();
            if state.pumping {
                return;
            }
            state.pumping = true;
        }
        loop {
            let next = {
                let mut state = self.state.lock();
                if state.handles == 0 {
                    state.pending.clear();
                    state.pumping = false;
                    return;
                }
                if state.running.len() >= state.limit {
                    state.pumping = false;
                    return;
                }
                let Some((id, run)) = state.pending.pop_front() else {
                    state.pumping = false;
                    return;
                };
                state.running.insert(id.clone(), run.ctx.shutdown().clone());
                // Emit `Started` before the future is spawned. A task dropped
                // before its first poll (for example when the runtime shuts
                // down) then still has a `Started` before the `SlotGuard`
                // reports its terminal event, instead of an orphaned
                // `Terminated` for a task that never started.
                let _ = self.tx.send(QueueEvent::Started(id.clone()));
                let slot = SlotGuard {
                    queue: self.internal_clone(),
                    id: id.clone(),
                    armed: true,
                };
                (slot, id, run)
            };
            let (slot, id, run) = next;
            self.state
                .lock()
                .runs
                .spawn(self.internal_clone().drive(slot, id, run));
        }
    }

    /// Cancel a task by key.
    ///
    /// A task still waiting for a slot is removed and reported as
    /// [`QueueEvent::Cancelled`] without ever running; a running task has its
    /// private shutdown triggered, and its own run reports the outcome.
    /// Returns whether `id` named a task the queue still knew about. A running
    /// task is only removed when its terminal event is published under the queue
    /// lock, so `true` also covers the short window after the run itself ended
    /// but before that release. It therefore does not promise that the outcome
    /// will be [`TerminationReason::Cancelled`]: a run that has already finished
    /// still reports its own outcome. A running task keeps its key until that
    /// point, so re-pushing the key before its terminal event still returns
    /// [`QueueError::AlreadyQueued`].
    pub fn cancel(&self, id: &K) -> bool {
        let mut guard = self.state.lock();
        if let Some(shutdown) = guard.running.get(id) {
            shutdown.trigger();
            return true;
        }
        if let Some(pos) = guard.pending.iter().position(|(key, _)| key == id) {
            guard.pending.remove(pos);
            // A task that never started gets `Cancelled`, not `Terminated`: the
            // "one Terminated per started task" contract stays intact.
            let _ = self.tx.send(QueueEvent::Cancelled(id.clone()));
            return true;
        }
        false
    }

    /// Run one task from slot acquisition to release.
    ///
    /// `slot` is created and `Started` is published by
    /// [`pump`](Self::pump) before the task is spawned, so a task dropped before
    /// its first poll still frees its key and reports a `Started` followed by a
    /// terminal event.
    async fn drive(self, slot: SlotGuard<K>, id: K, run: PendingRun) {
        let PendingRun { ctx, state, policy } = run;
        // A task's own events flow on a private channel; forwarding them tags
        // each with `id` onto the queue channel. `rx` is drained concurrently
        // with `build`: prefetch retry events are emitted while `build` is
        // still waiting, and holding them back until it resolves would hide the
        // retry from a queue consumer (and stall its view of a slow probe).
        let (tx, rx) = crate::create_channel();
        let mut terminal = None;
        // Resolving (prefetch) is watched by the private shutdown flag too:
        // dropping the future abandons the request, so cancelling a task that is
        // still probing the remote does not wait out its retries.
        let mut build_fut = Box::pin(state.build(&tx));
        let resolution = loop {
            tokio::select! {
                biased;
                () = ctx.shutdown().notified() => break None,
                event = rx.recv() => {
                    if let Ok(event) = event {
                        forward_task_event(&self.tx, &id, &mut terminal, event);
                    }
                }
                ready = &mut build_fut => break Some(ready),
            }
        };
        // Release the borrow of `tx` held by the build future before the ready
        // branch moves `tx` into the spawned run (or drops it on failure).
        drop(build_fut);
        // Either way the sending half must end here so the drain below
        // terminates:
        //   - success: `start` takes `tx` and drops it when the run finishes,
        //   - failure: the failure events are still ours to publish, so emit them
        //     and drop `tx` ourselves.
        let mut handle = None;
        match resolution {
            None => drop(tx),
            Some(Ok(ready)) => {
                // `start` returns as soon as the run is spawned; its events
                // arrive on `tx` while `rx` is drained below. Keep the handle
                // alive until the drain finishes: dropping it aborts the run.
                handle = Some(ready.start(policy, tx, &ctx));
            }
            Some(Err(e)) => {
                // Keep the "one Terminated per task" contract even when the
                // resolve fails and no run is ever spawned.
                event::emit_resolve_failed(&tx, e);
                drop(tx);
            }
        }
        // Hold the terminal event back so it can be published together with the
        // slot release: a caller that re-queues the same key on `Terminated` must
        // never observe the key as still running.
        while let Ok(event) = rx.recv().await {
            forward_task_event(&self.tx, &id, &mut terminal, event);
        }
        // The run's event channel closed; the run itself has finished, so the
        // handle can go without aborting anything.
        drop(handle);
        // A panicking run drops its sender before reporting; keep the
        // "exactly one `Terminated` per started task" contract.
        let terminal = terminal.unwrap_or(if ctx.is_cancelled() {
            Event::Terminated(TerminationReason::Cancelled)
        } else {
            Event::Terminated(TerminationReason::Failed)
        });
        slot.finish(terminal);
    }

    /// Publish `terminal` and free the slot as one step, then admit the next
    /// waiting task.
    fn finish(&self, id: &K, terminal: Event) {
        {
            let mut guard = self.state.lock();
            let _ = self.tx.send(QueueEvent::Task(id.clone(), terminal));
            guard.running.remove(id);
        }
        self.pump();
    }
}

/// Forward one task-local event to the queue stream, holding the terminal event
/// back so it can be published together with the slot release.
fn forward_task_event<K: Clone + 'static>(
    tx: &QueueTx<K>,
    id: &K,
    terminal: &mut Option<Event>,
    event: Event,
) {
    if matches!(event, Event::Terminated(_)) {
        *terminal = Some(event);
    } else {
        let _ = tx.send(QueueEvent::Task(id.clone(), event));
    }
}

/// Releases a task's slot on normal completion and on panic.
struct SlotGuard<K: Clone + Eq + Hash + Send + Sync + 'static> {
    queue: Queue<K>,
    id: K,
    armed: bool,
}

impl<K> SlotGuard<K>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
{
    fn finish(mut self, terminal: Event) {
        self.armed = false;
        self.queue.finish(&self.id, terminal);
    }
}

impl<K> Drop for SlotGuard<K>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if self.armed {
            self.queue
                .finish(&self.id, Event::Terminated(TerminationReason::Failed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PartialConfig, create_queue_channel};
    use url::Url;

    fn waiting(id: u8) -> (u8, PendingRun) {
        (
            id,
            PendingRun {
                ctx: Ctx::new(),
                state: State::new(
                    Url::parse("http://example.com/f.bin").unwrap(),
                    PartialConfig::default(),
                ),
                policy: StartPolicy::auto(),
            },
        )
    }

    #[tokio::test]
    async fn cancel_removes_a_waiting_task_and_reports_it() {
        let (tx, rx) = create_queue_channel::<u8>();
        let queue = Queue::new(1, tx);
        // Fill the only slot with a task that never runs here, then queue one
        // more so `cancel` sees it as waiting.
        queue.state.lock().running.insert(0, CtlShutdown::new());
        queue.state.lock().pending.push_back(waiting(7));

        assert!(queue.cancel(&7));
        assert!(queue.state.lock().pending.is_empty());
        assert!(
            matches!(rx.recv().await, Ok(QueueEvent::Cancelled(7))),
            "a waiting task reports Cancelled, never Started/Terminated"
        );
    }

    #[tokio::test]
    async fn cancel_of_an_unknown_key_is_false() {
        let (tx, _rx) = create_queue_channel::<u8>();
        let queue = Queue::new(1, tx);
        assert!(!queue.cancel(&9));
    }

    /// A shutting-down runtime can drop a spawned task before its first poll. The
    /// slot guard is created before the spawn so the key (and one concurrency
    /// slot) is released anyway; otherwise the key would report `AlreadyQueued`
    /// forever and permanently cost a slot. `Started` is published before the
    /// spawn, so the event sequence is `Queued`, `Started`, then one
    /// `Terminated` — never an orphaned `Terminated` without a `Started`.
    #[test]
    fn a_task_dropped_before_its_first_poll_releases_its_slot() {
        let (tx, rx) = create_queue_channel::<u8>();
        let queue = Queue::new(1, tx);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        {
            let _enter = rt.enter();
            queue
                .push(
                    7,
                    State::new(
                        Url::parse("http://example.com/f.bin").unwrap(),
                        PartialConfig::default(),
                    ),
                    StartPolicy::auto(),
                )
                .unwrap();
            assert!(
                queue.state.lock().running.contains_key(&7),
                "precondition: the task holds the only slot"
            );
        }
        // Dropping the runtime without ever polling the task drops its future.
        drop(rt);

        assert!(
            !queue.state.lock().running.contains_key(&7),
            "a task dropped before its first poll must not keep its key"
        );
        assert!(
            queue.state.lock().pending.is_empty(),
            "the released slot must not resurrect a queued task"
        );
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(
            matches!(events.first(), Some(QueueEvent::Queued(7))),
            "the task must be announced as queued, got {events:?}"
        );
        assert!(
            matches!(events.get(1), Some(QueueEvent::Started(7))),
            "Started must precede the terminal event even when the future never ran, got {events:?}"
        );
        assert!(
            matches!(
                events.get(2),
                Some(QueueEvent::Task(
                    7,
                    Event::Terminated(TerminationReason::Failed)
                ))
            ),
            "the dropped task must still report exactly one terminal event, got {events:?}"
        );
        assert_eq!(events.len(), 3, "unexpected extra events: {events:?}");
    }

    /// `State::build` retries emit `PrefetchError` while `build` is still
    /// sleeping between attempts; the queue must forward them as they happen
    /// instead of buffering them until the build finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn build_retry_events_are_forwarded_while_the_build_is_running() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                // Drop without a response so the prefetch attempt fails fast.
                drop(stream);
            }
        });
        let dir =
            std::env::temp_dir().join(format!("fd_queue_build_forward_{}", std::process::id()));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let url = Url::parse(&format!("http://{addr}/never.bin")).unwrap();
        let config = PartialConfig {
            save_dir: Some(dir.clone()),
            proxy: Some(crate::fast_down::Proxy::No),
            retry_times: Some(2),
            retry_gap: Some(std::time::Duration::from_secs(60)),
            ..PartialConfig::default()
        };
        let (tx, rx) = create_queue_channel::<u8>();
        let queue = Queue::new(1, tx);
        queue
            .push(1, State::new(url, config), StartPolicy::auto())
            .unwrap();

        // Wait for the retry error while the build is parked in the 60s retry
        // gap. If it were only forwarded after `build` resolved, this timeout
        // would never see it (and the task would stay stuck in build).
        let mut saw_started = false;
        let mut saw_prefetch_error = false;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Ok(event) = rx.recv().await {
                match event {
                    QueueEvent::Started(1) => saw_started = true,
                    QueueEvent::Task(1, Event::PrefetchError(_)) => {
                        assert!(saw_started, "Started must come before task events");
                        saw_prefetch_error = true;
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the retryable prefetch error must be forwarded during build");
        assert!(saw_prefetch_error);

        assert!(queue.cancel(&1));
        let mut terminated = None;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Ok(event) = rx.recv().await {
                if let QueueEvent::Task(1, Event::Terminated(reason)) = event {
                    terminated = Some(reason);
                    break;
                }
            }
        })
        .await
        .expect("a task cancelled during build must terminate");
        assert_eq!(terminated, Some(TerminationReason::Cancelled));
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// The forwarding helper preserves event order and holds the terminal event
    /// back for the slot release.
    #[tokio::test]
    async fn forwarding_holds_back_only_the_terminal_event() {
        let (tx, rx) = create_queue_channel::<u8>();
        let mut terminal = None;
        forward_task_event(&tx, &1, &mut terminal, Event::InvalidHeader("bad".into()));
        forward_task_event(
            &tx,
            &1,
            &mut terminal,
            Event::Terminated(TerminationReason::Failed),
        );
        assert!(
            matches!(terminal, Some(Event::Terminated(TerminationReason::Failed))),
            "the terminal event is held back"
        );
        drop(tx);
        let first = rx.recv().await.unwrap();
        assert!(matches!(first, QueueEvent::Task(1, Event::InvalidHeader(name)) if name == "bad"));
        assert!(
            rx.recv().await.is_err(),
            "no terminal event may be published before the slot is released"
        );
    }
}
