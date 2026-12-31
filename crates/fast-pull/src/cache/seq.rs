//! Pusher cache that reorders out-of-order chunks into sequential order.

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use std::collections::BTreeMap;

use super::util::{insert_chunk, rebuffer_tail, validate_push};

/// Pusher wrapper that reorders out-of-order chunks into sequential order.
///
/// Buffers chunks in a `BTreeMap` keyed by offset. Eviction starts once the buffered
/// size reaches `high_watermark` and hands chunks to the inner pusher in ascending
/// offset order — across gaps if need be, so memory stays bounded while a gap is
/// still unfilled — until the buffered size is at or below `low_watermark`, and
/// then keeps going through the contiguous run it is already writing. A run is
/// never cut, so the pass can take the buffer below `low_watermark`; a sequential
/// download buffers one contiguous run, so hitting the high watermark empties the
/// cache. The continuation position is local to a pass: a run left behind a gap
/// is untouched and the next pass starts again at its lowest offset, writing the
/// whole run, and only a partial write failure can leave a smaller tail as the
/// new lowest buffered chunk. `flush` drains the whole buffer.
///
/// While the buffered size is at or above the high watermark, a failed eviction
/// is retried before the next chunk is accepted: that chunk is handed back to
/// the caller instead of being buffered. A partial eviction can leave the
/// buffered size below the watermark (only the unwritten tail is put back), so a
/// push below it is accepted normally; the bound is therefore the high watermark
/// plus one accepted chunk (a single chunk larger than the watermark is buffered
/// whole, so it is its own bound). When `low_watermark` exceeds `high_watermark`
/// the effective bound is the low watermark plus one chunk instead.
pub struct CacheSeqPusher<P> {
    inner: P,
    cache: BTreeMap<u64, Bytes>,
    cache_size: usize,
    high_watermark: usize,
    low_watermark: usize,
}

impl<P> std::fmt::Debug for CacheSeqPusher<P> {
    /// Deliberately does not print the cached bytes: the cache holds downloaded
    /// payload, and `Bytes`' own `Debug` would dump it into every log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheSeqPusher")
            .field("cached", &self.cache_size)
            .field("entries", &self.cache.len())
            .field("high_watermark", &self.high_watermark)
            .field("low_watermark", &self.low_watermark)
            .finish_non_exhaustive()
    }
}

impl<P: Pusher> CacheSeqPusher<P> {
    /// Wrap `inner` with the given `high_watermark` / `low_watermark` (in bytes).
    ///
    /// Eviction to the inner pusher triggers once the buffered size reaches
    /// `high_watermark`. It drains chunks until the size is at or below
    /// `low_watermark`, finishing the contiguous run it is writing, so the cache
    /// can end up below that mark (a sequential download is emptied).
    ///
    /// `low_watermark` must not exceed `high_watermark`. A larger one makes
    /// `high_watermark` irrelevant: `evict_until` returns while the buffered size
    /// is at or below `low_watermark`, so a pass started at the high watermark
    /// stops before writing anything and the buffer keeps growing until it passes
    /// the low watermark, which then acts as the sole watermark.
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
        let mut expected = None;
        while let Some(entry) = self.cache.first_entry() {
            let start = *entry.key();
            if self.cache_size <= target_size && Some(start) != expected {
                break;
            }
            let chunk = entry.remove();
            let chunk_len = chunk.len();
            let next_pos = start
                .checked_add(chunk_len as u64)
                .expect("a cached chunk end must fit in the offset space");
            self.cache_size -= chunk_len;
            // Keep the chunk so a contract-violating remainder can be replaced
            // with the original bytes instead of being trusted.
            let original = chunk.clone();
            if let Err((e, ret)) = self.inner.push(&(start..next_pos), chunk) {
                rebuffer_tail(
                    &mut self.cache,
                    &mut self.cache_size,
                    start,
                    chunk_len,
                    &original,
                    ret,
                );
                return Err(e);
            }
            expected = Some(next_pos);
        }
        Ok(())
    }
}

