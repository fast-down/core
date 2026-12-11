//! Test doubles shared by more than one module's unit tests.
//!
//! Fakes used by a single test module stay next to that module.

#![allow(clippy::unwrap_used)]
#![allow(clippy::cast_possible_truncation)]

use crate::{MemPusher, ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Bytes from a string literal.
pub fn bb(s: &str) -> Bytes {
    Bytes::copy_from_slice(s.as_bytes())
}

/// Records every push and can be told to fail the next one, returning the bytes
/// so the cache decorators can re-buffer them.
#[derive(Clone)]
pub struct RecordingSink {
    pub pushes: Arc<Mutex<Vec<(ProgressEntry, Bytes)>>>,
    pub fail_next: Arc<AtomicBool>,
    pub listener_set: Arc<AtomicBool>,
}

impl RecordingSink {
    pub fn new() -> Self {
        Self {
            pushes: Arc::new(Mutex::new(Vec::new())),
            fail_next: Arc::new(AtomicBool::new(false)),
            listener_set: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Default for RecordingSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Pusher for RecordingSink {
    type Error = std::io::Error;

    fn set_listener(&mut self, _: ProgressListener) {
        self.listener_set.store(true, Ordering::SeqCst);
    }

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        if self.fail_next.fetch_and(false, Ordering::SeqCst) {
            return Err((std::io::Error::other("boom"), bytes));
        }
        self.pushes.lock().unwrap().push((range.clone(), bytes));
        Ok(())
    }
}

/// Sink whose first push reports the whole chunk as accepted with an **empty**
/// remainder (what a cache decorator does when it keeps the chunk for a later
/// flush), then writes normally. Records every range it is called with, so a
/// test can assert the engine does not retry the accepted chunk with a
/// zero-width range.
#[derive(Clone)]
pub struct EmptyRemainderSink {
    pub ranges: Arc<Mutex<Vec<ProgressEntry>>>,
    pub data: Arc<Mutex<Vec<u8>>>,
    held_once: Arc<AtomicBool>,
}

impl EmptyRemainderSink {
    pub fn new() -> Self {
        Self {
            ranges: Arc::new(Mutex::new(Vec::new())),
            data: Arc::new(Mutex::new(Vec::new())),
            held_once: Arc::new(AtomicBool::new(false)),
        }
    }

    fn write(&self, range: &ProgressEntry, bytes: &[u8]) {
        let mut g = self.data.lock().unwrap();
        if g.len() < range.end as usize {
            g.resize(range.end as usize, 0);
        }
        g[range.start as usize..range.end as usize].copy_from_slice(bytes);
    }
}

impl Default for EmptyRemainderSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Pusher for EmptyRemainderSink {
    type Error = std::io::Error;

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        self.ranges.lock().unwrap().push(range.clone());
        self.write(range, &bytes);
        if !self.held_once.swap(true, Ordering::SeqCst) {
            // The chunk is already in the buffer (as a decorator's would be
            // after the flush the contract promises), but the engine is told
            // the whole chunk was taken.
            return Err((std::io::Error::other("held"), Bytes::new()));
        }
        Ok(())
    }
}

/// Sink that fails every `push` and hands the bytes back, modelling a
/// persistent write failure such as a full disk, `EIO`, or a read-only mount.
#[derive(Clone, Copy, Debug, Default)]
pub struct FailingSink;

impl Pusher for FailingSink {
    type Error = std::io::Error;

    fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        Err((std::io::Error::other("persistent"), bytes))
    }
}

/// Sink that accepts nothing and hands back a remainder **longer** than the
/// chunk it was given, and not a suffix of it.
///
/// That is outside the [`Pusher`] contract — the engine reads it as zero
/// progress and retries — but a cache decorator around it must not let the bogus
/// tail overwrite the bytes cached after the chunk: it may only re-buffer as much
/// as the chunk it retried accounts for.
#[derive(Clone, Copy, Debug, Default)]
pub struct OverlongRemainderSink;

impl Pusher for OverlongRemainderSink {
    type Error = std::io::Error;

    fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        let mut longer = Vec::with_capacity(bytes.len() + 4);
        longer.extend_from_slice(b"!!!!");
        longer.extend_from_slice(&bytes);
        Err((std::io::Error::other("overlong"), Bytes::from(longer)))
    }
}

/// Inner sink that persists only the first 2 bytes of its first chunk, then
/// fails with the unwritten tail, to exercise partial-write re-buffering.
#[derive(Clone)]
pub struct PartialSink {
    pub pushes: Arc<Mutex<Vec<(ProgressEntry, Bytes)>>>,
    partial: Arc<AtomicBool>,
}

