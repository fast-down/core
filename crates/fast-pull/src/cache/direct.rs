//! Pusher cache that flushes contiguous runs without byte merging.

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use std::collections::BTreeMap;

use super::util::{insert_chunk, rebuffer_tail, runs_longest_first, validate_push};

/// Pusher wrapper that buffers chunks and flushes large contiguous runs without merging.
///
/// Not used by the built-in file pipeline, which uses [`crate::CacheSeqPusher`].
///
/// Out-of-order chunks are stored in a `BTreeMap`. When the buffered size reaches
/// the high watermark, contiguous runs are flushed to the inner pusher as-is (no
/// byte merging), longest first. This reduces CPU overhead compared to
/// [`CacheMergePusher`](crate::CacheMergePusher) at the cost of more individual
/// write calls.
///
/// Eviction works in whole contiguous runs, never splitting one to hit the
/// target exactly, so it can take the buffered size below `low_watermark`. A
/// sequential download is one such run: reaching the watermark flushes (and
/// therefore empties) the cache.
///
/// While the buffered size is at or above the high watermark, a failed eviction
/// is retried before the next chunk is accepted: that chunk is handed back to
/// the caller instead of being buffered. A partial eviction can leave the
/// buffered size below the watermark (only the unwritten tail is put back), so a
/// push below it is accepted normally; the bound is therefore the high watermark
/// plus one accepted chunk (a single chunk larger than the watermark is buffered
/// whole, so it is its own bound).
pub struct CacheDirectPusher<P> {
    inner: P,
    cache: BTreeMap<u64, Bytes>,
    cache_size: usize,
    high_watermark: usize,
    low_watermark: usize,
}

impl<P> std::fmt::Debug for CacheDirectPusher<P> {
    /// Deliberately does not print the cached bytes: the cache holds downloaded
    /// payload, and `Bytes`' own `Debug` would dump it into every log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheDirectPusher")
            .field("cached", &self.cache_size)
            .field("entries", &self.cache.len())
            .field("high_watermark", &self.high_watermark)
            .field("low_watermark", &self.low_watermark)
            .finish_non_exhaustive()
    }
}

impl<P: Pusher> CacheDirectPusher<P> {
    /// Wrap `inner` with the given `high_watermark` / `low_watermark` (in bytes).
    ///
    /// Eviction to the inner pusher triggers once the buffered size reaches
    /// `high_watermark`. It flushes whole contiguous runs (longest first) until
    /// the buffered size is at or below `low_watermark`; because a run cannot be
    /// split to hit that target exactly, the result can be below
    /// `low_watermark` — a sequential download, whose whole cache is one run,
    /// empties it.
    ///
    /// `low_watermark` must not exceed `high_watermark`. A larger `low_watermark`
    /// makes `high_watermark` irrelevant, because eviction does nothing until the
    /// buffered size passes `low_watermark`, which then acts as the sole watermark.
    ///
    /// With `high_watermark == low_watermark`, a push that lands the buffered size
    /// exactly on the watermark evicts nothing; the next push takes it above and
    /// eviction proceeds as usual.
    pub const fn new(inner: P, high_watermark: usize, low_watermark: usize) -> Self {
        Self {
            inner,
            cache: BTreeMap::new(),
            cache_size: 0,
            high_watermark,
            low_watermark,
        }
    }

    fn evict_until(&mut self, target_size: usize) -> Result<(), P::Error> {
        if self.cache_size <= target_size {
            return Ok(());
        }

        let runs = runs_longest_first(&self.cache);

        for (mut start, mut total_len) in runs {
            while total_len > 0 {
                let chunk = self
                    .cache
                    .remove(&start)
                    .expect("the eviction run is built from the cache keys");
                let len = chunk.len();
                self.cache_size -= len;
                total_len -= len;
                let next_start = start
                    .checked_add(len as u64)
                    .expect("a cached chunk end must fit in the offset space");
                let range = start..next_start;
                // Keep the chunk so a contract-violating remainder can be
                // replaced with the original bytes instead of being trusted.
                let original = chunk.clone();
                if let Err((e, ret_bytes)) = self.inner.push(&range, chunk) {
                    rebuffer_tail(
                        &mut self.cache,
                        &mut self.cache_size,
                        start,
                        len,
                        &original,
                        ret_bytes,
                    );
                    return Err(e);
                }
                start = next_start;
            }
            if self.cache_size <= target_size {
                break;
            }
        }
        Ok(())
    }
}

impl<P: Pusher> Pusher for CacheDirectPusher<P> {
    type Error = P::Error;

    fn set_listener(&mut self, cb: ProgressListener) {
        self.inner.set_listener(cb);
    }

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        validate_push(range, bytes.len());
        if bytes.is_empty() {
            return Ok(());
        }

