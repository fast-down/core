//! Traits that connect a [`TaskQueue`](crate::TaskQueue) to an async runtime.
//!
//! Implement [`Executor`] to spawn work onto your runtime, and [`Handle`] to give the
//! queue a way to abort the tasks it spawned.

use crate::{ArmedTask, TaskQueue};

/// User-defined executor that runs tasks on a [`TaskQueue`].
///
/// Implement this trait to integrate with any async runtime (e.g. tokio, smol).
/// The associated [`Handle`] type is used for task cancellation.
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
    /// - **Do not block.** The queue's lock is held and every other worker waits
    ///   on it: under the `spin` backend a blocking spawn spins the pool (and on
    ///   a single core can deadlock it), and under `std` it stalls the queue.
    ///   Hand the future to the runtime and return the handle.
    /// - **The returned handle carries no identity.** A worker is identified
    ///   solely by the [`ArmedTask`] it was handed: [`TaskQueue::steal`] and
    ///   [`TaskQueue::cancel_task`] locate the caller's registration by the
    ///   identity that value shares with the queue's `Task` handle (`same_identity`
    ///   compares them by allocation, not by cursor range). The value is
    ///   moved into the worker and cannot be cloned, so the identity cannot be
    ///   forged; the queue keeps its own [`handle`](ArmedTask::handle) of the
    ///   same identity (taken *before* this call). Moving that value into the
    ///   spawned future is what makes the worker look alive to the liveness sweep
    ///   in [`TaskQueue::set_threads`](TaskQueue::set_threads) and what lets a
    ///   shrink recover its unclaimed range; dropping it marks the worker dead, so
    ///   the queue no longer counts it as a live recipient. An `ArmedTask` cannot
    ///   be cloned, and a `handle` carries no lifetime, so an observer can
    ///   neither keep a worker alive nor substitute for moving the original value
    ///   in. A worker that passes a value the queue never registered (a fresh
    ///   `ArmedTask`, or one whose registration is already gone) gets
    ///   [`StealOutcome::Unregistered`](crate::StealOutcome::Unregistered).
    /// - **Do not panic.** `set_threads` calls this *while holding the queue
    ///   lock*, once for each range it has just claimed — either taken out of
    ///   `waiting` or split off a running task (fattest first). An unwind is
    ///   contained: the queue's unwind guard puts the range's still-unclaimed
    ///   remainder back into `waiting`, so a panic *before* the spawn loses
    ///   nothing. Only a span a worker this method had already spawned claimed is
    ///   past the cursor and can no longer be re-queued by the queue, exactly as
    ///   it is with a cooperative abort (the worker may still publish it). The
    ///   pool is left partially grown — every spawn that completed
    ///   stays registered — and the panic escapes a queue operation whose callers
    ///   have no reason to expect it to be fallible.
    /// - **A value the runtime drops inline is reclaimed by a later sweep.**
    ///   `set_threads` registers the returned handle unconditionally, so
    ///   dropping `task` inside `execute` *without running it* leaves a dead
    ///   registration whose unclaimed range the next liveness sweep (`steal`,
    ///   `add`, or `set_threads`) takes back into `waiting`. That is what a
    ///   runtime which has already shut down does to `spawn` — the future is shut
    ///   down without being polled — and no worker is left to pick its range up
    ///   until such a sweep runs. Keeping the value alive instead only delays
    ///   that reclaim for as long as it lives.
    fn execute(&self, task: ArmedTask, task_queue: TaskQueue<Self::Handle>) -> Self::Handle;
}

