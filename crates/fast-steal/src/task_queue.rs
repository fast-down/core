//! A concurrent work-stealing queue.
//!
//! [`TaskQueue`] holds pending and running [`Task`](crate::Task)s and lets worker
//! threads pull fresh work or steal a sub-range from a busy peer via
//! [`steal`](TaskQueue::steal). The number of running workers can be adjusted at
//! runtime with [`set_threads`](TaskQueue::set_threads).

#![allow(clippy::significant_drop_tightening)]
extern crate alloc;
use crate::{ArmedTask, Claim, Executor, Handle, Task};
#[cfg(test)]
use alloc::boxed::Box;
use alloc::{
    collections::{BTreeSet, vec_deque::VecDeque},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{fmt, ops::Range};
// One lock backend is always in use. Its critical sections are not as short as
// they look: `set_threads` calls user code (`Executor::execute`,
// `Handle::abort`) while holding it, and `steal`/`cancel_task` compare the
// caller's `ArmedTask` identity against every registration there. With `std`,
// `parking_lot` parks waiters instead of spinning them; a `no_std` build (the
// `spin` feature) spins. The `spin` backend therefore requires `execute` and
// `abort` never to block -- a blocking one starves every other worker, and on a
// single core without preemption deadlocks the pool -- and `spin::Mutex` is not
// interrupt-safe, so the queue must not be used from an interrupt handler.
// Exactly one backend is required.
#[cfg(feature = "std")]
use parking_lot::Mutex;
#[cfg(all(not(feature = "std"), feature = "spin"))]
use spin::Mutex;
#[cfg(not(any(feature = "std", feature = "spin")))]
compile_error!(
    "fast-steal needs a lock backend: enable the default `std` feature, or `spin` for `no_std`"
);

/// What [`TaskQueue::steal`] did with the caller's task.
///
/// Reported instead of a `bool` so the three cases stay distinguishable. A
/// value the queue never handed out is a programming error; a worker the queue
/// has deregistered is simply leaving, and that is a normal race with a shrink,
/// [`cancel_task`](TaskQueue::cancel_task), a liveness sweep, or an earlier
/// `NoWork` -- not a misuse. Both used to look like `false`, so a caller the
/// queue had already deregistered was indistinguishable from an empty queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[must_use]
pub enum StealOutcome {
    /// `task` now holds fresh work and the worker is registered against it.
    Refilled,
    /// The worker was registered but nothing was stealable: `waiting` held no
    /// usable (non-empty) task, and no registered cursor could be split or take
    /// another speculative sharer. It has been deregistered as a side effect (it
    /// is leaving), and that is permanent: no later call re-registers *this*
    /// worker, and `steal` reports [`Unregistered`](StealOutcome::Unregistered)
    /// for the same `ArmedTask` from then on. Only a later
    /// [`set_threads`](TaskQueue::set_threads) can restart or top up the pool,
    /// and the worker it spawns through
    /// [`Executor::execute`](crate::Executor::execute) is a **new** one. Any
    /// live worker still in the pool can pick up work added later by
    /// [`add`](TaskQueue::add) on its next [`steal`](TaskQueue::steal); only
    /// when no live worker remains must the caller wait for `set_threads`.
    NoWork,
    /// The queue holds no registration for the identity of the `ArmedTask` the
    /// caller passed: the worker is not registered (never was, or has already
    /// left through `NoWork`, a shrink, [`cancel_task`](TaskQueue::cancel_task),
    /// or a liveness sweep). No live registration is deregistered, no work is
    /// handed out, and the binding `*task` is not replaced. The entry sweep
    /// still runs before authentication, though: dead registrations are dropped
    /// and a dead owner's unclaimed remainder is moved to `waiting`. If the
    /// caller is a deregistered alias still sharing that dead owner's cursor,
    /// the sweep `take`s the cursor, so the range the caller observes through
    /// `get()` may become empty even though the outcome is `Unregistered` (the
    /// cursor belonged to the dead registration, not to the caller).
    Unregistered,
}

/// A concurrent work-stealing queue that manages a set of [`Task`]s.
///
/// Workers created by [`Executor::execute`] call [`steal`](TaskQueue::steal) to obtain
/// new work when their current task is exhausted. The queue supports splitting,
/// speculative execution, and dynamic thread adjustment.
pub struct TaskQueue<H: Handle> {
    inner: Arc<Mutex<TaskQueueInner<H>>>,
}
/// Shows the pool sizes only, never the handles: a `Handle` implementation is
/// not required to be `Debug`, and the queue is the wrong place to print
/// runtime-specific state.
///
/// `running` is the number of *registered* workers, which includes ones that
/// have died but not yet been swept; it is not the live pool size.
///
/// Uses `try_lock`, so formatting the queue from inside a queue operation (a
/// panic message while the lock is held, for example) reports `<locked>` instead
/// of deadlocking on a non-reentrant lock.
impl<H: Handle> fmt::Debug for TaskQueue<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut dbg = f.debug_struct("TaskQueue");
        match self.inner.try_lock() {
            Some(guard) => dbg
                .field("running", &guard.running.len())
                .field("waiting", &guard.waiting.len())
                .field("cancelled", &guard.cancelled.len()),
            None => dbg.field("lock", &"<locked>"),
        };
        dbg.finish()
    }
}
impl<H: Handle> Clone for TaskQueue<H> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}
struct TaskQueueInner<H: Handle> {
    running: VecDeque<(Task, H)>,
    waiting: VecDeque<Task>,
    /// Cancelled twins kept only for the speculative-sharer count.
    ///
    /// [`cancel_task`](TaskQueue::cancel_task) must deregister a twin so it is
    /// neither a growth target nor swept as an orphan, but `Handle::abort` is
    /// cooperative: the worker can keep claiming from the shared cursor until it
    /// observes the signal. These clones share that twin's identity and alive
    /// flag, so [`live_sharers`](TaskQueueInner::live_sharers) still counts the
    /// worker while it may claim. They are never growth victims, never own a
    /// cursor for [`sweep_dead`](TaskQueueInner::sweep_dead), and are pruned once
    /// the worker dies.
    cancelled: VecDeque<Task>,
    /// Test-only hook run after [`grow`](TaskQueueInner::grow) or
    /// [`steal`](TaskQueue::steal) has picked the fattest cursor and before it
    /// tries that cursor's split. A test uses it to claim from the cursor in
    /// between, so the split sees a stale snapshot and the fallback has to find
    /// another cursor. Production never installs one.
    ///
    /// Single-threaded only: the hook is one `FnMut`, taken out of the field
    /// while it runs, so a concurrent `steal`/`grow` would see `None` and
    /// silently skip it. It must not re-enter the queue (the lock is held) and
    /// may run more than once per `steal` call, because the `NoWork` retry loop
    /// runs the split search again. A panicking hook loses the boxed value for
    /// good.
    #[cfg(test)]
    before_split: Option<Box<dyn FnMut() + Send>>,
    /// Test-only hook run at the top of [`steal`](TaskQueue::steal), right after
    /// the entry sweep. A test uses it to kill a peer in the window between that
    /// sweep and the victim search. Production never installs one.
    ///
    /// The same single-threaded, non-reentrant, panic-loses-the-hook caveats as
    /// the `before_split` field apply.
    #[cfg(test)]
    after_sweep: Option<Box<dyn FnMut() + Send>>,
}

/// Returns the range of a spawn that unwound to `waiting`.
///
/// Growth takes a range out of `waiting` (or splits it off a running task)
/// before calling [`Executor::execute`], and registers the returned handle only
/// afterwards. An unwind from `execute` therefore drops the [`ArmedTask`] -- and
/// the range it still holds -- before the queue has any record of it, so no
/// liveness sweep could ever find it. This guard observes the same cursor and
/// puts the unclaimed remainder back on unwind. A panic *before* the spawn
/// therefore loses nothing. A span a worker the executor had already spawned
/// claimed is past the cursor and cannot be re-queued, exactly as it is with a
/// cooperative abort; the worker itself may still publish it.
struct ReclaimOnUnwind<'a> {
    waiting: &'a mut VecDeque<Task>,
    /// An observing handle of the [`ArmedTask`] moved into `execute`.
    observer: Task,
    /// Cleared once `execute` returned normally, before the spawn is registered.
    disarmed: bool,
}

impl Drop for ReclaimOnUnwind<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        if let Some(range) = self.observer.take() {
            self.waiting.push_back(Task::new(range));
        }
    }
}

impl<H: Handle> TaskQueueInner<H> {
    /// The running task with the most work left, optionally excluding `exclude`.
    fn fattest(&self, exclude: Option<&Task>) -> Option<Task> {
        self.running
            .iter()
            .map(|(task, _)| task)
            .filter(|task| task.is_alive() && exclude.is_none_or(|e| !task.same_cursor(e)))
            .max_by_key(|task| task.remain())
            .cloned()
    }
    /// Splits the fattest live cursor, falling back to every other one when that
    /// cursor's snapshot has gone stale.
    ///
    /// [`fattest`](TaskQueueInner::fattest) reads `remain` from a snapshot, but
    /// the cursor's owner can claim between that read and `split_two`, shrinking
    /// the remainder below `min_chunk_size`. Stopping at that one refusal would
    /// retire a `steal` caller with `NoWork` -- permanently -- or end growth while
    /// a smaller cursor still splits, so every live cursor is tried, fattest
    /// first. `remain` is read once per candidate: it is shared and other workers
    /// claim from it concurrently, so a sort over a live value would feed the sort
    /// an inconsistent ordering. The snapshot is only a hint about which cursor to
    /// try first anyway.
    fn split_any(&self, exclude: Option<&Task>, min_chunk_size: u64) -> Option<Range<u64>> {
        let mut candidates: Vec<_> = self
            .running
            .iter()
            .map(|(task, _)| task)
            .filter(|task| task.is_alive() && exclude.is_none_or(|e| !task.same_cursor(e)))
            .map(|task| (task.remain(), task))
            .collect();
        candidates.sort_unstable_by_key(|(remain, _)| core::cmp::Reverse(*remain));
        candidates
            .into_iter()
            .find_map(|(_, task)| task.split_two(min_chunk_size))
    }
    /// Number of live registrations sharing `task`'s progress cursor.
    ///
    /// This is what the speculative cap must count. Sizing the cursor's `Arc`
    /// refcount instead would also count dead registrations and plain identity
    /// clones held by observers, both of which inflate the count without putting
    /// another worker on the cursor.
    ///
    /// All three lists are scanned, and liveness is what decides. A shrink does
    /// not kill the worker it deregisters: [`Handle::abort`] is cooperative, so it
    /// signals the worker and pushes that worker's **own registration** onto
    /// `waiting` while the `ArmedTask` still claims from the shared cursor. Until
    /// the aborted worker observes the signal and drops its value, that `waiting`
    /// entry is a live sharer of its twin's cursor. On the
    /// [`steal`](TaskQueue::steal) path such an entry never reaches the share
    /// search, though: the drain at the top of `steal` takes the shared range
    /// over on a fresh cursor, which is safer than counting the parked worker and
    /// leaving it behind. The `waiting` term is therefore zero there; it is kept
    /// as a belt-and-braces count for a direct
    /// [`shareable`](TaskQueueInner::shareable) call (the tests do that), so the
    /// cap stays correct even if a future caller skips the drain.
    /// [`cancel_task`](TaskQueue::cancel_task) has the same window, but it must
    /// remove the twin from `running`; it parks a clone in `cancelled` for exactly
    /// this count, and the clone shares the worker's alive flag so it stops
    /// counting when the worker dies. A reclaimed range (`Task::new` built from a
    /// `take`) starts dead, as does a task added by a caller, so neither counts.
    ///
    /// No twin is counted twice: a registration lives in exactly one list (the
    /// shrink `drain`s it out of `running` before pushing it onto `waiting`, and
    /// `cancel_task` removes it from `running` as it pushes the clone), and
    /// [the sweeps](TaskQueueInner::sweep_dead) rebuild reclaimed work as a fresh,
    /// dead `Task`. The one way to alias an entry across the lists is a caller
    /// that violates [`add`](TaskQueue::add)'s precondition by handing over a
    /// live worker's handle, which can only make the count too high and therefore
    /// sharing more conservative.
    fn live_sharers(&self, task: &Task) -> usize {
        let shares = |registered: &Task| registered.is_alive() && registered.same_cursor(task);
        self.running
            .iter()
            .filter(|(registered, _)| shares(registered))
            .count()
            + self
                .waiting
                .iter()
                .filter(|registered| shares(registered))
                .count()
            + self
                .cancelled
                .iter()
                .filter(|registered| shares(registered))
                .count()
    }
    /// The live registration that can take another speculative sharer and has the
    /// most work left, excluding the caller's cursor.
    ///
    /// [`fattest`](TaskQueueInner::fattest) answers *where the most work is*, but
    /// the speculative cap is per cursor: the fattest one can already be full
    /// while a smaller one still has room. Splitting also tries every cursor,
    /// because a snapshot's fattest can shrink before its split lands. Ending
    /// either search in `NoWork` retires the calling worker for good.
    ///
    /// Only `running` entries are victims: a `waiting` registration has no worker
    /// the queue can point the caller at (a live one is a shrink-aborted
    /// registration whose worker is leaving; its cursor is either its own or a
    /// surviving twin's, and either way the caller's `waiting` drain in
    /// [`steal`](TaskQueue::steal) takes it over with `take` before this search
    /// runs). A live parked registration still counts as a sharer through
    /// [`live_sharers`](TaskQueueInner::live_sharers); that term is a
    /// belt-and-braces check for a direct call, not a state the `steal` path
    /// reaches.
    ///
    /// `max_speculative <= 1` admits nobody: the victim is itself a live
    /// registration on its cursor, so it already counts as one sharer.
    fn shareable(&self, exclude: &Task, max_speculative: usize) -> Option<Task> {
        if max_speculative <= 1 {
            return None;
        }
        self.running
            .iter()
            .map(|(task, _)| task)
            .filter(|task| {
                task.is_alive()
                    && !task.same_cursor(exclude)
                    && task.remain() > 0
                    && self.live_sharers(task) < max_speculative
            })
            .max_by_key(|task| task.remain())
            .cloned()
    }
    /// Drops dead registrations, returning an *orphaned* range to `waiting`.
    ///
    /// The sweep works in rounds, each over one snapshot of `running`. A round
    /// takes one snapshot pass over the entries -- the short-circuiting `all`
    /// check that decides whether there is work to do is an extra read, not a
    /// classification -- and builds both the dead indices and the set of cursors
    /// a live registration still owns from that one pass; the dead entries are
    /// then removed, and the next round takes a fresh snapshot. The sweep returns
    /// as soon as a snapshot finds no dead entry, so
    /// every entry left in `running` was alive when the last round read it (one
    /// that dies afterwards is simply a live worker that exited; the next sweep
    /// collects it). A death *between* a snapshot and the removals is therefore
    /// collected by the next round instead of leaving a zombie behind: reading
    /// liveness in two passes -- dead from one, owned cursors from the other --
    /// would leave such an entry neither reclaimed nor recorded as owning its
    /// cursor, while every caller here treats `running.len()` as the live pool.
    /// At most one round per entry is needed, because every round that is not the
    /// last removes at least one.
    ///
    /// Each round makes one snapshot of `running`, not a partition pass: the
    /// alive flags are read once and yield both the dead indices and the set of
    /// cursors a live registration still owns; only then are the dead entries
    /// removed -- in reverse index order, so the earlier removals do not shift the
    /// ones still to come -- and their cursors examined against the live set,
    /// which also includes live registrations parked in `waiting`. The queue is
    /// the last owner of an orphaned registration's task, so dropping the entry
    /// would lose work a surviving worker could still do: the unclaimed remainder
    /// is `take`n into `waiting` first.
    ///
    /// A dead speculative twin whose cursor is still shared with a *live*
    /// registration is not orphaned. That live peer is still claiming from the
    /// cursor, so the remainder is left with it instead of being reclaimed. If no
    /// live registration owns the cursor, the first dead arm's `take` reclaims it
    /// and the rest come back empty.
    ///
    /// This is an overhead choice, not a correctness one. `take` only lowers
    /// `end` to `start`, and a worker advances `start` *before* it executes the
    /// span, so a reclaimed cursor can never re-queue work the peer has already
    /// claimed, let alone run it twice: the peer's next claim simply comes back
    /// `Exhausted`. What reclaiming would cost is one refill for that peer — a
    /// `steal` round-trip for work it could have gone on claiming in place — and
    /// a pointless detour of the range through `waiting`.
    ///
    /// Registrations that die together cannot double-queue one cursor: the first
    /// `take` empties it and the rest come back `None`, so only one range is
    /// returned.
    ///
    /// Returns whether this sweep moved at least one unclaimed range into
    /// `waiting` -- that is, whether it made work newly findable there. Dropping
    /// a dead registration is *not* enough, and two common cases of that removal
    /// report `false`: its cursor was already empty (`take` returns `None`, so the
    /// sweep reclaims nothing), or its remainder is still owned by a live
    /// registration that `live_cursors` found (in `running` or parked in
    /// `waiting`), so the range stays with that peer instead of being reclaimed.
    /// `false` therefore says nothing about whether a live worker remains after
    /// the sweep; ask `running` for that.
    ///
    /// `cancelled` entries are pruned here and nowhere else. They are not cursor
    /// owners: [`cancel_task`](TaskQueue::cancel_task) leaves the cursor with the
    /// caller's registration, which is the owner `live_cursors` sees. That owner
    /// can die before the aborted twin observes its signal; the cursor is then
    /// orphaned even though the cancelled worker is still alive, so the remainder
    /// is reclaimed into `waiting` and the twin's next claim comes back
    /// `Exhausted`. Reclaiming is safe (`take` cannot re-queue a claimed span),
    /// and the work waits for the next `steal` or growth instead of being lost. A
    /// live `cancelled` entry stays only to keep
    /// [`live_sharers`](TaskQueueInner::live_sharers) honest until its aborted
    /// worker has actually observed the abort; dropping a dead one loses nothing,
    /// because the queue never relied on it to hold a cursor.
    fn sweep_dead(&mut self) -> bool {
        self.cancelled.retain(Task::is_alive);
        // Accumulated across rounds: a sweep can drop several dead entries and
        // still reclaim nothing (every cursor empty or owned by a live peer).
        let mut reclaimed_any = false;
        loop {
            // The common sweep has nothing to do: one short-circuiting scan and
            // no allocation.
            if self.running.iter().all(|(task, _)| task.is_alive()) {
                // Only an earlier round can have reclaimed here, and there is no
                // earlier round on the first pass, so a sweep with nothing to do
                // reports `false`.
                return reclaimed_any;
            }
            // One snapshot: `dead` and `live_cursors` come from this single pass,
            // so an entry that dies after it is left for the next round rather
            // than being recorded as a live owner of its cursor.
            let mut dead = Vec::new();
            let mut live_cursors = BTreeSet::new();
            for (i, (task, _)) in self.running.iter().enumerate() {
                if task.is_alive() {
                    live_cursors.insert(task.cursor_key());
                } else {
                    dead.push(i);
                }
            }
            // `waiting` can hold a live registration too: a shrink parks the
            // aborted worker's own handle there while that worker may still be
            // claiming from its shared cursor (abort is cooperative). Such a
            // cursor still has an owner, exactly as `live_sharers` counts it;
            // reclaiming its remainder would race the parked worker's next claim
            // (which comes back empty) and send the work through `waiting` for no
            // gain. Dead entries (reclaimed ranges, plain adds) stay out:
            // liveness is what decides.
            live_cursors.extend(
                self.waiting
                    .iter()
                    .filter(|task| task.is_alive())
                    .map(Task::cursor_key),
            );
            // The scan above saw a dead entry, and the alive flag only ever goes
            // from true to false. Each round therefore removes at least one entry
            // and the loop ends within `running.len()` rounds.
            debug_assert!(!dead.is_empty(), "liveness is monotone");
            for i in dead.into_iter().rev() {
                let Some((task, handle)) = self.running.remove(i) else {
                    continue;
                };
                if !live_cursors.contains(&task.cursor_key())
                    && let Some(range) = task.take()
                {
                    // Write the reclaimed range straight back to `waiting` before
                    // the entry's handle is dropped: a panicking `Handle::drop`
                    // must not take an already-reclaimed range down with it. Dead
                    // entries not reached before the panic stay in `running` for
                    // the next sweep.
                    self.waiting.push_back(Task::new(range));
                    reclaimed_any = true;
                }
                drop(handle);
            }
        }
    }
    /// Hands one claimed `range` to `executor` and registers the returned handle.
    ///
    /// The caller has already removed `range` from the queue -- `take`n out of
    /// `waiting` or split off a running task (fattest first, falling back to the
    /// other cursors when that snapshot is stale) -- so the range exists
    /// nowhere but in the value passed here. [`ReclaimOnUnwind`] is what keeps an
    /// [`Executor::execute`] panic from destroying it: `execute` has no way to
    /// refuse a spawn and its contract forbids panicking, but a caller that
    /// breaks that contract should still not cost the queue a range no sweep can
    /// find.
    fn spawn<E: Executor<Handle = H>>(
        &mut self,
        range: Range<u64>,
        executor: &E,
        queue: &TaskQueue<H>,
    ) {
        let armed = ArmedTask::new(range);
        let registered = armed.handle();
        let mut reclaim = ReclaimOnUnwind {
            waiting: &mut self.waiting,
            observer: registered.clone(),
            disarmed: false,
        };
        let handle = executor.execute(armed, queue.clone());
        reclaim.disarmed = true;
        drop(reclaim);
        self.running.push_back((registered, handle));
    }
    /// Runs and restores the test-only hook installed through
    /// `TaskQueue::set_before_split_hook`.
    #[cfg(test)]
    fn run_before_split_hook(&mut self) {
        let mut hook = self.before_split.take();
        if let Some(hook) = hook.as_mut() {
            hook();
        }
        self.before_split = hook;
    }
    /// Runs and restores the test-only hook installed through
    /// `TaskQueue::set_after_sweep_hook`.
    #[cfg(test)]
    fn run_after_sweep_hook(&mut self) {
        let mut hook = self.after_sweep.take();
        if let Some(hook) = hook.as_mut() {
            hook();
        }
        self.after_sweep = hook;
    }
    /// Spawns workers until `threads` is reached: first from `waiting`, then by
    /// splitting running ranges, fattest first.
    ///
    /// Shared by the growth branch of [`set_threads`](TaskQueue::set_threads) and
    /// by its post-shrink top-up. Every spawn is registered unconditionally; a
    /// runtime that drops the value inline leaves a dead registration whose range
    /// a later sweep reclaims.
    fn grow<E: Executor<Handle = H>>(
        &mut self,
        threads: usize,
        min_chunk_size: u64,
        executor: &E,
        queue: &TaskQueue<H>,
    ) {
        // Same filter and cursor handshake as `steal`'s waiting drain: claim
        // each range with `take`, skipping exhausted tasks instead of spending a
        // spawn slot on them. Taking the range also dedupes registrations that
        // alias one cursor -- the first empties it, the rest come back empty.
        while self.running.len() < threads
            && let Some(task) = self.waiting.pop_front()
        {
            let Some(range) = task.take() else {
                continue;
            };
            // The worker's lifetime travels with the value moved into `execute`;
            // the queue registers a plain handle of the same identity, which
            // reads the same alive flag without owning it.
            self.spawn(range, executor, queue);
        }
        while self.running.len() < threads {
            let Some(steal_task) = self.fattest(None) else {
                break;
            };
            #[cfg(test)]
            self.run_before_split_hook();
            // The fattest cursor can refuse to split when its owner claimed
            // between the snapshot above and this call. That refusal must not end
            // growth: a smaller cursor may still split, and this call is often the
            // only chance to reach `threads`.
            let Some(range) = steal_task
                .split_two(min_chunk_size)
                .or_else(|| self.split_any(None, min_chunk_size))
            else {
                break;
            };
            self.spawn(range, executor, queue);
        }
    }
}

/// A claimed span whose publication is still pending, returned by
/// [`TaskQueue::claim_guarded`].
///
/// Claiming advances the shared cursor past the span before the worker has
/// published it. If the worker's future is dropped in that window (a tokio
/// abort, a `JoinSet` drop, a runtime shutdown), the span would otherwise be
/// lost: the cursor already moved past it and no worker could claim it again.
/// This guard closes that hole. Call [`commit`](ClaimGuard::commit) once the
/// span has been handed to its sink (a successful send); if the guard is
/// dropped without committing, its [`Drop`] re-queues the span so another
/// worker picks it up.
///
/// The re-queue goes through a [`Weak`] to the queue's inner state: if the
/// queue itself is already gone (the session was torn down), the upgrade fails
/// and the drop is a no-op. There is no separate abandoned/inflight bookkeeping
/// and no extra lock -- an uncommitted span simply returns to `waiting`.
///
/// Correctness rests on two facts: the CAS in the claim hands each span to
/// exactly one worker per session, and the commit happens *after* the span
/// reaches the sink. So anything already in the sink was committed (never
/// re-queued), and anything re-queued never reached the sink -- re-downloading
/// it cannot overlap a delivered span.
///
/// Not `Clone`: the guard owns the span exclusively, so it is re-queued at most
/// once.
#[must_use = "dropping a ClaimGuard without committing re-queues its span"]
pub struct ClaimGuard<H: Handle> {
    inner: Weak<Mutex<TaskQueueInner<H>>>,
    span: Range<u64>,
    last: bool,
    committed: bool,
}
impl<H: Handle> ClaimGuard<H> {
    /// The span this guard claimed.
    #[must_use]
    pub fn span(&self) -> Range<u64> {
        self.span.clone()
    }
    /// Whether the claim consumed the rest of the range ([`Claim::Last`]), so
    /// the caller can keep its existing deregistration timing.
    #[must_use]
    pub const fn is_last(&self) -> bool {
        self.last
    }
    /// Marks the span as published. Consumes the guard so its [`Drop`] does not
    /// re-queue the span. No queue operation and no lock: just flips a flag and
    /// lets the value drop normally.
    pub fn commit(mut self) {
        self.committed = true;
    }
}
impl<H: Handle> Drop for ClaimGuard<H> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // The queue may already be gone (session teardown); then there is
        // nothing to re-queue into and the drop is harmless.
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut guard = inner.lock();
        guard.waiting.push_back(Task::new(self.span.clone()));
    }
}

