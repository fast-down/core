//! A `std::io::BufWriter`-style contiguous write buffer for
//! [`Pusher`](crate::Pusher)s.
//!
//! The file-backed types named below (`CacheFilePusher`, `StdFilePusher`) are
//! available with the `file` feature.

use super::util::validate_push;
use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::{Bytes, BytesMut};

/// Pusher decorator that provides `std::io::BufWriter`-style linear write buffering.
///
/// Unlike the other buffers in this module (`direct`, `merge`, `seq`), which key
/// chunks by `range.start` in a `BTreeMap` to absorb out-of-order writes, this
/// decorator mimics the fixed-size, sequential buffer (backed by `BytesMut`) of
/// `std::io::BufWriter`: it coalesces *contiguous* writes into a single `push` to
/// the inner pusher, flushing when the buffer is full or when an incoming chunk is
/// not contiguous with the buffered run.
///
/// This keeps the whole write chain in the `Pusher` abstraction: any `Pusher` (for
/// example a raw file sink such as `crate::StdFilePusher` with the `file`
/// feature) can be wrapped to gain syscall / inner-call batching without
/// depending on `std::io::BufWriter`.
///
/// # Position tracking
/// The decorator derives the logical next-write position as `run_start + buf.len()`
/// to detect contiguous vs. seeked writes, exactly like `StdFilePusher::write_at`. On a
/// non-contiguous write, the buffered run is flushed first and a new run is started
/// at the new offset.
///
/// # Error semantics
/// On an inner `push` failure during flush, the buffered run is retained internally
/// for retry and the incoming `bytes` are handed back as `Err((e, bytes))` so the
/// caller can retry them; this mirrors the other decorators in this module, which
/// keep failed data internally rather than dropping it.
///
/// # Drop
/// Unlike `std::io::BufWriter`, dropping does **not** flush: the buffered run (at
/// most `capacity` bytes) is discarded without an error, which matches the engine's
/// abort semantics (an aborted session is supposed to drop its unflushed buffer).
/// Any other caller must call [`flush`](Pusher::flush) itself.
pub struct BufWriterPusher<P> {
    inner: P,
    buf: BytesMut,
    capacity: usize,
    /// Start offset of the currently buffered contiguous run. The next-write
    /// position is always `run_start + buf.len()` while a run is buffered.
    run_start: u64,
}

impl<P: Pusher> std::fmt::Debug for BufWriterPusher<P> {
    /// Deliberately does not print the buffered bytes: the buffer can hold the
    /// whole download window (tens of MiB with the default configuration), and
    /// `Bytes`/`BytesMut`'s own `Debug` would dump it into every log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufWriterPusher")
            .field("capacity", &self.capacity)
            .field("buffered", &self.buf.len())
            .field("run_start", &self.run_start)
            .finish_non_exhaustive()
    }
}

/// Allocate an empty buffer for [`BufWriterPusher`].
///
/// Split out so `CacheFilePusher::new` can fail
/// on the allocation **before** it touches the file: `StdFilePusher::new`
/// truncates or extends it.
pub fn try_allocate(capacity: usize) -> Result<BytesMut, std::collections::TryReserveError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(capacity)?;
    let buf = BytesMut::from(Bytes::from(buf));
    // A release-effective check: the reuse relies on `bytes` keeping the
    // allocation through `Vec -> Bytes -> BytesMut`. If a future version stops
    // doing so, the "unallocatable capacity is an error" promise would silently
    // degrade into "allocate on first use"; fail loudly instead.
    assert!(
        buf.capacity() >= capacity,
        "the fallible allocation must survive the BytesMut conversion"
    );
    Ok(buf)
}

