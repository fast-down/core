//! Traits that connect a [`TaskQueue`](crate::TaskQueue) to an async runtime.
//!
//! Implement [`Executor`] to spawn work onto your runtime, and [`Handle`] to give the
//! queue a way to identify and abort the tasks it spawned.

use crate::{ArmedTask, TaskQueue};

/// User-defined executor that runs tasks on a [`TaskQueue`].
///
/// Implement this trait to integrate with any async runtime (e.g. tokio, smol).
/// The associated [`Handle`] type is used for task cancellation and identification.
pub trait Executor {
    /// The runtime-specific handle returned for each spawned worker.
    type Handle: Handle;
    /// Spawns a worker that processes `task` and, once exhausted, refills it via
    /// [`TaskQueue::steal`].
    ///
    /// # Contract
    ///
    /// - **Do not call back into the queue synchronously.** This method is
    ///   invoked by [`TaskQueue::set_threads`] *while the queue's internal lock
    ///   is held*; synchronously calling any `TaskQueue` method (`add`, `steal`,
    ///   `set_threads`, `cancel_task`) on `task_queue` from inside
    ///   `execute` deadlocks. Defer all queue access to the spawned worker
    ///   (e.g. inside `tokio::spawn`), which runs after the lock is released.
    /// - **It runs synchronously on the caller's thread.** `set_threads` may be
    ///   called from any thread, including one that is not inside an async
    ///   runtime (a GUI thread, for example), and the queue's lock is held
    ///   throughout. An executor that needs a runtime must capture its handle in
    ///   advance: calling `tokio::spawn` and relying on the ambient runtime
    ///   panics when there is none, which the bullet on panics forbids.
    /// - **The returned handle must identify the spawned worker.** Its
    ///   [`Handle::is_self`] must return `true` for the id the worker passes to
    ///   [`TaskQueue::steal`] — that handle is the worker's *only* registration
    ///   key. If it fails to match, `steal` reports
    ///   [`StealOutcome::Unregistered`](crate::StealOutcome::Unregistered) and the
    ///   worker exits while work may still be waiting.
    /// - **The spawned worker must keep the very `ArmedTask` it was given until
    ///   it exits.** It arrives by value and owns the registration's lifetime; the
    ///   queue keeps its own [`handle`](ArmedTask::handle) of the same identity
    ///   (taken *before* this call). Moving that value into the spawned future is
    ///   what makes the worker look alive to the liveness sweep in
    ///   [`TaskQueue::set_threads`](TaskQueue::set_threads) and what lets a shrink
    ///   recover its unclaimed range; dropping it marks the worker dead, so the
    ///   queue no longer counts it as a live recipient. An `ArmedTask` cannot be
    ///   cloned, and a `handle` carries no lifetime, so an observer can neither
    ///   keep a worker alive nor substitute for moving the original value in.
    /// - **Do not panic.** `set_threads` calls this *while holding the queue
    ///   lock*, once for each range it has just claimed — either taken out of
    ///   `waiting` or split off the fattest running task. An unwind drops that
    ///   one range on the floor (it is no longer in `waiting` and was never
    ///   registered) and leaves a partially grown `running` behind, so the loss
    ///   is silent and unrecoverable, and the panic escapes a queue operation
    ///   whose callers have no reason to expect it to be fallible.
    /// - **A value dropped inline is recovered by the call that spawned it.**
    ///   `set_threads` claims the range, takes a
    ///   [`handle`](ArmedTask::handle) of the same identity and only then calls
    ///   this method; when it returns it checks that handle. Dropping `task`
    ///   inside `execute` *without running it* therefore puts the range back into
    ///   the queue and stops the growth, instead of leaving it behind a
    ///   registration no worker is left to sweep. That is exactly what a runtime
    ///   which has already shut down does to `spawn` — the future is shut down
    ///   without being polled — so this path needs no special case here. A worker
    ///   that *ran* and then exited before the check — drained its range, or
    ///   claimed a prefix and then panicked — is not that case: the range it did
    ///   not claim is reclaimed and growth goes on, because the runtime has just
    ///   shown that it can run workers. The queue tells the two apart by the
    ///   cursor: only one nobody claimed from still reports the handed range.
    ///   Keeping the value alive instead only delays the reclaim for as long as it
    ///   lives. Capture whatever the spawn needs up front (e.g. a runtime handle
    ///   when the executor is constructed) so this method cannot fail, and never
    ///   panic here.
    fn execute(&self, task: ArmedTask, task_queue: TaskQueue<Self::Handle>) -> Self::Handle;
}