impl PartialSink {
    pub fn new() -> Self {
        Self {
            pushes: Arc::new(Mutex::new(Vec::new())),
            partial: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Default for PartialSink {
    fn default() -> Self {
        Self::new()
    }
}

impl Pusher for PartialSink {
    type Error = std::io::Error;

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        self.pushes
            .lock()
            .unwrap()
            .push((range.clone(), bytes.clone()));
        if !self.partial.swap(true, Ordering::SeqCst) {
            // A chunk shorter than two bytes still has a valid "written" prefix
            // (possibly empty); slicing at 2 unconditionally would panic in the
            // helper and look like a failure of the code under test.
            let rem = bytes.slice(2.min(bytes.len())..);
            return Err((std::io::Error::other("partial"), rem));
        }
        Ok(())
    }
}

/// Sink that models a disk error reported *after* a partial write: every `push`
/// persists one byte and then fails with the unwritten tail (the shape of
/// `ENOSPC`/`EIO` on a nearly full device). It never recovers, so a cache
/// decorator around it is under permanent pressure without ever failing whole
/// chunks the way [`FailingSink`] does.
#[derive(Clone, Copy, Debug, Default)]
pub struct TricklingSink;

impl Pusher for TricklingSink {
    type Error = std::io::Error;

    fn push(&mut self, _: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        if bytes.is_empty() {
            return Ok(());
        }
        Err((std::io::Error::other("trickle"), bytes.slice(1..)))
    }
}

/// Drive a cache decorator through overlapping re-pushes and assert that the
/// sink ends up with the newest bytes for every offset.
///
/// `wrap` builds the decorator around a [`MemPusher`]; the watermark is high
/// enough that nothing is evicted before `flush`, so the assertions cover the
/// cache's own content, not just its eviction order.
pub fn check_overlapping_repush<P, F>(wrap: F)
where
    P: Pusher<Error = std::io::Error>,
    F: Fn(MemPusher, usize, usize) -> P,
{
    const HIGH: usize = 1024;

    // `[0..100)` cached, then `[20..60)` re-pushed: the old chunk must be split
    // into `[0..20)` and `[60..100)`, not kept whole next to the new bytes.
    let sink = MemPusher::with_capacity(100);
    let receive = sink.receive.clone();
    let mut pusher = wrap(sink, HIGH, 0);
    pusher.push(&(0..100), bb(&"A".repeat(100))).unwrap();
    pusher.push(&(20..60), bb(&"B".repeat(40))).unwrap();
    pusher.flush().unwrap();
    let mut expected = vec![b'A'; 20];
    expected.extend_from_slice(&[b'B'; 40]);
    expected.extend_from_slice(&[b'A'; 40]);
    assert_eq!(
        *receive.lock(),
        expected,
        "the re-pushed range must replace the bytes it overlaps"
    );

    // Order-sensitive: the stale entry `[6..12)` is written *after* the fresh
    // `[0..10)` if both stay cached, so its bytes would win. The cache must not
    // hold two copies of the same offsets at all.
    let sink = MemPusher::with_capacity(20);
    let receive = sink.receive.clone();
    let mut pusher = wrap(sink, HIGH, 0);
    for (start, len) in [(0_u64, 6_usize), (6, 6), (12, 8)] {
        pusher
            .push(&(start..start + len as u64), Bytes::from(vec![b'A'; len]))
            .unwrap();
    }
    pusher.push(&(0..10), bb(&"B".repeat(10))).unwrap();
    pusher.push(&(10..20), bb(&"B".repeat(10))).unwrap();
    pusher.flush().unwrap();
    assert_eq!(
        *receive.lock(),
        vec![b'B'; 20],
        "a stale entry must not overwrite a newer one"
    );
}

/// A sink whose writes succeed but whose final `flush` panics.
///
/// The panic lands in the write driver *after* the pull side has finished, so
/// no worker is left holding the event channel open: this is the one driver
/// panic that a supervisor cannot observe before the channel closes. Tests use
/// it to pin that the session is already aborted when the drain sees the close.
#[derive(Default)]
pub struct FlushPanickingSink {
    /// Set once `flush` was reached, so a test can tell the panic really ran.
    pub flushed: Arc<AtomicBool>,
}

impl Pusher for FlushPanickingSink {
    type Error = std::io::Error;

    fn push(&mut self, _range: &ProgressEntry, _bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.flushed.store(true, Ordering::SeqCst);
        panic!("flush panic");
    }
}

/// A sink whose first `push` panics, while the pull side is still alive.
///
/// Unlike [`FlushPanickingSink`] this panics before every worker has exited, so
/// a prefetched response that no task consumed yet is still in the engine's
/// slot when the driver unwinds. Tests use it to pin that the write driver
/// releases such a value on the panic path.
#[derive(Clone, Copy, Debug, Default)]
pub struct PushPanickingSink;

impl Pusher for PushPanickingSink {
    type Error = std::io::Error;

    fn push(&mut self, _: &ProgressEntry, _: Bytes) -> Result<(), (Self::Error, Bytes)> {
        panic!("push panic");
    }
}