impl<P: Pusher> BufWriterPusher<P> {
    /// Build a buffered pusher with the given inner sink and buffer capacity.
    ///
    /// A zero capacity is accepted but degenerate: every write is at least as
    /// large as the capacity, so it bypasses the buffer and goes straight to the
    /// inner pusher. `CacheFilePusher::new` rejects it for the file pipeline.
    ///
    /// # Panics
    /// Panics if `capacity` exceeds `isize::MAX`. `BytesMut::with_capacity`
    /// cannot represent a larger allocation and would panic (or abort) inside
    /// the allocator; the explicit check reports the bad value instead. It also
    /// panics if the allocation itself fails (the allocator's abort or panic).
    /// Use [`try_new`](Self::try_new) to turn an allocation failure into an
    /// error, or `CacheFilePusher::new` when the capacity comes from
    /// configuration.
    #[must_use]
    pub fn new(inner: P, capacity: usize) -> Self {
        assert!(
            isize::try_from(capacity).is_ok(),
            "buffer capacity {capacity} exceeds the largest supported value {}",
            isize::MAX,
        );
        Self::try_new(inner, capacity).expect("the buffer allocation failed")
    }

    /// Build a buffered pusher, reporting an allocation failure instead of
    /// aborting.
    ///
    /// The buffer is allocated with [`Vec::try_reserve_exact`] and handed to
    /// `BytesMut` through `Bytes`, which reuses that allocation, so a large but
    /// representable `capacity` fails here as an error rather than inside the
    /// allocator. Only this constructor's allocation is fallible. When the inner
    /// sink does not retain the chunk handed to `push` (a leaf sink such as
    /// `StdFilePusher`), a failed `flush_buf` retry is
    /// the only other path that holds a shared reference to the split-off buffer
    /// while the remainder is put back, and it can fall back to `BytesMut`'s
    /// infallible `reserve`. An inner buffering decorator (another
    /// [`BufWriterPusher`](Self), or [`CacheSeqPusher`](crate::CacheSeqPusher)
    /// and its siblings) that keeps the chunk after a successful `push` leaves
    /// the empty buffer sharing its allocation too, so the next
    /// `extend_from_slice` takes the same infallible `reserve` path. Turning
    /// that into an error would mean giving up `split()`'s zero-copy handoff.
    ///
    /// # Errors
    /// Returns [`std::collections::TryReserveError`] when `capacity` cannot be
    /// allocated (including a capacity above `isize::MAX`).
    pub fn try_new(inner: P, capacity: usize) -> Result<Self, std::collections::TryReserveError> {
        let buf = try_allocate(capacity)?;
        Ok(Self::with_buffer(inner, buf, capacity))
    }

    /// Build from a buffer returned by [`try_allocate`].
    pub(crate) const fn with_buffer(inner: P, buf: BytesMut, capacity: usize) -> Self {
        Self {
            inner,
            buf,
            capacity,
            run_start: 0,
        }
    }

    /// Flush the currently buffered run to the inner pusher, if any.
    ///
    /// On an inner failure the unwritten tail is kept in `self.buf` and `Err(e)`
    /// is returned (data is still held internally for the next flush). A
    /// remainder longer than the run, or one that is not its suffix, violates
    /// the trait contract: it is not trusted, and the whole run is kept for a
    /// retry at its original offset.
    fn flush_buf(&mut self) -> Result<(), P::Error> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let start = self.run_start;
        let len = self.buf.len();
        let end = start
            .checked_add(len as u64)
            .expect("a buffered run end must fit in the offset space");
        // `BytesMut::split()` yields the filled prefix as a `Bytes` (O(1)) and
        // advances `self.buf` past it, so `self.buf` is left empty with
        // `capacity - len` bytes of tail capacity. On the success path the
        // split-off `Bytes` is dropped once the inner push returns *when the
        // inner sink does not retain the chunk* (a leaf sink such as
        // `StdFilePusher`), so the buffer is unique again and the next
        // `extend_from_slice` can reuse the shared allocation (possibly after a
        // zero-length memmove); only a run that filled the buffer exactly has no
        // room left. If the inner sink is itself a buffering decorator that
        // keeps the chunk after a successful push, the empty buffer stays
        // shared and the next write takes `BytesMut`'s infallible `reserve`
        // path. The error path keeps `original` (and often `rem`) alive while
        // the remainder is put back, so the allocation stays shared and
        // `reserve` falls back to a fresh allocation there too.
        let chunk: Bytes = self.buf.split().freeze();
        // Keep the run itself so a bogus remainder can be replaced instead of
        // trusted. `Bytes` is reference-counted, so this is a refcount bump.
        let original = chunk.clone();
        match self.inner.push(&(start..end), chunk) {
            Ok(()) => Ok(()),
            Err((e, rem)) => {
                // Clip an over-long remainder to the run it came from, and
                // reject a non-suffix one: either would otherwise be buffered
                // past the run and written over the following bytes on the next
                // flush. An untrusted remainder is treated as zero progress,
                // keeping the whole original run at `start`.
                let rem = if rem.len() <= len && original.ends_with(&rem) {
                    rem
                } else {
                    original
                };
                let written = len - rem.len();
                self.buf.extend_from_slice(&rem);
                self.run_start = start
                    .checked_add(written as u64)
                    .expect("the unwritten tail offset must fit in the offset space");
                Err(e)
            }
        }
    }
}