/// Handle returned by [`Executor::execute`], used to abort or identify a running task.
pub trait Handle {
    /// The value that identifies a spawned worker (compared by [`Handle::is_self`]).
    type Id;
    /// Requests cancellation of the worker this handle was returned for.
    ///
    /// # Contract
    ///
    /// Invoked by [`TaskQueue`](crate::TaskQueue) *while its internal lock is
    /// held* — the same reentrancy prohibition as [`Executor::execute`] applies:
    /// do not synchronously call back into the queue. Cancellation may be
    /// cooperative (a signal the worker observes at its next await point); the
    /// queue does not require the worker to have stopped when this returns.
    ///
    /// **Do not panic.** The queue calls this while holding its lock, with the
    /// surplus registrations already drained out of the running set; their tasks
    /// are still on the stack (in a local buffer and inside the `Drain` iterator)
    /// and are only pushed back onto the waiting queue after the loop. An unwind
    /// here drops every one of them, so the ranges those workers had not claimed
    /// are lost for the rest of the session — the same hazard as a panic in
    /// [`Executor::execute`], for the same reason.
    ///
    /// **Cancellation must not lose progress the worker already claimed but has
    /// not published yet.** A worker advances its cursor with
    /// [`Task::safe_add_start`](crate::Task::safe_add_start) (claiming a span) and
    /// only afterwards publishes the result of that span — a write, a send, an
    /// `await`. A hard abort (e.g. `AbortHandle::abort`) takes effect at the
    /// worker's next await point, which is typically inside that very publish, so
    /// the span is claimed and then dropped: the cursor has already moved past it,
    /// [`TaskQueue::set_threads`](TaskQueue::set_threads) can only reclaim what is
    /// still unclaimed, and no worker can ever claim the span again. Implementations
    /// must therefore either cancel cooperatively (observe the signal only between
    /// publishing one unit and claiming the next) or make the claim itself the
    /// publish point, so no await sits between "claimed" and "published". An `abort`
    /// that simply drops the worker mid-unit silently truncates the range it was
    /// working on.
    fn abort(&mut self);
    /// Returns whether `id` identifies the worker this handle was returned for.
    ///
    /// # Contract
    ///
    /// This is the *sole* registration key [`TaskQueue::steal`](crate::TaskQueue::steal)
    /// uses to authenticate a worker (see [`Executor::execute`]). It must be a
    /// pure predicate: `true` iff `id` is the id of the worker spawned by the
    /// `execute` call that returned this handle, consistent across calls. An
    /// implementation that misidentifies its worker makes `steal` silently
    /// strand waiting work.
    ///
    /// It is a hot-path predicate, not a callback point:
    ///
    /// - **Called while the queue lock is held**, a small constant number of
    ///   times per registered entry and call: `steal` asks at most once, stopping
    ///   at the first match; `cancel_task` first locates the caller with one
    ///   scan, then asks every entry sharing the caller's cursor, so the caller's
    ///   own entry (and any twin placed before it) is asked twice. The cost is
    ///   O(number of workers) per call, and the whole queue is blocked while it
    ///   runs.
    /// - **It must be lock-free and very short.** Acquiring a mutex, allocating,
    ///   doing I/O or awaiting here serialises the queue; a lock that another
    ///   thread can hold while it waits for the queue deadlocks it outright.
    /// - **It must not call back into the queue** (nor into [`Handle::abort`]):
    ///   any `TaskQueue` method (`add`, `steal`, `set_threads`, `cancel_task`)
    ///   re-takes the lock and deadlocks.
    fn is_self(&self, id: &Self::Id) -> bool;
}

#[cfg(test)]
mod tests {
    //! Contract tests: these pin the *requirements* [`TaskQueue`] places on
    //! implementors of [`Executor`] / [`Handle`], which the trait signatures
    //! alone cannot express.
    extern crate std;
    use crate::{ArmedTask, Claim, Executor, Handle, StealOutcome, Task, TaskQueue};
    use core::cell::{Cell, RefCell};
    use std::vec::Vec;