        // Retry a failing eviction before accepting more data: a sink that is
        // failing cannot drain, so buffering another chunk only delays the
        // error. A partial write can leave the unwritten tail behind, so the
        // buffered size may sit below the high watermark while the sink is
        // still failing; the next push retries the eviction anyway and hands
        // the chunk back instead of growing the cache. The bound is the high
        // watermark plus one accepted chunk: a push only inserts while the
        // buffered size is below the watermark, and eviction never adds to it.
        if self.cache_size >= self.high_watermark
            && let Err(e) = self.evict_until(self.low_watermark)
        {
            return Err((e, bytes));
        }

        insert_chunk(&mut self.cache, &mut self.cache_size, range.start, bytes);

        if self.cache_size >= self.high_watermark
            && let Err(e) = self.evict_until(self.low_watermark)
        {
            return Err((e, Bytes::new()));
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.evict_until(0)?;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::utils::testkit::{
        FailingSink, PartialSink, RecordingSink, TricklingSink, bb, check_overlapping_repush,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn empty_push_is_noop() {
        // a zero-length chunk returns `Ok(())` without buffering.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 0);
        p.push(&(0..0), Bytes::new()).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());
    }

    #[test]
    fn equal_watermarks_skip_only_the_exact_hit() {
        // With high == low, `evict_until` returns early only while `cache_size` is
        // exactly on the watermark. It is not a permanent no-op: the next push takes
        // the buffer above the watermark and eviction runs normally.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 10, 10);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());

        p.push(&(10..11), bb("B")).unwrap();
        let ranges: Vec<_> = sink
            .pushes
            .lock()
            .unwrap()
            .iter()
            .map(|(r, _)| r.clone())
            .collect();
        assert_eq!(ranges, vec![0..10, 10..11]);
    }

    #[test]
    fn below_watermark_buffers_until_flush() {
        // No eviction happens while below the high watermark; flush pushes each chunk.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 10);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(10..20), bb(&"B".repeat(10))).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..10);
        assert_eq!(pushes[1].0, 10..20);
        drop(pushes);
    }

    #[test]
    fn evicts_longest_run_first() {
        // runs are segmented, sorted longest-first, and each chunk is
        // flushed as-is in ascending offset order within a run.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 70, 0);
        // runB (length 40)
        p.push(&(100..120), bb(&"B".repeat(20))).unwrap();
        p.push(&(120..140), bb(&"B".repeat(20))).unwrap();
        // runC (length 10)
        p.push(&(200..210), bb(&"C".repeat(10))).unwrap();
        // runA (length 20, split so the trigger crosses the watermark mid-run)
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(10..20), bb(&"A".repeat(10))).unwrap();
        // The final 10 bytes of runA arrive after the eviction.
        p.push(&(20..30), bb(&"A".repeat(10))).unwrap();
        p.flush().unwrap();

        let pushes = sink.pushes.lock().unwrap();
        // Longest run (runB, length 40) must be flushed first.
        assert_eq!(pushes[0].0, 100..120);
        assert_eq!(pushes.len(), 6);
        drop(pushes);
    }

    #[test]
    fn duplicate_start_overwrites_old_bytes() {
        // re-inserting at an already-cached start replaces the old
        // bytes and keeps `cache_size` correct.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(0..10), bb(&"B".repeat(10))).unwrap();
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(&pushes[0].1[..], b"BBBBBBBBBB");
        drop(pushes);
    }

    #[test]
    fn overlapping_repush_replaces_the_bytes_it_covers() {
        // A re-pushed range must clip the cached entries it overlaps instead of
        // sitting next to them, or the eviction order decides which copy wins.
        check_overlapping_repush(CacheDirectPusher::new);
    }

    #[test]
    fn inner_push_failure_rebuffers_partial() {
        // when an inner push fails, the un-written tail is re-inserted
        // into the cache and the error is returned to the caller.
        let sink = RecordingSink::new();
        sink.fail_next.store(true, Ordering::SeqCst);
        let mut p = CacheDirectPusher::new(sink, 10, 0);
        let res = p.push(&(0..10), bb(&"A".repeat(10)));
        assert!(res.is_err());
    }