impl<P: Pusher> Pusher for BufWriterPusher<P> {
    type Error = P::Error;

    fn set_listener(&mut self, cb: ProgressListener) {
        self.inner.set_listener(cb);
    }

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        validate_push(range, bytes.len());
        if bytes.is_empty() {
            return Ok(());
        }

        // Flush if the buffer is non-empty and the incoming chunk is either
        // non-contiguous or would overflow the fixed capacity.
        let run_end = self.run_start.checked_add(self.buf.len() as u64);
        if !self.buf.is_empty()
            && (run_end != Some(range.start)
                || bytes.len() > self.capacity.saturating_sub(self.buf.len()))
            && let Err(e) = self.flush_buf()
        {
            // We still hold the existing buffered run; the caller's bytes were
            // not accepted, so hand them back for retry.
            return Err((e, bytes));
        }

        if self.buf.is_empty() {
            // Start a fresh contiguous run at this offset.
            self.run_start = range.start;
        }

        // Large writes bypass the buffer, matching `BufWriter`'s behaviour.
        if bytes.len() >= self.capacity {
            return self.inner.push(range, bytes);
        }

        self.buf.extend_from_slice(bytes.as_ref());
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.flush_buf()?;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Shared log of recorded pushes: offset range + bytes.
    type PushLog = Arc<Mutex<Vec<(u64, u64, Vec<u8>)>>>;