impl<H: Handle> TaskQueue<H> {
    /// Creates a queue from an iterator of `start..end` ranges, each wrapped in its
    /// own [`Task`].
    ///
    /// Ranges are independent units: two that overlap are executed twice, each
    /// through its own cursor, and nothing detects the overlap. The "no unit runs
    /// twice" guarantee applies within one cursor; a caller that builds ranges
    /// from progress bookkeeping must keep them disjoint.
    ///
    /// # Panics
    /// Panics if any range is inverted (`start > end`), via [`Task::new`].
    pub fn new(tasks: impl Iterator<Item = Range<u64>>) -> Self {
        let waiting: VecDeque<_> = tasks.map(Task::new).collect();
        Self {
            inner: Arc::new(Mutex::new(TaskQueueInner {
                // `running` starts empty: pre-sizing it to `waiting.len()` would
                // allocate a slot per pending task that no worker has claimed.
                running: VecDeque::new(),
                waiting,
                cancelled: VecDeque::new(),
                #[cfg(test)]
                before_split: None,
                #[cfg(test)]
                after_sweep: None,
            })),
        }
    }
    /// Appends a [`Task`] to the waiting queue so a future
    /// [`steal`](TaskQueue::steal) or [`set_threads`](TaskQueue::set_threads) can
    /// pick it up.
    ///
    /// Before appending, dead registrations are swept and their orphaned
    /// unclaimed ranges join `waiting` (see [`steal`](TaskQueue::steal), which
    /// does the same), so an `add` after a worker panicked does not leave that
    /// worker's range stranded behind a live-looking entry. A dead speculative
    /// twin's range is not stranded either: a live peer in `running` or `waiting`
    /// still owns that cursor and keeps it. A `cancelled` clone is not such a
    /// peer, so a twin whose owner is already gone has already had its range
    /// reclaimed into `waiting` by the sweep.
    ///
    /// Returns `true` if at least one worker **in `running`** is currently live
    /// (so the task will be picked up on that worker's next [`steal`](TaskQueue::steal)), or
    /// `false` if `running` holds no live worker — in which case the task stays
    /// stranded in `waiting` until a [`set_threads`](TaskQueue::set_threads) call
    /// spawns a worker to rescue it. A live entry parked in `waiting` (only a
    /// shrink puts one there) or in `cancelled` does **not** count: those
    /// registrations belong to workers that have already been signalled and are
    /// leaving.
    ///
    /// The return value is **best effort**: it reports whether a live worker
    /// exists at the moment of the call, not that one will call `steal` again. A
    /// worker that is alive and registered but will never call `steal` again (its
    /// future is already being dropped, or it is about to be aborted) still
    /// counts, and the task then waits for `set_threads`.
    ///
    /// # Precondition
    ///
    /// `task` must be a cursor the queue has not handed to any worker yet —
    /// usually a fresh [`Task::new`]. A [`Task`] handle of a worker that is still
    /// running (e.g. one obtained from
    /// [`ArmedTask::handle`](crate::ArmedTask::handle)) is accepted but wrong:
    /// the next [`steal`](TaskQueue::steal) or growth `take`s the cursor's whole
    /// remainder for another worker, emptying it underneath its live owner,
    /// whose next [`claim_guarded`](TaskQueue::claim_guarded) then reports
    /// `None`.
    ///
    /// The range must also be disjoint from every pending and running range: two
    /// cursors over the same bytes are two units and both execute. Deduplication
    /// only covers aliases of one cursor (the `take` handshake), not overlapping
    /// ranges.
    #[must_use]
    pub fn add(&self, task: Task) -> bool {
        let mut guard = self.inner.lock();
        guard.sweep_dead();
        guard.waiting.push_back(task);
        // The sweep's last snapshot found no dead entry, so everything left in
        // `running` is alive: this is the "a live worker remains" answer the
        // sweep used to compute for every caller.
        !guard.running.is_empty()
    }
    /// Claims a span from `task` and returns it wrapped in a [`ClaimGuard`] that
    /// re-queues the span if it is dropped before
    /// [`commit`](ClaimGuard::commit).
    ///
    /// This is the crate's atomic CAS claim plus a publication guard: the claim
    /// is unchanged, but the returned guard owns the span until the caller
    /// confirms it reached its sink. A worker future dropped between the claim
    /// and the publish (a hard abort, a runtime shutdown) drops the guard
    /// uncommitted, and its `Drop` puts the span back into `waiting` for
    /// another worker -- closing the claim→publish hole that a bare claim leaves
    /// open. Call `commit` right after the successful send/write.
    ///
    /// Returns `None` for [`Claim::Exhausted`] (nothing claimable); otherwise a
    /// guard whose [`is_last`](ClaimGuard::is_last) mirrors [`Claim::Last`] so
    /// the caller can keep its deregistration timing.
    ///
    /// `task` is borrowed, not consumed: the claim only reads and CAS-advances
    /// the shared cursor, so the worker keeps owning its [`ArmedTask`].
    #[must_use]
    pub fn claim_guarded(&self, task: &ArmedTask, start: u64, bias: u64) -> Option<ClaimGuard<H>> {
        let (span, last) = match task.safe_add_start(start, bias) {
            Claim::Span(span) => (span, false),
            Claim::Last(span) => (span, true),
            Claim::Exhausted => return None,
        };
        Some(ClaimGuard {
            inner: Arc::downgrade(&self.inner),
            span,
            last,
            committed: false,
        })
    }
    /// Tries to refill `task` with more work for the worker that owns it.
    ///
    /// The caller's *identity* is the `ArmedTask` it passes: the value the queue
    /// moved into [`Executor::execute`](crate::Executor::execute), which is not
    /// cloneable and therefore cannot be produced by anyone else. `steal` finds
    /// the caller's registration by that identity (`same_identity`, not the
    /// cursor range) and refills it. The function first hands out a
    /// pending task from the waiting queue; if none is available it tries to
    /// halve the busiest running task via `Task::split_two` (when each half would
    /// still be at least `min_chunk_size` long). That choice is a snapshot: its
    /// owner may claim from the cursor before the split lands, shrinking the
    /// remainder below the threshold, so a refused split there simply moves on to
    /// the other cursors, fattest first, instead of concluding that nothing is
    /// splittable. If no cursor splits and `max_speculative > 1`, it shares the
    /// cursor of the busiest running task that still has room for another sharer
    /// (`live_sharers < max_speculative`). The busiest cursor can already be at
    /// the cap while a smaller one is not, so every cursor is tried before the
    /// worker is deregistered.
    ///
    /// `min_chunk_size` is clamped to at least 1, so a caller passing `0` (e.g. an
    /// option that was never set) still splits down to single items rather than
    /// reaching `Task::split_two`'s zero-minimum refusal.
    ///
    /// `max_speculative` caps the number of workers that share one progress cursor.
    /// It is compared against the count of *live registrations* sharing that
    /// cursor, wherever they are parked: dead entries and observer clones do not
    /// count, and neither does a reclaim-rebuilt `waiting` task, but a live
    /// registration a shrink parked in `waiting` **does** count. Its
    /// [`Handle::abort`] is cooperative, so that worker keeps claiming from the
    /// shared cursor until it observes the signal, and a new sharer admitted
    /// without it would be one worker past the cap. In practice `steal` drains
    /// `waiting` before it shares, so such a registration is handed over with
    /// `take` instead of being left on the cursor (see `shareable`).
    /// `<= 1` disables sharing entirely, so a peer too small to split is left
    /// alone and the caller gets [`NoWork`](StealOutcome::NoWork).
    ///
    /// # Preconditions
    ///
    /// - **`task` must be the value this queue handed the worker.** It is the
    ///   [`ArmedTask`] moved into
    ///   [`Executor::execute`](crate::Executor::execute); the queue keeps a
    ///   [`Task`] handle of the same identity alongside and replaces it on a
    ///   refill. `steal` looks that registration up by identity under the queue
    ///   lock, so an `ArmedTask` the queue never registered -- a fresh value, or
    ///   the value of a worker that has already left -- reports
    ///   [`Unregistered`](StealOutcome::Unregistered): no live registration is
    ///   deregistered, no work is handed out, and the binding `*task` is not
    ///   replaced. The entry sweep still runs before authentication, so a dead
    ///   owner's shared cursor may be `take`n into `waiting`, emptying what a
    ///   deregistered alias observes through `get()` (see the `Unregistered`
    ///   outcome below).
    ///   There is nothing to pair against: the registration *is* the caller's
    ///   current task, so "not registered" and "registered against another task"
    ///   are the same answer. Identity is what counts (`same_identity`): sharing
    ///   the progress cursor is not enough, because a speculative twin has its
    ///   own registration.
    /// - **`task` should be exhausted.** Once the caller is authenticated,
    ///   whatever is still unclaimed in its task is first taken and put back
    ///   into the queue, whatever the outcome, so a caller that skips this
    ///   precondition loses no work; it is still a misuse, because the range is
    ///   handed out again while the caller may believe it owns it. For a
    ///   speculative twin this reclaim empties the *shared* cursor, so a peer
    ///   that had not drained it yet sees its remaining range vanish and must
    ///   call `steal` again. A refill then **overwrites `*task`**: the `waiting`
    ///   and split branches install a brand-new `ArmedTask`, dropping the caller's
    ///   value -- and with it the worker's old identity; the speculative-share
    ///   branch instead rebinds the caller's own value, so its lifetime (the
    ///   shared alive flag) survives while its cursor becomes the peer's. Its
    ///   *identity* does not: `share_state` builds a new `TaskInner`, so
    ///   `same_identity` is false across a share.
    ///
    /// A dead registration is swept before the caller is authenticated: its
    /// unclaimed range joins `waiting` (unless a live registration in `running` or
    /// `waiting` still owns that cursor, which keeps it), exactly as in
    /// [`set_threads`](TaskQueue::set_threads). Without that, a worker that
    /// panicked would leave its range stranded behind an entry the liveness scan
    /// skips. Leaving a shared cursor to the peer is an overhead choice, not a
    /// correctness one: `take` cannot re-queue a claimed span (see `sweep_dead`
    /// for why).
    ///
    /// Returns a [`StealOutcome`] describing the three possible outcomes:
    /// - [`Refilled`](StealOutcome::Refilled): `*task` now holds fresh work (the
    ///   previous value is overwritten, see above) and the worker's registration
    ///   is re-pointed at it. "Fresh" is what the queue handed out, not a
    ///   guarantee that work remains: a speculative twin can drain the shared
    ///   cursor before the caller looks again.
    /// - [`NoWork`](StealOutcome::NoWork): the worker was registered, but
    ///   nothing was stealable -- `waiting` held no usable (non-empty) task, and
    ///   no cursor could be split or take another sharer. It is *deregistered* as
    ///   a side effect -- finding no work means it is leaving -- and that
    ///   registration is gone for good: no call re-registers it, so only a later
    ///   [`set_threads`](TaskQueue::set_threads) can bring the pool back up, by
    ///   spawning new workers. `*task` is
    ///   left exhausted: the reclaim above found nothing, and a successful
    ///   reclaim always ends in [`Refilled`](StealOutcome::Refilled) instead,
    ///   because the non-empty range it puts back into `waiting` is reached by
    ///   the drain below. Before retiring the caller, `steal` sweeps once more
    ///   and retries the whole search if that sweep moved a range into
    ///   `waiting`: a peer that died after the entry sweep would otherwise leave
    ///   its range stranded behind a dead registration, with the last live worker
    ///   deregistered next to it. A sweep that only dropped a dead registration
    ///   without reclaiming anything is not retried -- it cannot make a cursor
    ///   splittable or shareable, since every search skips dead entries -- but the
    ///   caller's cached index is refreshed first, so retirement removes the
    ///   caller's own registration rather than a shifted live one. That sweep
    ///   narrows the window but cannot close it: a peer that dies after its last
    ///   liveness read, but before the caller's registration is removed, still
    ///   leaves a dead entry (and its unclaimed range) behind with no live worker
    ///   left to sweep it. The range then waits for the next
    ///   [`add`](TaskQueue::add) or [`set_threads`](TaskQueue::set_threads); a
    ///   caller that must not end a session with unreclaimed work should grow the
    ///   pool once more after the last worker reports `NoWork`.
    /// - [`Unregistered`](StealOutcome::Unregistered): no registration has this
    ///   `ArmedTask`'s identity. That is a worker that has already left (a
    ///   previous `NoWork`, a shrink, [`cancel_task`](TaskQueue::cancel_task), a
    ///   liveness sweep), or a value the queue
    ///   never handed out; the queue cannot tell those apart and need not, because
    ///   neither is a live worker. No live registration is deregistered, no work
    ///   is handed out, and the binding `*task` is not replaced. The entry sweep
    ///   above still ran before authentication, so dead registrations may have
    ///   been dropped and a dead owner's unclaimed remainder moved to `waiting`.
    ///   If the caller is a deregistered alias still sharing that dead owner's
    ///   cursor, the sweep `take`s the cursor, so the range the caller observes
    ///   through `get()` may become empty even though the outcome is
    ///   `Unregistered` (the cursor belonged to the dead registration, not to
    ///   the caller).
    pub fn steal(
        &self,
        task: &mut ArmedTask,
        min_chunk_size: u64,
        max_speculative: usize,
    ) -> StealOutcome {
        let min_chunk_size = min_chunk_size.max(1);
        let mut guard = self.inner.lock();
        guard.sweep_dead();
        #[cfg(test)]
        guard.run_after_sweep_hook();
        let Some(mut worker_idx) = guard
            .running
            .iter()
            .position(|(registered, _)| registered.same_identity(task.as_task()))
        else {
            return StealOutcome::Unregistered;
        };
        // The identity lookup *is* the authentication: the registration is the
        // caller's current task, so no separate id/task pairing can disagree.
        // `*task` is about to be overwritten. Hand anything it still holds back
        // to the queue so a caller that skipped the exhaustion precondition
        // cannot silently drop a range. Other handles on that cursor may exist --
        // the queue's registration and a speculative twin's peer -- but none of
        // them can claim what this `take` removed: they all share the cursor and
        // `take` emptied it.
        if let Some(range) = task.as_task().take() {
            guard.waiting.push_back(Task::new(range));
        }
        loop {
            let mut found = false;
            while let Some(new_task) = guard.waiting.pop_front() {
                // Exhausted (`None`) tasks are skipped, never handed to a worker.
                if let Some(range) = new_task.take() {
                    *task = ArmedTask::new(range);
                    found = true;
                    break;
                }
            }
            if !found && let Some(steal_task) = guard.fattest(Some(task.as_task())) {
                #[cfg(test)]
                guard.run_before_split_hook();
                if let Some(range) = steal_task.split_two(min_chunk_size) {
                    *task = ArmedTask::new(range);
                    found = true;
                }
            }
            if !found {
                // The fattest cursor's snapshot can be stale by the time the
                // split lands (its owner claimed in between). Trying every live
                // cursor, fattest first, keeps the common case above free of
                // allocation; this path only runs when that one split failed.
                if let Some(range) = guard.split_any(Some(task.as_task()), min_chunk_size) {
                    *task = ArmedTask::new(range);
                    found = true;
                }
            }
            // No cursor produced a split: every live remainder is below
            // `2 * min_chunk_size` at its current value, so sharing is the only
            // way left. The speculative cap is per cursor, and one cursor can
            // already be full while another still has room, so every shareable
            // cursor is tried before the caller is deregistered. `NoWork` retires
            // the worker for good, so refusing one here would shrink the pool
            // permanently while work was still available.
            if !found && let Some(steal_task) = guard.shareable(task.as_task(), max_speculative) {
                task.share_state(&steal_task);
                found = true;
            }
            if found {
                guard.running[worker_idx].0 = task.handle();
                return StealOutcome::Refilled;
            }
            // Nothing was stealable in this snapshot, but a peer can die between
            // the entry sweep and the searches above (`ArmedTask::drop` needs no
            // queue lock). Its registration would then sit in `running` as dead,
            // its range unreachable, while this caller -- possibly the last live
            // worker -- is retired by `NoWork`: the work would wait for an
            // external `add`/`set_threads`. Sweep again, and retry the whole
            // search only when that sweep moved a range into `waiting`: the next
            // round's drain pops it immediately and returns `Refilled`, so such a
            // retry cannot be wasted.
            //
            // A sweep that merely dropped a dead registration without reclaiming
            // anything is not worth a retry. `fattest` / `split_any` /
            // `shareable` skip dead registrations already, so removing one cannot
            // make any cursor splittable or shareable. `waiting` cannot have
            // grown on its own either: this loop holds the queue lock throughout,
            // and the drain at the top of this very round left it empty. Retrying
            // there would search exactly the same live state and find nothing.
            //
            // Removing a registration still shifts every later entry left, so the
            // cached `worker_idx` stops naming the caller even when nothing was
            // reclaimed. Re-find it whenever the sweep shrank `running`: the
            // retire path below removes `worker_idx`, and a stale one silently
            // deregisters whichever live worker shifted into that slot (losing its
            // unclaimed range), or removes nothing at all when the index is past
            // the end (`VecDeque::remove` returns `None`), leaving the caller
            // registered after it reported `NoWork`.
            // `reclaimed` decides only whether to search again, never whether the
            // index is still valid.
            //
            // Termination: each retry is paid for by one sweep that reclaimed, and
            // a reclaim requires removing at least one dead registration from
            // `running`. `running.len()` only shrinks while this lock is held
            // (nothing can push), so the number of retries is bounded by the
            // number of reclaims, which is bounded by the `running.len()` seen
            // when the loop was entered.
            let before = guard.running.len();
            let reclaimed = guard.sweep_dead();
            if guard.running.len() == before {
                // Nothing was removed: the cached index is still valid and no new
                // work can exist.
                break;
            }
            // At least one registration was removed, so entries after it shifted
            // left and `worker_idx` is stale. Re-find it before the retire path
            // can use it.
            let Some(idx) = guard
                .running
                .iter()
                .position(|(registered, _)| registered.same_identity(task.as_task()))
            else {
                // Unreachable: the caller's alive flag is owned by the `ArmedTask`
                // it passed in, and `sweep_dead` only removes dead registrations.
                // Answering `Unregistered` here would also be wrong -- the reclaim
                // above may already have moved this caller's remainder into
                // `waiting`, while `Unregistered` promises not to hand out work
                // or replace the binding (its entry sweep still runs).
                // Retiring by index is unsafe too: `worker_idx` may now name a
                // shifted live entry, so report `NoWork` without touching
                // `running`.
                debug_assert!(false, "a live caller's registration vanished");
                return StealOutcome::NoWork;
            };
            worker_idx = idx;
            if !reclaimed {
                // Only empty/dead registrations were dropped: no cursor became
                // splittable or shareable (the searches skip dead entries) and
                // `waiting` was drained at the top of this round, so another
                // search would find nothing.
                break;
            }
        }
        guard.running.remove(worker_idx);
        StealOutcome::NoWork
    }
    /// Adjusts the number of registered workers, spawning or aborting as needed.
    ///
    /// # What it actually does
    ///
    /// - **`threads` is the target for this call and an upper bound on how many
    ///   workers it may *register*.** It can stop short when `waiting` is empty
    ///   and no live range can be split (the fattest is tried first, then every
    ///   other cursor), so a `Some(())` return does
    ///   not promise that many live workers. Every spawn is registered
    ///   unconditionally (a value the runtime dropped is registered dead and
    ///   swept later), so the loop calls [`Executor::execute`](crate::Executor::execute)
    ///   only until `running` reaches `threads`. `set_threads(0, ..)` keeps one
    ///   worker rather than pausing
    ///   the pool, and there is no constant upper bound on the target: with
    ///   `min_chunk_size == 1` (or unset) the ceiling is `threads` or one worker
    ///   per remaining unit, whichever is smaller. [`Executor::execute`] is called
    ///   under the queue's lock and has no way to refuse a spawn, so callers that
    ///   take the count from untrusted input must bound it themselves. `fast-pull`
    ///   passes its `concurrent` option as this target; a later
    ///   `DownloadResult::set_threads` call can raise it. `min_chunk_size` is
    ///   clamped to at least 1 as well.
    /// - **A worker that exits via [`StealOutcome::NoWork`] is not replaced
    ///   automatically, and it is never re-registered.** Finding nothing removes
    ///   its entry for good: `steal` reports
    ///   [`Unregistered`](StealOutcome::Unregistered) for its `ArmedTask` from
    ///   then on,
    ///   and the queue never spawns a replacement on its own. Only a later
    ///   `set_threads` call grows the pool again, by spawning **new** workers
    ///   through the executor; the live pool can therefore stay below the target
    ///   in between. This is why [`add`](TaskQueue::add) reports whether a live
    ///   worker exists: a caller that adds work after the pool drained must grow
    ///   it again.
    /// - It first sweeps dead workers out of `running` (`Task::is_alive`), taking
    ///   the unclaimed range of an *orphaned* one (no live registration shares
    ///   its cursor) back into `waiting`, then grows or shrinks toward the
    ///   requested count. A dead speculative twin only loses its entry while a
    ///   live registration in `running` or `waiting` still owns the cursor: that
    ///   peer keeps the cursor and whatever remains on it, so it does not have to
    ///   refill for work it already owns. That is an overhead choice, not a
    ///   correctness one: `take` lowers `end` to `start`, which the peer has
    ///   already moved past, so a reclaim could not re-queue a claimed span. A
    ///   live `cancelled` clone does not own a cursor, so it cannot keep one alive
    ///   this way (see [`cancel_task`](TaskQueue::cancel_task)).
    /// - **Growth drains `waiting` with the same `take` handshake as
    ///   [`steal`](TaskQueue::steal).** Each registration has its range claimed
    ///   via `Task::take`; exhausted ones are dropped instead of
    ///   spending a spawn slot, and registrations aliasing one cursor are
    ///   deduplicated by that claim: the first takes the remaining range, the
    ///   rest come back empty and are skipped. The worker is spawned on a fresh
    ///   task built from the claimed range, so growth never adds a second worker
    ///   to an existing cursor.
    /// - **`max_speculative` does not apply here.** It is a
    ///   [`steal`](TaskQueue::steal) parameter bounding only how many workers
    ///   `steal` may let *speculatively share* one progress cursor.
    ///   `set_threads` cannot exceed that bound because it never makes a new
    ///   worker share a cursor: a `waiting` claim hands the remaining range to a
    ///   new worker on a fresh cursor (a shared cursor is emptied by the `take`,
    ///   not duplicated), and every split hands out a brand-new cursor too.
    /// - **Returning `Some(())` does not mean `threads` live workers exist.**
    ///   Growth is fed from `waiting` and from halves split off running tasks
    ///   (fattest first, falling back to the others when a snapshot is stale);
    ///   when both run dry (an empty `waiting` plus a single unsplittable task) it
    ///   returns `Some(())` having spawned fewer workers, leaving the shortfall
    ///   for a later call to fill. A worker that dies while growth runs also stays
    ///   counted in `running` until the next sweep, so the call can stop at
    ///   `threads` registrations with fewer live ones. It returns `None` only when
    ///   the pool is short of `threads` right now -- including the top-up after a
    ///   shrink -- and no `executor` was supplied, even if no work is available
    ///   to spawn.
    /// - **Growth spawns until it runs out of work.** Each step claims a range
    ///   (from `waiting`, or a half split off a running task, fattest first) and
    ///   calls [`Executor::execute`] on it, registering the returned handle
    ///   unconditionally. There is no classification of the spawn: a value the
    ///   runtime drops without running it is registered dead, and a later
    ///   liveness sweep (`steal`, `add`, or the next `set_threads`) reclaims its
    ///   unclaimed range into `waiting`. The loop therefore stops when `waiting`
    ///   holds nothing usable and no live task can be split, or when `threads` is
    ///   reached — and a runtime that drops every spawn registers one dead entry
    ///   per range the loop had to hand out and no more: as many entries as there
    ///   were splittable or pending ranges, each range left to the sweep.
    /// - **Shrink puts the aborted workers' unclaimed ranges back into `waiting`.**
    ///   Every worker beyond `threads` has [`Handle::abort`] called on it and
    ///   its registered `Task` is pushed onto `waiting`, so a surviving worker's
    ///   next `steal` (or the next growth) can `take` the range an aborted
    ///   worker had not claimed yet. Only *unclaimed* work is recoverable: whatever
    ///   the aborted worker had already claimed (moved the cursor past) before it
    ///   observed the abort is gone, which is exactly why [`Handle::abort`] carries
    ///   its own contract: `abort` must be **cooperative**. It may signal the
    ///   worker, but it must not synchronously terminate a future that has
    ///   already claimed a span. A span past the cursor belongs to no registered
    ///   task, so neither this reclaim nor `sweep_dead` can recover it. A
    ///   speculative sharer's reclaimed `Task` aliases its
    ///   surviving twin's cursor, and the shared `take` handshake partitions that
    ///   cursor safely instead of executing it twice. That reclaimed `Task` is the
    ///   aborted worker's **own registration**, so it stays alive — and counts
    ///   against [`steal`](TaskQueue::steal)'s `max_speculative` as a sharer of
    ///   the twin's cursor — until the aborted worker observes the signal and
    ///   drops its value; the shrink itself adds no worker to a cursor, so it
    ///   still cannot raise the sharer count. **Every path listed here
    ///   that drops a registration reclaims its work first** — this shrink, and
    ///   the liveness sweeps at the top of [`steal`](TaskQueue::steal) and
    ///   [`add`](TaskQueue::add) — so a worker that exited or panicked does not
    ///   take its unclaimed range with it; the exceptions are a dead speculative
    ///   twin, whose live peer in `running` or `waiting` still owns that cursor and
    ///   so keeps the remainder, and [`cancel_task`](TaskQueue::cancel_task), whose
    ///   twins share the caller's cursor and are left for the caller to keep.
    /// - **[`Handle::abort`] must not panic.** The surplus registrations are
    ///   moved out of `running` into a local buffer, and every drained `Task` is
    ///   pushed back onto `waiting` before the first `abort` runs. An unwind
    ///   inside `abort` (or in a surplus handle's `Drop`) therefore cannot lose
    ///   any of those ranges: they are already back in `waiting`, with nothing
    ///   pushed twice, while the handles the loop had not reached are dropped
    ///   with the unwind without their workers being signalled. The lock survives
    ///   an unwind (neither backend poisons it), so the queue stays usable.
    ///   [`Executor::execute`] carries the same warning for the same reason --
    ///   user code called with the queue's state half moved -- although growth
    ///   hands its range back to `waiting` on unwind.
    /// - **[`Executor::execute`] is called while the queue's lock is held** (both for
    ///   the `waiting` drain and for each split), so an executor must not re-enter
    ///   the queue synchronously from it.
    ///
    /// Returns `None` whenever the pool is short of `threads` after the entry
    /// sweep (or after a shrink's second sweep) and no `executor` was supplied,
    /// regardless of whether any work exists to spawn; `Some(())` otherwise.
    /// With an executor, growth may still spawn nothing when no work is
    /// available. "Short" is evaluated after the entry sweep and again after a
    /// shrink's second sweep: a kept worker that died during the shrink can leave
    /// the pool short, and that top-up needs an executor like any other growth. A
    /// `None` return may already have dropped dead registrations and moved their
    /// unclaimed ranges back to `waiting`; call again with an executor to grow.
    /// **A shrink performed by the same call is not rolled back**: the surplus
    /// workers have already been aborted and their registrations parked in
    /// `waiting`, so the pool is smaller even though the call reports that it
    /// could not finish the request.
    #[must_use]
    pub fn set_threads<E: Executor<Handle = H>>(
        &self,
        threads: usize,
        min_chunk_size: u64,
        executor: Option<&E>,
    ) -> Option<()> {
        let threads = threads.max(1);
        let min_chunk_size = min_chunk_size.max(1);
        let mut guard = self.inner.lock();
        // The sweep does both jobs: it reclaims dead registrations and leaves
        // `running` with only entries alive in its last snapshot, so
        // `running.len()` is the pool size to compare against `threads`.
        guard.sweep_dead();
        let len = guard.running.len();
        if len < threads {
            let executor = executor?;
            guard.grow(threads, min_chunk_size, executor, self);
        } else if len > threads {
            // Move the surplus out of `running` without running user code, then
            // park every drained `Task` in `waiting` before the first `abort`.
            // If an `abort` (or a handle's drop) unwinds, the tasks are already
            // safely in `waiting`; nothing was pushed twice, and the handles the
            // loop had not reached simply drop with the unwind.
            let surplus = guard.running.split_off(threads);
            let mut handles = Vec::with_capacity(surplus.len());
            for (task, handle) in surplus {
                // Only *unclaimed* work survives below: `task` here is the
                // registration, and its cursor still starts at the first byte
                // the worker had not claimed. Anything the worker claimed past
                // that cursor is not recoverable by this reclaim or by
                // `sweep_dead`, so `Handle::abort` must be cooperative -- it may
                // signal the worker but must not tear down a future that has
                // already claimed a span.
                guard.waiting.push_back(task);
                handles.push(handle);
            }
            for mut handle in handles {
                handle.abort();
            }
            // A worker the shrink kept can exit between the sweep above and this
            // drain (nothing waits for it), leaving a dead registration in the
            // prefix. `running.len()` would then equal `threads` while fewer
            // workers are alive, and the reclaimed work sits in `waiting` with
            // possibly no survivor left to trigger the sweep that would reclaim
            // the rest. Sweep once more and top the pool back up to the target;
            // the growth is bounded by `threads`, so a runtime that drops spawns
            // inline cannot make this loop forever.
            guard.sweep_dead();
            if guard.running.len() < threads {
                // The top-up needs an executor exactly like the growth branch
                // above: a kept worker that died during the shrink can leave the
                // pool short with reclaimable work in `waiting`, so reporting
                // `Some(())` here would tell the caller the request was handled
                // when it was not.
                let executor = executor?;
                guard.grow(threads, min_chunk_size, executor, self);
            }
        }
        Some(())
    }
    /// Aborts every running task that shares `armed`'s progress cursor and does
    /// not belong to the worker that owns `armed`.
    ///
    /// The caller's identity is unforgeable: only the worker owns its
    /// [`ArmedTask`], which is not `Clone` and carries its registration's
    /// identity. A [`Task`] handle would not do — a clone shares the identity and
    /// any observer could pass another worker's — which is why this method takes
    /// the value itself. The call is a no-op unless a registration has this
    /// identity; the twins are then the entries sharing `armed`'s cursor
    /// (`same_cursor`) other than that very registration. Both guards are
    /// load-bearing:
    ///
    /// - An unregistered caller matches no entry in `running`. Without that guard
    ///   *every* twin would be aborted, including the one that should survive,
    ///   leaving work in `waiting` with no worker to claim it. A caller can
    ///   legitimately reach this state after a
    ///   [`set_threads`](TaskQueue::set_threads) shrink deregisters it, because
    ///   the abort that follows is cooperative and the worker keeps running
    ///   until it observes the signal.
    /// - Matching twins by cursor alone would abort and deregister a worker whose
    ///   remaining range is then neither reclaimed nor kept. Excluding the
    ///   caller's own registration (by identity) turns a twin-less call into a
    ///   no-op instead of destroying the caller's own work.
    ///
    /// Aborted twins are *deregistered* (removed from `running`) so a later
    /// [`set_threads`](TaskQueue::set_threads) liveness sweep does not mistake
    /// them for live workers. The caller's own registration stays. Their
    /// remaining work is **not** reclaimed into
    /// `waiting`: an aborted twin shares the caller's cursor, so the caller's own
    /// still-live task already owns and advances whatever range is left.
    /// Reclaiming would only add a redundant `waiting` entry — the `take`
    /// handshake that `steal` applies to a shared cursor partitions it
    /// atomically, so a reclaimed twin would *not* execute the same bytes twice.
    ///
    /// A twin parked in `waiting` is deliberately not part of this sweep, and it
    /// is not missed: the only way a *live* registration gets there is a
    /// [`set_threads`](TaskQueue::set_threads) shrink, which has already called
    /// [`Handle::abort`] on exactly that worker. It has no `running` entry left,
    /// so there is nothing here to deregister, and the range it still points at is
    /// the caller's own shared cursor — leaving the entry for the next `steal` or
    /// growth `take` keeps it claimable instead of dropping a work source, and
    /// aborting it twice would break the rule above that a twin's claim is left to
    /// whoever still owns the cursor.
    ///
    /// Deregistering a twin removes it from `running` so a later sweep does not
    /// mistake it for a live worker and growth cannot hand it fresh work. The
    /// cooperative abort means it may still claim for a while, though, so its
    /// registration is parked in `cancelled`: it shares the worker's alive flag,
    /// which makes `live_sharers` keep counting it until the worker actually dies.
    /// `cancelled` is not a cursor owner for `sweep_dead` (the caller's own
    /// registration is), is never a growth victim, and its dead entries are
    /// pruned by that sweep. This keeps the speculative cap correct without
    /// leaving a registration `running` could hand new work to or `waiting`
    /// growth could take. If the caller's registration dies before the twin
    /// observes its abort, the cursor is orphaned even though the cancelled worker
    /// is still alive: the sweep reclaims the remainder into `waiting` and the
    /// twin's next claim comes back
    /// [`Exhausted`](crate::Claim::Exhausted).
    ///
    /// Every twin is removed from `running` and parked in `cancelled` *before*
    /// the first [`Handle::abort`] runs, so a panicking `abort` (a contract
    /// violation) cannot leave a deregistered-looking twin registered: the queue
    /// is consistent even then. The handles `abort` was not reached for are
    /// dropped with the unwind without being aborted (no `no_std` build can catch
    /// the panic), but each twin's `Task` registration stays parked in
    /// `cancelled`, counted by `live_sharers` until its worker dies and a later
    /// sweep prunes it.
    ///
    /// # Caller obligations
    ///
    /// "Abort the twins once the shared range is finished" is *not* a safe
    /// precondition to rely on. `fast-pull`, the production caller, invokes this
    /// as soon as its own claim reaches the shared end — before it publishes
    /// (writes) that claim — so a twin may still hold a span it has claimed but
    /// not yet written. No range is lost here (the twin's cursor is shared, and
    /// its claim is gone from it), but an [`Handle::abort`] that kills the twin
    /// mid-publish *does* truncate that span, which is exactly what that method's
    /// contract forbids. A caller that aborts twins must therefore implement
    /// cooperative cancellation, or cancel only after the twins have observed the
    /// end of the cursor.
    pub fn cancel_task(&self, armed: &ArmedTask) {
        let mut guard = self.inner.lock();
        let own_task = armed.as_task();
        // Authenticate first: only a registered identity may abort its twins.
        // An unregistered caller (e.g. one a shrink just dropped) is a no-op,
        // and without this check every entry sharing the cursor would be hit.
        if !guard
            .running
            .iter()
            .any(|(registered, _)| registered.same_identity(own_task))
        {
            return;
        }
        // Deregister every twin whose task shares the caller's cursor but is not
        // the caller's own registration, and park it in `cancelled` so
        // `live_sharers` keeps counting it against `max_speculative` until the
        // aborted worker actually dies. The caller's own entry is kept.
        //
        // The queue state is updated *before* any `abort` runs: `VecDeque`'s
        // `retain_mut` does not truncate on a panicking closure, so aborting
        // inside it would leave an already-aborted twin in `running` if `abort`
        // broke its "do not panic" contract. Removing and parking first means the
        // worst an unwind can do is leave some twins un-signalled -- their
        // registrations are gone, so their next `steal` reports `Unregistered`.
        let mut twins = Vec::new();
        for i in (0..guard.running.len()).rev() {
            let is_twin = {
                let (own, _) = &guard.running[i];
                own.same_cursor(own_task) && !own.same_identity(own_task)
            };
            if is_twin && let Some((own, handle)) = guard.running.remove(i) {
                guard.cancelled.push_back(own);
                twins.push(handle);
            }
        }
        for mut handle in twins.into_iter().rev() {
            handle.abort();
        }
    }
    /// Installs the test-only hook `grow` and `steal` run between picking the
    /// fattest cursor and trying its split.
    ///
    /// Only one hook can be installed, and tests install it on a queue no other
    /// thread is driving: the hook is a single `FnMut` taken out of the field
    /// while it runs, so a concurrent operation would silently skip it. See the
    /// field documentation for the rest of the semantics.
    #[cfg(test)]
    fn set_before_split_hook(&self, hook: Box<dyn FnMut() + Send>) {
        let mut guard = self.inner.lock();
        debug_assert!(
            guard.before_split.is_none(),
            "a test hook is already installed"
        );
        guard.before_split = Some(hook);
    }
    /// Installs the test-only hook `steal` runs right after its entry sweep.
    ///
    /// Same single-installation, single-threaded restriction as
    /// [`set_before_split_hook`](TaskQueue::set_before_split_hook).
    #[cfg(test)]
    fn set_after_sweep_hook(&self, hook: Box<dyn FnMut() + Send>) {
        let mut guard = self.inner.lock();
        debug_assert!(
            guard.after_sweep.is_none(),
            "a test hook is already installed"
        );
        guard.after_sweep = Some(hook);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    extern crate std;
    use crate::{ArmedTask, Claim, Executor, Handle, StealOutcome, Task, TaskQueue};
    use std::{
        boxed::Box,
        collections::{HashMap, HashSet},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        vec::Vec,
    };
    use tokio::{sync::mpsc, task::AbortHandle};

    struct TokioExecutor {
        tx: mpsc::UnboundedSender<(u64, u64)>,
        speculative: usize,
    }
    #[derive(Clone)]
    struct TokioHandle {
        abort: AbortHandle,
    }

    impl Handle for TokioHandle {
        fn abort(&mut self) {
            self.abort.abort();
        }
    }

    impl Executor for TokioExecutor {
        type Handle = TokioHandle;
        fn execute(
            &self,
            mut task: ArmedTask,
            task_queue: TaskQueue<Self::Handle>,
        ) -> Self::Handle {
            let tx = self.tx.clone();
            let speculative = self.speculative;
            let handle = tokio::spawn(async move {
                loop {
                    // The worker's cooperative cancellation point: `abort` lands
                    // here, between claiming one unit and claiming the next, so a
                    // claimed span is always published. Without it the future
                    // never suspends and `abort` could never take effect.
                    tokio::task::yield_now().await;
                    let range = task.get();
                    if range.start >= range.end {
                        if task_queue.steal(&mut task, 1, speculative) != StealOutcome::Refilled {
                            break;
                        }
                        continue;
                    }
                    let i = range.start;
                    let res = fib_fast(i);
                    // Another (speculative) worker may have claimed `i` first; its
                    // claim wins and this duplicate result is simply dropped.
                    if !matches!(task.safe_add_start(i, 1), Claim::Exhausted) {
                        tx.send((i, res)).unwrap();
                    }
                }
            });
            let abort_handle = handle.abort_handle();
            TokioHandle {
                abort: abort_handle,
            }
        }
    }

    fn fib_fast(n: u64) -> u64 {
        let mut a = 0;
        let mut b = 1;
        for _ in 0..n {
            (a, b) = (b, a + b);
        }
        a
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_task_queue() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let executor = TokioExecutor { tx, speculative: 1 };
        let pre_data = [1..20, 41..48];
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        drop(executor);
        let mut data = HashMap::new();
        while let Some((i, res)) = rx.recv().await {
            assert!(
                data.insert(i, res).is_none(),
                "number {i} with value {res} was computed twice"
            );
        }
        for range in pre_data {
            for i in range {
                assert_eq!((i, data.get(&i)), (i, Some(&fib_fast(i))));
                data.remove(&i);
            }
        }
        assert_eq!(data.len(), 0);
    }

    /// End-to-end proof that shrinking the worker pool mid-run does not lose work.
    ///
    /// Eight workers are started, allowed to make progress, then the pool is cut to
    /// two. The aborted workers' in-progress tasks are reclaimed into `waiting` and
    /// picked up by the survivors via [`steal`], so every number must still be
    /// computed exactly once with no gaps.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_threads_decrease_keeps_all_work() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor = StealExecutor {
            tx,
            speculative: 1,
            next_id: Arc::new(Mutex::new(0)),
            released: released.clone(),
            steals: Arc::new(Mutex::new(0)),
        };
        let pre_data = [1..20, 41..48];
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        // Spin up 8 workers and hold them in-flight on the `released` gate, then
        // shrink to 2 mid-run. The 6 excess workers are genuinely cancelled (the
        // worker loop's `.await` point makes `abort` effective) and their
        // remaining ranges are reclaimed into `waiting`.
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        task_queue.set_threads(2, 1, Some(&executor)).unwrap();
        // The decrease branch must have actually reduced the running pool.
        assert_eq!(task_queue.inner.lock().running.len(), 2);
        // Release the survivors so they drain `waiting` via a working `steal`
        // and finish every number exactly once.
        released.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(executor);
        let mut seen = HashSet::new();
        while let Some((_, i, res)) = rx.recv().await {
            assert!(seen.insert(i), "number {i} was computed twice");
            assert_eq!(res, i);
        }
        // Every number must be present despite the mid-run shrink: the reclaimed
        // ranges were picked up by the survivors via a working `steal`.
        for range in pre_data {
            for i in range {
                assert!(seen.contains(&i), "number {i} was never computed");
            }
        }
        assert_eq!(seen.len(), 26);
    }

    /// A *correct* executor used to genuinely exercise work-stealing and
    /// mid-run reclaim. Its worker loop has an `.await` point so
    /// [`Handle::abort`] actually cancels in-flight tasks (the `id` it reports is
    /// for the test's per-worker counts, not for the queue).
    ///
    /// This is what lets a shrink truly reclaim a busy worker's remaining range
    /// into `waiting` and have the survivors pick it up via [`steal`], instead
    /// of the existing tests' brute-force completion + `safe_add_start`
    /// deduplication.
    struct StealExecutor {
        tx: mpsc::UnboundedSender<(usize, u64, u64)>,
        speculative: usize,
        next_id: Arc<Mutex<usize>>,
        released: Arc<std::sync::atomic::AtomicBool>,
        steals: Arc<Mutex<usize>>,
    }
    #[derive(Clone)]
    struct StealHandle {
        abort: AbortHandle,
    }
    impl Handle for StealHandle {
        fn abort(&mut self) {
            self.abort.abort();
        }
    }
    impl Executor for StealExecutor {
        type Handle = StealHandle;
        fn execute(&self, mut task: ArmedTask, q: TaskQueue<Self::Handle>) -> Self::Handle {
            let id = {
                let mut g = self.next_id.lock().unwrap();
                let i = *g;
                *g += 1;
                i
            };
            let tx = self.tx.clone();
            let speculative = self.speculative;
            let released = self.released.clone();
            let steals = self.steals.clone();
            // Stay in-flight (and keep `abort` effective via the `.await` point)
            // until the test flips `released`, so a mid-run shrink sees this
            // worker as still running.
            let handle = tokio::spawn(async move {
                while !released.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::task::yield_now().await;
                }
                loop {
                    loop {
                        let range = task.get();
                        if range.start >= range.end {
                            break;
                        }
                        // Yield between numbers so a busy worker stays
                        // schedulable while its peers steal from it, instead of
                        // finishing its whole range in one uninterruptible burst.
                        tokio::task::yield_now().await;
                        let i = range.start;
                        let res = i;
                        if matches!(task.safe_add_start(i, 1), Claim::Exhausted) {
                            continue;
                        }
                        tx.send((id, i, res)).unwrap();
                    }
                    tokio::task::yield_now().await;
                    if q.steal(&mut task, 1, speculative) != StealOutcome::Refilled {
                        break;
                    }
                    *steals.lock().unwrap() += 1;
                }
            });
            StealHandle {
                abort: handle.abort_handle(),
            }
        }
    }

    /// Genuinely verifies work-stealing: one worker gets a huge range while the
    /// other seven get single-number crumbs, so the crumb workers *must* `steal`
    /// from the busy peer to finish. With a working `steal` every crumb worker
    /// ends up computing more than its initial 1-number crumb; if the queue could
    /// not authenticate a caller (identity mismatch) only the single big worker
    /// does >1 number.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_steal_distributes_work() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let steals = Arc::new(Mutex::new(0));
        let executor = StealExecutor {
            tx,
            speculative: 1,
            next_id: Arc::new(Mutex::new(0)),
            released: released.clone(),
            steals: steals.clone(),
        };
        // One big task [7..1000] plus seven single-number crumbs.
        let pre_data = [0..1, 1..2, 2..3, 3..4, 4..5, 5..6, 6..7, 7..1000];
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        drop(executor);
        released.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut seen = std::collections::HashSet::new();
        let mut per_worker = HashMap::new();
        while let Some((wid, i, res)) = rx.recv().await {
            assert!(seen.insert(i), "number {i} computed twice");
            assert_eq!(res, i);
            *per_worker.entry(wid).or_insert(0) += 1;
        }
        assert_eq!(seen.len(), 1000, "not all numbers were computed");
        // The discriminating check: with working steal, crumb workers steal from
        // the big peer, so at least one of them ends up doing more than its
        // initial 1-number crumb. A queue that failed to authenticate the
        // caller makes `steal` a no-op (no `worker_idx` is found), leaving
        // *exactly one* worker (the big one) above 1.
        //
        // A working steal always leaves the big worker plus at least one crumb
        // worker above 1: every successful steal hands that worker at least one
        // more unit on top of its own crumb, so landing at 1 means zero steals --
        // the broken case. Whether a steal lands *at all* does depend on the
        // runtime scheduling the crumb workers while the big range still has
        // work: each worker yields once per unit, so a fair scheduler runs them
        // long before 993 units are gone, but that is a fairness assumption, not
        // a statistical law. Asserting >= 3 was flaky because *how many* crumb
        // workers win is genuinely scheduling-dependent; >= 2 only needs one.
        // The `steals` counter pins the same invariant from the other side.
        assert!(
            *steals.lock().unwrap() > 0,
            "no worker ever stole from the big peer"
        );
        let multi = per_worker.values().filter(|&&c| c > 1).count();
        assert!(
            multi >= 2,
            "steal did not distribute work; only {multi} workers exceeded their \
             initial crumb (per-worker counts: {per_worker:?})"
        );
    }

    /// Genuinely verifies mid-run reclaim: 8 workers split a big task, then the
    /// pool is cut to 2. The 6 aborted workers are truly cancelled (the worker
    /// loop's `.await` point makes `abort` effective) and their remaining ranges
    /// are reclaimed into `waiting`, where the 2 survivors pick them up via
    /// `steal`. If reclaim or `steal` failed, those reclaimed ranges would be
    /// lost and the count would fall short of 1000.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_threads_decrease_reclaims_via_steal() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor = StealExecutor {
            tx,
            speculative: 1,
            next_id: Arc::new(Mutex::new(0)),
            released: released.clone(),
            steals: Arc::new(Mutex::new(0)),
        };
        let task_queue = TaskQueue::new(std::iter::once(0..1000));
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        // Workers are spinning on `released` (in-flight), so the shrink sees
        // them as still running.
        task_queue.set_threads(2, 1, Some(&executor)).unwrap();
        assert_eq!(task_queue.inner.lock().running.len(), 2);
        released.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(executor);
        let mut seen = std::collections::HashSet::new();
        while let Some((_, i, res)) = rx.recv().await {
            assert!(seen.insert(i), "number {i} computed twice (reclaim failed)");
            assert_eq!(res, i);
        }
        // All 1000 must be present: the reclaimed ranges were picked up by the
        // survivors via steal. A `steal` that failed to authenticate loses them.
        assert_eq!(seen.len(), 1000, "reclaimed work was lost");
    }

    /// The README work-stealing example is a *running* doctest (`cargo test
    /// --doc` executes it, the docs are the README), but a doctest can only fail
    /// by panicking: it cannot assert that a steal actually happened. This mirrors
    /// that example (one big task + crumb workers, every worker's own
    /// `ArmedTask` as its identity) and
    /// asserts that steals *did* happen -- not merely that the result is correct,
    /// which static pre-slicing would also satisfy.
    ///
    /// Like `test_steal_distributes_work`, the assertion is a fairness
    /// assumption, not a statistical law: it needs the runtime to schedule at
    /// least one crumb worker while the big range still has work. Each worker
    /// yields once per unit, so a fair multi-threaded scheduler does that long
    /// before the 993 units are gone, but an extremely unfair one could finish
    /// the big range first and never steal.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_readme_steal_actually_happens() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let released = Arc::new(AtomicBool::new(false));
        let steals = Arc::new(Mutex::new(0));
        let executor = StealExecutor {
            tx,
            speculative: 1,
            next_id: Arc::new(Mutex::new(0)),
            released: released.clone(),
            steals: steals.clone(),
        };
        // README pattern: one big task plus seven single-number crumbs.
        let pre_data = [0..1, 1..2, 2..3, 3..4, 4..5, 5..6, 6..7, 7..1000];
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        drop(executor);
        released.store(true, Ordering::Relaxed);
        let mut seen = HashSet::new();
        while let Some((_, i, res)) = rx.recv().await {
            assert!(seen.insert(i), "number {i} computed twice");
            assert_eq!(res, i);
        }
        assert_eq!(seen.len(), 1000, "not all numbers were computed");
        // The discriminating check: steals must have actually occurred.
        assert!(
            *steals.lock().unwrap() > 0,
            "no steal ever happened -- the README example would be silently broken"
        );
    }

    /// A lightweight executor used only to exercise `set_threads` bookkeeping
    /// without performing real work. It records how many workers it spawned and
    /// keeps each handed [`ArmedTask`] alive so the `running` deque stays
    /// populated and inspectable after the call returns.
    struct HoldExecutor {
        spawned: Arc<Mutex<usize>>,
        tasks: Arc<Mutex<Vec<ArmedTask>>>,
    }
    struct HoldHandle;
    impl Handle for HoldHandle {
        fn abort(&mut self) {}
    }
    impl Executor for HoldExecutor {
        type Handle = HoldHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            *self.spawned.lock().unwrap() += 1;
            // Keep the worker's value alive so `set_threads` shrink can move its
            // registration back to `waiting`. No real work is done and no
            // background task is spawned, so the test runtime exits cleanly.
            self.tasks.lock().unwrap().push(task);
            HoldHandle
        }
    }

    /// An executor whose runtime is already gone: `execute` drops the armed
    /// value inline, exactly as tokio's `spawn` does on a shut-down runtime
    /// (the future is shut down without ever being polled). The handle it
    /// returns therefore names a registration whose task is dead by the time
    /// `set_threads` stores it.
    ///
    /// It shares [`HoldHandle`] with [`HoldExecutor`] on purpose: a `TaskQueue`
    /// is parameterised by its handle type, so a test that drives one queue with
    /// both executors needs them to agree on it.
    struct DroppingExecutor {
        calls: Arc<Mutex<usize>>,
    }
    impl Executor for DroppingExecutor {
        type Handle = HoldHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            *self.calls.lock().unwrap() += 1;
            drop(task);
            HoldHandle
        }
    }

    /// A spawn the runtime dropped inline leaves a dead registration holding its
    /// range; the next call's liveness sweep must hand that range back instead
    /// of losing it. Nothing reclaims it immediately, because no worker is left
    /// to run and growth no longer classifies the spawn.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_sweeps_the_range_when_execute_drops_the_task() {
        let dead = DroppingExecutor {
            calls: Arc::new(Mutex::new(0)),
        };
        let q = TaskQueue::new(std::iter::once(0..100));
        q.set_threads(4, 1, Some(&dead)).unwrap();
        // One attempt: the dead registration fills `running` and `waiting` is
        // empty, so neither growth loop has anything left to hand out.
        assert_eq!(*dead.calls.lock().unwrap(), 1);
        {
            let g = q.inner.lock();
            assert_eq!(
                g.running.len(),
                1,
                "the dropped spawn is registered as a dead entry"
            );
            assert!(!g.running[0].0.is_alive(), "and it is dead");
            assert_eq!(g.running[0].0.get(), 0..100, "still holding its range");
            assert!(g.waiting.is_empty(), "nothing was re-queued inline");
        }
        // The reclaim only moved the range: a live executor dispatches it again.
        let live = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        q.set_threads(1, 1, Some(&live)).unwrap();
        assert_eq!(*live.spawned.lock().unwrap(), 1);
        {
            let g = q.inner.lock();
            assert_eq!(g.running.len(), 1);
            assert!(g.running[0].0.is_alive());
            assert_eq!(g.running[0].0.get(), 0..100);
            assert!(g.waiting.is_empty());
        }
    }

    /// A split handed to a runtime that drops it is not lost: its half stays in
    /// the dead registration, so the registrations still partition the original
    /// range. The next sweep hands those halves back to `waiting` for a survivor.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_threads_keeps_dropped_split_ranges_for_a_sweep() {
        let live = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(std::iter::once(0..100));
        q.set_threads(1, 1, Some(&live)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 1);

        let dead = DroppingExecutor {
            calls: Arc::new(Mutex::new(0)),
        };
        q.set_threads(4, 1, Some(&dead)).unwrap();
        assert!(
            *dead.calls.lock().unwrap() >= 1,
            "the split loop must hand halves to the executor"
        );
        {
            let g = q.inner.lock();
            assert_eq!(g.running.len(), 4, "each split has a registration");
            let mut ranges: Vec<_> = g.running.iter().map(|(task, _)| task.get()).collect();
            ranges.sort_by_key(|r| r.start);
            assert_eq!(ranges.first().unwrap().start, 0);
            assert_eq!(ranges.last().unwrap().end, 100);
            for w in ranges.windows(2) {
                assert_eq!(
                    w[0].end, w[1].start,
                    "dropped halves must not punch a hole: {ranges:?}"
                );
            }
        }

        // Sweeping the dead entries hands their halves back; the one live worker
        // keeps its own range and needs no replacement.
        q.set_threads(1, 1, Some(&live)).unwrap();
        let g = q.inner.lock();
        assert_eq!(g.running.len(), 1);
        let mut waiting: Vec<_> = g.waiting.iter().map(Task::get).collect();
        drop(g);
        waiting.sort_by_key(|r| r.start);
        assert_eq!(waiting, [12..25, 25..50, 50..100]);
    }

    /// An executor whose first spawn claims a prefix of its range and *then*
    /// exits (drops the armed value), and whose later spawns keep theirs. This is
    /// the shape a panic after a claim, or a cancellation that lands between two
    /// claims, leaves behind: one worker died, the runtime itself is healthy.
    struct ClaimsThenExitsOnce {
        calls: Arc<Mutex<usize>>,
        tasks: Arc<Mutex<Vec<ArmedTask>>>,
    }
    impl Executor for ClaimsThenExitsOnce {
        type Handle = HoldHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            let first = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls == 1
            };
            if first {
                let range = task.get();
                assert_eq!(
                    task.safe_add_start(range.start, 10),
                    Claim::Span(range.start..range.start + 10),
                    "the first worker claims a prefix before it exits"
                );
                drop(task);
            } else {
                self.tasks.lock().unwrap().push(task);
            }
            HoldHandle
        }
    }

    /// A spawn that claimed part of its range and then exited does not stop
    /// growth: the work still in `waiting` is handed out in the same call, and
    /// the dead registration's unclaimed remainder goes back to `waiting` on the
    /// next sweep. Before the classification was removed, the same call also
    /// reclaimed and re-spawned that remainder; now it takes one more call.
    #[test]
    fn set_threads_keeps_growing_when_a_worker_exits_after_a_claim() {
        let ex = ClaimsThenExitsOnce {
            calls: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new([0..100, 200..300, 400..500].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        // The first spawn exited, but the other two waiting ranges still got
        // workers: growth did not stop at the dead one.
        assert_eq!(*ex.calls.lock().unwrap(), 3);
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 3, "the pool reached the target");
            assert!(guard.waiting.is_empty());
        }

        // The next call sweeps the dead entry (10..100 back to `waiting`) and
        // spends one more spawn on it.
        q.set_threads(3, 1, Some(&ex)).unwrap();
        assert_eq!(
            *ex.calls.lock().unwrap(),
            4,
            "the reclaimed remainder must be handed out"
        );
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 3, "the pool is back at the target");
        assert!(guard.waiting.is_empty());
        let mut ranges: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
        drop(guard);
        ranges.sort_by_key(|r| r.start);
        // The exiting worker claimed 0..10 and never published it; the queue can
        // only recover what its cursor had not passed.
        assert_eq!(ranges, [10..100, 200..300, 400..500]);
    }

    /// The first worker keeps its range, the first *split* spawn claims
    /// `start..start + 10` and exits, and later spawns keep theirs. This is the
    /// shape a split-off half takes when its worker dies after one claim.
    struct ClaimsThenExitsOnSplit {
        calls: Arc<Mutex<usize>>,
        /// The `ArmedTask` of every worker that stayed alive, so their
        /// registrations do not turn dead behind the assertions.
        tasks: Arc<Mutex<Vec<ArmedTask>>>,
    }
    impl Executor for ClaimsThenExitsOnSplit {
        type Handle = HoldHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call == 2 {
                let range = task.get();
                assert_eq!(
                    task.safe_add_start(range.start, 10),
                    Claim::Span(range.start..range.start + 10),
                    "the split worker claims a prefix before it exits"
                );
                drop(task);
            } else {
                self.tasks.lock().unwrap().push(task);
            }
            HoldHandle
        }
    }

    /// A worker spawned on a split that claims a prefix and then exits leaves the
    /// rest of its half behind. The sweep must reclaim exactly the unclaimed
    /// remainder: the claimed prefix is gone (the cursor has passed it), and
    /// `running` plus `waiting` still tile the original range around that one
    /// span -- no other hole, no overlap.
    ///
    /// This is the split-side counterpart of
    /// `set_threads_keeps_growing_when_a_worker_exits_after_a_claim`, which covers
    /// a worker spawned from `waiting`.
    #[test]
    fn a_sweep_reclaims_only_the_unclaimed_tail_of_a_dead_split() {
        let ex = ClaimsThenExitsOnSplit {
            calls: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(core::iter::once(0..100));
        q.set_threads(4, 1, Some(&ex)).unwrap();
        assert_eq!(*ex.calls.lock().unwrap(), 4, "growth reached the target");
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 4);
            assert!(
                guard.running.iter().any(|(task, _)| !task.is_alive()),
                "the split worker that exited must be a dead registration"
            );
            // Its half is 50..100 and it claimed 50..60, so the registration
            // still points at 60..100.
            assert!(
                guard
                    .running
                    .iter()
                    .any(|(task, _)| !task.is_alive() && task.get() == (60..100)),
                "the dead split worker must hold the unclaimed tail"
            );
        }

        // A sweep with no growth: the request is the pool size after the sweep is
        // known to be short, so `set_threads` reports `None` -- but the sweep at
        // its top still runs and reclaims the dead registration's tail.
        assert!(
            q.set_threads::<ClaimsThenExitsOnSplit>(4, 1, None)
                .is_none(),
            "growth is needed again and no executor was supplied"
        );
        let waiting: Vec<_> = q.inner.lock().waiting.iter().map(Task::get).collect();
        assert_eq!(waiting.len(), 1, "only one range may come back");
        assert_eq!(
            waiting[0],
            60..100,
            "only the unclaimed tail may be reclaimed"
        );

        let ranges = all_ranges(&q);
        assert_eq!(
            ranges,
            [0..25, 25..37, 37..50, 60..100],
            "the queue must tile 0..100 except for the claimed span: the sweep \
             either lost work (a hole) or reclaimed the claimed prefix twice \
             (an overlap)"
        );
        // Spell the tiling out: every boundary is exact except the one gap, which
        // must be exactly the span the dead worker claimed.
        let claimed = 50..60;
        let mut next = 0;
        for range in &ranges {
            if range.start != next {
                assert_eq!(
                    next..range.start,
                    claimed,
                    "an unexpected hole at {next}..{}: {ranges:?}",
                    range.start
                );
            }
            next = range.end;
        }
        assert_eq!(next, 100, "the queue lost the tail: {ranges:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_threads_increase_spawns_exact_count() {
        let ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(std::iter::once(0..100));
        q.set_threads(4, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 4);
        assert_eq!(*ex.spawned.lock().unwrap(), 4);
    }

    /// Shrinking aborts the surplus workers *and* puts their unclaimed ranges
    /// back into `waiting`. Both halves matter: a shrink that merely dropped the
    /// registrations looks identical in `running`, and the reclaimed ranges are
    /// the only way that work survives.
    #[test]
    fn test_set_threads_decrease_aborts_and_reclaims() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(std::iter::once(0..100));
        q.set_threads(4, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 4);
        // Shrink to a single worker: the other 3 must be aborted and reclaimed.
        q.set_threads(1, 1, Some(&ex)).unwrap();
        assert_eq!(
            ex.aborted(),
            [1, 2, 3],
            "every surplus worker is aborted, in `running` order"
        );
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        let mut waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
        drop(guard);
        waiting.sort_by_key(|range| range.start);
        assert_eq!(
            waiting,
            [25..50, 50..75, 75..100],
            "the surplus workers' unclaimed ranges came back"
        );
        // Tasks are reclaimed, not re-spawned: the executor never ran again.
        assert_eq!(ex.slots.lock().unwrap().len(), 4);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_threads_noop_keeps_worker_count() {
        let ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(std::iter::once(0..100));
        q.set_threads(2, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 2);
        // Calling again with the same count must be a no-op.
        q.set_threads(2, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_threads_none_executor_early_return() {
        let ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(std::iter::once(0..100));
        // Need more workers but no executor available -> early return `None`.
        assert!(q.set_threads::<HoldExecutor>(4, 1, None).is_none());
        assert_eq!(q.inner.lock().running.len(), 0);
        // Bring up 2 workers with a real executor.
        q.set_threads(2, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 2);
        // len == threads -> no-op branch, returns `Some(())` even without executor.
        assert!(q.set_threads::<HoldExecutor>(2, 1, None).is_some());
        assert_eq!(q.inner.lock().running.len(), 2);

        // A short pool with no work to spawn for still reports `None` without an
        // executor: the executor check runs before growth can discover there is
        // nothing to spawn.
        let empty: TaskQueue<HoldHandle> = TaskQueue::new(core::iter::empty());
        assert!(
            empty.set_threads::<HoldExecutor>(4, 1, None).is_none(),
            "a short pool without an executor returns `None` even when empty"
        );
        assert_eq!(empty.inner.lock().running.len(), 0);
        let empty_ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        assert!(empty.set_threads(4, 1, Some(&empty_ex)).is_some());
        assert_eq!(empty.inner.lock().running.len(), 0);
        assert_eq!(
            *empty_ex.spawned.lock().unwrap(),
            0,
            "with an executor an empty queue returns `Some(())` having spawned nothing"
        );

        // The same holds when a single unsplittable worker cannot grow the pool.
        let tiny = TaskQueue::new(core::iter::once(0..1));
        let tiny_ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        tiny.set_threads(1, 1, Some(&tiny_ex)).unwrap();
        assert!(
            tiny.set_threads::<HoldExecutor>(4, 1, None).is_none(),
            "an unsplittable pool short of `threads` still needs an executor"
        );
        assert_eq!(tiny.inner.lock().running.len(), 1);
    }

    /// Repeated increase/decrease must never lose or duplicate a task.
    ///
    /// Fifty independent single-element ranges are used so `remain == 1` and
    /// `split_two` never fires; every move is then a pure `waiting` <-> `running`
    /// transfer. The core invariant `waiting.len() + running.len() == total` must
    /// hold after every resize, and `running` must land exactly at the requested
    /// size (clamped to what `waiting` can supply). A broken hand-off (e.g. a
    /// task dropped during reclaim, or a double-drain on increase) would break
    /// one of these assertions immediately.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_set_threads_oscillate_keeps_invariant() {
        let ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        // 50 independent single-element tasks: remain == 1, so `split_two` is dead
        // code here and each resize is a deterministic transfer.
        let q = TaskQueue::new((0..50).map(|i| i..i + 1));
        let total = {
            let g = q.inner.lock();
            g.waiting.len() + g.running.len()
        };
        assert_eq!(total, 50);
        // Oscillate the pool size many times across increase and decrease.
        let pattern = [8usize, 2, 8, 3, 8, 1, 8, 4, 8, 2, 5, 8, 1];
        // The exact work the queue holds after every resize: 50 single-element
        // ranges. Counting them would miss a task that was replaced by another
        // one, or a range that silently grew or shrank.
        let expected: Vec<_> = (0..50).map(|i| i..i + 1).collect();
        for &threads in &pattern {
            q.set_threads(threads, 1, Some(&ex)).unwrap();
            let guard = q.inner.lock();
            let running = guard.running.len();
            let waiting = guard.waiting.len();
            // No task may vanish or be double-claimed across a resize.
            assert_eq!(
                running + waiting,
                total,
                "task lost/duplicated at threads={threads}"
            );
            // `running` must match the request, clamped to the available pool.
            assert_eq!(
                running,
                threads.min(total),
                "running {running} != min({threads}, {total}) at threads={threads}"
            );
            drop(guard);
            assert_eq!(
                all_ranges(&q),
                expected,
                "a range was lost, duplicated or altered at threads={threads}"
            );
        }
        // `threads.max(1)` clamps zero to one; with `running == 1` after the
        // oscillation pattern this is a no-op, leaving the single worker alive.
        q.set_threads(0, 1, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert_eq!(guard.waiting.len(), total - 1);
        drop(guard);
        assert_eq!(all_ranges(&q), expected);
    }

    /// `add` pushes onto the waiting queue, and a live worker's `steal` then pulls
    /// that freshly-added task off `waiting` before falling back to stealing from a
    /// busy peer.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_add_then_steal_pulls_from_waiting() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let released = Arc::new(AtomicBool::new(false));
        let executor = StealExecutor {
            tx,
            speculative: 1,
            next_id: Arc::new(Mutex::new(0)),
            released: released.clone(),
            steals: Arc::new(Mutex::new(0)),
        };
        // A single tiny initial task so exactly one worker is registered and the
        // waiting queue starts empty.
        let q = TaskQueue::new(std::iter::once(0..1));
        q.set_threads(1, 1, Some(&executor)).unwrap();
        // `add` lands a brand-new task in `waiting`. A live worker
        // exists, so `add` reports `true`.
        assert!(
            q.add(Task::new(100..110)),
            "a live worker exists to pick up the added task"
        );
        assert_eq!(q.inner.lock().waiting.len(), 1);

        drop(executor);
        released.store(true, Ordering::Relaxed);

        let mut seen = HashSet::new();
        while let Some((_id, i, _res)) = rx.recv().await {
            seen.insert(i);
        }
        // The initial task ran...
        assert!(seen.contains(&0), "initial task was not executed");
        // ...and the `add`ed task was pulled from `waiting` via `steal`.
        for i in 100..110 {
            assert!(
                seen.contains(&i),
                "added task range element {i} was never stolen"
            );
        }
    }

    // ---------------------------------------------------------------------
    // Deterministic, runtime-free queue-level tests.
    //
    // The tokio executors above drive the queue end-to-end but can only observe
    // *outcomes*: which branch of `steal` runs is decided by scheduling luck.
    // `SyncExecutor` spawns nothing at all -- it parks each worker's `ArmedTask`
    // in a slot -- so a test can call `steal` / `cancel_task` /
    // `set_threads` directly from the test thread and assert on the queue's
    // internal bookkeeping with zero races.
    // ---------------------------------------------------------------------

    struct SyncExecutor {
        /// One slot per spawned worker. `None` means that worker's value is
        /// currently held by the test (playing the worker itself) or that the
        /// worker has exited and released it.
        slots: Arc<Mutex<Vec<Option<ArmedTask>>>>,
        aborted: Arc<Mutex<Vec<usize>>>,
    }
    struct SyncHandle {
        /// Which worker this handle aborts; only the test reads it, through
        /// `SyncExecutor::aborted`. The queue never does.
        id: usize,
        aborted: Arc<Mutex<Vec<usize>>>,
    }
    impl Handle for SyncHandle {
        fn abort(&mut self) {
            self.aborted.lock().unwrap().push(self.id);
        }
    }
    impl Executor for SyncExecutor {
        type Handle = SyncHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            // Locks a mutex that is *not* the queue's, honouring the "never
            // re-enter TaskQueue from execute" contract documented in executor.rs.
            let id = {
                let mut slots = self.slots.lock().unwrap();
                let id = slots.len();
                slots.push(Some(task));
                id
            };
            SyncHandle {
                id,
                aborted: self.aborted.clone(),
            }
        }
    }
    impl SyncExecutor {
        fn new() -> Self {
            Self {
                slots: Arc::new(Mutex::new(Vec::new())),
                aborted: Arc::new(Mutex::new(Vec::new())),
            }
        }
        /// An observing handle of the task worker `id` currently holds.
        fn task_of(&self, id: usize) -> Task {
            self.slots.lock().unwrap()[id]
                .as_ref()
                .expect("worker holds its task")
                .handle()
        }
        /// The value worker `id` holds, still owning the worker's lifetime.
        fn take_value_of(&self, id: usize) -> ArmedTask {
            self.slots.lock().unwrap()[id]
                .take()
                .expect("worker holds its task")
        }
        /// Takes the value worker `id` holds and drains its range to `end..end`,
        /// exactly as a real worker leaves its cursor before calling `steal`.
        /// The test now owns the worker's lifetime.
        fn drained_task_of(&self, id: usize) -> ArmedTask {
            let task = self.take_value_of(id);
            let range = task.get();
            assert!(range.start < range.end, "worker {id} had no work to drain");
            assert_eq!(
                task.safe_add_start(range.start, range.end - range.start),
                Claim::Last(range.clone()),
                "draining claims the whole range"
            );
            assert_eq!(task.get(), range.end..range.end, "worker {id} not drained");
            task
        }
        /// Mirror a real worker keeping the value `steal` handed it, and return
        /// an observing handle to it.
        fn rebind(&self, id: usize, task: ArmedTask) -> Task {
            let handle = task.handle();
            self.slots.lock().unwrap()[id] = Some(task);
            handle
        }
        /// Simulate worker `id` exiting: it drops its value.
        fn kill(&self, id: usize) {
            self.slots.lock().unwrap()[id] = None;
        }
        fn live_workers(&self) -> usize {
            self.slots.lock().unwrap().iter().flatten().count()
        }
        fn aborted(&self) -> Vec<usize> {
            self.aborted.lock().unwrap().clone()
        }
    }

    /// A `running` entry for `task`: the observing handle plus a worker handle
    /// with the given id. For tests that exercise `sweep_dead`'s bookkeeping
    /// directly, without any executor having spawned the worker.
    fn registration(id: usize, task: &ArmedTask) -> (Task, SyncHandle) {
        (
            task.handle(),
            SyncHandle {
                id,
                aborted: Arc::new(Mutex::new(Vec::new())),
            },
        )
    }

    /// Every range the queue accounts for -- `running` and `waiting` together --
    /// sorted by start. Callers assert that this is a partition of the work the
    /// queue was given, so a lost or duplicated range is caught even when the
    /// entry counts still add up.
    fn all_ranges<H: Handle>(q: &TaskQueue<H>) -> Vec<core::ops::Range<u64>> {
        let guard = q.inner.lock();
        let mut ranges: Vec<_> = guard
            .running
            .iter()
            .map(|(task, _)| task.get())
            .chain(guard.waiting.iter().map(Task::get))
            .collect();
        drop(guard);
        ranges.sort_by_key(|range| range.start);
        ranges
    }

    /// `Clone` is hand-written rather than derived (a derive would wrongly demand
    /// `H: Clone`). It must alias the shared inner state, not copy it.
    #[test]
    fn clone_shares_the_same_inner_queue() {
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::empty());
        let q2 = q.clone();
        let _ = q2.add(Task::new(0..5));
        assert_eq!(q.inner.lock().waiting.len(), 1);
        assert!(Arc::ptr_eq(&q.inner, &q2.inner));
    }

    /// `TaskQueue::new` inherits `Task::from`'s panic contract.
    #[test]
    #[should_panic(expected = "range.start <= range.end")]
    fn new_inherits_the_reversed_range_panic() {
        // Inline `10..5` would trip `clippy::reversed_empty_ranges`.
        let bad = core::ops::Range {
            start: 10u64,
            end: 5u64,
        };
        let _: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::once(bad));
    }

    /// `add` only appends, so with no live worker the task is stranded until an
    /// explicit `set_threads` runs. The same test pins that `set_threads` reports
    /// success even when it spawned nothing because there was no work to hand out.
    #[test]
    fn add_is_inert_without_a_live_worker() {
        let ex = SyncExecutor::new();
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::empty());
        assert!(q.set_threads(4, 1, Some(&ex)).is_some());
        assert_eq!(q.inner.lock().running.len(), 0, "nothing was spawned");

        assert!(
            !q.add(Task::new(0..100)),
            "no live worker: the task is stranded"
        );
        assert_eq!(q.inner.lock().waiting.len(), 1);
        // No worker exists to call `steal`, so only an explicit `set_threads`
        // ever rescues the task.
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert_eq!(guard.waiting.len(), 0);
        drop(guard);
    }

    /// The `true` branch of `add`: when at least one live worker exists,
    /// `add` reports `true` (a worker can pick the new task up via `steal`).
    #[test]
    fn add_returns_true_when_a_live_worker_exists() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..1));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 1, "one live worker spawned");
        assert!(
            q.add(Task::new(5..6)),
            "a live worker exists to pick up the new task"
        );
    }

    /// Liveness is the owned value's `Drop`, not the identity's strong count: a
    /// [`Task`] handle held by an observer outlives the worker but must not keep
    /// it alive.
    #[test]
    fn external_task_clone_does_not_keep_an_exited_worker_alive() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..10));
        q.set_threads(1, 1, Some(&ex)).unwrap();

        // An observer's handle: it shares the identity but carries no lifetime.
        let _observer = ex.task_of(0);
        assert!(q.inner.lock().running[0].0.is_alive());

        // The worker exits: the executor drops the armed task it was handed.
        ex.kill(0);
        assert!(
            !q.inner.lock().running[0].0.is_alive(),
            "an observer's clone must not keep the exited worker alive"
        );

        // The liveness sweep agrees and collects the dead entry, then grows back
        // to one worker on the reclaimed range.
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert!(
            guard.running[0].0.is_alive(),
            "the dead entry was replaced, not kept"
        );
        drop(guard);
    }

    /// `add`'s return value tracks real liveness, not strong counts: with the
    /// worker gone and only an observer's clone left, no worker will pick the
    /// task up and `add` must say so.
    #[test]
    fn add_reports_real_liveness_not_a_lingering_clone() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..10));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let _observer = ex.task_of(0);
        assert!(
            q.add(Task::new(100..110)),
            "the registered worker is alive and will pick the task up"
        );

        ex.kill(0);
        assert!(
            !q.add(Task::new(200..210)),
            "a clone outliving the worker must not count as a live worker"
        );
        // `add` also sweeps the dead registration, handing its range back.
        let guard = q.inner.lock();
        assert!(guard.running.is_empty(), "the dead worker was reaped");
        assert_eq!(
            guard.waiting.len(),
            3,
            "the first add, the dead worker's range, and the second add all wait"
        );
        assert_eq!(guard.waiting[1].get(), 0..10, "the reaped range is queued");
    }

    /// An unregistered caller is reported as [`StealOutcome::Unregistered`] — not
    /// as the [`StealOutcome::NoWork`] a registered worker gets on an empty queue
    /// — and hands out no work; here nothing is consumed from `waiting`.
    ///
    /// The task passed here still has all its work left on purpose: every
    /// assertion runs *after* the identity lookup, so an unregistered caller must
    /// leave the live worker registered, the waiting work available, and its own
    /// binding untouched. The entry sweep still runs before authentication; this
    /// queue has no dead registrations for it to reap, so `waiting` keeps its one
    /// task (a dead owner's shared cursor would still be `take`n into `waiting`,
    /// emptying what a deregistered alias observes through `get()`).
    #[test]
    fn steal_rejects_an_unregistered_worker() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let _ = q.add(Task::new(500..510));
        let mut t = ArmedTask::new(0..10);
        assert_eq!(
            q.steal(&mut t, 1, 1),
            StealOutcome::Unregistered,
            "a caller that was never registered is a programming error"
        );
        assert_eq!(t.get(), 0..10);
        assert_eq!(
            q.inner.lock().waiting.len(),
            1,
            "waiting must not be disturbed by an unknown caller"
        );
    }

    /// A worker's identity is the `ArmedTask` itself, and there is no separate
    /// id to disagree with it: a value taken from another worker *is* that
    /// worker asking, so `steal` refills it (here by splitting the first
    /// worker's range) instead of rejecting some "id/task mismatch". The queue
    /// keeps both registrations, each now holding its own half.
    #[test]
    fn steal_identifies_the_caller_by_the_armed_task_it_holds() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        // Worker 1's value, drained: the only thing that identifies the caller
        // is its registration, which `steal` must therefore find.
        let mut t = ex.drained_task_of(1);
        assert_eq!(
            q.steal(&mut t, 1, 1),
            StealOutcome::Refilled,
            "the value's own registration authenticates the caller"
        );
        assert_eq!(t.get(), 5..10, "the refill is the split-off half");
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 2, "nobody was deregistered");
        assert_eq!(
            guard.running[0].0.get(),
            0..5,
            "the victim keeps the lower half"
        );
        assert!(
            guard.running[1].0.same_identity(t.as_task()),
            "the caller's registration is rebound to the new ArmedTask"
        );
        assert_eq!(guard.running[1].0.get(), t.get());
        assert_eq!(
            guard.waiting.len(),
            0,
            "the split was handed out, not queued"
        );
        drop(guard);
        assert_eq!(
            q.steal(&mut t, 1, 1),
            StealOutcome::Refilled,
            "the rebound registration authenticates the worker's next steal"
        );
    }

    /// The three outcomes are distinct: `NoWork` deregisters the registered worker
    /// that found nothing, whereas `Unregistered` deregisters no live
    /// registration, hands out no work, and does not replace the binding (though
    /// its entry sweep still runs; here it has no dead entries to reap).
    #[test]
    fn steal_outcome_separates_no_work_from_unregistered() {
        // Empty queue: the registered worker gets `NoWork` and is deregistered.
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..1));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::NoWork);
        assert_eq!(
            q.inner.lock().running.len(),
            0,
            "`NoWork` deregisters the worker that found nothing"
        );

        // A value no registration matches: `Unregistered`. No live registration
        // is deregistered and the waiting work stays available; this queue has
        // no dead entries for the entry sweep to reap.
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..1));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let _ = q.add(Task::new(100..200));
        let mut t = ArmedTask::new(0..0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Unregistered);
        assert_eq!(
            q.inner.lock().running.len(),
            1,
            "`Unregistered` deregisters nobody"
        );
        assert_eq!(
            q.inner.lock().waiting.len(),
            1,
            "`Unregistered` consumes no work"
        );
        assert_eq!(t.get(), 0..0);
    }

    /// `Unregistered` touches nothing belonging to the caller, but the liveness
    /// sweep that opens `steal` still runs: a dead registration is reaped and its
    /// unclaimed range moves to `waiting` before the caller is rejected. A caller
    /// that reads the outcome as "the queue was not touched" would misjudge the
    /// pool.
    #[test]
    fn steal_unregistered_still_reaps_a_dead_peer() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        // Worker 1 dies holding all of 100..200; worker 0 is still live.
        ex.kill(1);

        let mut t = ArmedTask::new(0..0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Unregistered);
        assert_eq!(t.get(), 0..0, "the rejected caller's task is untouched");
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "the dead entry was still swept");
        assert_eq!(guard.waiting.len(), 1, "its range came back");
        assert_eq!(guard.waiting[0].get(), 100..200);
    }

    /// `Unregistered` still runs the entry sweep before authentication: when the
    /// caller is a deregistered alias whose shared cursor has lost its owner, the
    /// sweep reclaims the remainder into `waiting` and the caller observes its
    /// `get()` become empty even though the binding `*task` is not replaced.
    #[test]
    fn unregistered_steal_still_reclaims_a_dead_owners_shared_cursor() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 0 drains its crumb and aliases worker 1's 100..200 cursor.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 60, 2), StealOutcome::Refilled);
        let _ = ex.rebind(0, t0);

        // Worker 0 cancels its twin: worker 1 is parked in `cancelled` but stays
        // alive (cooperative abort), while worker 0 remains the cursor's owner.
        let v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert_eq!(ex.aborted(), [1]);
        assert_eq!(q.inner.lock().cancelled.len(), 1);

        // The owner dies; the still-alive cancelled twin is now a deregistered
        // alias holding a cursor whose owner is dead.
        drop(v0);
        let mut twin = ex.take_value_of(1);
        assert_eq!(
            twin.get(),
            100..200,
            "the twin still shares the full cursor"
        );

        assert_eq!(
            q.steal(&mut twin, 1, 1),
            StealOutcome::Unregistered,
            "the parked twin has no registration of its own"
        );
        assert_eq!(
            twin.get(),
            100..100,
            "the entry sweep `take`s the dead owner's cursor, emptying the alias"
        );
        let guard = q.inner.lock();
        assert!(guard.running.is_empty(), "the dead owner was swept");
        assert_eq!(guard.waiting.len(), 1, "the remainder moved to waiting");
        assert_eq!(guard.waiting[0].get(), 100..200);
        assert_eq!(guard.cancelled.len(), 1, "the alive twin is still parked");
    }

    #[test]
    fn steal_prefers_waiting_over_robbing_a_peer() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..2, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let _ = q.add(Task::new(500..510));
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Refilled);
        assert_eq!(t.get(), 500..510);
        assert_eq!(
            ex.task_of(1).get(),
            100..200,
            "the fat peer keeps its range: waiting wins over split_two"
        );
        // The worker is re-registered against its brand-new task.
        assert!(q.inner.lock().running[0].0.same_cursor(t.as_task()));
    }

    /// The waiting drain loop pops until it finds *usable* work: an exhausted task
    /// yields `None` and is discarded rather than handed to a worker.
    #[test]
    fn steal_skips_exhausted_waiting_tasks() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..2));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let _ = q.add(Task::new(7..7));
        let _ = q.add(Task::new(500..510));
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Refilled);
        assert_eq!(t.get(), 500..510);
        assert_eq!(
            q.inner.lock().waiting.len(),
            0,
            "both were popped; the unusable one is dropped"
        );
    }

    /// A lone worker that has drained its range cannot be refilled from itself.
    ///
    /// Under the exhausted-task precondition the caller's own task has no work
    /// left, so self-exclusion is no longer *separately* observable: a
    /// zero-remain task is unsplittable and unsharable whether or not the victim
    /// scan filters it out. What this pins is the outcome -- `NoWork`, never a
    /// phantom refill with the caller's own cursor -- plus deregistration. The
    /// predicate itself is pinned by `fattest_skips_the_excluded_cursor`.
    #[test]
    fn steal_excludes_the_caller_as_a_victim() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..1000));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 2), StealOutcome::NoWork);
        assert_eq!(
            t.get(),
            1000..1000,
            "the caller's own drained task is not refilled"
        );
        assert_eq!(
            q.inner.lock().running.len(),
            0,
            "a worker that found no work is deregistered"
        );
    }

    /// `fattest(exclude)` leaves every registration on the excluded cursor out of
    /// the search. That is observable directly even though `steal` empties the
    /// caller's cursor before it looks for a victim: what it excludes is the
    /// whole cursor, so a twin's peer is excluded with it.
    #[test]
    fn fattest_skips_the_excluded_cursor() {
        // One registration: excluding it leaves no candidate at all.
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let only = ex.task_of(0);
        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.fattest(None).map(|task| task.get()),
                Some(0..100),
                "the cursor is there when nothing is excluded"
            );
            assert!(
                guard.fattest(Some(&only)).is_none(),
                "the only cursor in the pool was excluded"
            );
        }

        // Two registrations share the excluded cursor, so both are skipped; the
        // independent cursor is still found (and is not the fattest by `remain`,
        // so the exclusion is what selects it).
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101, 200..201].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 1, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        let guard = q.inner.lock();
        assert_eq!(t0.get(), 200..201, "worker 0 shares worker 2's cursor");
        assert_eq!(
            guard.fattest(Some(&t0)).map(|task| task.get()),
            Some(100..101),
            "both registrations on the excluded cursor must be skipped"
        );
    }

    /// A caller that passes a task with work still left must not lose it: the
    /// refill overwrites `*task`, so the unclaimed range is taken and handed back
    /// to the queue first.
    #[test]
    fn steal_reclaims_a_callers_unclaimed_range() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        // Worker 1 still owns all of 100..200.
        let mut t = ex.take_value_of(1);
        let old = t.handle();
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Refilled);
        let t = ex.rebind(1, t);
        // The range it held came back through `waiting` and was handed to the
        // same worker, so none of it was dropped.
        assert_eq!(t.get(), 100..200);
        assert_eq!(
            q.inner.lock().waiting.len(),
            0,
            "the reclaimed range was handed out, not duplicated"
        );
        assert_eq!(
            old.get(),
            100..100,
            "the old cursor was drained by the reclaim, so nobody re-executes it"
        );
    }

    /// A speculative twin that calls `steal` without draining its shared cursor
    /// first: the reclaim `take`s the *shared* remainder into `waiting`, so the
    /// peer's cursor empties too and the caller gets the range back on a fresh
    /// cursor. A `clone` instead of a `take` would hand the same bytes to two
    /// workers.
    #[test]
    fn steal_reclaims_a_twins_shared_cursor_whole() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 0 drains its crumb and joins worker 1's cursor speculatively:
        // `min_chunk_size = 100` refuses to halve 100..200.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 100, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        assert_eq!(t0.get(), 100..200, "worker 0 shares worker 1's cursor");
        assert!(t0.same_cursor(&ex.task_of(1)));

        // Worker 0 calls `steal` again without draining: the reclaim must take
        // the shared remainder, emptying the peer's cursor as well.
        let mut t0 = ex.take_value_of(0);
        assert_eq!(q.steal(&mut t0, 100, 2), StealOutcome::Refilled);
        assert_eq!(t0.get(), 100..200, "the reclaimed range comes back whole");
        assert!(
            !t0.as_task().same_cursor(&ex.task_of(1)),
            "the refill installs a fresh cursor, so the twin no longer shares"
        );
        let t0 = ex.rebind(0, t0);
        // `take` empties the cursor to start..start, not end..end.
        assert_eq!(
            ex.task_of(1).get(),
            100..100,
            "the shared cursor was emptied to start..start, so the peer cannot re-claim the span"
        );
        assert_eq!(t0.get(), 100..200);
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 2, "no registration was lost");
            assert!(guard.waiting.is_empty(), "the range was handed out again");
            assert!(
                guard.running[0].0.same_identity(&t0),
                "the caller's registration is rebound to its fresh cursor"
            );
            assert_eq!(guard.running[0].0.get(), t0.get());
        }
        let mut t0 = ex.take_value_of(0);
        assert_eq!(
            q.steal(&mut t0, 100, 2),
            StealOutcome::Refilled,
            "the rebound registration survives the worker's next steal"
        );
    }

    #[test]
    fn steal_splits_the_busiest_peer() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..2, 10..14, 100..200].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Refilled);
        // 100..200 has the most work left, so it -- not 10..14 -- is halved.
        assert_eq!(t.get(), 150..200);
        assert_eq!(ex.task_of(2).get(), 100..150);
        assert_eq!(
            ex.task_of(1).get(),
            10..14,
            "the smaller peer is left alone"
        );
        {
            let guard = q.inner.lock();
            assert!(
                guard.running[0].0.same_identity(t.as_task()),
                "the caller's registration is rebound to the split-off ArmedTask"
            );
            assert_eq!(guard.running[0].0.get(), t.get());
        }
        assert_eq!(
            q.steal(&mut t, 1, 1),
            StealOutcome::Refilled,
            "the rebound registration authenticates the worker's next steal"
        );
    }

    /// When the fattest peer is too small to halve (`remain < min_chunk_size * 2`)
    /// the queue falls back to *sharing* it -- but only with speculation enabled.
    ///
    /// The two cases are tested separately because a worker that exhausts its
    /// task and finds no stealable work is deregistered from `running` (so a
    /// concurrent shrink does not mistakenly wait for it). In production a
    /// worker exits after its first `steal` reports anything but
    /// [`StealOutcome::Refilled`]; retrying with different parameters on a
    /// deregistered worker is a test-only scenario.
    #[test]
    fn steal_shares_speculatively_only_when_allowed() {
        // Case 1: speculation disabled -> the crumb is left alone.
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::NoWork);
        assert_eq!(
            ex.task_of(1).get(),
            100..101,
            "the crumb is left alone when speculation is off"
        );

        // Case 2: speculation enabled -> the caller aliases the peer's state.
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 2), StealOutcome::Refilled);
        assert_eq!(t.get(), 100..101);
        assert!(
            t.as_task().same_cursor(&ex.task_of(1)),
            "speculation must alias, not copy"
        );
        {
            let guard = q.inner.lock();
            assert!(
                guard.running[0].0.same_identity(t.as_task()),
                "the sharing worker's registration is rebound to the rebuilt task"
            );
            assert_eq!(guard.running[0].0.get(), t.get());
        }
        assert_eq!(
            q.steal(&mut t, 1, 2),
            StealOutcome::Refilled,
            "the rebound registration authenticates the worker's next steal"
        );
    }

    /// The speculation cap limits how many *live registrations* share one cursor.
    /// The cap `live_sharers() < max_speculative` admits a new sharer only while
    /// fewer than `max_speculative` live workers already alias that cursor,
    /// keeping the total at `max_speculative`.
    #[test]
    fn steal_caps_the_number_of_speculative_sharers() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 1..2, 2..3].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        // All crumbs tie on `remain`, and `max_by_key` documents that ties resolve
        // to the *last* element, so worker 0 joins worker 2.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 1, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        assert!(t0.same_cursor(&ex.task_of(2)));
        // Worker 1 tries to become the third sharer of that same crumb and is
        // refused: the live sharer count has reached the cap.
        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 1, 2), StealOutcome::NoWork);
        let target = ex.task_of(2);
        let guard = q.inner.lock();
        let sharers = guard
            .running
            .iter()
            .filter(|(task, _)| task.is_alive() && task.same_cursor(&target))
            .count();
        assert_eq!(
            sharers, 2,
            "the refused worker must not become a third sharer"
        );
    }

    /// The speculative cap counts *registrations*, not handles: an observer's
    /// `Task` clone shares the cursor without driving it, so it must not use up a
    /// speculative slot.
    ///
    /// Two observer clones of the victim's cursor are taken first. A cap sized by
    /// the cursor's `Arc` refcount would already see them (registration + armed
    /// value + two clones) and refuse the very first share; `live_sharers` admits
    /// it and then still refuses the third *registration*, so the cap keeps
    /// working while the clones are ignored.
    #[test]
    fn a_task_clone_does_not_occupy_a_speculative_slot() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101, 200..201].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        let observer_a = ex.task_of(2);
        let observer_b = ex.task_of(2);

        // Ties on `remain` resolve to the last element, so worker 0 joins
        // worker 2's cursor.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(
            q.steal(&mut t0, 1, 2),
            StealOutcome::Refilled,
            "two observer clones must not fill the only free speculative slot"
        );
        let t0 = ex.rebind(0, t0);
        assert!(t0.same_cursor(&observer_a));

        // Worker 1 is now the third *registration* on that cursor and is refused.
        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 1, 2), StealOutcome::NoWork);
        let guard = q.inner.lock();
        assert_eq!(
            guard.live_sharers(&observer_b),
            2,
            "the cap still counts registrations, clones or not"
        );
        drop(guard);
        assert_eq!(
            q.inner.lock().running.len(),
            2,
            "the refused worker is deregistered"
        );
    }

    /// A refused split must not end the search for a victim.
    ///
    /// The fattest cursor can be full of speculative sharers while a smaller one
    /// still admits another. Reporting `NoWork` there retires the calling worker
    /// for good, so a four-worker pool would permanently lose a worker while work
    /// was still shareable.
    #[test]
    fn steal_shares_a_smaller_cursor_when_the_fattest_is_full() {
        let ex = SyncExecutor::new();
        // Worker 0 owns the fattest range; worker 1's crumb is small.
        let q = TaskQueue::new([0..10, 100..101, 200..201, 300..301].into_iter());
        q.set_threads(4, 1, Some(&ex)).unwrap();

        // Worker 3 gives up its crumb and joins worker 0's cursor: with
        // `min_chunk_size = 10` the 10-wide range cannot be split, and the
        // speculative cap of 2 still has room for one sharer.
        let mut t3 = ex.drained_task_of(3);
        assert_eq!(q.steal(&mut t3, 10, 2), StealOutcome::Refilled);
        let t3 = ex.rebind(3, t3);
        assert!(
            t3.same_cursor(&ex.task_of(0)),
            "worker 3 shares the fattest cursor"
        );

        // Worker 2 gives up its crumb too. The fattest cursor is now at the cap
        // and cannot be split, but worker 1's 100..101 has room for a sharer.
        let mut t2 = ex.drained_task_of(2);
        assert_eq!(
            q.steal(&mut t2, 10, 2),
            StealOutcome::Refilled,
            "NoWork here would retire a worker while another cursor was shareable"
        );
        let t2 = ex.rebind(2, t2);
        assert!(
            t2.same_cursor(&ex.task_of(1)),
            "worker 2 shares the smaller cursor instead"
        );
        assert_eq!(
            q.inner.lock().running.len(),
            4,
            "the caller must stay registered"
        );
    }

    /// `min_chunk_size * 2` used to saturate, so a huge caller-supplied value
    /// (forwarded by `fast-pull` from `options.min_chunk_size`) skipped the split
    /// instead of panicking or wrapping.
    #[test]
    fn steal_skips_split_on_a_huge_min_chunk_size() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..2, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let mut t = ex.drained_task_of(0);
        // No panic, no silent disable: the split branch is simply never taken
        // (`remain / 2 < min`), so the fat peer keeps its whole range.
        assert_eq!(q.steal(&mut t, u64::MAX, 1), StealOutcome::NoWork);
        assert_eq!(
            ex.task_of(1).get(),
            100..200,
            "the peer is untouched when the split is skipped"
        );
    }

    /// The same threshold in `set_threads`'s split-to-grow loop refuses a huge
    /// `min_chunk_size`, so the branch is skipped rather than panicking.
    #[test]
    fn set_threads_skips_split_on_a_huge_min_chunk_size() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100));
        assert!(q.set_threads(2, u64::MAX, Some(&ex)).is_some());
        // The single waiting task is still spawned, but no extra split worker is
        // created because `remain / 2 < min` is true.
        assert_eq!(q.inner.lock().running.len(), 1);
    }

    /// `steal` clamps `min_chunk_size` to at least 1, so the `0` an unset option
    /// produces still splits down to single units instead of reaching
    /// `Task::split_two`'s zero-minimum refusal and retiring the caller with
    /// `NoWork`.
    #[test]
    fn steal_clamps_a_zero_min_chunk_size_to_one() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(
            q.steal(&mut t0, 0, 1),
            StealOutcome::Refilled,
            "a zero minimum must be clamped, not passed through as a refusal"
        );
        assert_eq!(t0.get(), 150..200, "the clamped minimum halves the peer");
        assert_eq!(ex.task_of(1).get(), 100..150);
        assert_eq!(
            q.inner.lock().running.len(),
            2,
            "the caller must stay registered"
        );
    }

    /// The same clamp in `set_threads`: a zero minimum must still split the
    /// waiting range into the requested pool rather than leaving one worker.
    #[test]
    fn set_threads_clamps_a_zero_min_chunk_size_to_one() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100));
        assert!(q.set_threads(2, 0, Some(&ex)).is_some());
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 2, "a zero minimum must still split");
        let mut ranges: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
        drop(guard);
        ranges.sort_by_key(|range| range.start);
        assert_eq!(ranges, [0..50, 50..100]);
    }

    /// A refused split of the *fattest* cursor must not end `steal`'s search: its
    /// `remain` is a snapshot, and its owner can claim between that read and
    /// `split_two`. The smaller cursor still splits, and the caller must get that
    /// half instead of `NoWork`, which would retire it for good.
    #[test]
    fn steal_falls_back_to_a_smaller_cursor_when_the_fattest_split_goes_stale() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..100, 100..180, 300..301].into_iter());
        q.set_threads(3, 10, Some(&ex)).unwrap();
        // The hook runs after `steal` picks the fattest cursor (0..100, 100
        // units) and before its split: claiming 81 units leaves 19, so
        // `19 / 2 < 10` refuses the split the snapshot promised.
        let victim = ex.take_value_of(0);
        let mut claimed = false;
        q.set_before_split_hook(Box::new(move || {
            if !claimed {
                claimed = true;
                assert_eq!(victim.safe_add_start(0, 81), Claim::Span(0..81));
            }
        }));
        let mut caller = ex.drained_task_of(2);
        assert_eq!(
            q.steal(&mut caller, 10, 1),
            StealOutcome::Refilled,
            "a stale refusal of the fattest cursor retired the caller"
        );
        assert_eq!(
            caller.get(),
            140..180,
            "the smaller cursor supplied the half"
        );
        assert_eq!(
            q.inner.lock().running.len(),
            3,
            "the caller must stay registered"
        );
    }

    /// `grow` must try every cursor when the fattest one's snapshot has gone
    /// stale. Ending growth at that one refusal leaves the pool short for the rest
    /// of the session, because `set_threads` is normally called once at start.
    #[test]
    fn grow_falls_back_to_a_smaller_cursor_when_the_fattest_split_goes_stale() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..100, 100..180].into_iter());
        q.set_threads(2, 10, Some(&ex)).unwrap();
        let victim = ex.take_value_of(0);
        let mut claimed = false;
        q.set_before_split_hook(Box::new(move || {
            if !claimed {
                claimed = true;
                assert_eq!(victim.safe_add_start(0, 81), Claim::Span(0..81));
            }
        }));
        assert!(q.set_threads(3, 10, Some(&ex)).is_some());
        let guard = q.inner.lock();
        assert_eq!(
            guard.running.len(),
            3,
            "growth stopped at the stale snapshot of the fattest cursor"
        );
        let mut ranges: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
        drop(guard);
        ranges.sort_by_key(|range| range.start);
        assert_eq!(ranges, [81..100, 100..140, 140..180]);
    }

    /// Growth must apply the same `take` filter as `steal`: an exhausted
    /// registration in `waiting` must not consume a spawn slot. With
    /// `[empty, real]` and room for three workers, the real range still gets a
    /// worker and the pool fills by splitting it -- never by spawning a worker
    /// on the unusable registration.
    #[test]
    fn set_threads_growth_skips_empty_waiting_tasks() {
        let ex = SyncExecutor::new();
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::empty());
        let _ = q.add(Task::new(7..7));
        let _ = q.add(Task::new(500..510));
        q.set_threads(3, 1, Some(&ex)).unwrap();

        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 3, "the pool is filled");
        assert_eq!(guard.waiting.len(), 0, "the real task was consumed");
        let mut ranges: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
        drop(guard);
        ranges.sort_by_key(|r| r.start);
        assert!(
            ranges.iter().all(|r| r.start < r.end),
            "growth spent spawn slots on empty tasks: {ranges:?}"
        );
        // The real work is still represented, partitioned across the pool.
        assert_eq!(
            ranges,
            [500..505, 505..507, 507..510],
            "growth must partition 500..510 across the pool: {ranges:?}"
        );
        assert!(
            ranges.windows(2).all(|w| w[0].end == w[1].start),
            "the ranges must be contiguous: {ranges:?}"
        );
        assert_eq!(
            ranges.iter().map(|r| r.end - r.start).sum::<u64>(),
            10,
            "the ranges must cover exactly 500..510: {ranges:?}"
        );
    }

    /// A shrink puts aborted workers' tasks back into `waiting`, and a later
    /// grow must not spawn one worker per reclaimed registration: several of
    /// them may alias one cursor (a speculative sharer reclaimed while its twin
    /// survives). Growth applies the same `take` handshake, so the reclaimed
    /// cursor is claimed once and the new worker gets a fresh cursor.
    /// A shrink+grow round trip therefore never puts two workers on one cursor
    /// -- the property `max_speculative` bounds for `steal`.
    #[test]
    fn set_threads_shrink_grow_never_duplicates_a_cursor() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..5, 5..10].into_iter());
        // `min_chunk_size = 10` makes both 5-wide ranges unsplittable, so worker
        // 0 can only join worker 1's cursor speculatively.
        q.set_threads(2, 10, Some(&ex)).unwrap();
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 10, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        assert!(
            t0.same_cursor(&ex.task_of(1)),
            "worker 0 aliases worker 1's cursor"
        );

        // Shrink to 1: worker 1 is aborted and its task reclaimed into `waiting`,
        // still aliasing the survivor's cursor.
        q.set_threads(1, 10, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 1);
        assert_eq!(q.inner.lock().waiting.len(), 1);

        // Grow back. The reclaimed alias must be drained with `take`, not spawned
        // as a second sharer of the survivor's cursor.
        q.set_threads(2, 10, Some(&ex)).unwrap();
        let tasks: Vec<_> = {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 2);
            guard.running.iter().map(|(task, _)| task.clone()).collect()
        };
        for (i, a) in tasks.iter().enumerate() {
            for b in &tasks[i + 1..] {
                assert!(
                    !a.same_cursor(b),
                    "shrink+grow spawned two workers on one cursor, \
                     bypassing the speculative-sharing cap"
                );
            }
        }
    }

    /// `grow` must dedupe *several* registrations that alias one cursor, not just
    /// one: the first `take` claims the shared remainder, the rest come back empty
    /// and are skipped instead of each spending a spawn slot. A `break` instead of
    /// a `continue` on the empty ones would leave the later aliases in `waiting`;
    /// spawning them anyway would put two workers on one cursor.
    #[test]
    fn grow_dedupes_every_alias_of_one_cursor() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..100, 200..205, 300..305].into_iter());
        // `min_chunk_size = 60` makes every range unsplittable, so both crumb
        // workers can only join the fat cursor speculatively.
        q.set_threads(3, 60, Some(&ex)).unwrap();
        for id in [1, 2] {
            let mut task = ex.drained_task_of(id);
            assert_eq!(q.steal(&mut task, 60, 3), StealOutcome::Refilled);
            ex.rebind(id, task);
        }
        let survivor = ex.task_of(0);
        assert!(
            ex.task_of(1).same_cursor(&survivor) && ex.task_of(2).same_cursor(&survivor),
            "both crumb workers share the fat cursor"
        );

        // Shrink to one: both aliases are parked in `waiting`, still alive and
        // still sharing the survivor's cursor.
        q.set_threads(1, 60, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 1);
        assert_eq!(
            q.inner.lock().waiting.len(),
            2,
            "both parked registrations alias one cursor"
        );

        // Grow back: the first alias's `take` claims the whole shared remainder,
        // the second comes back empty and must be skipped, not spawned.
        q.set_threads(3, 60, Some(&ex)).unwrap();
        assert_eq!(
            ex.slots.lock().unwrap().len(),
            4,
            "one spawn for the two aliases, not one each"
        );
        {
            let guard = q.inner.lock();
            assert!(guard.waiting.is_empty(), "the empty alias is dropped");
            assert_eq!(guard.running.len(), 2);
            assert!(
                !guard.running[0].0.same_cursor(&guard.running[1].0),
                "the new worker got a fresh cursor, not a share of the survivor's"
            );
        }
        // `take` empties the cursor to start..start, not end..end.
        assert_eq!(
            survivor.get(),
            0..0,
            "the alias's `take` emptied the survivor's cursor to start..start"
        );
    }

    /// Baseline for the next test: with no sharing, one worker owns one task, so
    /// the liveness sweep collects its slot as soon as it exits.
    #[test]
    fn running_sweep_collects_an_exited_worker() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 2);
        ex.kill(0);
        // The entry sweep drops the dead worker, so the request then matches the
        // surviving pool: the call takes the no-op branch and needs no executor.
        let _ = q.set_threads::<SyncExecutor>(1, 1, None);
        assert_eq!(q.inner.lock().running.len(), 1, "the dead slot is swept");
    }

    /// A dead worker's unclaimed range goes back to `waiting` when the sweep
    /// collects its slot: the queue is the last owner of that task, so dropping
    /// the entry would lose work a surviving worker could still do.
    #[test]
    fn running_sweep_reclaims_a_dead_workers_range() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 100..110].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 0 exits without claiming anything.
        ex.kill(0);
        // The entry sweep reclaims the range before the size check; the request
        // then matches the surviving pool, so no executor is needed.
        let _ = q.set_threads::<SyncExecutor>(1, 1, None);

        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "the dead slot is swept");
        assert_eq!(guard.waiting.len(), 1, "its range came back");
        assert_eq!(guard.waiting[0].get(), 0..10);
    }

    /// The liveness sweep keys off the armed identity's alive flag, so a dead
    /// worker's *registration* is reclaimed even while a twin still shares its
    /// cursor — the cursor itself is left to the live twin (see
    /// `a_dead_twin_leaves_the_shared_cursor_to_the_live_peer`).
    #[test]
    fn speculative_sharing_no_longer_defeats_liveness_sweep() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 1, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        // Both `running` entries now share one and the same cursor.
        let guard = q.inner.lock();
        assert!(guard.running[0].0.same_cursor(&guard.running[1].0));
        drop(guard);

        // Worker 0 exits, leaving worker 1 as the only live worker. The handle
        // the test kept observes the death but cannot prevent it.
        ex.kill(0);
        assert!(!t0.is_alive(), "the kept handle does not own the lifetime");
        assert_eq!(ex.live_workers(), 1);

        // The liveness sweep alone must drop the dead worker's slot, even
        // though its speculative twin still references the shared cursor. The
        // request is the one *live* worker, so no executor is needed and the call
        // is not an early return.
        let _ = q.set_threads::<SyncExecutor>(1, 1, None);
        assert_eq!(
            q.inner.lock().running.len(),
            1,
            "dead worker deregistered despite its speculative twin"
        );
    }

    /// A dead speculative twin must not take the shared cursor with it: the live
    /// peer still owns that remainder, and emptying the cursor would only force
    /// it into an unnecessary refill (`Exhausted`, then a `steal` round-trip) for
    /// work it could have gone on claiming. No correctness is at stake -- `take`
    /// cannot re-queue a span the peer already claimed.
    ///
    /// Only the dead registration may be dropped here; the cursor and its range
    /// stay with the peer.
    #[test]
    fn a_dead_twin_leaves_the_shared_cursor_to_the_live_peer() {
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::empty());
        // Two registrations on one cursor, exactly as speculative sharing builds
        // them: separate identities and lifetimes, one progress cursor.
        let peer = ArmedTask::new(0..10);
        let mut twin = ArmedTask::new(0..0);
        twin.share_state(peer.as_task());
        assert!(twin.as_task().same_cursor(peer.as_task()));
        let mut guard = q.inner.lock();
        guard.running.push_back(registration(0, &twin));
        guard.running.push_back(registration(1, &peer));
        drop(guard);

        // The twin's worker exits without claiming anything; the peer lives on.
        drop(twin);

        let mut guard = q.inner.lock();
        let reclaimed = guard.sweep_dead();
        assert!(
            !guard.running.is_empty(),
            "the live peer remains registered"
        );
        assert!(
            !reclaimed,
            "a cursor its live peer still owns is not reclaimed"
        );
        assert_eq!(
            guard.running.len(),
            1,
            "only the dead registration is dropped"
        );
        assert_eq!(
            guard.running[0].0.get(),
            0..10,
            "the live peer's cursor is untouched"
        );
        assert_eq!(
            guard.waiting.len(),
            0,
            "an owned cursor must not be reclaimed"
        );
        drop(guard);
        assert_eq!(peer.get(), 0..10, "the peer keeps its whole range");
    }

    /// A handle that kills another worker when it is dropped.
    ///
    /// `sweep_dead` drops the handle of every entry it removes, so this is the
    /// only way a test can make a *still live* registration die in the middle of
    /// a sweep -- after the snapshot that read it as alive. Only the `ArmedTask`'s
    /// `Drop` clears the alive flag, and nothing else runs between the sweep's
    /// reads.
    struct KillOnDrop {
        victim: Arc<Mutex<Option<ArmedTask>>>,
    }
    impl KillOnDrop {
        fn inert() -> Self {
            Self {
                victim: Arc::new(Mutex::new(None)),
            }
        }
    }
    impl Handle for KillOnDrop {
        fn abort(&mut self) {}
    }
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            // Take the victim out of the slot first: the lock must not be held
            // while the armed value's `Drop` runs, and the temporary in an
            // `if let` scrutinee would live for the whole body.
            let victim = self.victim.lock().unwrap().take();
            if let Some(victim) = victim {
                drop(victim);
            }
        }
    }

    /// A worker that dies *during* a sweep must not survive it as a zombie.
    ///
    /// The sweep's own removals are what kill this worker, so it is alive for the
    /// snapshot that classifies it and dead only afterwards. Reading liveness once
    /// per round is not enough: the dead-work scan and the live-cursor set must
    /// come from the *same* snapshot, and a death after it must be collected by
    /// another round before the sweep returns. Every caller treats
    /// `running.len()` as the live pool right after the sweep.
    ///
    /// The victim's cursor is shared with a twin that stays alive, so the cursor
    /// and its range must stay with that twin instead of being taken.
    #[test]
    fn sweep_collects_a_worker_that_dies_during_the_sweep() {
        let q: TaskQueue<KillOnDrop> = TaskQueue::new(core::iter::empty());

        // Alive for the first snapshot; killed when the sweep reaps the orphan.
        let victim = ArmedTask::new(0..10);
        let mut peer = ArmedTask::new(0..0);
        peer.share_state(victim.as_task());
        assert!(
            peer.as_task().same_cursor(victim.as_task()),
            "the peer shares the cursor"
        );
        let victim_registration = victim.handle();
        let peer_registration = peer.handle();

        // An orphaned dead entry: reclaiming it drops the handle that kills.
        let orphan = ArmedTask::new(100..110);
        let orphan_registration = orphan.handle();
        drop(orphan);

        let mut guard = q.inner.lock();
        guard.running.push_back((
            orphan_registration,
            KillOnDrop {
                victim: Arc::new(Mutex::new(Some(victim))),
            },
        ));
        guard
            .running
            .push_back((victim_registration.clone(), KillOnDrop::inert()));
        guard
            .running
            .push_back((peer_registration.clone(), KillOnDrop::inert()));
        drop(guard);

        let mut guard = q.inner.lock();
        assert!(
            guard.sweep_dead(),
            "the orphaned range was reclaimed in a later round"
        );
        assert!(
            !guard.running.is_empty(),
            "the live peer remains registered"
        );
        assert_eq!(
            guard.running.len(),
            1,
            "a worker that died during the sweep survived it as a zombie"
        );
        assert!(
            guard.running[0].0.same_cursor(&peer_registration),
            "the live peer is the survivor"
        );
        assert_eq!(
            guard.waiting.len(),
            1,
            "only the orphaned range may come back"
        );
        assert_eq!(guard.waiting[0].get(), 100..110);
        drop(guard);
        assert!(
            !victim_registration.is_alive(),
            "the mid-sweep kill happened"
        );
        assert_eq!(peer.get(), 0..10, "the live peer keeps the shared cursor");
    }

    /// The last arm on a cursor *is* the orphan, so its death must reclaim the
    /// range: nobody shares the cursor, and the queue is the last owner of it.
    #[test]
    fn the_last_dead_arm_reclaims_the_cursor() {
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::empty());
        let dead = ArmedTask::new(100..110);
        q.inner.lock().running.push_back(registration(0, &dead));

        // The worker claims nothing before it exits: the whole range is left.
        drop(dead);

        let mut guard = q.inner.lock();
        let reclaimed = guard.sweep_dead();
        assert!(
            guard.running.is_empty(),
            "no live worker remains once the last arm dies"
        );
        assert!(reclaimed, "its orphaned range made work newly findable");
        assert_eq!(guard.waiting.len(), 1, "its range came back");
        assert_eq!(
            guard.waiting[0].get(),
            100..110,
            "the take()ed remainder is queued"
        );
    }

    /// `sweep_dead` reports *reclaimed work*, not "a live registration remains"
    /// and not "a dead registration was dropped". Dropping a dead entry only pays
    /// when its cursor still holds an unclaimed range that no live registration
    /// owns; an empty cursor and a cursor a live peer still owns both leave
    /// `waiting` empty, so a caller that retries on the sweep's answer (the
    /// `NoWork` window in `steal`) would be searching the same live state again.
    #[test]
    fn sweep_dead_reports_only_reclaimed_work() {
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::empty());

        // A dead registration whose cursor still holds work: the remainder comes
        // back and the sweep reports it.
        let dead_with_work = ArmedTask::new(100..110);
        q.inner
            .lock()
            .running
            .push_back(registration(0, &dead_with_work));
        // The worker exits without claiming anything.
        drop(dead_with_work);
        let mut guard = q.inner.lock();
        let waiting = guard.waiting.len();
        assert!(
            guard.sweep_dead(),
            "the unclaimed remainder was moved to `waiting`"
        );
        assert!(
            guard.running.is_empty(),
            "the dead registration was dropped"
        );
        assert_eq!(
            guard.waiting.len(),
            waiting + 1,
            "its range came back to `waiting`"
        );
        assert_eq!(guard.waiting[waiting].get(), 100..110);
        drop(guard);

        // A dead registration whose cursor is already empty: dropping it makes
        // nothing newly findable, so the sweep reports `false` even though
        // `running` shrank.
        let dead_empty = ArmedTask::new(200..210);
        let mut guard = q.inner.lock();
        guard.running.push_back(registration(1, &dead_empty));
        // Claim the whole cursor through an observing handle; `take` leaves the
        // registration with nothing to reclaim.
        assert_eq!(dead_empty.handle().take(), Some(200..210));
        drop(guard);
        drop(dead_empty);
        let mut guard = q.inner.lock();
        let waiting = guard.waiting.len();
        assert!(
            !guard.sweep_dead(),
            "an empty cursor reclaims nothing, so there is no new work"
        );
        assert!(
            guard.running.is_empty(),
            "the dead registration was dropped anyway"
        );
        assert_eq!(
            guard.waiting.len(),
            waiting,
            "nothing was moved to `waiting`"
        );
        drop(guard);

        // No dead registration at all: `running` is untouched and nothing is
        // reclaimed.
        let alive = ArmedTask::new(300..310);
        q.inner.lock().running.push_back(registration(2, &alive));
        let mut guard = q.inner.lock();
        let waiting = guard.waiting.len();
        assert!(
            !guard.sweep_dead(),
            "a sweep with no dead registration reclaims nothing"
        );
        assert_eq!(guard.running.len(), 1, "the live registration is untouched");
        assert_eq!(
            guard.waiting.len(),
            waiting,
            "nothing was moved to `waiting`"
        );
        drop(guard);
        assert_eq!(alive.get(), 300..310, "the live cursor is untouched");
    }

    /// `cancel_task` is the speculation cleanup path: when one sharer finishes the
    /// shared range it aborts the others, sparing the caller.
    ///
    /// Worker 1 becomes a genuine twin by aliasing worker 0's cursor: its own
    /// crumb cannot be split under the large `min_chunk_size`, so `steal` takes
    /// the speculative-share branch. The caller's identity is then the
    /// `ArmedTask` it owns, which is what spares it from the abort.
    #[test]
    fn cancel_task_aborts_twins_but_spares_the_caller() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..101].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 1 shares worker 0's cursor rather than stealing a half range.
        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 10, 2), StealOutcome::Refilled);
        let t1 = ex.rebind(1, t1);
        assert!(
            t1.same_cursor(&ex.task_of(0)),
            "worker 1 aliases worker 0's cursor"
        );

        // Worker 1 finished the shared range and cancels its twins. Its own
        // value is the authentication; it is not aborted itself.
        let v1 = ex.take_value_of(1);
        q.cancel_task(&v1);
        assert_eq!(ex.aborted(), [0], "only the peer sharer is aborted");
        // The aborted twin is now deregistered, leaving only the
        // caller's own entry. (Previously it lingered in `running`.)
        assert_eq!(
            q.inner.lock().running.len(),
            1,
            "aborted twin is deregistered; the caller stays"
        );
        assert!(
            q.inner.lock().running[0].0.same_identity(&t1),
            "the survivor is the caller's own registration"
        );
    }

    /// The normal (non-panicking) path must abort *every* twin, not just the
    /// first: three workers share one cursor, and `cancel_task` on one of them
    /// aborts the other two in their original `running` order while parking both
    /// in `cancelled`. A second call is a no-op.
    #[test]
    fn cancel_task_aborts_every_twin_on_the_normal_path() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200, 2..3].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();

        // Worker 0 drains its crumb and joins worker 1's fat cursor: `60`
        // refuses to halve 100..200, so the share branch runs.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 60, 3), StealOutcome::Refilled);
        let _ = ex.rebind(0, t0);
        assert!(
            ex.task_of(0).same_cursor(&ex.task_of(1)),
            "worker 0 aliases worker 1's cursor"
        );

        // Worker 2 drains its own crumb and joins the same shared cursor.
        let mut t2 = ex.drained_task_of(2);
        assert_eq!(q.steal(&mut t2, 60, 3), StealOutcome::Refilled);
        let _ = ex.rebind(2, t2);
        assert!(
            ex.task_of(2).same_cursor(&ex.task_of(1)),
            "worker 2 aliases worker 1's cursor too"
        );

        let v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert_eq!(
            ex.aborted(),
            [1, 2],
            "both twins are aborted once, in `running` order"
        );
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 1, "only the caller stays registered");
            assert!(
                guard.running[0].0.same_identity(v0.as_task()),
                "the surviving registration is the caller's own"
            );
            assert_eq!(guard.cancelled.len(), 2, "both twins are parked");
            assert!(
                guard.cancelled.iter().all(Task::is_alive),
                "cooperative aborts have not killed the twins yet"
            );
            assert!(
                guard
                    .cancelled
                    .iter()
                    .all(|parked| parked.same_cursor(v0.as_task())),
                "both parked clones share the caller's cursor"
            );
        }

        // A second call finds no remaining twin and produces no new abort.
        q.cancel_task(&v0);
        assert_eq!(ex.aborted(), [1, 2], "a second cancel is a no-op");

        // Both aborted twins are deregistered: their next steal says so.
        let mut twin1 = ex.take_value_of(1);
        let mut twin2 = ex.take_value_of(2);
        assert_eq!(q.steal(&mut twin1, 1, 1), StealOutcome::Unregistered);
        assert_eq!(q.steal(&mut twin2, 1, 1), StealOutcome::Unregistered);
    }

    /// `cancel_task` aborts and deregisters the twin but does **not** reclaim the
    /// remaining range into `waiting`: the caller's still-live task already owns
    /// that cursor, so reclaiming would double-execute. Called before the shared
    /// range is finished (i.e. on live work) it loses nothing, because the caller
    /// keeps the whole remainder.
    #[test]
    fn cancel_task_does_not_reclaim_unfinished_work() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 0 aliases worker 1's 100..200 cursor instead of splitting it:
        // `min_chunk_size = 60` makes `remain < min_chunk_size * 2`, so
        // `split_two` refuses and the speculative-share branch runs.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 60, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        assert!(
            t0.same_cursor(&ex.task_of(1)),
            "worker 0 aliases worker 1's cursor"
        );
        assert_eq!(t0.remain(), 100);

        // Worker 0 cancels its twin while the shared range is still unfinished.
        let v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert_eq!(ex.aborted(), [1]);
        assert_eq!(
            q.inner.lock().running.len(),
            1,
            "aborted victim is deregistered"
        );
        assert_eq!(
            q.inner.lock().waiting.len(),
            0,
            "100 units of unfinished work were intentionally NOT reclaimed (would double-execute)"
        );
        assert_eq!(
            t0.remain(),
            100,
            "the caller's cursor still owns every remaining unit"
        );

        // The cancelled twin dying must not make the sweep reclaim its share:
        // the caller's live registration still owns the cursor.
        ex.kill(1);
        q.inner.lock().sweep_dead();
        assert_eq!(
            q.inner.lock().waiting.len(),
            0,
            "a dead cancelled twin's range is owned by the caller, not orphaned"
        );
        assert_eq!(
            t0.remain(),
            100,
            "the caller still owns the whole remainder"
        );
        // And the caller itself can claim that remainder to the end.
        let range = t0.get();
        assert_eq!(
            v0.safe_add_start(range.start, range.end - range.start),
            Claim::Last(range),
            "cancel_task must not take the caller's claim away"
        );
    }

    /// The other side of the `cancelled` rule: a live clone is not a cursor
    /// owner. If the caller's registration -- the owner `cancel_task` left the
    /// cursor with -- dies before the aborted twin observes its signal, the sweep
    /// reclaims the whole remainder into `waiting` and the twin's next claim comes
    /// back `Exhausted`. The work is not lost; it waits for the next worker.
    #[test]
    fn a_cancelled_twin_cannot_keep_an_orphaned_cursor() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 0 aliases worker 1's 100..200 cursor: `min_chunk_size = 60`
        // refuses the split, so the speculative-share branch runs.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 60, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        assert!(
            t0.same_cursor(&ex.task_of(1)),
            "worker 0 aliases worker 1's cursor"
        );

        // The owner cancels its twin while the shared range is unfinished. The
        // caller's registration stays and owns the cursor; the twin is parked in
        // `cancelled` and still alive (the abort is cooperative).
        let v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert_eq!(ex.aborted(), [1]);
        assert_eq!(q.inner.lock().cancelled.len(), 1, "the live twin is parked");

        // The owner dies before the twin observes the abort.
        drop(v0);
        q.inner.lock().sweep_dead();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 0, "the dead owner was swept");
        assert_eq!(
            guard.waiting.len(),
            1,
            "the orphaned cursor was reclaimed even though the twin is alive"
        );
        assert_eq!(
            guard.waiting[0].get(),
            100..200,
            "the whole remainder came back"
        );
        assert_eq!(guard.cancelled.len(), 1, "the twin is still parked");
        drop(guard);

        let mut twin = ex.take_value_of(1);
        assert_eq!(twin.get(), 100..100, "the twin's cursor was emptied");
        assert_eq!(
            twin.safe_add_start(100, 1),
            Claim::Exhausted,
            "the cancelled twin cannot claim from a reclaimed cursor"
        );
        assert_eq!(
            q.steal(&mut twin, 1, 1),
            StealOutcome::Unregistered,
            "its registration is gone, so `steal` cannot re-register it"
        );

        // The range is not lost: a new worker picks it up from `waiting`.
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert_eq!(guard.running[0].0.get(), 100..200);
        assert!(guard.waiting.is_empty());
    }

    /// A twin removed by `cancel_task` keeps occupying a speculative slot until
    /// its cooperatively aborted worker actually dies.
    ///
    /// `cancel_task` must deregister the twin (growth must not hand it work, the
    /// sweep must not treat it as a live worker), but `Handle::abort` is
    /// cooperative: the worker can keep claiming from the shared cursor. Parking a
    /// clone in `cancelled` keeps `live_sharers` honest without putting the
    /// registration back into `running` or `waiting`.
    #[test]
    fn a_cancelled_twin_counts_against_the_cap_until_it_dies() {
        let ex = SyncExecutor::new();
        // Worker 2 shares worker 0's 100..200 cursor: with `min_chunk_size = 60`
        // the range cannot split, and the cap of 2 still has one free slot.
        let q = TaskQueue::new([0..100, 200..205, 300..301].into_iter());
        q.set_threads(3, 60, Some(&ex)).unwrap();
        let mut t2 = ex.drained_task_of(2);
        assert_eq!(q.steal(&mut t2, 60, 2), StealOutcome::Refilled);
        let _ = ex.rebind(2, t2);
        assert!(
            ex.task_of(2).same_cursor(&ex.task_of(0)),
            "worker 2 aliases worker 0's cursor"
        );
        // Drain worker 1 so its cursor cannot be the third party's fallback.
        let _v1 = ex.drained_task_of(1);

        // Worker 0 (the owner) cancels its twin while worker 2's value is still
        // alive: the abort has not been observed yet.
        let v0 = ex.take_value_of(0);
        let owner = v0.handle();
        q.cancel_task(&v0);
        assert_eq!(ex.aborted(), [2], "the twin is signalled");
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 2, "worker 2 left `running`");
            assert_eq!(guard.cancelled.len(), 1, "its live clone is parked");
            assert_eq!(
                guard.live_sharers(&owner),
                2,
                "the cancelled twin still drives the cursor"
            );
            let caller = ArmedTask::new(400..1100);
            assert!(
                guard.shareable(caller.as_task(), 2).is_none(),
                "a third sharer must be refused while the cancelled twin can claim"
            );
            assert!(
                guard.shareable(caller.as_task(), 1).is_none(),
                "`max_speculative <= 1` still refuses everyone"
            );
        }

        // The twin now observes the abort and dies; the next sweep drops its
        // clone, which frees the slot.
        ex.kill(2);
        q.inner.lock().sweep_dead();
        {
            let guard = q.inner.lock();
            assert!(guard.cancelled.is_empty(), "the dead clone is pruned");
            assert_eq!(guard.live_sharers(&owner), 1);
            let caller = ArmedTask::new(400..1100);
            let chosen = guard
                .shareable(caller.as_task(), 2)
                .expect("the freed slot admits a sharer again");
            assert!(
                chosen.same_cursor(&owner),
                "the surviving owner's cursor is shareable once the twin is dead"
            );
        }
    }

    /// A live `cancelled` clone must not be counted as a running worker by
    /// growth: with `running` empty, `set_threads` still spawns up to its target.
    #[test]
    fn cancelled_twins_do_not_block_growth_when_running_is_empty() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 60, Some(&ex)).unwrap();
        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 60, 2), StealOutcome::Refilled);
        let _ = ex.rebind(1, t1);

        let mut v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert_eq!(q.inner.lock().cancelled.len(), 1);
        // The caller finishes its cursor, then leaves: `running` is now empty
        // while the cancelled twin's value is still alive in its slot.
        assert_eq!(v0.safe_add_start(0, 1), Claim::Last(0..1));
        assert_eq!(q.steal(&mut v0, u64::MAX, 1), StealOutcome::NoWork);
        assert_eq!(q.inner.lock().running.len(), 0);
        assert_eq!(q.inner.lock().cancelled.len(), 1);

        assert!(!q.add(Task::new(10..20)), "no live worker exists");
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 2, "growth ignored `cancelled`");
        assert_eq!(guard.cancelled.len(), 1, "the live twin is still parked");
    }

    /// `add` accepts a range with the same numbers as a live cursor: owner
    /// detection is pointer identity, not numeric equality, so the new cursor
    /// must be taken normally.
    #[test]
    fn an_added_range_with_the_same_numbers_is_a_different_cursor() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..10));
        // The huge minimum refuses every split, leaving exactly one worker.
        q.set_threads(2, 100, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 1, "nothing could be split");
        let live = ex.task_of(0);

        let added = Task::new(0..10);
        assert!(
            !added.same_cursor(&live),
            "a fresh Task has its own state even with equal numbers"
        );
        assert!(q.add(added), "worker 0 is live");
        let mut caller = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut caller, 100, 1), StealOutcome::Refilled);
        assert_eq!(caller.get(), 0..10, "the added range is taken");
        assert!(
            !caller.as_task().same_cursor(&live),
            "the taken cursor is the added one, not the drained live cursor"
        );
        assert!(q.inner.lock().waiting.is_empty());
    }

    /// The documented precondition violation: `add` accepts a live worker's own
    /// handle, but the next drain cannot tell an observer from the owner, so it
    /// `take`s the cursor's whole remainder and the worker's next claim comes back
    /// `Exhausted`. Nothing is duplicated (the `take` handshake serialises), and
    /// this test pins the "accepted but wrong" contract instead of leaving it as
    /// prose.
    #[test]
    fn add_accepts_a_live_workers_handle_and_empties_it() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..100, 200..300].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        let live = ex.task_of(0);
        assert!(q.add(live), "worker 0 is live");

        // Worker 1 drains its own range and steals: the queued handle aliases
        // worker 0's cursor, so `take` hands the whole remainder to worker 1.
        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 1, 1), StealOutcome::Refilled);
        assert_eq!(t1.get(), 0..100);

        let t0 = ex.take_value_of(0);
        assert_eq!(
            t0.safe_add_start(0, 1),
            Claim::Exhausted,
            "the owner's cursor was emptied underneath it"
        );
        assert_eq!(t0.get(), 0..0);
    }

    /// An `ArmedTask` that was never registered must not abort anyone, even when
    /// it aliases a live worker's cursor. This is the shape of a speculative twin
    /// value that nobody registered: holding it is not proof of being that
    /// worker, and `cancel_task` takes the value precisely because a `Task` clone
    /// could otherwise be passed on someone else's behalf.
    #[test]
    fn cancel_task_ignores_an_unregistered_twin() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        let peer = ex.task_of(1);
        let mut twin = ArmedTask::new(0..0);
        twin.share_state(&peer);
        assert!(
            twin.as_task().same_cursor(&peer),
            "the twin aliases the peer's cursor"
        );
        // The twin has an identity of its own, and no registration matches it.
        q.cancel_task(&twin);

        assert!(
            ex.aborted().is_empty(),
            "an unregistered twin must not abort its peer"
        );
        assert_eq!(q.inner.lock().running.len(), 2, "no worker deregistered");
        assert_eq!(q.inner.lock().waiting.len(), 0, "nothing was reclaimed");
        assert_eq!(peer.remain(), 100, "the peer keeps its whole range");
    }

    /// A caller deregistered by a shrink (but still running cooperatively) is a
    /// no-op: its registration is gone, so it cannot abort the worker meant to
    /// drain `waiting`. The caller here really shares the surviving worker's
    /// cursor, so without the identity guard every entry sharing that cursor
    /// would be aborted.
    #[test]
    fn cancel_task_after_deregistration_is_a_noop() {
        let ex = SyncExecutor::new();
        // Worker 0 keeps 100..200; worker 1 starts on the 0..1 crumb.
        let q = TaskQueue::new([100..200, 0..1].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 1 drains its crumb and aliases worker 0's 100..200 cursor:
        // `min_chunk_size = 60` refuses the split, so the share branch runs.
        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 60, 2), StealOutcome::Refilled);
        let _ = ex.rebind(1, t1);
        let peer = ex.task_of(0);
        assert!(
            ex.task_of(1).same_cursor(&peer),
            "worker 1 shares the surviving worker's cursor"
        );

        // Shrink to one: worker 1 is deregistered (aborted cooperatively) while
        // worker 0, the cursor's live owner, stays in `running`.
        q.set_threads(1, 60, Some(&ex)).unwrap();
        assert_eq!(
            ex.aborted(),
            [1],
            "the shrink aborted the shared-cursor worker"
        );
        assert_eq!(
            q.inner.lock().running.len(),
            1,
            "only the live owner stays registered"
        );
        assert_eq!(peer.get(), 100..200, "the shared cursor is untouched");

        // The deregistered caller still holds its ArmedTask and shares worker
        // 0's cursor. `cancel_task` must be a no-op rather than abort the owner.
        let t1 = ex.take_value_of(1);
        q.cancel_task(&t1);
        assert_eq!(
            ex.aborted(),
            [1],
            "a deregistered caller must not abort the surviving cursor owner"
        );
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "no worker deregistered");
        assert!(
            guard.running[0].0.same_identity(&peer),
            "the live owner is still registered"
        );
        assert_eq!(guard.running[0].0.get(), 100..200);
        assert!(guard.cancelled.is_empty(), "no twin was parked");
        assert_eq!(
            guard.waiting.len(),
            1,
            "the parked shrink range stays queued"
        );
        assert!(guard.waiting[0].same_cursor(&peer));
    }

    /// The entry sweep removes workers that died before the call, so the request
    /// is satisfied without entering the shrink branch and needs no executor.
    #[test]
    fn set_threads_sweeps_workers_dead_before_the_call() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new((0..5).map(|i| i * 10..(i + 1) * 10));
        q.set_threads(5, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 5);

        // Kill the first 3 workers. The entry sweep removes them first, leaving
        // [alive3, alive4], so the request is already satisfied and the shrink
        // branch does not run at all.
        ex.kill(0);
        ex.kill(1);
        ex.kill(2);

        q.set_threads(2, 1, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(
            guard.running.len(),
            2,
            "the sweep drops the dead entries; the pool is already at the target"
        );
        assert!(
            guard.running.iter().all(|(task, _)| task.is_alive()),
            "a dead worker must not survive the sweep and be aborted later"
        );
        let survivors: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
        drop(guard);
        assert_eq!(
            survivors,
            [30..40, 40..50],
            "the two live workers are the survivors"
        );
        // The dead ids must not appear here: aborting them would mean the shrink
        // ran on the pre-sweep pool.
        assert!(
            ex.aborted().is_empty(),
            "shrink aborted ids the sweep had already removed: {:?}",
            ex.aborted()
        );
    }

    /// A worker deregistered by a failed `steal` (no work found) is rejected
    /// on all subsequent steal attempts — even after new work is added to
    /// `waiting`. Only `set_threads` can re-register a worker.
    #[test]
    fn steal_after_deregistration_is_permanently_rejected() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..1));
        q.set_threads(1, 1, Some(&ex)).unwrap();

        let mut t = ex.drained_task_of(0);
        // No work anywhere: steal reports `NoWork` and deregisters worker 0.
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::NoWork);
        assert_eq!(q.inner.lock().running.len(), 0, "worker deregistered");

        // Add fresh work to waiting.
        let _ = q.add(Task::new(100..200));
        assert_eq!(q.inner.lock().waiting.len(), 1);

        // The deregistered worker still cannot steal -- and now says so
        // explicitly instead of reporting the same `NoWork` as an empty queue.
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Unregistered);
        assert_eq!(
            q.inner.lock().waiting.len(),
            1,
            "waiting undisturbed by rejected caller"
        );

        // Only set_threads can rescue the stranded work.
        q.set_threads(1, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 1);
        assert_eq!(q.inner.lock().waiting.len(), 0);
    }

    /// Multiple registered workers calling `steal` concurrently from
    /// different OS threads: the mutex serialises access, so every task from
    /// `waiting` is handed out exactly once with no loss or duplication.
    #[test]
    fn concurrent_steal_from_waiting_no_loss_or_dup() {
        use std::thread;

        let ex = SyncExecutor::new();
        let q = TaskQueue::new((0..4).map(|i| i * 100..(i + 1) * 100));
        q.set_threads(4, 1, Some(&ex)).unwrap();

        // Add 4 fresh tasks to waiting.
        for i in 0..4u64 {
            let _ = q.add(Task::new(1000 + i * 100..1100 + i * 100));
        }

        let mut handles = Vec::new();
        for id in 0..4usize {
            let q = q.clone();
            let mut t = ex.drained_task_of(id);
            handles.push(thread::spawn(move || {
                let outcome = q.steal(&mut t, 1, 1);
                (id, outcome, t.get())
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        // All 4 succeed (4 waiting tasks available).
        let stolen: Vec<_> = results
            .iter()
            .filter(|(_, outcome, _)| *outcome == StealOutcome::Refilled)
            .map(|(_, _, r)| r.clone())
            .collect();
        assert_eq!(stolen.len(), 4, "all 4 workers got work from waiting");

        // Ranges are non-overlapping and cover exactly 1000..1400.
        let mut sorted = stolen;
        sorted.sort_by_key(|r| r.start);
        assert_eq!(
            sorted,
            [1000..1100, 1100..1200, 1200..1300, 1300..1400],
            "the stolen ranges must partition 1000..1400"
        );
        for w in sorted.windows(2) {
            assert_eq!(
                w[0].end, w[1].start,
                "hole or overlap detected: {:?} and {:?}",
                w[0], w[1]
            );
            assert!(w[0].end > w[0].start, "empty range handed out: {:?}", w[0]);
            assert_eq!(w[0].end - w[0].start, 100);
        }
        assert!(sorted[3].end > sorted[3].start);
        assert_eq!(sorted[3].end - sorted[3].start, 100);
        assert_eq!(sorted.iter().map(|r| r.end - r.start).sum::<u64>(), 400);
        let mut returned: Vec<_> = results.iter().map(|(_, _, r)| r.clone()).collect();
        returned.sort_by_key(|r| r.start);
        assert_eq!(
            returned, sorted,
            "each worker's returned range must be one of the four distinct waiting ranges"
        );
    }

    /// Multiple workers concurrently splitting the same fat peer: the CAS in
    /// `split_two` serialises splits so the resulting sub-ranges form a
    /// non-overlapping *partition* of the original.
    #[test]
    fn concurrent_steal_split_no_overlap() {
        use std::thread;

        let ex = SyncExecutor::new();
        // Worker 3 gets the fat task; workers 0-2 get crumbs.
        let q = TaskQueue::new([0..1, 1..2, 2..3, 0..1000].into_iter());
        q.set_threads(4, 1, Some(&ex)).unwrap();

        let mut handles = Vec::new();
        for id in 0..3usize {
            let q = q.clone();
            let mut t = ex.drained_task_of(id);
            // Each thread returns its task, not a range snapshot: the task owns
            // the worker's lifetime, and a worker that drops it while its
            // peers are still stealing looks dead to the queue -- whose sweep
            // would (correctly) hand its unclaimed range to someone else. That
            // would make the "stolen ranges" below the same range twice.
            handles.push(thread::spawn(move || {
                let outcome = q.steal(&mut t, 1, 1);
                (id, outcome, t)
            }));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

        // All 3 must succeed by splitting the fat peer.
        for (id, outcome, task) in &results {
            assert_eq!(
                *outcome,
                StealOutcome::Refilled,
                "worker {id} failed to steal via split"
            );
            let range = task.get();
            assert!(range.end - range.start > 0, "worker {id} got empty range");
        }

        // The workers' *final* holdings must form a partition: a later split can
        // carve a sub-range out of an earlier steal, so the final snapshot -- not
        // the range handed out at refill time -- is what partitions 0..1000. The
        // fat worker's own remaining range is part of that partition too; leaving
        // it out would let a split that loses a middle piece pass the checks
        // below.
        let mut ranges: Vec<_> = results.iter().map(|(_, _, task)| task.get()).collect();
        ranges.push(ex.task_of(3).get());
        ranges.sort_by_key(|r| r.start);
        assert_eq!(
            ranges.first().unwrap().start,
            0,
            "the partition must start at 0: {ranges:?}"
        );
        assert_eq!(
            ranges.last().unwrap().end,
            1000,
            "the partition must end at 1000: {ranges:?}"
        );
        let mut total = 0;
        for w in ranges.windows(2) {
            assert_eq!(
                w[0].end, w[1].start,
                "split ranges leave a hole: {ranges:?}"
            );
            total += w[0].end - w[0].start;
        }
        total += ranges.last().unwrap().end - ranges.last().unwrap().start;
        assert_eq!(total, 1000, "split ranges do not cover 0..1000: {ranges:?}");
    }

    /// A peer claiming units with `safe_add_start` while another registered
    /// worker repeatedly drains its own cursor and steals/shares the peer's:
    /// every claimed span and the queue's final (empty) remainder must tile the
    /// original range with no loss or overlap.
    #[test]
    fn concurrent_steal_and_peer_claims_partition_the_range() {
        use std::sync::mpsc;
        use std::thread;

        const END: u64 = 4_000;
        const MIN_CHUNK: u64 = 8;

        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..END));
        q.set_threads(1, 1, Some(&ex)).unwrap();

        // The queue's single worker owns 0..END; move its value to the peer
        // thread. A second, manually registered worker starts on an empty cursor
        // and plays the stealer.
        let peer_task = ex.take_value_of(0);
        let mut stealer_task = ArmedTask::new(0..0);
        {
            let mut guard = q.inner.lock();
            assert_eq!(guard.running.len(), 1);
            let (registered, handle) = registration(1, &stealer_task);
            guard.running.push_back((registered, handle));
        }

        // The peer holds off claiming until the stealer has completed its first
        // refill, so the stealer cannot lose the scheduling race to a peer that
        // drains all 4000 units before `steal` runs once. If the stealer exits
        // early (for example with `NoWork`), its sender drops and `recv` returns
        // an error, so the peer is released instead of hanging.
        let (refilled_tx, refilled_rx) = mpsc::channel();
        let peer = thread::spawn(move || {
            let _ = refilled_rx.recv();
            let mut spans = Vec::new();
            loop {
                let range = peer_task.get();
                if range.start >= range.end {
                    break;
                }
                match peer_task.safe_add_start(range.start, 1) {
                    Claim::Span(span) | Claim::Last(span) => spans.push(span),
                    Claim::Exhausted => {}
                }
            }
            spans
        });

        let stealer_queue = q.clone();
        let stealer = thread::spawn(move || {
            let mut spans = Vec::new();
            let mut refills = 0usize;
            let last_outcome = loop {
                // Drain whatever this worker currently owns, then ask for more.
                loop {
                    let range = stealer_task.get();
                    if range.start >= range.end {
                        break;
                    }
                    match stealer_task.safe_add_start(range.start, 1) {
                        Claim::Span(span) | Claim::Last(span) => spans.push(span),
                        Claim::Exhausted => {}
                    }
                }
                match stealer_queue.steal(&mut stealer_task, MIN_CHUNK, 2) {
                    StealOutcome::Refilled => {
                        refills += 1;
                        if refills == 1 {
                            let _ = refilled_tx.send(());
                        }
                    }
                    outcome => break outcome,
                }
            };
            (spans, refills, last_outcome)
        });

        let mut spans = peer.join().unwrap();
        let (stealer_spans, refills, last_outcome) = stealer.join().unwrap();
        spans.extend(stealer_spans);
        spans.sort_unstable_by_key(|span| span.start);
        assert!(refills > 0, "the stealer never obtained any work");
        assert_eq!(
            last_outcome,
            StealOutcome::NoWork,
            "the stealer must leave through NoWork, not a lost registration"
        );
        let mut next = 0;
        for span in spans {
            assert_eq!(
                span.start, next,
                "a span was skipped or claimed twice: next expected {next}, got {span:?}"
            );
            assert!(span.end > span.start, "an empty span was reported");
            next = span.end;
        }
        assert_eq!(next, END, "the claims must cover 0..{END}");
        let mut guard = q.inner.lock();
        guard.sweep_dead();
        assert!(
            guard.running.iter().all(|(task, _)| task.remain() == 0),
            "no unclaimed range may remain in running"
        );
        assert!(
            guard.waiting.is_empty(),
            "no unclaimed range may remain in waiting"
        );
    }

    /// A guard dropped without committing re-queues its span exactly once, and
    /// the span is stealable again through the normal `steal` path.
    #[test]
    fn claim_guard_uncommitted_drop_requeues_span_once() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100u64));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let task = ex.take_value_of(0);

        let guard = q.claim_guarded(&task, 0, 40).expect("0..40 claimable");
        assert_eq!(guard.span(), 0..40);
        assert!(!guard.is_last());
        assert_eq!(task.get(), 40..100, "the claim advanced the cursor");
        drop(guard); // uncommitted -> re-queue

        {
            let inner = q.inner.lock();
            assert_eq!(inner.waiting.len(), 1, "exactly one re-queued task");
            assert_eq!(inner.waiting[0].get(), 0..40);
        }

        // The re-queued span is handed back out through `steal`.
        let mut worker = ArmedTask::new(0..0);
        {
            let mut inner = q.inner.lock();
            let (registered, handle) = registration(1, &worker);
            inner.running.push_back((registered, handle));
        }
        assert_eq!(q.steal(&mut worker, 1, 1), StealOutcome::Refilled);
        assert_eq!(worker.get(), 0..40);
    }

    /// A committed guard does not re-queue on drop: `waiting` stays empty.
    #[test]
    fn claim_guard_committed_drop_does_not_requeue() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100u64));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let task = ex.take_value_of(0);

        let guard = q.claim_guarded(&task, 0, 40).expect("0..40 claimable");
        guard.commit();
        let inner = q.inner.lock();
        assert!(
            inner.waiting.is_empty(),
            "a committed span is not re-queued"
        );
    }

    /// Dropping the queue before the guard makes the `Weak` upgrade fail: the
    /// guard's drop is a harmless no-op and does not panic.
    #[test]
    fn claim_guard_drop_after_queue_gone_is_noop() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100u64));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let task = ex.take_value_of(0);
        let guard = q.claim_guarded(&task, 0, 40).expect("0..40 claimable");
        drop(q);
        drop(ex);
        drop(task);
        drop(guard); // queue already gone: must not panic
    }

    /// An exhausted cursor yields `None`; a claim that consumes the rest of the
    /// range reports `is_last() == true`.
    #[test]
    fn claim_guard_exhausted_is_none_and_last_flag() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..10u64));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let task = ex.take_value_of(0);

        let guard = q.claim_guarded(&task, 0, 10).expect("0..10 claimable");
        assert!(guard.is_last(), "the claim consumed the whole range");
        assert_eq!(guard.span(), 0..10);
        guard.commit();
        assert!(
            q.claim_guarded(&task, 10, 1).is_none(),
            "an exhausted cursor yields None"
        );
    }

    /// Under contention, `claim_guarded` with a random commit/drop decision per
    /// claim still completes every byte exactly once: committed spans are
    /// recorded, dropped spans return to `waiting` and are claimed again, and
    /// the recorded spans tile the range with no loss or overlap.
    #[test]
    fn concurrent_claim_guarded_random_commit_drop_completes_exactly_once() {
        use std::sync::mpsc;
        use std::thread;

        const END: u64 = 4_000;
        const MIN_CHUNK: u64 = 8;
        const WORKERS: usize = 4;

        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..END));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let first = ex.take_value_of(0);

        // Register the remaining workers on empty cursors; they refill via steal.
        let mut tasks = Vec::new();
        tasks.push(first);
        for id in 1..WORKERS {
            let t = ArmedTask::new(0..0);
            {
                let mut inner = q.inner.lock();
                let (registered, handle) = registration(id, &t);
                inner.running.push_back((registered, handle));
            }
            tasks.push(t);
        }

        let (done_tx, done_rx) = mpsc::channel();
        let mut handles = Vec::new();
        for (id, mut task) in tasks.into_iter().enumerate() {
            let q = q.clone();
            let done_tx = done_tx.clone();
            handles.push(thread::spawn(move || {
                let mut committed = Vec::new();
                let mut seed = (id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                loop {
                    loop {
                        let range = task.get();
                        if range.start >= range.end {
                            break;
                        }
                        let Some(guard) = q.claim_guarded(&task, range.start, 1) else {
                            continue;
                        };
                        let span = guard.span();
                        // xorshift64* — deterministic per worker, no deps.
                        seed ^= seed >> 12;
                        seed ^= seed << 25;
                        seed ^= seed >> 27;
                        let r = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
                        if (r >> 63) == 0 {
                            guard.commit();
                            committed.push(span);
                        } else {
                            drop(guard); // re-queue
                        }
                    }
                    match q.steal(&mut task, MIN_CHUNK, 2) {
                        StealOutcome::Refilled => {}
                        // NoWork/Unregistered: this worker is leaving.
                        _ => break,
                    }
                }
                let _ = done_tx.send(committed);
            }));
        }
        drop(done_tx);
        let mut spans = Vec::new();
        while let Ok(part) = done_rx.recv() {
            spans.extend(part);
        }
        for h in handles {
            h.join().unwrap();
        }

        spans.sort_unstable_by_key(|s| s.start);
        let mut next = 0;
        for span in spans {
            assert_eq!(
                span.start, next,
                "a byte was skipped or completed twice: expected {next}, got {span:?}"
            );
            assert!(span.end > span.start, "an empty span was recorded");
            next = span.end;
        }
        assert_eq!(next, END, "the committed spans must cover 0..{END}");
        let mut inner = q.inner.lock();
        inner.sweep_dead();
        assert!(
            inner.running.iter().all(|(t, _)| t.remain() == 0),
            "no unclaimed range may remain in running"
        );
        assert!(
            inner.waiting.is_empty(),
            "no unclaimed range may remain in waiting"
        );
    }

    /// `cancel_task` is a no-op when the registered caller has no speculative
    /// twin: nothing is aborted and no worker is deregistered. This guards
    /// against the call spuriously dropping the caller from `running`.
    #[test]
    fn cancel_task_registered_caller_without_twin_is_noop() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        // Worker 0 owns its own task and shares no cursor with anyone.
        let v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert!(ex.aborted().is_empty(), "nothing to abort without a twin");
        assert_eq!(
            q.inner.lock().running.len(),
            2,
            "both workers must stay registered"
        );
    }

    /// Pins the *correct* handoff when a speculative sharer is reclaimed by a
    /// `set_threads` shrink.
    ///
    /// A speculative sharer aliases its twin's progress cursor (same `state`
    /// pointer). When the shrink aborts the sharer and pushes its task into
    /// `waiting`, that reclaimed task still points at the *surviving* twin's
    /// cursor. The next `steal` or growth to drain it calls `take()` on the
    /// shared cursor: `take()` atomically claims the remaining range for the new
    /// worker and empties the shared cursor, so the survivor twin exits cleanly on
    /// its next `safe_add_start` and the range is executed exactly once.
    ///
    /// This guards against a regression where the handoff would be "fixed" by
    /// dropping the reclaimed task — which would instead LOSE the remaining work
    /// when the survivor is the only live worker left.
    #[test]
    fn shrink_reclaims_speculative_sharer_task_aliasing_live_cursor() {
        let ex = SyncExecutor::new();
        // `min_chunk = 10` makes the 5-element peers too small to split, forcing
        // the *share* branch of `steal` instead of `split_two`.
        let q = TaskQueue::new([0..5, 5..10].into_iter());
        q.set_threads(2, 10, Some(&ex)).unwrap();

        // Worker 0 speculatively aliases worker 1's cursor (5..10).
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 10, 2), StealOutcome::Refilled);
        let t0 = ex.rebind(0, t0);
        assert!(
            t0.same_cursor(&ex.task_of(1)),
            "worker 0 now aliases worker 1's cursor"
        );

        // Shrink to 1: aborts worker 1, reclaims its task into `waiting`.
        q.set_threads(1, 10, Some(&ex)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        let survivor = guard.running[0].0.clone();

        // The reclaimed waiting task aliases the *still-running* survivor's
        // cursor. Whoever drains it next -- a `steal` or a growth -- takes that
        // cursor over rather than copying it.
        assert_eq!(
            guard.waiting.len(),
            1,
            "the aborted sharer's task was reclaimed"
        );
        assert!(
            guard.waiting[0].same_cursor(&survivor),
            "reclaimed task shares the survivor's cursor; the take() handshake transfers it safely"
        );
        drop(guard);

        // Grow again: the new worker drains `waiting` by taking the shared
        // cursor's remainder and gets it on a fresh cursor, while the survivor's
        // cursor is emptied underneath it. The range is handed over, not
        // executed twice.
        q.set_threads(2, 10, Some(&ex)).unwrap();
        let handoff = ex.task_of(2);
        assert_eq!(handoff.get(), 5..10, "the new worker takes the remainder");
        assert_eq!(survivor.get(), 5..5, "the survivor's cursor was emptied");
        assert!(
            !handoff.same_cursor(&survivor),
            "the new worker owns a fresh cursor, not the survivor's"
        );
    }

    /// The shrink shape the speculative cap has to survive: a worker
    /// speculatively shares a fat cursor, then a shrink to two keeps that cursor's
    /// *owner* and a second, unshared cursor while aborting the sharer.
    ///
    /// The sharer's registration is parked in `waiting` and is still alive there:
    /// [`Handle::abort`] is cooperative, so the worker keeps claiming from the
    /// shared cursor until it observes the signal. That live parked registration
    /// is the state the cap used to miss.
    ///
    /// Layout after the shrink:
    /// - `running[0]`: worker 0, the surviving owner, on cursor A (`0..100`).
    /// - `running[1]`: worker 1, on its own cursor B (`200..205`).
    /// - `waiting[0]`: worker 2's live registration, the aborted sharer, also on
    ///   cursor A.
    fn shrunk_twin_with_a_live_waiting_registration() -> (SyncExecutor, TaskQueue<SyncHandle>) {
        let ex = SyncExecutor::new();
        // `min_chunk_size = 60` refuses to halve the fat `0..100` cursor
        // (`100 / 2 < 60`), so the crumb worker must share it speculatively.
        let q = TaskQueue::new([0..100, 200..205, 300..301].into_iter());
        q.set_threads(3, 60, Some(&ex)).unwrap();

        let mut t2 = ex.drained_task_of(2);
        assert_eq!(q.steal(&mut t2, 60, 2), StealOutcome::Refilled);
        let _ = ex.rebind(2, t2);
        assert!(
            ex.task_of(2).same_cursor(&ex.task_of(0)),
            "worker 2 must share the fat cursor, not split it"
        );

        // Shrink to 2: keeps workers 0 and 1, aborts worker 2 and parks its
        // registration in `waiting`. The abort is cooperative, so that
        // registration stays alive until the worker's value is dropped.
        q.set_threads(2, 60, Some(&ex)).unwrap();
        assert_eq!(ex.aborted(), [2], "the shrink aborted exactly worker 2");
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 2);
            assert_eq!(guard.waiting.len(), 1, "worker 2's registration is parked");
            assert!(
                guard.waiting[0].is_alive(),
                "a cooperative abort leaves the worker alive in `waiting`"
            );
            assert!(
                guard.waiting[0].same_cursor(&guard.running[0].0),
                "the parked registration shares the surviving twin's cursor"
            );
        }
        (ex, q)
    }

    /// The speculative cap counts a live twin a `set_threads` shrink parked in
    /// `waiting`.
    ///
    /// The shrink only *signals* the worker it deregisters: the `ArmedTask` keeps
    /// claiming from the shared cursor until it observes the abort, so the
    /// registration left in `waiting` is a live sharer of its twin's cursor.
    /// Admitting another worker there would put `max_speculative + 1` workers on
    /// one cursor -- exactly what the cap exists to bound.
    ///
    /// This is a direct unit test of `shareable`/`live_sharers`, not an
    /// end-to-end `steal` path: `steal` drains `waiting` before it looks for a
    /// share, so the parked registration is normally taken over on a fresh cursor
    /// instead of counted
    /// (`steal_keeps_the_cap_after_a_shrink_stranded_a_live_twin` pins that). The
    /// count still has to be right for a direct call and for any caller that
    /// consults the cap without draining first.
    #[test]
    fn the_speculative_cap_counts_a_live_twin_parked_in_waiting() {
        let (ex, q) = shrunk_twin_with_a_live_waiting_registration();
        let shared = ex.task_of(0); // cursor A, the surviving owner's
        let own = ex.task_of(1); // cursor B, unshared
        // A caller on a third cursor: the worker asking for somewhere to go.
        let caller = ArmedTask::new(400..1100);

        let guard = q.inner.lock();
        let parked = guard.waiting[0].clone();
        assert!(
            guard
                .running
                .iter()
                .all(|(registered, _)| !registered.same_identity(&parked)),
            "the shrink moved the registration out of `running`: it must not be counted twice"
        );
        assert_eq!(
            guard.live_sharers(&shared),
            2,
            "the surviving owner and the cooperatively aborted sharer both drive cursor A"
        );
        assert_eq!(
            guard.live_sharers(&own),
            1,
            "an unshared cursor counts only its own worker"
        );

        // The cap is 2, so cursor A is full: the caller must be offered the
        // smaller cursor that still has room, never a third place on A.
        let chosen = guard
            .shareable(caller.as_task(), 2)
            .expect("cursor B still has room for a sharer");
        assert!(
            !chosen.same_cursor(&shared),
            "the cap ignored the live twin parked in `waiting` and admitted a third sharer"
        );
        assert!(
            chosen.same_cursor(&own),
            "the caller is offered the cursor that still has room"
        );

        // `<= 1` still admits nobody, even onto a cursor with room.
        assert!(guard.shareable(caller.as_task(), 1).is_none());
        assert!(guard.shareable(caller.as_task(), 0).is_none());
    }

    /// End-to-end twinship in `waiting`: a worker on another cursor must not
    /// become the `max_speculative + 1`th sharer of the fat cursor after a shrink
    /// stranded a live twin there.
    ///
    /// `steal` drains `waiting` before it looks for a share, so the parked
    /// registration is handed over with the shared `take` handshake instead of
    /// being counted and left behind: the caller gets the stranded range on a
    /// fresh cursor, the survivor's cursor is emptied, and no cursor ends up with
    /// more than `max_speculative` live registrations.
    #[test]
    fn steal_keeps_the_cap_after_a_shrink_stranded_a_live_twin() {
        let (ex, q) = shrunk_twin_with_a_live_waiting_registration();
        let survivor = ex.task_of(0);

        let mut t1 = ex.drained_task_of(1);
        assert_eq!(q.steal(&mut t1, 60, 2), StealOutcome::Refilled);
        let t1 = ex.rebind(1, t1);
        assert_eq!(
            t1.get(),
            0..100,
            "the drained twin's shared cursor is handed over whole"
        );
        assert!(
            !t1.same_cursor(&survivor),
            "the stealer took the range over on a fresh cursor; sharing it would be one past the cap"
        );

        let guard = q.inner.lock();
        assert_eq!(
            survivor.get(),
            0..0,
            "the survivor's shared cursor was emptied"
        );
        assert!(
            guard.waiting.is_empty(),
            "the parked twin was drained, not left to be counted again"
        );
        for target in guard
            .running
            .iter()
            .map(|(registered, _)| registered)
            .chain(guard.waiting.iter())
        {
            let sharers = guard.live_sharers(target);
            assert!(
                sharers <= 2,
                "cursor {target:?} has {sharers} live sharers, cap is 2"
            );
        }
    }

    /// `cancel_task` looks for twins in `running`; a twin a shrink parked in
    /// `waiting` was already aborted by that shrink and must be left alone here.
    ///
    /// It is not a miss: there is no `running` entry left to deregister, and
    /// aborting it again would drop the parked registration whose range is still
    /// claimable through the shared cursor. The caller must also not be mistaken
    /// for it -- only one abort may happen, and it is the shrink's.
    #[test]
    fn cancel_task_leaves_a_shrunk_twins_parked_registration_alone() {
        let (ex, q) = shrunk_twin_with_a_live_waiting_registration();
        // The owner is the caller: it shares the parked twin's cursor.
        let v0 = ex.take_value_of(0);
        q.cancel_task(&v0);
        assert_eq!(
            ex.aborted(),
            [2],
            "only the shrink's abort may be issued; no second abort of the parked twin"
        );
        let guard = q.inner.lock();
        assert_eq!(
            guard.running.len(),
            2,
            "the caller and its peer stay registered"
        );
        assert_eq!(guard.waiting.len(), 1, "the parked twin stays claimable");
        assert!(
            guard.waiting[0].is_alive(),
            "the parked twin is still winding down"
        );
        drop(guard);
        let _ = ex.rebind(0, v0);
    }

    /// A shrink reclaims only the range the cursor has not passed: a span the
    /// worker already claimed is not put back into `waiting`, so it can never be
    /// executed twice. Whether that span still gets published is the worker's
    /// own obligation — a hard abort that drops it mid-publish truncates it, as
    /// [`Handle::abort`] documents.
    #[test]
    fn shrink_reclaims_only_the_unclaimed_part_of_a_worker() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 100..120].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();

        // Worker 1 has claimed 100..103 and has not published it yet.
        let t1 = ex.take_value_of(1);
        assert_eq!(
            t1.safe_add_start(100, 3),
            Claim::Span(100..103),
            "the claim stops short of the range's end"
        );
        assert_eq!(t1.get(), 103..120);

        // Shrinking to one worker requests the abort of worker 1 and reclaims
        // only what its cursor has not passed.
        q.set_threads(1, 1, Some(&ex)).unwrap();
        assert_eq!(ex.aborted(), [1]);
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert_eq!(guard.waiting.len(), 1);
        assert_eq!(
            guard.waiting[0].get(),
            103..120,
            "only the unclaimed tail may be reclaimed"
        );
        drop(guard);
        assert_eq!(
            t1.get(),
            103..120,
            "the cursor still starts after the claimed span"
        );
    }

    /// The registration a shrink parks in `waiting` is the aborted worker's *own*
    /// handle, not a snapshot: whatever that worker claims before it observes the
    /// abort is already gone from the range the next `take` hands out.
    ///
    /// This is the handshake the shrink+twin path depends on: the parked
    /// registration and the worker's `ArmedTask` share one cursor, so a `steal`
    /// that drains `waiting` takes over exactly the unclaimed tail and the worker
    /// exits on its next claim.
    #[test]
    fn a_shrunk_workers_parked_registration_tracks_its_late_claims() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 100..120].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        // The test plays the aborted worker: it keeps the value, so the
        // registration parked by the shrink stays alive.
        let t1 = ex.take_value_of(1);
        q.set_threads(1, 1, Some(&ex)).unwrap();
        assert_eq!(ex.aborted(), [1]);
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 1);
            assert_eq!(guard.waiting.len(), 1, "worker 1's registration is parked");
            assert_eq!(guard.waiting[0].get(), 100..120);
        }

        // The aborted worker claims one unit before it observes the signal; the
        // parked registration sees it because both drive the same cursor.
        assert_eq!(t1.safe_add_start(100, 1), Claim::Span(100..101));
        assert_eq!(
            q.inner.lock().waiting[0].get(),
            101..120,
            "the parked registration is not a snapshot"
        );

        // The survivor drains `waiting`; `take` hands it only the unclaimed tail,
        // on a fresh cursor, and empties the parked registration's cursor.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 1, 1), StealOutcome::Refilled);
        assert_eq!(t0.get(), 101..120);
        assert_eq!(
            t1.get(),
            101..101,
            "the take emptied the shared cursor instead of leaving work on it"
        );
        assert_eq!(t1.safe_add_start(101, 1), Claim::Exhausted);
        assert!(q.inner.lock().waiting.is_empty());
    }

    /// A worker that dies with work still unclaimed must not strand it: the next
    /// `steal` reaps the dead registration and hands its range to a survivor.
    ///
    /// Before `steal` swept, the fat-task scan merely *skipped* dead entries and
    /// only `set_threads` reclaimed them -- so a panicking worker's whole
    /// remaining range was unreachable until someone happened to resize the pool.
    #[test]
    fn steal_reaps_a_dead_peers_range() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        // Worker 1 dies mid-task: its registration stays, its range unclaimed.
        ex.kill(1);

        // No `set_threads`: only the survivor's refill can rescue the range.
        let mut t0 = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t0, 1, 1), StealOutcome::Refilled);
        assert_eq!(t0.get(), 100..200, "the dead peer's range was stranded");
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "the dead entry was reaped");
        assert_eq!(guard.waiting.len(), 0);
    }

    /// `steal` sweeps only once at entry, but a peer can die right after that
    /// sweep: dropping its `ArmedTask` needs no queue lock. Every victim search
    /// then skips it as dead, so the caller -- possibly the last live worker --
    /// used to retire itself with `NoWork` while the dead peer's range sat in
    /// `running`, unreachable until an external `add`/`set_threads`. The sweep
    /// before `NoWork` must reclaim that range and hand it over.
    #[test]
    fn steal_resweeps_before_retiring_the_last_live_worker() {
        let q: TaskQueue<KeepHandle> = TaskQueue::new(core::iter::empty());
        let peer = ArmedTask::new(200..300);
        let peer_registration = peer.handle();
        let mut caller = ArmedTask::new(0..0);
        {
            let mut guard = q.inner.lock();
            guard
                .running
                .push_back((peer_registration.clone(), KeepHandle));
            guard.running.push_back((caller.handle(), KeepHandle));
        }
        // Kill the peer in the window between the entry sweep and the victim
        // search: that sweep saw it alive, and every search below skips it.
        let mut peer = Some(peer);
        q.set_after_sweep_hook(Box::new(move || drop(peer.take())));

        assert_eq!(
            q.steal(&mut caller, 1, 1),
            StealOutcome::Refilled,
            "retiring the caller here would strand the dead peer's range"
        );
        assert_eq!(caller.get(), 200..300, "the re-swept range is handed over");
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "only the caller stays registered");
        assert!(guard.waiting.is_empty());
        drop(guard);
        assert!(!peer_registration.is_alive(), "the mid-call kill happened");
    }

    /// The retire sweep can remove a dead registration without reclaiming
    /// anything: the peer already claimed its whole range before exiting, so
    /// `take` on its cursor returns `None` and `sweep_dead` reports `false`.
    /// The removal still shifts the caller's entry left. The cached index must
    /// be refreshed even though no retry is needed, or retirement silently
    /// removes nothing when the stale index is past the end of `running`
    /// (`VecDeque::remove` returns `None`), leaving the caller registered after
    /// it reported `NoWork`.
    #[test]
    fn a_retire_after_an_empty_dead_registration_removes_the_caller() {
        let q: TaskQueue<KeepHandle> = TaskQueue::new(core::iter::empty());
        let peer = ArmedTask::new(200..210);
        let peer_registration = peer.handle();
        // The peer claimed its whole range and is about to exit: its cursor is
        // empty, so the retire sweep drops the registration and reclaims nothing.
        assert_eq!(peer_registration.take(), Some(200..210));
        let mut caller = ArmedTask::new(0..0);
        {
            let mut guard = q.inner.lock();
            guard
                .running
                .push_back((peer_registration.clone(), KeepHandle));
            guard.running.push_back((caller.handle(), KeepHandle));
        }
        // Kill the peer in the window between the entry sweep and the retire
        // sweep: the entry sweep saw it alive, and every search skips it.
        let mut peer = Some(peer);
        q.set_after_sweep_hook(Box::new(move || drop(peer.take())));

        assert_eq!(
            q.steal(&mut caller, 1, 1),
            StealOutcome::NoWork,
            "nothing is stealable: the peer's cursor is empty"
        );
        let guard = q.inner.lock();
        assert!(
            guard.running.is_empty(),
            "the sweep dropped the peer and retirement dropped the caller"
        );
        assert!(guard.waiting.is_empty(), "no range was reclaimed");
        drop(guard);
        assert!(!peer_registration.is_alive(), "the mid-call kill happened");
    }

    /// The dangerous shape of the same stale index: a live worker sits *after*
    /// the caller, so the shifted stale index lands on that worker instead of
    /// running past the end. Retiring with the cached index silently
    /// deregisters it, and the queue loses track of its unclaimed range; no
    /// later sweep can reclaim it.
    #[test]
    fn a_retire_after_an_empty_dead_registration_keeps_a_live_worker() {
        let q: TaskQueue<KeepHandle> = TaskQueue::new(core::iter::empty());
        // Three registrations: [dead peer, caller, live peer]. The dead peer's
        // cursor is empty, so the retire sweep removes it but reclaims nothing.
        let dead_peer = ArmedTask::new(200..210);
        let dead_peer_registration = dead_peer.handle();
        assert_eq!(dead_peer_registration.take(), Some(200..210));
        let mut caller = ArmedTask::new(0..0);
        let live_peer = ArmedTask::new(300..400);
        let live_peer_registration = live_peer.handle();
        {
            let mut guard = q.inner.lock();
            guard
                .running
                .push_back((dead_peer_registration.clone(), KeepHandle));
            guard.running.push_back((caller.handle(), KeepHandle));
            guard
                .running
                .push_back((live_peer_registration.clone(), KeepHandle));
        }
        // Kill the dead peer only after the entry sweep: it was alive when that
        // sweep ran, and every search below skips it.
        let mut dead_peer = Some(dead_peer);
        q.set_after_sweep_hook(Box::new(move || drop(dead_peer.take())));

        // `min_chunk_size = u64::MAX` and `max_speculative = 1` leave the live
        // peer's 100 units unsplittable and unshareable, so the caller finds no
        // work and reaches the retire path with the live peer still registered.
        assert_eq!(
            q.steal(&mut caller, u64::MAX, 1),
            StealOutcome::NoWork,
            "nothing is stealable under this min_chunk_size / cap"
        );
        let guard = q.inner.lock();
        assert_eq!(
            guard.running.len(),
            1,
            "only the live peer stays registered"
        );
        assert!(
            guard.running[0].0.same_identity(&live_peer_registration),
            "the retire path must remove the caller, not the shifted live peer"
        );
        assert!(
            !guard
                .running
                .iter()
                .any(|(registered, _)| registered.same_identity(caller.as_task())),
            "the caller's own registration is the one that was retired"
        );
        assert!(guard.waiting.is_empty(), "no range was reclaimed");
        drop(guard);
        assert!(
            !dead_peer_registration.is_alive(),
            "the mid-call kill happened"
        );
    }

    /// `add` reaps a dead registration too, so a task added after a worker
    /// panicked is not queued behind a range nobody can reach.
    #[test]
    fn add_reaps_a_dead_peers_range() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..1, 100..200].into_iter());
        q.set_threads(2, 1, Some(&ex)).unwrap();
        ex.kill(1);
        assert!(q.add(Task::new(500..510)), "worker 0 is still live");

        let mut t0 = ex.drained_task_of(0);
        // FIFO: the reaped range comes before the added one.
        assert_eq!(q.steal(&mut t0, 1, 1), StealOutcome::Refilled);
        assert_eq!(t0.get(), 100..200);
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert_eq!(guard.waiting.len(), 1, "the added task still waits");
        assert_eq!(guard.waiting[0].get(), 500..510);
    }

    /// A `usize::MAX` request is bounded by the work, not by a constant: growth
    /// stops once no range can be split under `min_chunk_size`. Eight one-byte
    /// pieces are all this queue can feed, so eight workers is all it spawns.
    #[test]
    fn set_threads_stops_at_the_splittable_work() {
        let ex = HoldExecutor {
            spawned: Arc::new(Mutex::new(0)),
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(core::iter::once(0..8));
        q.set_threads(usize::MAX, 1, Some(&ex)).unwrap();
        assert_eq!(
            q.inner.lock().running.len(),
            8,
            "the pool grows only as far as the splittable work feeds it"
        );
    }

    /// `None` does not roll back the sweep: dead registrations are dropped and
    /// the ranges they still hold are handed back to `waiting`, so the next call
    /// with an executor can still spend them.
    #[test]
    fn set_threads_none_still_reclaims_dead_work() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..10));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        ex.kill(0);

        assert!(q.set_threads::<SyncExecutor>(2, 1, None).is_none());
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 0, "the dead entry was swept");
        assert_eq!(guard.waiting.len(), 1, "its range went back to waiting");
        assert_eq!(guard.waiting[0].get(), 0..10);
    }

    /// `Debug` shows the pool sizes without requiring `H: Debug` (`SyncHandle`
    /// has no `Debug` impl at all) and without locking the queue.
    #[test]
    fn queue_debug_reports_the_pool_sizes() {
        use std::format;
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::once(0..5));
        let text = format!("{q:?}");
        assert!(text.contains("waiting: 1"), "pool sizes missing: {text}");
        assert!(text.contains("running: 0"), "pool sizes missing: {text}");
    }

    /// The `try_lock` fallback: formatting the queue while its lock is held
    /// reports `<locked>` instead of blocking on a non-reentrant mutex. This is
    /// the path a panic message or a log line takes when it formats the queue
    /// from inside a queue operation.
    #[test]
    fn queue_debug_reports_a_held_lock() {
        use std::format;
        let q: TaskQueue<SyncHandle> = TaskQueue::new(core::iter::once(0..5));
        let guard = q.inner.lock();
        let text = format!("{q:?}");
        drop(guard);
        assert!(text.contains("<locked>"), "held lock not reported: {text}");
        assert!(
            !text.contains("waiting: 1"),
            "a held lock must not print pool sizes: {text}"
        );
    }

    /// Drives one full refill under the `spin` backend: an extra smoke test for
    /// the path `std` builds never compile. It is not the only coverage there --
    /// the test module has no `cfg` gate, so `cargo test --no-default-features
    /// --features spin` runs the whole suite against `spin::Mutex` too.
    #[cfg(all(feature = "spin", not(feature = "std")))]
    #[test]
    fn spin_backend_serves_a_refill() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..10));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        let _ = q.add(Task::new(100..110));

        let mut t = ex.drained_task_of(0);
        assert_eq!(q.steal(&mut t, 1, 1), StealOutcome::Refilled);
        assert_eq!(t.get(), 100..110);
        assert!(q.inner.lock().running[0].0.is_alive());
    }

    /// A handle for tests that inspect the queue directly: aborting is a no-op
    /// and the type carries no state.
    struct KeepHandle;
    impl Handle for KeepHandle {
        fn abort(&mut self) {}
    }

    /// The identity lookup is the only authentication `steal` has. A value the
    /// queue never handed out that happens to *share* a registered cursor (a
    /// `same_cursor` match) must not be mistaken for that worker: the lookup
    /// would then take the real worker's range and register the forger under the
    /// real worker's slot.
    #[test]
    fn steal_refuses_a_value_that_only_shares_the_cursor() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new(core::iter::once(0..100));
        q.set_threads(1, 1, Some(&ex)).unwrap();
        // Keeps the real worker alive while the test plays the forger.
        let registered = ex.take_value_of(0);

        let mut forger = ArmedTask::new(0..0);
        forger.share_state(&registered.handle());

        assert_eq!(
            q.steal(&mut forger, 1, 1),
            StealOutcome::Unregistered,
            "only the registered identity may steal"
        );
        assert_eq!(
            registered.get(),
            0..100,
            "the forger's cursor must not take the real worker's range"
        );
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "the real registration is untouched");
        assert!(guard.waiting.is_empty(), "no range was moved to waiting");
    }

    /// A shrink parks the aborted worker's own registration in `waiting` while
    /// that worker may still be claiming from a shared cursor. Sweeping a dead
    /// twin of that cursor must leave the range with the parked twin instead of
    /// reclaiming it: the parked worker's next claim would come back empty while
    /// its work detoured through `waiting`.
    #[test]
    fn a_parked_live_twin_keeps_its_cursor_owned_across_a_sweep() {
        let q: TaskQueue<KeepHandle> = TaskQueue::new(core::iter::empty());
        let parked = ArmedTask::new(0..100);
        let mut dead_twin = ArmedTask::new(0..0);
        dead_twin.share_state(&parked.handle());
        {
            let mut guard = q.inner.lock();
            guard.running.push_back((dead_twin.handle(), KeepHandle));
            guard.waiting.push_back(parked.handle());
        }
        drop(dead_twin);

        let mut guard = q.inner.lock();
        guard.sweep_dead();
        assert!(guard.running.is_empty(), "the dead twin was removed");
        assert_eq!(
            guard.waiting.len(),
            1,
            "the parked registration must not come with a reclaimed copy"
        );
        assert_eq!(
            parked.get(),
            0..100,
            "the parked twin still owns the whole cursor"
        );
    }

    /// The same parked registration stops counting once its worker exits: the
    /// speculative cap must not be held by a `Task` whose `ArmedTask` is gone.
    #[test]
    fn a_dead_parked_registration_does_not_count_as_a_sharer() {
        let q: TaskQueue<KeepHandle> = TaskQueue::new(core::iter::empty());
        let owner = ArmedTask::new(0..100);
        let mut parked = ArmedTask::new(0..0);
        parked.share_state(&owner.handle());
        {
            let mut guard = q.inner.lock();
            guard.running.push_back((owner.handle(), KeepHandle));
            guard.waiting.push_back(parked.handle());
            assert_eq!(
                guard.live_sharers(&owner.handle()),
                2,
                "a live parked twin shares the cursor"
            );
        }
        drop(parked);

        assert_eq!(
            q.inner.lock().live_sharers(&owner.handle()),
            1,
            "a parked registration whose worker exited must not occupy a slot"
        );
    }

    /// Two registrations that share one cursor and die together must return that
    /// range once, not twice: the first `take` empties the cursor and the second
    /// comes back `None`.
    #[test]
    fn two_dead_arms_of_one_cursor_return_one_range() {
        let q: TaskQueue<KeepHandle> = TaskQueue::new(core::iter::empty());
        let a = ArmedTask::new(0..100);
        let mut b = ArmedTask::new(0..0);
        b.share_state(&a.handle());
        {
            let mut guard = q.inner.lock();
            guard.running.push_back((a.handle(), KeepHandle));
            guard.running.push_back((b.handle(), KeepHandle));
        }
        drop(a);
        drop(b);

        let mut guard = q.inner.lock();
        guard.sweep_dead();
        assert!(guard.running.is_empty());
        assert_eq!(
            guard.waiting.len(),
            1,
            "the shared cursor must be queued once"
        );
        assert_eq!(guard.waiting[0].get(), 0..100);
    }

    /// Slots a [`KillingExecutor`] parks its spawned values in. The handle takes
    /// slot 0, simulating a *kept* worker that exits at the same moment a shrink
    /// aborts a surplus one.
    #[derive(Clone)]
    struct Slots(Arc<Mutex<Vec<Option<ArmedTask>>>>);
    struct KillingHandle(Slots);
    impl Handle for KillingHandle {
        fn abort(&mut self) {
            // Called once per surplus worker. Simulate the first (kept)
            // worker exiting at the same moment: its value is dropped, so the
            // registration the shrink keeps is already dead.
            self.0.0.lock().unwrap()[0].take();
        }
    }
    struct KillingExecutor(Slots);
    impl Executor for KillingExecutor {
        type Handle = KillingHandle;
        fn execute(&self, task: ArmedTask, _: TaskQueue<Self::Handle>) -> Self::Handle {
            let mut slots = self.0.0.lock().unwrap();
            slots.push(Some(task));
            KillingHandle(self.0.clone())
        }
    }

    /// A shrink takes its `len` snapshot before draining, and nothing waits for
    /// the workers it keeps. If one of them exits in between, its registration
    /// stays in `running` as a dead entry while `running.len()` still equals the
    /// target. The call must sweep that entry and top the pool back up; otherwise
    /// it returns a short pool with reclaimable work sitting in `waiting`, and
    /// with no survivor left there is nothing to run the sweep that fixes it.
    #[test]
    fn a_shrink_that_loses_a_preserved_worker_tops_the_pool_back_up() {
        let slots = Arc::new(Mutex::new(Vec::new()));
        let ex = KillingExecutor(Slots(slots.clone()));
        let q = TaskQueue::new([0..10, 20..30, 40..50].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 3);

        q.set_threads(2, 1, Some(&ex)).unwrap();

        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 2);
            assert!(
                guard.running.iter().all(|(task, _)| task.is_alive()),
                "the shrink kept a dead registration instead of topping the pool up"
            );
            let mut running: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
            running.sort_by_key(|r| r.start);
            assert_eq!(running, [20..30, 40..50]);
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(
                waiting.len(),
                1,
                "the reclaimed range stays queued for a survivor"
            );
            assert_eq!(waiting[0], 0..10);
        }
        assert_eq!(
            all_ranges(&q),
            [0..10, 20..30, 40..50],
            "the shrink and top-up must preserve every range"
        );
        assert_eq!(
            slots.lock().unwrap().len(),
            4,
            "the top-up spawned exactly one replacement worker"
        );
        assert_eq!(
            slots.lock().unwrap()[3].as_ref().unwrap().get(),
            40..50,
            "the replacement worker takes the parked range"
        );
    }

    /// The same shrink shape with no executor: after the second sweep the pool is
    /// short, and there is no way to top it up. Reporting `Some(())` there would
    /// tell the caller the request was handled while reclaimable work sits in
    /// `waiting` with too few workers to run it.
    #[test]
    fn a_shrink_that_needs_growth_without_an_executor_returns_none() {
        let slots = Arc::new(Mutex::new(Vec::new()));
        let ex = KillingExecutor(Slots(slots));
        let q = TaskQueue::new([0..10, 20..30, 40..50].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 3);

        assert!(
            q.set_threads::<KillingExecutor>(2, 1, None).is_none(),
            "the shrink lost a kept worker and needs an executor to top up"
        );
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1, "only one kept worker survived");
        assert_eq!(guard.running[0].0.get(), 20..30);
        let mut waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
        waiting.sort_by_key(|r| r.start);
        assert_eq!(
            waiting,
            [0..10, 40..50],
            "both the parked and the reclaimed range wait for growth"
        );
        drop(guard);
        assert_eq!(all_ranges(&q), [0..10, 20..30, 40..50]);

        // With an executor the next call tops the pool back up.
        assert!(q.set_threads(2, 1, Some(&ex)).is_some());
        assert_eq!(q.inner.lock().running.len(), 2);
        assert_eq!(
            all_ranges(&q),
            [0..10, 20..30, 40..50],
            "the top-up must preserve every range"
        );
    }

    /// A healthy shrink needs no executor: the kept workers are alive, so the
    /// pool is already at the target after the second sweep and the call returns
    /// `Some(())` after aborting and parking the surplus workers.
    #[test]
    fn set_threads_healthy_shrink_without_executor_succeeds() {
        let ex = SyncExecutor::new();
        let q = TaskQueue::new([0..10, 20..30, 40..50].into_iter());
        q.set_threads(3, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 3);

        assert!(
            q.set_threads::<SyncExecutor>(2, 1, None).is_some(),
            "a shrink that keeps two live workers needs no executor"
        );
        assert_eq!(ex.aborted(), [2], "only the surplus worker is aborted");
        assert_eq!(
            ex.slots.lock().unwrap().len(),
            3,
            "the shrink spawned no replacement"
        );
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 2);
            let mut running: Vec<_> = guard.running.iter().map(|(task, _)| task.get()).collect();
            running.sort_by_key(|r| r.start);
            assert_eq!(running, [0..10, 20..30]);
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(waiting.len(), 1, "the aborted worker's range is parked");
            assert_eq!(waiting[0], 40..50);
        }
        assert_eq!(all_ranges(&q), [0..10, 20..30, 40..50]);
    }

    /// An executor that drops its `ArmedTask` inline and then panics, exactly as a
    /// runtime that fails mid-spawn would. It panics on the `panic_on`-th call;
    /// every other call stores the task and returns a handle normally.
    struct PanicsOnce {
        calls: Arc<Mutex<usize>>,
        panic_on: usize,
        tasks: Arc<Mutex<Vec<ArmedTask>>>,
    }
    struct PanicAbortHandle {
        aborts: Arc<Mutex<usize>>,
    }
    impl Handle for PanicAbortHandle {
        /// Records the call and then panics: the queue calls this while holding
        /// its lock, so this is the shape of a `Handle` that breaks its contract.
        fn abort(&mut self) {
            *self.aborts.lock().unwrap() += 1;
            panic!("handle abort panicked");
        }
    }
    impl Executor for PanicsOnce {
        type Handle = PanicAbortHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            let call = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if call == self.panic_on {
                // The hostile shape: the value is gone before the unwind, so the
                // range exists nowhere but in the observer the guard keeps.
                drop(task);
                panic!("executor panicked mid-spawn");
            }
            self.tasks.lock().unwrap().push(task);
            PanicAbortHandle {
                aborts: Arc::new(Mutex::new(0)),
            }
        }
    }

    /// An executor whose worker thread claims a prefix of the spawn's range,
    /// synchronously reports it, and only then panics inside `execute`. This
    /// models a runtime whose worker starts before `execute` unwinds: the panic
    /// guard may requeue only the unclaimed tail.
    struct ClaimsPrefixThenPanics {
        claimed: Arc<Mutex<Vec<core::ops::Range<u64>>>>,
        /// Keeps the worker's value -- and thus its alive flag -- parked.
        worker: Arc<Mutex<Option<ArmedTask>>>,
    }
    impl Executor for ClaimsPrefixThenPanics {
        type Handle = PanicAbortHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            let (claimed_tx, claimed_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let range = task.get();
                let span = match task.safe_add_start(range.start, 10) {
                    Claim::Span(span) | Claim::Last(span) => span,
                    Claim::Exhausted => panic!("the worker's first claim must succeed"),
                };
                let _ = claimed_tx.send(span);
                task
            });
            let span = claimed_rx
                .recv()
                .expect("the worker must report its claimed prefix");
            self.claimed.lock().unwrap().push(span);
            *self.worker.lock().unwrap() = Some(worker.join().unwrap());
            panic!("executor panicked after its worker claimed a prefix");
        }
    }

    /// An `Executor::execute` panic must not cost the queue the range it had
    /// already claimed for that spawn: the guard puts the unclaimed remainder back
    /// into `waiting`, the lock stays usable, and a later call dispatches it.
    #[test]
    fn set_threads_requeues_a_range_when_execute_panics() {
        let ex = PanicsOnce {
            calls: Arc::new(Mutex::new(0)),
            panic_on: 1,
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(core::iter::once(0..100));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.set_threads(2, 1, Some(&ex))
        }))
        .is_err();
        assert!(panicked, "the executor's panic must escape the queue call");

        {
            let guard = q.inner.lock();
            assert!(
                guard.running.is_empty(),
                "the unwound spawn was never registered"
            );
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(waiting.len(), 1, "the spawn's range must come back");
            assert_eq!(
                waiting[0],
                0..100,
                "the range `take`n for the spawn must come back, not vanish"
            );
        }

        // The queue still works: a live executor dispatches the same range.
        let live = PanicAbortExecutor {
            slots: Arc::new(Mutex::new(Vec::new())),
            aborts: Arc::new(Mutex::new(0)),
        };
        q.set_threads(1, 1, Some(&live)).unwrap();
        let guard = q.inner.lock();
        assert_eq!(guard.running.len(), 1);
        assert!(guard.running[0].0.is_alive());
        assert_eq!(guard.running[0].0.get(), 0..100);
        assert!(guard.waiting.is_empty());
    }

    /// When the first spawn succeeds and a later one panics, the recovery must
    /// keep the already-registered worker alive and intact, requeue only the
    /// failed spawn's range, and let the next call top the pool up without
    /// duplicating slots or losing ranges.
    #[test]
    fn set_threads_keeps_existing_registrations_when_a_later_execute_panics() {
        let ex = PanicsOnce {
            calls: Arc::new(Mutex::new(0)),
            panic_on: 2,
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new([0..100, 200..300].into_iter());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.set_threads(3, 1, Some(&ex))
        }))
        .is_err();
        assert!(panicked, "the executor's panic must escape the queue call");
        assert_eq!(*ex.calls.lock().unwrap(), 2);

        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.running.len(),
                1,
                "the first successful spawn stays registered"
            );
            assert!(
                guard.running[0].0.is_alive(),
                "the first worker is still alive"
            );
            assert_eq!(
                guard.running[0].0.get(),
                0..100,
                "the first registration keeps its cursor"
            );
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(waiting.len(), 1, "only the failed spawn's range comes back");
            assert_eq!(waiting[0], 200..300);
        }
        assert_eq!(
            ex.tasks.lock().unwrap().len(),
            1,
            "the executor kept only the first worker's task"
        );
        assert_eq!(ex.tasks.lock().unwrap()[0].get(), 0..100);

        // A live executor tops the pool up on the next call.
        let live = PanicAbortExecutor {
            slots: Arc::new(Mutex::new(Vec::new())),
            aborts: Arc::new(Mutex::new(0)),
        };
        q.set_threads(3, 1, Some(&live)).unwrap();
        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 3, "the pool reaches the target");
            assert!(guard.waiting.is_empty());
        }
        assert_eq!(
            live.slots.lock().unwrap().len(),
            2,
            "the top-up spawns only the two missing workers"
        );
        assert_eq!(
            all_ranges(&q),
            [0..100, 200..250, 250..300],
            "the existing registration and the split waiting range must tile the work"
        );
    }

    /// When growth splits a running range and the split's spawn panics, the
    /// unwind guard requeues the split-off high half while the already-registered
    /// worker keeps its low half. This covers the split branch of `grow`, which
    /// the waiting-drain tests above never reach.
    #[test]
    fn set_threads_requeues_the_split_half_when_execute_panics() {
        let ex = PanicsOnce {
            calls: Arc::new(Mutex::new(0)),
            panic_on: 2,
            tasks: Arc::new(Mutex::new(Vec::new())),
        };
        let q = TaskQueue::new(core::iter::once(0..100));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.set_threads(2, 1, Some(&ex))
        }))
        .is_err();
        assert!(panicked, "the executor's panic must escape the queue call");
        assert_eq!(*ex.calls.lock().unwrap(), 2);

        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.running.len(),
                1,
                "the first worker from `waiting` stays registered"
            );
            assert!(guard.running[0].0.is_alive());
            assert_eq!(
                guard.running[0].0.get(),
                0..50,
                "the registered worker keeps the split's low half"
            );
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(
                waiting.len(),
                1,
                "the failed spawn's high half must come back to waiting"
            );
            assert_eq!(waiting[0], 50..100);
        }
        assert_eq!(ex.tasks.lock().unwrap().len(), 1);
        assert_eq!(
            ex.tasks.lock().unwrap()[0].get(),
            0..50,
            "the worker's own value shares the split cursor"
        );
    }

    /// A spawn whose worker thread has already claimed a prefix before `execute`
    /// panics: the unwind guard must requeue only the unclaimed tail, never the
    /// prefix the worker may still publish.
    #[test]
    fn set_threads_requeues_only_the_unclaimed_tail_when_execute_panics_after_a_claim() {
        let ex = ClaimsPrefixThenPanics {
            claimed: Arc::new(Mutex::new(Vec::new())),
            worker: Arc::new(Mutex::new(None)),
        };
        let q = TaskQueue::new(core::iter::once(0..100));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.set_threads(1, 1, Some(&ex))
        }))
        .is_err();
        assert!(panicked, "the executor's panic must escape the queue call");
        {
            let claimed = ex.claimed.lock().unwrap();
            assert_eq!(
                claimed.len(),
                1,
                "the worker claimed the spawn's prefix before the panic"
            );
            assert_eq!(claimed[0], 0..10);
        }
        {
            let guard = q.inner.lock();
            assert!(
                guard.running.is_empty(),
                "the unwound spawn was never registered"
            );
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(
                waiting.len(),
                1,
                "only the unclaimed tail may return to waiting"
            );
            assert_eq!(waiting[0], 10..100);
        }
        assert!(
            ex.worker
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .handle()
                .is_alive(),
            "the worker that claimed the prefix is still alive"
        );
    }

    /// A `Handle::abort` panic inside `cancel_task` unwinds while the queue's lock
    /// is held. Neither backend poisons the lock, so the queue must still serve
    /// work, and the twin must be *deregistered and parked* before the abort runs:
    /// `VecDeque::retain_mut` does not truncate on a panicking closure, so doing
    /// the abort inside it would leave the twin registered with nothing left to
    /// remove it. Nothing is lost here either, because the twins share the caller's
    /// cursor and `cancel_task` never reclaims anything.
    #[test]
    fn a_panicking_abort_in_cancel_task_leaves_the_queue_usable() {
        let aborts = Arc::new(Mutex::new(0));
        let q: TaskQueue<PanicAbortHandle> = TaskQueue::new(core::iter::empty());
        let mut caller = ArmedTask::new(0..10);
        let mut twin = ArmedTask::new(0..0);
        twin.share_state(caller.as_task());
        {
            let mut guard = q.inner.lock();
            guard.running.push_back((
                caller.handle(),
                PanicAbortHandle {
                    aborts: aborts.clone(),
                },
            ));
            guard.running.push_back((
                twin.handle(),
                PanicAbortHandle {
                    aborts: aborts.clone(),
                },
            ));
        }
        assert!(q.add(Task::new(100..110)), "a live worker exists");

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.cancel_task(&caller);
        }))
        .is_err();
        assert!(panicked, "the handle's panic must escape `cancel_task`");
        assert_eq!(*aborts.lock().unwrap(), 1, "the twin was aborted once");

        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.running.len(),
                1,
                "the twin is deregistered before `abort` runs"
            );
            assert!(
                guard.running[0].0.same_identity(caller.as_task()),
                "the caller's own registration must survive the unwind"
            );
            assert_eq!(
                guard.cancelled.len(),
                1,
                "the twin's live clone is parked before `abort` runs"
            );
            assert!(
                guard.cancelled[0].is_alive(),
                "the cooperative abort has not killed the twin yet"
            );
            assert_eq!(
                guard.waiting.len(),
                1,
                "the only queued task is the one `add` put there"
            );
        }
        assert_eq!(
            q.steal(&mut caller, 1, 1),
            StealOutcome::Refilled,
            "the queue must still be usable after the unwind"
        );
        assert_eq!(caller.get(), 100..110);
    }

    /// The same panic with *two* twins pins the two-phase order rather than the
    /// single-twin special case: every twin is removed from `running` and parked
    /// in `cancelled` before the first `abort` runs, so the unwind cannot leave
    /// the second one registered (or unparked). With one twin, "park all, then
    /// abort" and "abort as you remove" look identical.
    #[test]
    fn a_panicking_abort_in_cancel_task_parks_every_twin_first() {
        let aborts = Arc::new(Mutex::new(0));
        let q: TaskQueue<PanicAbortHandle> = TaskQueue::new(core::iter::empty());
        let mut caller = ArmedTask::new(0..10);
        let mut twin_a = ArmedTask::new(0..0);
        twin_a.share_state(caller.as_task());
        let mut twin_b = ArmedTask::new(0..0);
        twin_b.share_state(caller.as_task());
        {
            let mut guard = q.inner.lock();
            for task in [&caller, &twin_a, &twin_b] {
                guard.running.push_back((
                    task.handle(),
                    PanicAbortHandle {
                        aborts: aborts.clone(),
                    },
                ));
            }
        }
        assert!(q.add(Task::new(100..110)), "a live worker exists");

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.cancel_task(&caller);
        }))
        .is_err();
        assert!(panicked, "the handle's panic must escape `cancel_task`");
        assert_eq!(
            *aborts.lock().unwrap(),
            1,
            "the first abort panicked, so exactly one was reached"
        );

        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.running.len(),
                1,
                "both twins are deregistered before the first `abort` runs"
            );
            assert!(
                guard.running[0].0.same_identity(caller.as_task()),
                "the caller's own registration must survive the unwind"
            );
            assert_eq!(
                guard.cancelled.len(),
                2,
                "both twins are parked, not just the one the abort reached"
            );
            assert!(
                guard.cancelled.iter().all(Task::is_alive),
                "a cooperative abort has not killed either twin yet"
            );
            assert!(
                guard
                    .cancelled
                    .iter()
                    .all(|parked| parked.same_cursor(caller.as_task())),
                "both parked clones share the caller's cursor"
            );
            assert_eq!(
                guard.waiting.len(),
                1,
                "the only queued task is the one `add` put there"
            );
        }
        assert_eq!(
            q.steal(&mut caller, 1, 1),
            StealOutcome::Refilled,
            "the queue must still be usable after the unwind"
        );
        assert_eq!(caller.get(), 100..110);
    }

    /// A `Handle` whose `Drop` panics once: the queue drops handles while
    /// holding its lock. The unwind must release the lock and leave the queue
    /// consistent and usable.
    struct PanicDropHandle {
        panicked: Arc<AtomicBool>,
    }
    impl Handle for PanicDropHandle {
        fn abort(&mut self) {}
    }
    impl Drop for PanicDropHandle {
        fn drop(&mut self) {
            assert!(
                self.panicked.swap(true, Ordering::SeqCst),
                "handle drop panicked"
            );
        }
    }

    #[test]
    fn a_panicking_drop_in_cancel_task_leaves_the_queue_usable() {
        let panicked = Arc::new(AtomicBool::new(false));
        let q: TaskQueue<PanicDropHandle> = TaskQueue::new(core::iter::empty());
        let mut caller = ArmedTask::new(0..10);
        let mut twin = ArmedTask::new(0..0);
        twin.share_state(caller.as_task());
        {
            let mut guard = q.inner.lock();
            guard.running.push_back((
                caller.handle(),
                PanicDropHandle {
                    panicked: panicked.clone(),
                },
            ));
            guard.running.push_back((
                twin.handle(),
                PanicDropHandle {
                    panicked: panicked.clone(),
                },
            ));
        }
        assert!(q.add(Task::new(100..110)), "a live worker exists");

        let panicked_drop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.cancel_task(&caller);
        }))
        .is_err();
        assert!(
            panicked_drop,
            "the handle's drop panic must escape `cancel_task`"
        );
        assert!(
            panicked.load(Ordering::SeqCst),
            "the twin's handle was dropped"
        );

        {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 1, "the twin is deregistered");
            assert!(
                guard.running[0].0.same_identity(caller.as_task()),
                "the caller's own registration survived"
            );
            assert_eq!(guard.cancelled.len(), 1, "the twin is parked in cancelled");
            assert_eq!(guard.waiting.len(), 1, "the queued task is untouched");
        }
        assert_eq!(
            q.steal(&mut caller, 1, 1),
            StealOutcome::Refilled,
            "the queue must still be usable after the unwind"
        );
        assert_eq!(caller.get(), 100..110);
    }

    /// A panicking `Handle::drop` in `sweep_dead` must not cost the sweep the
    /// ranges it has already reclaimed: each range is written back to `waiting`
    /// before its entry's handle is dropped. Entries not yet removed stay in
    /// `running` for a later sweep, and nothing is pushed twice.
    #[test]
    fn a_panicking_drop_in_sweep_dead_keeps_reclaimed_ranges() {
        let q: TaskQueue<PanicDropHandle> = TaskQueue::new(core::iter::empty());
        let first_dead = ArmedTask::new(0..10);
        let panicking_dead = ArmedTask::new(20..30);
        let last_dead = ArmedTask::new(40..50);
        let first_registration = first_dead.handle();
        let panicking_registration = panicking_dead.handle();
        let last_registration = last_dead.handle();
        drop(first_dead);
        drop(panicking_dead);
        drop(last_dead);
        {
            let mut guard = q.inner.lock();
            // Removal runs in reverse index order: `last_dead` is reclaimed
            // cleanly, then `panicking_dead`'s handle panics on drop, and
            // `first_dead` is not reached.
            guard.running.push_back((
                first_registration.clone(),
                PanicDropHandle {
                    panicked: Arc::new(AtomicBool::new(true)),
                },
            ));
            guard.running.push_back((
                panicking_registration,
                PanicDropHandle {
                    panicked: Arc::new(AtomicBool::new(false)),
                },
            ));
            guard.running.push_back((
                last_registration,
                PanicDropHandle {
                    panicked: Arc::new(AtomicBool::new(true)),
                },
            ));
        }

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.inner.lock().sweep_dead();
        }))
        .is_err();
        assert!(panicked, "the handle's drop panic must escape `sweep_dead`");

        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.running.len(),
                1,
                "the unreached dead entry stays in `running`"
            );
            assert!(
                guard.running[0].0.same_identity(&first_registration),
                "the entry not reached before the panic is still registered"
            );
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(
                waiting,
                [40..50, 20..30],
                "every range reclaimed before the panic must already be in `waiting`"
            );
        }

        // The remaining dead entry is still collectable by a later sweep; its
        // handle no longer panics because its `panicked` flag is already set.
        let mut guard = q.inner.lock();
        assert!(
            guard.sweep_dead(),
            "the remaining dead entry is collected and reclaimed"
        );
        assert!(guard.running.is_empty(), "no zombie entry survived");
        let mut waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
        waiting.sort_by_key(|range| range.start);
        assert_eq!(waiting, [0..10, 20..30, 40..50]);
    }

    /// An executor whose handles panic on `abort`, for the shrink path.
    struct PanicAbortExecutor {
        slots: Arc<Mutex<Vec<Option<ArmedTask>>>>,
        aborts: Arc<Mutex<usize>>,
    }
    impl Executor for PanicAbortExecutor {
        type Handle = PanicAbortHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            self.slots.lock().unwrap().push(Some(task));
            PanicAbortHandle {
                aborts: self.aborts.clone(),
            }
        }
    }

    /// A `Handle::abort` panic inside the shrink branch must not cost the queue
    /// any of the drained ranges: every surplus `Task` is parked in `waiting`
    /// before the first `abort` runs, so the unwind leaves the ranges queued
    /// (exactly once each), the kept prefix registered, and the queue usable.
    #[test]
    fn a_panicking_abort_in_a_shrink_keeps_the_drained_ranges() {
        let slots = Arc::new(Mutex::new(Vec::new()));
        let aborts = Arc::new(Mutex::new(0));
        let ex = PanicAbortExecutor {
            slots: slots.clone(),
            aborts: aborts.clone(),
        };
        let q = TaskQueue::new(core::iter::once(0..100));
        q.set_threads(4, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 4);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.set_threads(1, 1, Some(&ex))
        }))
        .is_err();
        assert!(panicked, "the handle's panic must escape `set_threads`");
        assert_eq!(*aborts.lock().unwrap(), 1, "one abort was attempted");

        let mut worker = {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 1, "the kept prefix survived");
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(
                waiting,
                [50..75, 75..100, 25..50],
                "every drained range returned to `waiting` once"
            );
            drop(guard);
            slots.lock().unwrap()[0]
                .take()
                .expect("the kept worker still holds its task")
        };
        assert_eq!(
            all_ranges(&q),
            [0..25, 25..50, 50..75, 75..100],
            "the unwind must lose no range and duplicate none"
        );
        assert_eq!(
            q.steal(&mut worker, 1, 1),
            StealOutcome::Refilled,
            "the queue must still be usable after the unwind"
        );
        assert_eq!(
            worker.get(),
            50..75,
            "the survivor steals the first parked range"
        );
        assert_eq!(all_ranges(&q), [0..25, 25..50, 50..75, 75..100]);
    }

    /// An executor whose handles panic on `Drop`, for the shrink path.
    struct PanicDropExecutor {
        slots: Arc<Mutex<Vec<Option<ArmedTask>>>>,
        panicked: Arc<AtomicBool>,
    }
    impl Executor for PanicDropExecutor {
        type Handle = PanicDropHandle;
        fn execute(&self, task: ArmedTask, _q: TaskQueue<Self::Handle>) -> Self::Handle {
            self.slots.lock().unwrap().push(Some(task));
            PanicDropHandle {
                panicked: self.panicked.clone(),
            }
        }
    }

    /// A surplus handle whose `Drop` panics inside the shrink branch must not
    /// cost the queue any of the drained ranges: every surplus `Task` is parked
    /// in `waiting` before the first handle is aborted or dropped, so the unwind
    /// leaves the ranges queued (exactly once each), the kept prefix registered,
    /// and the queue usable.
    #[test]
    fn a_panicking_drop_in_a_shrink_keeps_the_drained_ranges() {
        let slots = Arc::new(Mutex::new(Vec::new()));
        let panicked = Arc::new(AtomicBool::new(false));
        let ex = PanicDropExecutor {
            slots: slots.clone(),
            panicked: panicked.clone(),
        };
        let q = TaskQueue::new(core::iter::once(0..100));
        q.set_threads(4, 1, Some(&ex)).unwrap();
        assert_eq!(q.inner.lock().running.len(), 4);

        let panicked_drop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            q.set_threads(1, 1, Some(&ex))
        }))
        .is_err();
        assert!(
            panicked_drop,
            "the surplus handle's drop panic must escape `set_threads`"
        );
        assert!(
            panicked.load(Ordering::SeqCst),
            "a surplus handle was dropped"
        );

        let mut worker = {
            let guard = q.inner.lock();
            assert_eq!(guard.running.len(), 1, "the kept prefix survived");
            let waiting: Vec<_> = guard.waiting.iter().map(Task::get).collect();
            assert_eq!(
                waiting,
                [50..75, 75..100, 25..50],
                "every drained range returned to `waiting` in order once"
            );
            drop(guard);
            slots.lock().unwrap()[0]
                .take()
                .expect("the kept worker still holds its task")
        };
        {
            let guard = q.inner.lock();
            assert_eq!(
                guard.running.len(),
                1,
                "only the kept registration remains in `running`"
            );
            assert!(
                guard.running[0].0.same_identity(worker.as_task()),
                "the kept prefix's registration survived the unwind"
            );
        }
        assert_eq!(
            all_ranges(&q),
            [0..25, 25..50, 50..75, 75..100],
            "the unwind must lose no range and duplicate none"
        );
        assert_eq!(
            q.steal(&mut worker, 1, 1),
            StealOutcome::Refilled,
            "the queue must still be usable after the unwind"
        );
        assert_eq!(
            worker.get(),
            50..75,
            "the survivor steals the first parked range"
        );
        assert_eq!(all_ranges(&q), [0..25, 25..50, 50..75, 75..100]);
    }
}