    #[test]
    fn evict_stops_early_at_low_watermark() {
        // once the buffered size drops to <= low_watermark, the
        // eviction loop breaks early and the remaining (separate) run stays buffered.
        // The three chunks are kept as separate runs via gaps.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 30);
        p.push(&(0..60), bb(&"A".repeat(60))).unwrap();
        p.push(&(100..120), bb(&"B".repeat(20))).unwrap();
        p.push(&(200..220), bb(&"C".repeat(20))).unwrap();

        let pushes = sink.pushes.lock().unwrap();
        // runA and runB are flushed: the longest-first pass drains runA, is still
        // above the low watermark, and drains runB, after which the buffered size
        // (20) is <= 30 and runC stays behind.
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..60);
        assert_eq!(pushes[1].0, 100..120);
        drop(pushes);
    }

    #[test]
    fn set_listener_forwards_to_inner() {
        // the listener is forwarded to the inner pusher.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 0);
        p.set_listener(Box::new(|_| {}));
        assert!(sink.listener_set.load(Ordering::SeqCst));
    }

    #[test]
    fn direct_evict_partial_write_rebuffers_chunk_tail_at_correct_offset() {
        // A run of three 10-byte chunks [0..30) is evicted chunk-by-chunk; a partial
        // inner write on the first chunk (first 2 bytes persisted, tail returned) must
        // re-buffer that chunk's 8-byte tail at offset 2 and retry it on flush.
        let sink = PartialSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 30, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(10..20), bb(&"B".repeat(10))).unwrap();
        let res = p.push(&(20..30), bb(&"C".repeat(10)));
        assert!(res.is_err());
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        // First chunk handed to inner, then its tail retried at [2..10), then the rest.
        assert_eq!(pushes.len(), 4);
        assert_eq!(pushes[0].0, 0..10);
        assert_eq!(pushes[1].0, 2..10);
        assert_eq!(&pushes[1].1[..], b"AAAAAAAA");
        assert_eq!(pushes[2].0, 10..20);
        assert_eq!(pushes[3].0, 20..30);
    }

    #[test]
    fn persistent_failure_keeps_the_cache_bounded() {
        // A sink that fails permanently must not turn every later push into
        // "accepted but buffered": the first chunk is held internally, the rest
        // are handed back to the caller, so the buffered size stays at the
        // watermark instead of growing with the download.
        let mut p = CacheDirectPusher::new(FailingSink, 10, 0);
        let (_, held) = p.push(&(0..10), bb(&"A".repeat(10))).unwrap_err();
        assert!(
            held.is_empty(),
            "the chunk that hit the failure is held internally"
        );
        assert_eq!(p.cache_size, 10);
        for i in 0..5 {
            let start = 10 + i * 10;
            let (_, ret) = p
                .push(&(start..start + 10), bb(&"B".repeat(10)))
                .unwrap_err();
            assert_eq!(ret.len(), 10, "later chunks go back to the caller");
            assert_eq!(p.cache_size, 10, "the buffered size must not grow");
        }
    }

    #[test]
    fn partial_persistent_failure_is_bounded_by_one_chunk() {
        // A sink that fails *after* writing a prefix leaves only the unwritten
        // tail behind, so cache_size falls below the high watermark. The next
        // chunk is still accepted: the bound is the watermark plus one accepted
        // chunk, not the watermark itself.
        let mut p = CacheDirectPusher::new(TricklingSink, 10, 0);
        // The chunk is buffered, evicted, and only its unwritten tail comes back.
        let (_, held) = p.push(&(0..10), bb(&"A".repeat(10))).unwrap_err();
        assert!(held.is_empty(), "the accepted chunk is held internally");
        assert_eq!(p.cache_size, 9);

        // Below the watermark: the chunk is accepted and buffered, which is the
        // documented bound (watermark plus one chunk).
        let (_, held) = p.push(&(10..20), bb(&"B".repeat(10))).unwrap_err();
        assert!(held.is_empty(), "the chunk is buffered, not returned");
        assert_eq!(p.cache_size, 18);

        // At the watermark: the chunk goes back to the engine instead.
        let (_, ret) = p.push(&(20..30), bb(&"C".repeat(10))).unwrap_err();
        assert_eq!(ret.len(), 10, "a chunk at the watermark is not buffered");
        assert_eq!(p.cache_size, 17, "the retried eviction persisted one byte");

        assert!(p.flush().is_err(), "the sink never accepts a full chunk");

        // Each failing flush moves exactly one byte and shifts the lowest key by
        // one; the cache size and contents stay consistent with the unwritten
        // suffixes.
        assert_eq!(p.cache_size, 16);
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![4, 10]);
        assert_eq!(&p.cache[&4][..], &[b'A'; 6][..]);
        assert_eq!(&p.cache[&10][..], &[b'B'; 10][..]);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );

        assert!(p.flush().is_err(), "the sink never accepts a full chunk");
        assert_eq!(p.cache_size, 15);
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![5, 10]);
        assert_eq!(&p.cache[&5][..], &[b'A'; 5][..]);
        assert_eq!(&p.cache[&10][..], &[b'B'; 10][..]);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );
    }

    #[test]
    fn direct_evict_overlong_remainder_keeps_the_original_chunk() {
        // The sink returns more bytes than the chunk it was pushed with (and the
        // remainder is not a suffix). `rebuffer_tail` must keep the original
        // chunk at its own offset instead of storing the bogus tail, or the next
        // eviction would write bytes past the run's end.
        use crate::utils::testkit::OverlongRemainderSink;
        let mut p = CacheDirectPusher::new(OverlongRemainderSink, 20, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        // Reaching the watermark starts the eviction, which fails on the first
        // chunk and keeps it internally; the second chunk stays buffered.
        let (_, held) = p.push(&(10..20), bb(&"B".repeat(10))).unwrap_err();
        assert!(held.is_empty(), "the buffered chunk is held internally");
        assert!(p.flush().is_err(), "the sink never accepts a chunk");
        assert_eq!(
            p.cache.keys().copied().collect::<Vec<_>>(),
            vec![0, 10],
            "the failed chunk must stay at its own offset; the neighbour is untouched"
        );
        assert_eq!(
            &p.cache[&0][..],
            &[b'A'; 10][..],
            "the original chunk must be kept, not the bogus remainder"
        );
        assert_eq!(
            &p.cache[&10][..],
            &[b'B'; 10][..],
            "the neighbouring chunk must not be overwritten by the bogus tail"
        );
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_length_mismatch() {
        let mut p = CacheDirectPusher::new(RecordingSink::new(), 100, 0);
        let _ = p.push(&(0..2), bb("abc"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_reversed_range_without_overflowing() {
        let mut p = CacheDirectPusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = p.push(&range, bb("ab"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_an_empty_chunk_with_a_reversed_range() {
        let mut p = CacheDirectPusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = p.push(&range, Bytes::new());
    }

    #[test]
    #[should_panic(expected = "overflows the offset space")]
    fn push_rejects_a_range_whose_end_overflows() {
        let mut p = CacheDirectPusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry {
            start: u64::MAX,
            end: u64::MAX,
        };
        let _ = p.push(&range, bb("a"));
    }

    #[test]
    fn push_accepts_a_range_ending_at_the_offset_space_limit() {
        // A one-byte chunk at `u64::MAX - 1..u64::MAX` is the legal maximum
        // boundary: its end fits in u64 and it must be cached and evicted with
        // its exact range rather than rejected like the overflowing range above.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 0);
        let range = ProgressEntry {
            start: u64::MAX - 1,
            end: u64::MAX,
        };
        p.push(&range, bb("z")).unwrap();
        assert_eq!(p.cache_size, 1);
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, range);
        assert_eq!(&pushes[0].1[..], b"z");
        drop(pushes);
        assert_eq!(p.cache_size, 0);
    }

    #[test]
    fn a_rejected_push_leaves_the_cache_usable() {
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 100, 0);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = p.push(&(0..2), bb("abc"));
        }));
        assert!(panicked.is_err());
        assert_eq!(p.cache_size, 0, "a rejected push must not buffer bytes");
        p.push(&(0..3), bb("abc")).unwrap();
        p.flush().unwrap();
        assert_eq!(sink.pushes.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_low_watermark_above_the_high_one_acts_as_the_only_watermark() {
        // Documented for a `low_watermark > high_watermark`: eviction does
        // nothing until the cache passes `low`, which then acts as the sole
        // watermark.
        let sink = RecordingSink::new();
        let mut p = CacheDirectPusher::new(sink.clone(), 10, 30);
        p.push(&(0..30), bb(&"A".repeat(30))).unwrap();
        assert!(
            sink.pushes.lock().unwrap().is_empty(),
            "nothing may be evicted while the cache is at the low watermark"
        );
        p.push(&(30..31), bb("B")).unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..30);
        assert_eq!(pushes[1].0, 30..31);
        drop(pushes);
        assert_eq!(p.cache_size, 0, "the pass drains the whole run");
    }

    #[test]
    fn debug_reports_the_watermarks_and_size_but_not_the_payload() {
        let mut p = CacheDirectPusher::new(RecordingSink::new(), 100, 0);
        p.push(&(0..13), bb("secretpayload")).unwrap();
        let text = format!("{p:?}");
        assert!(text.contains("cached"), "missing cache size: {text}");
        assert!(text.contains("13"), "missing cached length: {text}");
        assert!(
            !text.contains("secretpayload"),
            "Debug must not print the cached payload: {text}"
        );
        assert!(
            !text.contains("115, 101, 99"),
            "Debug must not print a byte list either: {text}"
        );
    }
}