/// Handle returned by [`Executor::execute`], used to abort a running task.
///
/// The handle carries no worker identity: the queue authenticates a worker by
/// the [`ArmedTask`] it owns, never by anything on this type. See the identity
/// bullet in [`Executor::execute`].
pub trait Handle {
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
    /// **Do not panic.** The queue calls this while holding its lock, from two
    /// places: the shrink branch of
    /// [`set_threads`](crate::TaskQueue::set_threads), with the surplus
    /// registrations already drained out of the running set; and
    /// [`cancel_task`](crate::TaskQueue::cancel_task), where every twin has
    /// already been removed from the running set and parked for the sharer count
    /// before the first `abort` runs, so an unwind there cannot leave one
    /// registered (and no range is at risk either: the twins share the caller's
    /// cursor, which the caller keeps). In the shrink branch every drained `Task`
    /// is back in `waiting` before the first `abort` runs, so an unwind loses no
    /// unclaimed range: the handles the loop had not reached are dropped with the
    /// unwind and their workers are not signalled, but their registrations stay
    /// in `waiting`. In [`cancel_task`](crate::TaskQueue::cancel_task) the
    /// handles `abort` was not reached for are likewise dropped without being
    /// aborted; their registrations remain parked in `cancelled`. Either way the
    /// panic escapes a queue operation whose callers have no reason to expect it
    /// to be fallible.
    ///
    /// **Cancellation must not lose progress the worker already claimed but has
    /// not published yet.** A worker advances its cursor with
    /// [`ArmedTask::safe_add_start`](crate::ArmedTask::safe_add_start) (claiming a span) and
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
    ///
    /// **It must not block.** Under the `spin` backend the queue lock spins while
    /// this runs, so a blocking implementation starves every other worker (and on
    /// a single core without preemption deadlocks the pool). The default `std`
    /// backend parks waiters instead, but blocking here still stalls the queue.
    ///
    /// # Dropping the handle
    ///
    /// The queue owns each handle. Whenever it drops one from a queue
    /// operation it holds its lock: when a liveness sweep removes a dead
    /// registration, when
    /// [`steal`](crate::TaskQueue::steal) retires a worker with
    /// [`NoWork`](crate::StealOutcome::NoWork), when
    /// [`cancel_task`](crate::TaskQueue::cancel_task) deregisters a twin, and when
    /// [`set_threads`](crate::TaskQueue::set_threads) shrinks the pool (each
    /// surplus handle is dropped right after `abort`). The exception is dropping
    /// the last [`TaskQueue`](crate::TaskQueue) clone: that drops the shared inner
    /// state without taking the lock, so any handles still in `running` are
    /// dropped with it. `Drop` is therefore under the same rules as
    /// [`abort`](Self::abort): cheap, non-blocking, never panicking, and never
    /// calling back into the queue. A blocking drop spins the pool under `spin`.
    /// An unwind from it cannot lose ranges: `sweep_dead` writes each reclaimed
    /// range to `waiting` before dropping that entry's handle, and the shrink
    /// parks its drained tasks in `waiting` before aborting any handle.
    /// [`steal`](crate::TaskQueue::steal)'s `NoWork` retires an exhausted worker,
    /// and [`cancel_task`](crate::TaskQueue::cancel_task) only drops twins that
    /// share the caller's cursor, so neither has a range to lose.
    fn abort(&mut self);
}

#[cfg(test)]
mod tests {
    //! Contract tests: these pin the *requirements* [`TaskQueue`] places on
    //! implementors of [`Executor`] / [`Handle`], which the trait signatures
    //! alone cannot express.
    extern crate std;
    use crate::{ArmedTask, Claim, Executor, Handle, StealOutcome, Task, TaskQueue};
    use core::cell::RefCell;
    use std::vec::Vec;

    /// A runtime-free stub: `execute` spawns nothing, keeps each handed
    /// `ArmedTask` alive in `tasks` (honouring the keep-alive contract) and
    /// returns a handle with no state at all -- cancellation is the only thing
    /// the queue needs from it.
    struct StubExecutor {
        /// The `ArmedTask` each spawned worker was handed, held for the
        /// duration of the test: dropping it marks the worker dead, so the queue
        /// would treat it as gone. `None` once the test has taken the value to
        /// play the worker itself.
        tasks: RefCell<Vec<Option<ArmedTask>>>,
    }
    struct StubHandle;
    impl Handle for StubHandle {
        fn abort(&mut self) {}
    }
    impl Executor for StubExecutor {
        type Handle = StubHandle;
        fn execute(&self, task: ArmedTask, _queue: TaskQueue<Self::Handle>) -> Self::Handle {
            self.tasks.borrow_mut().push(Some(task));
            StubHandle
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
    fn queue_with_one_worker() -> (StubExecutor, TaskQueue<StubHandle>) {
        let executor = StubExecutor {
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

    /// CONTRACT (identity): the queue authenticates a caller solely by the
    /// identity of the `ArmedTask` it handed to `execute`. That exact value --
    /// moved into the worker and never cloneable -- is what gets refilled.
    #[test]
    fn the_armed_task_identity_lets_the_worker_steal_waiting_work() {
        let (executor, queue) = queue_with_one_worker();
        let mut task = executor.drained_task_of(0);
        assert_eq!(queue.steal(&mut task, 1, 1), StealOutcome::Refilled);
        assert_eq!(task.get(), 10..20);
    }

    /// An `ArmedTask` the queue never registered is refused outright, even with
    /// waiting work available: nothing but the registered identity authenticates
    /// a caller, so there is no id to forge and no task pairing to get wrong.
    /// The outcome is [`StealOutcome::Unregistered`], distinct from the
    /// [`StealOutcome::NoWork`] a registered but starved worker gets, and the
    /// waiting queue is left alone.
    #[test]
    fn an_unregistered_armed_task_cannot_steal() {
        use std::format;
        let (_executor, queue) = queue_with_one_worker();
        let mut task = ArmedTask::new(0..10);
        assert_eq!(queue.steal(&mut task, 1, 1), StealOutcome::Unregistered);
        assert_eq!(task.get(), 0..10, "the refused value is untouched");
        // `10..20` still waits for a registered worker.
        let text = format!("{queue:?}");
        assert!(
            text.contains("waiting: 1"),
            "the queue still holds it: {text}"
        );
    }
}