    /// A runtime-free stub: `execute` spawns nothing, keeps each handed
    /// `ArmedTask` alive in `tasks` (honouring the keep-alive contract) and
    /// returns a handle carrying a sequential id. `honest` controls whether
    /// `is_self` upholds its contract or violates it (always `false`).
    struct StubExecutor {
        honest: bool,
        next_id: Cell<usize>,
        /// The `ArmedTask` each spawned worker was handed, held for the
        /// duration of the test: dropping it marks the worker dead, so the queue
        /// would treat it as gone. `None` once the test has taken the value to
        /// play the worker itself.
        tasks: RefCell<Vec<Option<ArmedTask>>>,
    }
    struct StubHandle {
        honest: bool,
        id: usize,
    }
    impl Handle for StubHandle {
        type Id = usize;
        fn abort(&mut self) {}
        fn is_self(&self, id: &Self::Id) -> bool {
            self.honest && self.id == *id
        }
    }
    impl Executor for StubExecutor {
        type Handle = StubHandle;
        fn execute(&self, task: ArmedTask, _queue: TaskQueue<Self::Handle>) -> Self::Handle {
            let id = self.next_id.get();
            self.next_id.set(id + 1);
            self.tasks.borrow_mut().push(Some(task));
            StubHandle {
                honest: self.honest,
                id,
            }
        }
    }
    impl StubExecutor {
        /// Takes the value worker `id` holds and advances it to `end..end`,
        /// exactly as a real worker leaves its cursor before calling `steal`.
        fn drained_task_of(&self, id: usize) -> ArmedTask {
            let task = self.tasks.borrow_mut()[id]
                .take()
                .expect("worker still holds its task");
            let range = task.get();
            assert!(range.start < range.end, "worker {id} had no work to drain");
            assert_eq!(
                task.safe_add_start(range.start, range.end - range.start),
                Claim::Last(range),
                "draining claims the whole range"
            );
            task
        }
    }

    /// Returns the queue together with its executor: the test must keep the
    /// executor (and with it the retained `Task`s) alive for as long as the
    /// queue's registration is used.
    fn queue_with_one_worker(honest: bool) -> (StubExecutor, TaskQueue<StubHandle>) {
        let executor = StubExecutor {
            honest,
            next_id: Cell::new(0),
            tasks: RefCell::new(Vec::new()),
        };
        let queue = TaskQueue::new(core::iter::once(0..10));
        // Registers worker 0: its task is handed to `execute`, which retains it,
        // and its handle is stored in `running`. The stub spawns nothing, so
        // nothing consumes the `10..20` we enqueue next -- by construction it
        // stays in `waiting`.
        queue
            .set_threads(1, 1, Some(&executor))
            .expect("executor provided");
        let _ = queue.add(Task::new(10..20));
        (executor, queue)
    }

    /// CONTRACT (`is_self`): the handle returned by `execute` MUST report `true`
    /// for the id of the worker spawned in that same call. This is the *sole*
    /// registration key `steal` has.
    #[test]
    fn honest_is_self_lets_the_worker_steal_waiting_work() {
        let (executor, queue) = queue_with_one_worker(true);
        let mut task = executor.drained_task_of(0);
        assert_eq!(queue.steal(&0, &mut task, 1, 1), StealOutcome::Refilled);
        assert_eq!(task.get(), 10..20);
    }

    /// A broken `is_self` (always `false`) makes `steal` report
    /// [`StealOutcome::Unregistered`] -- distinct from the
    /// [`StealOutcome::NoWork`] a drained queue reports -- while the waiting queue
    /// still holds `10..20`. A worker that treats any non-`Refilled` outcome as
    /// "no work left" exits and silently strands that work.
    #[test]
    fn broken_is_self_strands_waiting_work() {
        let (executor, queue) = queue_with_one_worker(false);
        let mut task = executor.drained_task_of(0);
        // Same queue state as the honest twin above; only `is_self` differs.
        assert_eq!(queue.steal(&0, &mut task, 1, 1), StealOutcome::Unregistered);
        // The caller's task was not refilled, yet 10..20 was never handed out.
        assert_eq!(task.get(), 10..10);
    }

    /// CONTRACT (id pairing): an id that no registered handle recognises is
    /// treated as an unregistered worker -- `steal` refuses it outright, even
    /// with an honest `is_self` and work available.
    #[test]
    fn unregistered_id_cannot_steal() {
        let (executor, queue) = queue_with_one_worker(true);
        let mut task = executor.drained_task_of(0);
        // Worker ids handed out so far: only 0. Id 7 was never registered.
        assert_eq!(queue.steal(&7, &mut task, 1, 1), StealOutcome::Unregistered);
        assert_eq!(task.get(), 10..10);
    }
}