    /// Inner pusher that records every `push` it receives.
    #[derive(Clone, Debug, Default)]
    struct RecordingPusher {
        log: PushLog,
    }
    impl Pusher for RecordingPusher {
        type Error = std::io::Error;
        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            self.log
                .lock()
                .unwrap()
                .push((range.start, range.end, bytes.to_vec()));
            Ok(())
        }
    }

    /// Inner pusher that fails the first `push`, then succeeds on every retry.
    #[derive(Clone, Debug)]
    struct FlakyPusher {
        log: PushLog,
        did_fail: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Pusher for FlakyPusher {
        type Error = std::io::Error;
        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            if self.did_fail.load(std::sync::atomic::Ordering::Relaxed) {
                self.log
                    .lock()
                    .unwrap()
                    .push((range.start, range.end, bytes.to_vec()));
                return Ok(());
            }
            self.did_fail
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Err((std::io::Error::other("boom"), bytes))
        }
    }

    /// Inner pusher that writes only the first 2 bytes of the chunk on its first call,
    /// then fails returning the unwritten tail as `rem`. Exercises partial-write handling.
    #[derive(Clone, Debug)]
    struct PartialPusher {
        log: PushLog,
        wrote_partial: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Pusher for PartialPusher {
        type Error = std::io::Error;
        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            self.log
                .lock()
                .unwrap()
                .push((range.start, range.end, bytes.to_vec()));
            if !self
                .wrote_partial
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                // Pretend we persisted the first 2 bytes, then failed with the tail left over.
                let rem = bytes.slice(2..);
                return Err((std::io::Error::other("partial"), rem));
            }
            Ok(())
        }
    }

    /// Inner pusher that records every `set_listener` call and fires the listener on each
    /// successful `push`, so the test can observe whether `BufWriterPusher` forwards it.
    #[derive(Default)]
    struct ListenerRecordingPusher {
        fired: Arc<Mutex<Vec<(u64, u64)>>>,
        listener: Option<ProgressListener>,
    }
    impl Pusher for ListenerRecordingPusher {
        type Error = std::io::Error;
        fn set_listener(&mut self, cb: ProgressListener) {
            self.listener = Some(cb);
        }
        fn push(
            &mut self,
            range: &ProgressEntry,
            _bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            if let Some(cb) = &mut self.listener {
                cb(range.clone());
            }
            self.fired.lock().unwrap().push((range.start, range.end));
            Ok(())
        }
    }

    #[test]
    fn wrapping_a_buffering_cache_decorator_keeps_data_intact() {
        // When the inner sink is itself a buffering decorator (here
        // `CacheSeqPusher`), a successful inner push retains the split-off
        // `Bytes`, so the empty `BufWriter` buffer stays shared with it and the
        // next write falls back to an infallible allocation. That must not lose
        // or duplicate data across repeated flushes.
        use crate::CacheSeqPusher;
        let log = Arc::new(Mutex::new(Vec::new()));
        let inner = CacheSeqPusher::new(RecordingPusher { log: log.clone() }, 1024, 0);
        let mut bp = BufWriterPusher::new(inner, 64);
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        bp.push(&(4..8), Bytes::from_static(b"efgh")).unwrap();
        // Hand [0..8) to the inner cache decorator, which keeps it until its own
        // flush: the split-off Bytes shares the buffer's allocation.
        bp.flush_buf().unwrap();
        assert!(
            log.lock().unwrap().is_empty(),
            "the inner cache decorator buffers the run until its own flush"
        );
        // Writing again while the chunk is still retained must not corrupt or
        // drop either run.
        bp.push(&(8..12), Bytes::from_static(b"ijkl")).unwrap();
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], (0, 8, b"abcdefgh".to_vec()));
        assert_eq!(l[1], (8, 12, b"ijkl".to_vec()));
    }

    #[test]
    fn contiguous_writes_coalesce_into_one_push() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 1024);
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        bp.push(&(4..8), Bytes::from_static(b"efgh")).unwrap();
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1, "expected a single coalesced push");
        assert_eq!(l[0], (0, 8, b"abcdefgh".to_vec()));
        drop(l);
    }

    #[test]
    fn noncontiguous_write_flushes_existing_run() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 1024);
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        // Non-contiguous: forces a flush of [0..4) then starts a new run.
        bp.push(&(10..14), Bytes::from_static(b"efgh")).unwrap();
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], (0, 4, b"abcd".to_vec()));
        assert_eq!(l[1], (10, 14, b"efgh".to_vec()));
        drop(l);
    }

    #[test]
    fn capacity_overflow_flushes() {
        // Capacity 4: the second (contiguous) write overflows and flushes [0..4).
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 4);
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        bp.push(&(4..8), Bytes::from_static(b"efgh")).unwrap();
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], (0, 4, b"abcd".to_vec()));
        assert_eq!(l[1], (4, 8, b"efgh".to_vec()));
        drop(l);
    }

    #[test]
    fn large_write_bypasses_buffer() {
        let log = Arc::new(Mutex::new(Vec::new()));
        // Capacity 4, but write 8 bytes directly -> should bypass buffering.
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 4);
        bp.push(&(0..8), Bytes::from_static(b"abcdefgh")).unwrap();
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0], (0, 8, b"abcdefgh".to_vec()));
        drop(l);
    }

    #[test]
    fn random_access_write_is_correct_with_mem_pusher() {
        let mem = crate::MemPusher::with_capacity(16);
        let mut bp = BufWriterPusher::new(mem, 8 * 1024);
        bp.push(&(2..5), Bytes::from_static(b"234")).unwrap();
        bp.flush().unwrap();

        let content = bp.inner.receive.lock().clone();
        // `MemPusher` grows rather than pre-sizing, so a write at [2..5) yields 5 bytes.
        assert_eq!(content, b"\0\x00234");
    }

    #[test]
    fn failed_inner_push_is_retained_and_retried() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(
            FlakyPusher {
                log: log.clone(),
                did_fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            1024,
        );

        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        // First flush hits the failing inner push; data is retained internally.
        assert!(bp.flush().is_err());
        // Next flush retries and succeeds.
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0], (0, 4, b"abcd".to_vec()));
        drop(l);
    }

    #[test]
    fn empty_push_is_a_noop() {
        // a zero-length chunk returns `Ok(())` without touching the buffer.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 1024);
        bp.push(&(0..0), Bytes::new()).unwrap();
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn flush_failure_during_push_returns_caller_bytes() {
        // a non-contiguous write while the buffer is non-empty triggers
        // an inner flush; when that flush fails, the caller's bytes are handed back.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(
            FlakyPusher {
                log,
                did_fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            1024,
        );
        // Buffered run [0..4); the FlakyPusher fails its first inner push.
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        // Non-contiguous write forces a flush of [0..4), which fails; the incoming
        // bytes [10..14) are returned to the caller.
        let res = bp.push(&(10..14), Bytes::from_static(b"efgh"));
        assert!(res.is_err());
        let (_e, remaining) = res.unwrap_err();
        assert_eq!(&remaining[..], b"efgh");
    }

    #[test]
    fn flush_buf_partial_write_is_retained_and_retried() {
        // A partial inner write (first 2 of 4 bytes persisted, then failure with the
        // 2-byte tail as `rem`) must leave exactly that tail buffered for retry.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(
            PartialPusher {
                log: log.clone(),
                wrote_partial: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            1024,
        );
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        // First flush hits the partial failure; the 2-byte tail stays in `self.buf`.
        assert!(bp.flush().is_err());
        // Retry flushes only the retained tail.
        bp.flush().unwrap();

        let l = log.lock().unwrap();
        // The inner saw the full 4-byte chunk first, then the 2-byte tail on retry.
        assert_eq!(l.len(), 2);
        assert_eq!(l[0], (0, 4, b"abcd".to_vec()));
        assert_eq!(l[1], (2, 4, b"cd".to_vec()));
    }

    #[test]
    fn buf_writer_forwards_set_listener_and_fires_on_flush() {
        let sink = ListenerRecordingPusher::default();
        let fired = sink.fired.clone();
        let mut bp = BufWriterPusher::new(sink, 1024);
        bp.set_listener(Box::new(|_r: ProgressEntry| {}));
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        // A buffered write has not reached the inner sink yet, so no listener fired.
        assert!(
            fired.lock().unwrap().is_empty(),
            "buffered write must not reach the inner listener before flush"
        );
        bp.flush().unwrap();
        // On flush the coalesced range reaches the inner sink and its listener fires.
        assert_eq!(fired.lock().unwrap().as_slice(), &[(0, 4)]);
    }

    #[test]
    fn capacity_full_does_not_flush_prematurely() {
        // Capacity 4: two contiguous 2-byte writes fill the buffer exactly. Reaching
        // `== capacity` must NOT trigger a flush; only `> capacity` does.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 4);
        bp.push(&(0..2), Bytes::from_static(b"ab")).unwrap();
        bp.push(&(2..4), Bytes::from_static(b"cd")).unwrap();
        assert!(
            log.lock().unwrap().is_empty(),
            "reaching exactly capacity must not flush"
        );
        bp.flush().unwrap();
        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0], (0, 4, b"abcd".to_vec()));
    }

    #[test]
    fn failed_noncontiguous_flush_keeps_old_run_for_retry() {
        // A non-contiguous write forces a flush of the buffered [0..4) run; when that
        // flush fails, the caller's bytes are returned AND the old run is kept so it can
        // be retried on the next flush.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(
            FlakyPusher {
                log: log.clone(),
                did_fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            1024,
        );
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        let res = bp.push(&(10..14), Bytes::from_static(b"efgh"));
        assert!(res.is_err());
        // The old run must still be retryable.
        bp.flush().unwrap();
        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0], (0, 4, b"abcd".to_vec()));
    }

    #[test]
    #[should_panic(expected = "exceeds the largest supported value")]
    fn new_rejects_a_capacity_larger_than_isize_max() {
        // `BytesMut::with_capacity` would panic inside the allocator (with a
        // generic message) on some targets and abort on others; the constructor
        // checks first so the bad value is named and the panic is deterministic.
        let _ = BufWriterPusher::new(RecordingPusher::default(), usize::MAX);
    }

    #[test]
    fn the_testkit_overlong_sink_cannot_grow_the_run() {
        // The shared `OverlongRemainderSink` returns `bytes.len() + 4`, which is
        // outside the contract. The run kept for a retry may only cover the
        // bytes the original chunk accounts for.
        use crate::utils::testkit::OverlongRemainderSink;
        let mut bp = BufWriterPusher::new(OverlongRemainderSink, 16);
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        assert!(bp.flush().is_err());
        assert_eq!(
            bp.buf.len(),
            4,
            "the over-long remainder must be clipped to the original run"
        );
        assert_eq!(bp.run_start, 0);
        assert!(bp.buf.len() <= bp.capacity);
    }

    #[test]
    fn try_new_reports_an_unallocatable_capacity() {
        // The fallible constructor must turn the allocation failure into an
        // error instead of aborting the process. `usize::MAX` is a
        // `CapacityOverflow` on every target.
        let err = BufWriterPusher::try_new(RecordingPusher::default(), usize::MAX)
            .expect_err("an unallocatable capacity must be reported");
        let _ = err;
    }

    /// Inner sink that records the range and returns a remainder longer than the
    /// chunk (and not a suffix of it).
    #[derive(Clone)]
    struct OverlongRecordingPusher {
        log: PushLog,
    }
    impl Pusher for OverlongRecordingPusher {
        type Error = std::io::Error;
        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            self.log
                .lock()
                .unwrap()
                .push((range.start, range.end, bytes.to_vec()));
            let mut longer = Vec::with_capacity(bytes.len() + 4);
            longer.extend_from_slice(b"!!!!");
            longer.extend_from_slice(&bytes);
            Err((std::io::Error::other("overlong"), Bytes::from(longer)))
        }
    }

    #[test]
    fn an_overlong_remainder_is_clipped_to_the_run() {
        // A remainder longer than the run (and not its suffix) must not grow
        // `self.buf` past the run: the next flush may only cover the bytes the
        // original run accounted for. Before the clip, the bogus tail stayed
        // buffered and the next flush pushed `0..12` over the following data.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(OverlongRecordingPusher { log: log.clone() }, 1024);
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        assert!(bp.flush().is_err());
        assert!(
            bp.buf.len() <= bp.capacity,
            "the retained run must stay within the buffer capacity"
        );
        // The retained run is the original chunk, not the bogus 8-byte
        // remainder: a retry covers exactly [0..4).
        bp.push(&(4..8), Bytes::from_static(b"efgh")).unwrap();
        assert!(bp.flush().is_err());
        let l = log.lock().unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].0, 0);
        assert_eq!(l[0].1, 4, "the first attempt covers the original run");
        assert_eq!(
            l[1].1, 8,
            "the retry must stop at the original run's end, not at 12"
        );
        drop(l);
    }

    /// Inner sink that returns a remainder of the same length as the chunk but
    /// with different bytes (not a suffix of it).
    #[derive(Clone)]
    struct NonSuffixRecordingPusher {
        log: PushLog,
    }
    impl Pusher for NonSuffixRecordingPusher {
        type Error = std::io::Error;
        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            self.log
                .lock()
                .unwrap()
                .push((range.start, range.end, bytes.to_vec()));
            // Same length, wrong bytes: only the suffix check can reject it.
            let mut bogus = bytes.to_vec();
            bogus[0] ^= 0xff;
            Err((std::io::Error::other("non-suffix"), Bytes::from(bogus)))
        }
    }

    #[test]
    fn a_non_suffix_remainder_keeps_the_original_run() {
        // A length-only check accepts this remainder (it is the same length as
        // the run), and the bogus bytes would replace the buffered run and be
        // written over the following data on the retry. The suffix check must
        // keep the original at its offset.
        let mut bp = BufWriterPusher::new(
            NonSuffixRecordingPusher {
                log: Arc::new(Mutex::new(Vec::new())),
            },
            1024,
        );
        bp.push(&(0..4), Bytes::from_static(b"abcd")).unwrap();
        assert!(bp.flush().is_err());
        assert_eq!(
            bp.run_start, 0,
            "the retry must stay at the original offset"
        );
        assert_eq!(
            &bp.buf[..],
            b"abcd",
            "the original run must be kept, not the bogus remainder"
        );
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_length_mismatch() {
        // The explicit validation names the violated contract in every build
        // instead of shifting the following bytes silently.
        let mut bp = BufWriterPusher::new(RecordingPusher::default(), 1024);
        let _ = bp.push(&(0..2), Bytes::from_static(b"abc"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_reversed_range_without_overflowing() {
        // The explicit check rejects an inverted range in release builds too.
        let mut bp = BufWriterPusher::new(RecordingPusher::default(), 1024);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = bp.push(&range, Bytes::from_static(b"ab"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_an_empty_chunk_with_a_reversed_range() {
        let mut bp = BufWriterPusher::new(RecordingPusher::default(), 1024);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = bp.push(&range, Bytes::new());
    }

    #[test]
    #[should_panic(expected = "overflows the offset space")]
    fn push_rejects_a_range_whose_end_overflows() {
        let mut bp = BufWriterPusher::new(RecordingPusher::default(), 1024);
        let range = ProgressEntry {
            start: u64::MAX,
            end: u64::MAX,
        };
        let _ = bp.push(&range, Bytes::from_static(b"a"));
    }

    #[test]
    fn accepts_a_chunk_ending_at_the_maximum_offset() {
        // The legal maximum boundary: a one-byte chunk at u64::MAX - 1 ends
        // exactly at u64::MAX and must pass validation and reach the sink with
        // the same range and byte.
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 1024);
        let range = ProgressEntry {
            start: u64::MAX - 1,
            end: u64::MAX,
        };
        bp.push(&range, Bytes::from_static(b"z")).unwrap();
        bp.flush().unwrap();
        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0], (u64::MAX - 1, u64::MAX, b"z".to_vec()));
    }

    #[test]
    fn a_rejected_push_leaves_the_buffer_usable() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log: log.clone() }, 1024);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = bp.push(&(0..2), Bytes::from_static(b"abc"));
        }));
        assert!(panicked.is_err());
        assert!(bp.buf.is_empty(), "a rejected push must not buffer bytes");
        bp.push(&(0..3), Bytes::from_static(b"abc")).unwrap();
        bp.flush().unwrap();
        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0], (0, 3, b"abc".to_vec()));
    }

    #[test]
    fn debug_reports_capacity_and_position_but_not_the_payload() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut bp = BufWriterPusher::new(RecordingPusher { log }, 1024);
        bp.push(&(0..13), Bytes::from_static(b"secretpayload"))
            .unwrap();
        let text = format!("{bp:?}");
        assert!(text.contains("capacity"), "missing capacity: {text}");
        assert!(text.contains("13"), "missing buffered length: {text}");
        assert!(
            !text.contains("secretpayload"),
            "Debug must not print the buffered payload: {text}"
        );
        assert!(
            !text.contains("115, 101, 99"),
            "Debug must not print a byte list either: {text}"
        );
    }
}
