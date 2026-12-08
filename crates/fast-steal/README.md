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
  `Executor::execute`, `Handle::abort` and `Handle::is_self` while holding that
  lock, so with `spin` those must never block, and `spin::Mutex` is not
  interrupt-safe: do not use the queue from an interrupt handler.

Exactly one lock backend must be enabled; with both, `std` wins.

## Example

The executor captures the runtime it was built on and spawns every worker
through that handle, never through a bare `tokio::spawn`: `set_threads` may be
called from a plain OS thread (with no runtime context), and `tokio::spawn`
would panic there. Each worker yields at a cooperative cancellation point,
claims one unit with `safe_add_start`, and only then does the work, so an abort
can never drop a span that was claimed but not published.

```rust
use fast_steal::{ArmedTask, Claim, Executor, Handle, StealOutcome, TaskQueue};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{runtime::Handle as RuntimeHandle, sync::mpsc, task::AbortHandle};

/// Spawns workers on the runtime captured when the executor is built.
struct TokioExecutor {
    rt: RuntimeHandle,
    tx: mpsc::UnboundedSender<(u64, u64)>,
    speculative: usize,
    // Hands out a distinct id per spawned worker. That id is the worker's
    // *only* registration key with the queue -- see `is_self` below.
    next_id: AtomicUsize,
}

#[derive(Clone)]
struct TokioHandle {
    id: usize,
    abort: AbortHandle,
}

impl Handle for TokioHandle {
    type Id = usize;

    fn abort(&mut self) {
        // Cooperative cancellation: the worker can only be aborted where its
        // future suspends, and it yields only *between* publishing one unit and
        // claiming the next. A hard stop in the middle of a claim would lose
        // the claimed-but-unwritten span.
        self.abort.abort();
    }

    // Must report `true` for the id of the worker this handle was returned for.
    // Get this wrong (e.g. always `false`) and `steal` cannot authenticate the
    // caller: it reports `StealOutcome::Unregistered`, so the worker exits while
    // the queue may still hold work.
    fn is_self(&self, id: &Self::Id) -> bool {
        self.id == *id
    }
}

impl Executor for TokioExecutor {
    type Handle = TokioHandle;

    fn execute(&self, mut task: ArmedTask, task_queue: TaskQueue<Self::Handle>) -> Self::Handle {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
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
                    // work; `NoWork` and `Unregistered` both end its loop.
                    if task_queue.steal(&id, &mut task, 1, speculative)
                        != StealOutcome::Refilled
                    {
                        break;
                    }
                    continue;
                }

                // Claim before computing. `safe_add_start` advances the shared
                // cursor atomically, so two workers can never compute the same
                // unit. A stale `current.start` yields a shorter span that
                // begins at the real cursor; always use the returned range.
                let i = match task.safe_add_start(current.start, 1) {
                    Claim::Span(span) | Claim::Last(span) => span.start,
                    Claim::Exhausted => continue,
                };
                let res = fib(i);
                tx.send((i, res)).unwrap();
            }
        });
        TokioHandle {
            id,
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
            next_id: AtomicUsize::new(0),
        };
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        // `threads` is a target, not a promise: it *registers* at most this many
        // workers and stops early once no range is left to hand out. `execute`
        // itself may run more than `threads` times, because a worker that exits
        // before it can be registered frees its slot again.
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

### `Claim`

[`Task::safe_add_start`] atomically advances the shared cursor and reports what
the caller got:

- `Claim::Span(range)` — claimed `range`; work may remain after it.
- `Claim::Last(range)` — claimed `range`, which consumed the rest of the task as
  of that claim. Later splits never shrink the end below `range.end`, so a
  `Last` stays the last claim.
- `Claim::Exhausted` — nothing was claimable: the cursor is already at the end,
  or the supplied `start` ran ahead of it.

Always use the returned range instead of assuming `start..start + bias`: a stale
`start` still succeeds, but the span begins at the real cursor and is shorter
than the bias. Claim before computing or publishing, so a cancellation can never
leave a span that no worker will ever claim again.

### `StealOutcome`

[`TaskQueue::steal`] refills a worker whose range is exhausted:

- `StealOutcome::Refilled` — `*task` now holds fresh work and the worker is
  re-registered against it. "Fresh" is what the queue handed out, not a promise
  that work remains: a speculative twin can drain the shared cursor first.
- `StealOutcome::NoWork` — the worker was registered but nothing was stealable:
  `waiting` was empty and no registered cursor could be split or take another
  sharer. It is deregistered as a side effect (it is leaving), and that is
  permanent: no later call re-registers that worker. Only a later
  [`TaskQueue::set_threads`] gets work moving again, and it does so by spawning a
  **new** worker through `Executor::execute`.
- `StealOutcome::Unregistered` — `id` matches no live registration, or `task` is
  not that worker's registered task. No work is handed out and the caller's
  state is unchanged (dead registrations are still swept first).

Only `Refilled` means "more work". Treating `Unregistered` as a harmless
"nothing to do" makes a broken `is_self` look like an empty queue and strands
work; `NoWork` genuinely means the queue had nothing for this worker at that
moment, so a worker that gets it must exit.

### `set_threads`

[`TaskQueue::set_threads`] takes a worker target (`threads`), a minimum split
size, and an optional executor:

- `threads` is a target and an upper bound on how many workers **that call
  registers**, not a promise. Growth drains `waiting`, then splits the fattest
  running range, and stops as soon as both run dry; it returns `Some(())` even
  when fewer workers were registered than requested. `Executor::execute` itself
  may be called more than `threads` times, because a spawn that exits or is
  dropped before it can be registered frees its slot again. `0` is clamped to
  one, and there is no constant upper bound on the target (with
  `min_chunk_size == 1` the ceiling is `threads` or one worker per remaining
  unit), so callers must bound untrusted values themselves.
- A worker that exits through `StealOutcome::NoWork` is **not** replaced
  automatically, and it is never re-registered. The live pool can sit below the
  target until the next `set_threads` call, which fills it with new workers; the
  queue never spawns a worker on its own.
- Shrinking aborts the surplus workers and returns their not-yet-claimed ranges
  to `waiting` for the survivors. `Handle::abort` must be cooperative — it may
  signal the worker but must not synchronously terminate a future that has
  already claimed a span, because that span is past the cursor and no sweep can
  reclaim it — and it must not panic: the drained ranges are still on the stack,
  and an unwind loses them.
- `Executor::execute` is called while the queue's lock is held, for both the
  `waiting` drain and every split, so it must not re-enter the queue.

[`Task::safe_add_start`]: https://docs.rs/fast-steal/latest/fast_steal/struct.Task.html#method.safe_add_start
[`TaskQueue::steal`]: https://docs.rs/fast-steal/latest/fast_steal/struct.TaskQueue.html#method.steal
[`TaskQueue::set_threads`]: https://docs.rs/fast-steal/latest/fast_steal/struct.TaskQueue.html#method.set_threads