impl<P: Pusher> Pusher for CacheSeqPusher<P> {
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
    use crate::BufWriterPusher;
    use crate::utils::testkit::{
        FailingSink, OverlongRemainderSink, PartialSink, RecordingSink, TricklingSink, bb,
        check_overlapping_repush,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn empty_push_is_noop() {
        // a zero-length chunk returns `Ok(())` immediately.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 0);
        p.push(&(0..0), Bytes::new()).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());
    }

    #[test]
    fn duplicate_start_overwrites_old_bytes() {
        // re-inserting at an already-cached start replaces the old entry
        // and adjusts `cache_size` so the total does not grow.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 0);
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
        check_overlapping_repush(CacheSeqPusher::new);
    }

    #[test]
    fn evict_stops_at_gap_once_below_target() {
        // when the cache has dropped to <= low_watermark and the next
        // cached chunk is not contiguous with what was just flushed, eviction stops.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 30);
        p.push(&(0..40), bb(&"A".repeat(40))).unwrap();
        p.push(&(40..80), bb(&"B".repeat(40))).unwrap();
        // This insertion reaches the high watermark (100) and triggers eviction to 30.
        // During eviction A (40) then B (40) are flushed; cache_size drops to 20 (<= 30)
        // but the next buffered chunk starts at 200 (a gap, not contiguous with the
        // previous flush end of 80), so the loop breaks and C stays buffered.
        p.push(&(200..220), bb(&"C".repeat(20))).unwrap();

        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..40);
        assert_eq!(pushes[1].0, 40..80);
        drop(pushes);
    }

    #[test]
    fn inner_push_failure_during_push_eviction_propagates() {
        // Re-buffers the remainder and propagates the error from `push`.
        let sink = RecordingSink::new();
        sink.fail_next.store(true, Ordering::SeqCst);
        let mut p = CacheSeqPusher::new(sink, 10, 0);
        let res = p.push(&(0..10), bb(&"A".repeat(10)));
        assert!(res.is_err());
    }

    #[test]
    fn inner_push_failure_during_flush_propagates() {
        // Via `flush`: the failing chunk is re-buffered and the error surfaces.
        let sink = RecordingSink::new();
        sink.fail_next.store(true, Ordering::SeqCst);
        let mut p = CacheSeqPusher::new(sink, 100, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        assert!(p.flush().is_err());
    }

    #[test]
    fn set_listener_forwards_to_inner() {
        // the listener is forwarded to the inner pusher.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 0);
        p.set_listener(Box::new(|_| {}));
        assert!(sink.listener_set.load(Ordering::SeqCst));
    }

    #[test]
    fn evict_breaks_on_gap_below_target() {
        // once `cache_size` has dropped to <= target but the next
        // buffered chunk is not the expected sequential position, eviction
        // stops early and the gapped chunk remains buffered.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 20, 10);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(20..30), bb(&"B".repeat(10))).unwrap();
        // [0..10] is flushed; [20..30] stays buffered because of the gap at 10.
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, 0..10);
        drop(pushes);
    }

    #[test]
    fn evict_until_partial_write_rebuffers_tail_at_correct_offset() {
        // A partial inner write (first 2 of 10 bytes persisted, then failure with the
        // 8-byte tail as `rem`) must re-buffer the tail at offset 2 and flush only it on retry.
        let sink = PartialSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 10, 0);
        // Reaches high watermark (10) and evicts: the partial failure re-buffers [2..10).
        let res = p.push(&(0..10), bb(&"A".repeat(10)));
        assert!(res.is_err());
        // Retry flushes the retained tail, not the already-written prefix.
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..10); // original chunk handed to inner
        assert_eq!(pushes[1].0, 2..10); // tail re-buffered at correct offset
        assert_eq!(&pushes[1].1[..], b"AAAAAAAA");
    }

    #[test]
    fn overlong_remainder_is_clipped_instead_of_overwriting_the_neighbour() {
        // A sink that returns a remainder longer than the chunk it was pushed
        // with is outside the contract. The decorator must not let the bogus
        // tail cover the next cached chunk: `flush` evicts [0..10), the sink
        // hands back 14 bytes, and the cache may only keep the 10 bytes that
        // chunk accounts for — the original chunk itself, because a remainder
        // that is not a suffix cannot describe what was written.
        let mut p = CacheSeqPusher::new(OverlongRemainderSink, 1024, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(10..20), bb(&"B".repeat(10))).unwrap();
        assert_eq!(
            p.cache_size, 20,
            "both chunks are buffered before the flush"
        );
        assert!(p.flush().is_err(), "the sink never accepts a chunk");

        assert_eq!(
            p.cache.keys().copied().collect::<Vec<_>>(),
            vec![0, 10],
            "an over-long tail must not create an entry that reaches past 10"
        );
        assert_eq!(
            p.cache[&0].len(),
            10,
            "the tail must be clipped to the retried chunk's length"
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
    fn evict_continues_across_gaps_while_above_target() {
        // The "across gaps if need be" guarantee: while `cache_size` is still above
        // `low_watermark`, eviction must not stop at a gap — it keeps draining so memory
        // stays bounded even when an earlier offset is still missing. Here every chunk
        // has a gap before it, yet all three are flushed because `cache_size` stays
        // above `low_watermark` until the very last one.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 30);
        p.push(&(0..40), bb(&"A".repeat(40))).unwrap();
        p.push(&(200..240), bb(&"B".repeat(40))).unwrap();
        p.push(&(400..440), bb(&"C".repeat(40))).unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 3);
        assert_eq!(pushes[0].0, 0..40);
        assert_eq!(pushes[1].0, 200..240);
        assert_eq!(pushes[2].0, 400..440);
    }

    #[test]
    fn failed_push_eviction_retains_callers_chunk_for_retry() {
        // When a push-triggered eviction fails, the caller's chunk is held internally
        // (empty remainder returned) and must still be written by a later flush.
        let sink = RecordingSink::new();
        sink.fail_next.store(true, Ordering::SeqCst);
        let mut p = CacheSeqPusher::new(sink.clone(), 10, 0);
        let res = p.push(&(0..10), bb(&"A".repeat(10)));
        assert!(res.is_err());
        assert_eq!(
            res.unwrap_err().1.len(),
            0,
            "buffered data is held internally, not returned to the caller"
        );
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, 0..10);
    }

    #[test]
    fn persistent_failure_keeps_the_cache_bounded() {
        // A sink that fails permanently must not turn every later push into
        // "accepted but buffered": the first chunk is held internally, the rest
        // are handed back to the caller, so the buffered size stays at the
        // watermark instead of growing with the download.
        let mut p = CacheSeqPusher::new(FailingSink, 10, 0);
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
        let mut p = CacheSeqPusher::new(TricklingSink, 10, 0);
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
    fn seq_and_buf_writer_layers_both_rebuffer_on_a_partial_failure() {
        // The production stack puts `BufWriterPusher` inside `CacheSeqPusher`.
        // With `high = 10, low = 0` and a 12-byte `BufWriter`, pushing A [0..10)
        // evicts it into the `BufWriter` (which buffers it); pushing B [20..24)
        // stays below the high watermark. The first flush evicts B, which makes
        // the `BufWriter` flush A: the partial sink writes 2 bytes of A and hands
        // back the 8-byte tail, so the `BufWriter` keeps A's tail *and* returns B
        // untouched, which `CacheSeqPusher` re-buffers whole.
        use crate::utils::testkit::PartialSink;
        let sink = PartialSink::new();
        let mut p = CacheSeqPusher::new(BufWriterPusher::new(sink.clone(), 12), 10, 0);
        p.push(&(0..10), Bytes::from_static(b"0123456789")).unwrap();
        p.push(&(20..24), Bytes::from_static(b"wxyz")).unwrap();
        assert_eq!(p.cache_size, 4, "only B is still in the seq cache");
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![20]);
        assert_eq!(&p.cache[&20][..], b"wxyz");

        assert!(
            p.flush().is_err(),
            "the inner BufWriter fails while flushing A's prefix"
        );
        assert_eq!(
            p.cache_size, 4,
            "B must be re-buffered whole in the seq cache after the inner push fails"
        );
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![20]);
        assert_eq!(&p.cache[&20][..], b"wxyz");
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );
        {
            let pushes = sink.pushes.lock().unwrap();
            assert_eq!(pushes.len(), 1, "only A reached the partial sink so far");
            assert_eq!(pushes[0].0, 0..10);
        }

        // Retrying lets the BufWriter flush A's retained tail [2..10), then
        // buffer and flush B [20..24).
        p.flush().unwrap();
        assert_eq!(p.cache_size, 0, "the cache must be empty after the retry");
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 3);
        assert_eq!(pushes[0].0, 0..10);
        assert_eq!(&pushes[0].1[..], b"0123456789");
        assert_eq!(
            pushes[1].0,
            2..10,
            "the BufWriter must have retained A's unwritten tail"
        );
        assert_eq!(&pushes[1].1[..], b"23456789");
        assert_eq!(pushes[2].0, 20..24);
        assert_eq!(&pushes[2].1[..], b"wxyz");
        // Reconstruct the bytes actually persisted (PartialSink wrote the first
        // 2 bytes of A on its first call and everything else on its later calls)
        // and check that A and B are covered exactly once.
        let mut persisted = [0u8; 24];
        let mut covered = [0u8; 24];
        persisted[..2].copy_from_slice(&pushes[0].1[..2]);
        for count in &mut covered[..2] {
            *count += 1;
        }
        for push in &pushes[1..] {
            let start = usize::try_from(push.0.start).unwrap();
            let end = usize::try_from(push.0.end).unwrap();
            persisted[start..end].copy_from_slice(&push.1);
            for count in &mut covered[start..end] {
                *count += 1;
            }
        }
        drop(pushes);
        assert_eq!(&persisted[..10], b"0123456789");
        assert_eq!(&persisted[20..24], b"wxyz");
        assert!(
            covered[..10].iter().all(|&c| c == 1) && covered[20..24].iter().all(|&c| c == 1),
            "A and B must each be persisted exactly once: {covered:?}"
        );
    }

    #[test]
    fn an_oversized_chunk_is_its_own_cache_bound() {
        // A chunk larger than the watermark cannot be kept below it: it is
        // buffered whole, so the documented bound is the watermark plus the
        // chunk, and a failing sink leaves the cache at that chunk's size.
        let mut p = CacheSeqPusher::new(FailingSink, 10, 0);
        let (_, held) = p.push(&(0..30), bb(&"A".repeat(30))).unwrap_err();
        assert!(held.is_empty(), "the accepted chunk is held internally");
        assert_eq!(p.cache_size, 30, "the oversized chunk is the bound");

        let (_, ret) = p.push(&(30..40), bb(&"B".repeat(10))).unwrap_err();
        assert_eq!(ret.len(), 10, "the next chunk must not be buffered");
        assert_eq!(p.cache_size, 30, "only the retained chunk is buffered");
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_length_mismatch() {
        let mut p = CacheSeqPusher::new(RecordingSink::new(), 100, 0);
        let _ = p.push(&(0..2), bb("abc"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_reversed_range_without_overflowing() {
        let mut p = CacheSeqPusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = p.push(&range, bb("ab"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_an_empty_chunk_with_a_reversed_range() {
        let mut p = CacheSeqPusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = p.push(&range, Bytes::new());
    }

    #[test]
    #[should_panic(expected = "overflows the offset space")]
    fn push_rejects_a_range_whose_end_overflows() {
        let mut p = CacheSeqPusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry {
            start: u64::MAX,
            end: u64::MAX,
        };
        let _ = p.push(&range, bb("a"));
    }

    #[test]
    fn accepts_a_chunk_ending_at_the_maximum_offset() {
        // The legal maximum boundary: a one-byte chunk at u64::MAX - 1 ends
        // exactly at u64::MAX and must pass validation and reach the sink with
        // the same range and byte.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 0);
        let range = ProgressEntry {
            start: u64::MAX - 1,
            end: u64::MAX,
        };
        p.push(&range, bb("z")).unwrap();
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, range);
        assert_eq!(&pushes[0].1[..], b"z");
    }

    #[test]
    fn a_rejected_push_leaves_the_cache_usable() {
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 100, 0);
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
        // Documented for a `low_watermark > high_watermark`: the high one is
        // irrelevant because `evict_until(low)` returns while the cache is at or
        // below `low`. The cache must keep growing past the high mark and drain
        // only once it passes the low one.
        let sink = RecordingSink::new();
        let mut p = CacheSeqPusher::new(sink.clone(), 10, 30);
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
        let mut p = CacheSeqPusher::new(RecordingSink::new(), 100, 0);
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
