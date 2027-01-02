# fast-steal

[![GitHub last commit](https://img.shields.io/github/last-commit/fast-down/core/main)](https://github.com/fast-down/core/commits/main)
[![Test](https://github.com/fast-down/core/workflows/Test/badge.svg)](https://github.com/fast-down/core/actions)
[![codecov](https://codecov.io/gh/fast-down/core/branch/main/graph/badge.svg)](https://codecov.io/gh/fast-down/core)
[![Latest version](https://img.shields.io/crates/v/fast-steal.svg)](https://crates.io/crates/fast-steal)
[![Documentation](https://docs.rs/fast-steal/badge.svg)](https://docs.rs/fast-steal)
[![License](https://img.shields.io/crates/l/fast-steal.svg)](https://github.com/fast-down/core/blob/main/LICENSE)

`fast-steal` is an ultra-fast multi-threaded library with fine-grained work stealing.

## Highlights

1. `no_std` support
2. Ultra-fine-grained work stealing for maximum throughput
3. Safe Rust — no `unsafe` code
4. Core paths covered by tests, on both lock backends

## Features

- `std` (default) — backs the queue's lock with `parking_lot::Mutex`.
- `spin` — for `no_std`: build with `--no-default-features --features spin` to use
  `spin::Mutex`; the crate then needs `alloc` too, and `portable-atomic` is a
  dependency either way (`spin` only swaps the queue's lock). The queue calls
  `Executor::execute` and `Handle::abort` while holding that
  lock, so with `spin` those must never block, and `spin::Mutex` is not
  interrupt-safe: do not use the queue from an interrupt handler.

Exactly one lock backend must be enabled; with both, `std` wins.

## Example

The executor captures the runtime it was built on and spawns every worker
through that handle, never through a bare `tokio::spawn`: `set_threads` may be
called from a plain OS thread (with no runtime context), and `tokio::spawn`
would panic there. Each worker yields at a cooperative cancellation point,
then claims one unit with `claim_guarded` and does the work, committing the
guard once the unit is published. The claim guard re-queues a span dropped
before it is committed, so even a hard abort between claim and publish loses
no work.

```rust
use fast_steal::{ArmedTask, Executor, Handle, StealOutcome, TaskQueue};
use std::collections::HashMap;
use tokio::{runtime::Handle as RuntimeHandle, sync::mpsc, task::AbortHandle};

/// Spawns workers on the runtime captured when the executor is built.
struct TokioExecutor {
    rt: RuntimeHandle,
    tx: mpsc::UnboundedSender<(u64, u64)>,
    speculative: usize,
}

#[derive(Clone)]
struct TokioHandle {
    abort: AbortHandle,
}

impl Handle for TokioHandle {
    fn abort(&mut self) {
        // The worker claims through `claim_guarded`, whose guard re-queues any
        // span dropped before it is committed, so even this hard abort loses no
        // claimed-but-unpublished work. Cooperative cancellation is still
        // preferred to avoid re-downloading bytes discarded mid-unit.
        self.abort.abort();
    }
}

impl Executor for TokioExecutor {
    type Handle = TokioHandle;

    fn execute(&self, mut task: ArmedTask, task_queue: TaskQueue<Self::Handle>) -> Self::Handle {
        let tx = self.tx.clone();
        let speculative = self.speculative;
        // `execute` runs while the queue's internal lock is held: never touch
        // `task_queue` synchronously here. Defer every queue call to the spawned
        // worker, which starts after the lock is released.
        let handle = self.rt.spawn(async move {
            loop {
                // The cooperative cancellation point. `AbortHandle::abort` only
                // takes effect where the future suspends, so yielding here --
                // between publishing one unit and claiming the next -- lets a
                // pool shrink stop this worker without losing a claimed span.
                tokio::task::yield_now().await;

                // One snapshot of the cursor per iteration: `start` and `end`
                // move independently while other workers steal from this task.
                let current = task.get();
                if current.start >= current.end {
                    // `Refilled` is the only outcome that hands this worker more
                    // work; `NoWork` and `Unregistered` both end its loop. The
                    // `ArmedTask` itself is the caller's identity: it cannot be
                    // cloned, so another worker cannot impersonate this one.
                    if task_queue.steal(&mut task, 1, speculative) != StealOutcome::Refilled {
                        break;
                    }
                    continue;
                }

                // Claim before computing. `claim_guarded` advances the shared
                // cursor atomically, so two workers can never compute the same
                // unit *within this cursor*; two overlapping ranges are two
                // units and both run (see `TaskQueue::new`). A stale
                // `current.start` yields a shorter span that begins at the real
                // cursor; always use the returned range. The guard re-queues the
                // span if this future is dropped before `commit`.
                let Some(guard) = task_queue.claim_guarded(&task, current.start, 1) else {
                    continue;
                };
                let i = guard.span().start;
                let res = fib(i);
                tx.send((i, res)).unwrap();
                guard.commit();
            }
        });
        TokioHandle {
            abort: handle.abort_handle(),
        }
    }
}

fn fib(n: u64) -> u64 {
    match n {
        0 => 0,
        1 => 1,
        _ => fib(n - 1) + fib(n - 2),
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

#[tokio::main]
async fn main() {
    // The second run sets `speculative = 2`, which lets one extra worker share
    // a busy worker's range; the first keeps it at 1 (no sharing).
    for (pre_data, speculative) in [([1..10, 13..19], 1), ([1..20, 25..29], 2)] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let executor = TokioExecutor {
            rt: RuntimeHandle::current(),
            tx,
            speculative,
        };
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        // `threads` is a target, not a promise: it *registers* at most this many
        // workers and stops early once no range is left to hand out.
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        // Shrinking aborts the surplus workers at their yield point; whatever
        // they had not claimed goes back to `waiting` for the survivors.
        task_queue.set_threads(2, 1, Some(&executor)).unwrap();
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
}
```

## API notes

### `Claim` and `ClaimGuard`

[`TaskQueue::claim_guarded`] atomically advances the shared cursor and reports what
the caller got, wrapped in a [`ClaimGuard`]:

- `Some(guard)` with `guard.is_last() == false` — claimed `guard.span()`; work may
  remain after it (`Claim::Span`).
- `Some(guard)` with `guard.is_last() == true` — claimed `guard.span()`, which
  consumed the rest of the task as of that claim (`Claim::Last`). Later splits
  never shrink the end below `span.end`, so a `Last` stays the last claim.
- `None` — nothing was claimable (`Claim::Exhausted`): the cursor is already at
  the end, the supplied `start` ran ahead of it, or the call asked for no forward
  progress (a zero bias, or a `start` far enough behind the cursor that
  `start + bias` does not pass it).

Always use the returned span instead of assuming `start..start + bias`: a stale
`start` still succeeds, but the span begins at the real cursor and is shorter
than the bias. Claim before computing, so two workers never compute the same
unit. The guard owns the span until you call `guard.commit()`; call it right
after the span reaches its sink (a successful send/write). If the worker's
future is dropped before committing — a hard abort, a runtime shutdown — the
guard's `Drop` re-queues the span so another worker picks it up, closing the
claim→publish hole. Committing is lock-free and does no queue work.

### `StealOutcome`

[`TaskQueue::steal`] refills a worker whose range is exhausted:

- `StealOutcome::Refilled` — `*task` now holds fresh work and the worker is
  re-registered against it. "Fresh" is what the queue handed out, not a promise
  that work remains: a speculative twin can drain the shared cursor first.
- `StealOutcome::NoWork` — the worker was registered but nothing was stealable:
  `waiting` held no usable (non-empty) task, and no registered cursor could be
  split or take another sharer. It is deregistered as a side effect (it is
  leaving), and that is
  permanent: no later call re-registers that worker. Only a later
  [`TaskQueue::set_threads`] can restart or top up the pool, by spawning a
  **new** worker through `Executor::execute`. If a live worker remains in the
  pool, work added later with [`TaskQueue::add`] can be picked up on that
  worker's next `steal`; only when no live worker remains must the caller wait
  for `set_threads`.
- `StealOutcome::Unregistered` — no registration has the identity of the
  `ArmedTask` passed: the worker has already left (a failed steal, a shrink,
  `cancel_task`, a liveness sweep), or the value was never handed out. No live
  registration is deregistered, no work is handed out, and the binding itself is
  not replaced. Dead registrations are still swept first, so a dead owner's
  unclaimed range moves to `waiting`; if the caller is a deregistered alias
  still sharing that cursor, the sweep may empty the range it observes.

Only `Refilled` means "more work". Treating `Unregistered` as a harmless
"nothing to do" would let a worker that already left download a range the queue
no longer associates with it; `NoWork` genuinely means the queue had nothing for
this worker at that moment, so a worker that gets it must exit.

Both calls take the `ArmedTask` itself, never an id: it is the one value the
queue moved into `Executor::execute`, it is not `Clone`, and it carries its
registration's identity. A `Task` clone shares that identity but would let an
observer stand in for another worker, so neither `steal` nor `cancel_task`
accepts one.

### `set_threads`

[`TaskQueue::set_threads`] takes a worker target (`threads`), a minimum split
size, and an optional executor:

- `threads` is a target and an upper bound on how many workers **that call
  registers**, not a promise. Growth drains `waiting`, then splits the fattest
  running range (falling back to every other cursor when that one's snapshot has
  gone stale), and stops as soon as both run dry; it returns `Some(())` even
  when fewer workers were registered than requested, and a worker that dies while
  growth runs stays counted until the next sweep, so `Some(())` does not promise
  `threads` live workers either. A call that is short of `threads` **without** an
  executor returns `None` — including the top-up after a shrink, when a kept
  worker died during the call, and even when no work exists to spawn. The sweep
  still runs, so the next call with an executor resumes the growth. A shrink the
  same call performed is not rolled back: the surplus workers are already aborted
  and their registrations parked in `waiting`, so the pool is smaller even though
  the call reports `None`. Every
  spawn is registered,
  including one a dead runtime drops (it is swept later), so `Executor::execute`
  runs at most until the pool reaches `threads`. `0` is clamped to
  one, and there is no constant upper bound on the target (with
  `min_chunk_size == 1` the ceiling is `threads` or one worker per remaining
  unit), so callers must bound untrusted values themselves.
- A worker that exits through `StealOutcome::NoWork` is **not** replaced
  automatically, and it is never re-registered. The live pool can sit below the
  target until the next `set_threads` call, which fills it with new workers; the
  queue never spawns a worker on its own.
- Shrinking aborts the surplus workers and returns their not-yet-claimed ranges
  to `waiting` for the survivors. A span a worker already claimed through
  [`TaskQueue::claim_guarded`] but had not committed is re-queued by its
  [`ClaimGuard`]'s `Drop`, so even a hard abort loses no claimed work; cooperative
  cancellation is still preferred to avoid re-downloading bytes discarded
  mid-unit. `Handle::abort` must not panic: the drained ranges are already back in
  `waiting` when an unwind happens, but the handles it had not reached are
  dropped without aborting their workers.
- `Executor::execute` is called while the queue's lock is held, for both the
  `waiting` drain and every split, so it must not re-enter the queue.

[`TaskQueue::claim_guarded`]: https://docs.rs/fast-steal/latest/fast_steal/struct.TaskQueue.html#method.claim_guarded
[`ClaimGuard`]: https://docs.rs/fast-steal/latest/fast_steal/struct.ClaimGuard.html
[`TaskQueue::add`]: https://docs.rs/fast-steal/latest/fast_steal/struct.TaskQueue.html#method.add
[`TaskQueue::steal`]: https://docs.rs/fast-steal/latest/fast_steal/struct.TaskQueue.html#method.steal
[`TaskQueue::set_threads`]: https://docs.rs/fast-steal/latest/fast_steal/struct.TaskQueue.html#method.set_threads
