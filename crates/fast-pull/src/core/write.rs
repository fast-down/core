//! The write driver both engines feed.
//!
//! A session has exactly one writer: the sink is not `Sync`, so a single
//! blocking task owns it and serialises every `push`. The driver is the same
//! whether one worker produced the chunks or twenty, so the retry loop, the
//! `Pushing`/`PushError` events, the clock beats and the final flush live here
//! once instead of in each engine.
//!
//! It deliberately knows nothing about ranges: it receives `(worker, range,
//! bytes)` and either the push succeeds, the sink rejects the whole chunk, or
//! the sink took a prefix and hands the tail back. The tail is retried from its
//! own start, and an empty tail means the sink accepted the chunk (a decorator
//! may be holding it until its next flush), which the contract counts as
//! written.

use crate::core::{ProgressClock, flush_sink};
use crate::{Event, ProgressEntry, Pusher, WorkerId};
use bytes::Bytes;
use crossfire::{MTx, mpmc};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// One chunk on its way to the sink.
pub type WriteItem = (WorkerId, ProgressEntry, Bytes);

/// What a non-blocking receive found.
pub enum Received {
    /// A chunk to write.
    Item(WriteItem),
    /// Nothing yet; the driver wakes again after the engine's poll interval to
    /// observe cancellation.
    Timeout,
    /// Every engine-side sender is gone: the session pulled everything.
    Closed,
}

/// Everything a write driver needs besides the sink and its chunks.
pub struct Ctx<'a, E1, E2>
where
    E1: Send + Unpin + 'static,
    E2: Send + Unpin + 'static,
{
    /// The session's event channel.
    pub tx: &'a MTx<mpmc::List<Event<E1, E2>>>,
    /// Last-progress clock the stall watchdog reads.
    pub clock: &'a ProgressClock,
    /// Session cancellation.
    pub token: &'a CancellationToken,
    /// Stall watchdog stop signal, cancelled once the final flush begins.
    pub watch_stop: &'a CancellationToken,
    /// Delay before retrying a rejected chunk.
    pub retry_gap: Duration,
    /// Give-up window for the final flush.
    pub stall_timeout: Duration,
}

impl<E1, E2> Ctx<'_, E1, E2>
where
    E1: Send + Unpin + 'static,
    E2: Send + Unpin + 'static,
{
    /// Write every chunk `recv` yields, then flush the sink.
    ///
    /// Returns early on cancellation, leaving the sink unflushed so a cancelled
    /// download cannot be finalised. A session is done when the event channel
    /// disconnects, which the caller observes by draining it.
    pub fn run<W, F>(&self, mut pusher: W, mut recv: F)
    where
        W: Pusher<Error = E2>,
        F: FnMut() -> Received,
    {
        loop {
            if self.token.is_cancelled() {
                return;
            }
            let (id, mut spin, mut data) = match recv() {
                Received::Item(item) => item,
                Received::Timeout => continue,
                Received::Closed => break,
            };
            loop {
                if self.token.is_cancelled() {
                    return;
                }
                let _ = self.tx.send(Event::Pushing(id, spin.clone()));
                let len_before_push = data.len();
                match pusher.push(&spin, data) {
                    Ok(()) => {
                        // A completed write is direct evidence that the session
                        // is moving, and unlike the listener it is available
                        // from every sink: `set_listener` may be the default
                        // no-op.
                        self.clock.beat();
                        break;
                    }
                    Err((err, bytes)) => {
                        let _ = self.tx.send(Event::PushError(id, spin.clone(), err));
                        let written = len_before_push.saturating_sub(bytes.len());
                        data = bytes;
                        spin.start += written as u64;
                        // An empty remainder means the sink took the whole
                        // chunk: a decorator may be holding it for its next
                        // flush, and the contract counts that as written.
                        // Pushing nothing would only report a zero-width range
                        // and call `push` with an empty buffer, which a sink is
                        // not required to accept.
                        //
                        // Beat: the stall watchdog counts an accepted chunk or a
                        // completed write as progress, not a successful push, so
                        // this chunk moved the pipeline even though nothing was
                        // written.
                        if data.is_empty() {
                            self.clock.beat();
                            break;
                        }
                    }
                }
                std::thread::park_timeout(self.retry_gap);
            }
        }
        // Every pulled chunk has been handled; only the flush is left.
        flush_sink(
            &mut pusher,
            self.tx,
            self.token,
            self.watch_stop,
            self.retry_gap,
            self.stall_timeout,
        );
    }
}
