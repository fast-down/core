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
4. Core paths covered by tests for stability and reliability

## Features

- `std` (default) — backs the queue's lock with `parking_lot::Mutex`.
- `spin` — for `no_std`: build with `--no-default-features --features spin` to use
  `spin::Mutex`; the crate then needs `alloc` too, and `portable-atomic` is a
  dependency either way (`spin` only swaps the queue's lock).

Exactly one lock backend must be enabled; with both, `std` wins.

```rust,no_run
extern crate std;
use fast_steal::{ArmedTask, Claim, Executor, Handle, StealOutcome, TaskQueue};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    sync::mpsc,
    task::AbortHandle,
};

pub struct TokioExecutor {
    tx: mpsc::UnboundedSender<(u64, u64)>,
    speculative: usize,
    // Hands out a distinct id per spawned worker. That id is the worker's
    // *only* registration key with the queue -- see `is_self` below.
    next_id: AtomicUsize,
}
#[derive(Clone)]
pub struct TokioHandle {
    id: usize,
    abort: AbortHandle,
}

impl Handle for TokioHandle {
    type Id = usize;
    fn abort(&mut self) {
        self.abort.abort();
    }
    // Must report `true` for the id of the worker this handle was returned for.
    // Get this wrong (e.g. always `false`) and `steal` cannot authenticate the
    // caller: it reports `StealOutcome::Unregistered`, which a worker that only
    // checks for `Refilled` reads as "no work left" and exits -- while the
    // waiting queue still holds work. No error, no panic, just permanently
    // stranded tasks.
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
        // Note: `execute` runs while the queue's internal lock is held. Never
        // touch `task_queue` synchronously here -- defer it into the spawned
        // task, which starts after the lock is released.
        let handle = tokio::spawn(async move {
            loop {
                // The cooperative cancellation point. `AbortHandle::abort` only
                // takes effect where the future suspends, so this yield -- placed
                // *between* publishing one unit and claiming the next -- is what
                // lets a pool shrink cancel this worker without losing a span it
                // has already claimed. A loop with no await point can never be
                // aborted, and a yield between "claimed" and "published" would
                // truncate the range. See `Handle::abort`'s contract.
                tokio::task::yield_now().await;
                // One snapshot of the cursor per element: `start` and `end` move
                // independently while other workers steal from this task.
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
                let i = current.start;
                let res = fib(i);
                // `safe_add_start` is what makes speculative sharing safe: if
                // another worker already claimed `i`, it reports `Exhausted`
                // and we simply drop our (duplicate) result instead of
                // sending it.
                if !matches!(task.safe_add_start(i, 1), Claim::Exhausted) {
                    println!("task: {i} = {res}");
                    tx.send((i, res)).unwrap();
                } else {
                    println!("task-failed: {i} = {res}");
                }
            }
        });
        let abort = handle.abort_handle();
        TokioHandle { id, abort }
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
    for (pre_data, speculative) in [([1..10, 13..19], 1), ([1..20, 41..48], 2)] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let executor = TokioExecutor {
            tx,
            speculative,
            next_id: AtomicUsize::new(0),
        };
        let task_queue = TaskQueue::new(pre_data.iter().cloned());
        task_queue.set_threads(8, 1, Some(&executor)).unwrap();
        // Shrinking the pool aborts the surplus workers at their yield point;
        // whatever they had not claimed goes back to `waiting` for the survivors.
        task_queue.set_threads(2, 1, Some(&executor)).unwrap();
        drop(executor);
        let mut data = HashMap::new();
        while let Some((i, res)) = rx.recv().await {
            println!("main: {i} = {res}");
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
