//! Pusher cache that merges each flush run into a single contiguous buffer.

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::{Bytes, BytesMut};
use std::collections::{BTreeMap, btree_map::Entry};

use super::util::{insert_chunk, rebuffer_tail, runs_longest_first, validate_push};

/// Pusher wrapper that buffers chunks and merges each flush run into a single [`Bytes`].
///
/// Not used by the built-in file pipeline, which uses [`crate::CacheSeqPusher`].
///
/// Out-of-order chunks are stored in a `BTreeMap`. When the buffered size reaches
/// the high watermark, contiguous runs are coalesced into one contiguous
/// [`BytesMut`] each and pushed, longest run first. This minimizes write calls to
/// the inner pusher at the cost of an extra memory copy.
///
/// Eviction works in whole contiguous runs, never splitting one to hit the target
/// exactly, so it can take the buffered size below `low_watermark`. A sequential
/// download is one such run: reaching the watermark flushes (and therefore
/// empties) the cache.
///
/// While the buffered size is at or above the high watermark, a failed eviction
/// is retried before the next chunk is accepted: that chunk is handed back to
/// the caller instead of being buffered. A partial eviction can leave the
/// buffered size below the watermark (only the unwritten tail is put back), so a
/// push below it is accepted normally; the bound is therefore the high watermark
/// plus one accepted chunk (a single chunk larger than the watermark is buffered
/// whole, so it is its own bound).
///
/// Reaching `low_watermark` stops the *pushing*, not the coalescing: a run still
/// split across several chunks is merged and put back for a later pass, while a
/// run that is already one chunk is left alone. That keeps later passes cheap at
/// the cost of one allocation and copy per not-yet-merged run left behind — so a
/// pass that writes nothing can still allocate as much as the remaining cache.
/// A pass that **fails** stops at the failed run: the runs after it keep their
/// original chunks, so retrying the flush does not copy the whole remaining
/// cache on every attempt.
pub struct CacheMergePusher<P> {
    inner: P,
    cache: BTreeMap<u64, Bytes>,
    cache_size: usize,
    high_watermark: usize,
    low_watermark: usize,
}

impl<P> std::fmt::Debug for CacheMergePusher<P> {
    /// Deliberately does not print the cached bytes: the cache holds downloaded
    /// payload, and `Bytes`' own `Debug` would dump it into every log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheMergePusher")
            .field("cached", &self.cache_size)
            .field("entries", &self.cache.len())
            .field("high_watermark", &self.high_watermark)
            .field("low_watermark", &self.low_watermark)
            .finish_non_exhaustive()
    }
}

impl<P: Pusher> CacheMergePusher<P> {
    /// Wrap `inner` with the given `high_watermark` / `low_watermark` (in bytes).
    ///
    /// Eviction to the inner pusher triggers once the buffered size reaches
    /// `high_watermark`. It pushes whole contiguous runs (longest first) until
    /// the buffered size is at or below `low_watermark`; since a run is not split
    /// to hit that target, the result can be below `low_watermark` — a sequential
    /// download, whose whole cache is one run, empties it.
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

        // Grown on demand: reserving the whole cache up front meant every
        // eviction (even one that drains a single chunk) allocated as much as
        // the entire buffer, and `split()` then handed that allocation away.
        let mut curr_buf = BytesMut::new();
        let mut err = None;
        for (start, total_len) in runs {
            // Once a run has failed, leave every later run in its original chunk
            // structure: merging it only to put it back would copy the remaining
            // cache on every retry of the failed flush. The next `evict_until`
            // recomputes the runs and merges then.
            if err.is_some() {
                break;
            }
            let need_push = self.cache_size > target_size;
            let first_bytes = match self.cache.entry(start) {
                Entry::Occupied(entry) => {
                    let is_merged = entry.get().len() == total_len;
                    if !need_push && is_merged {
                        continue;
                    }
                    entry.remove()
                }
                Entry::Vacant(_) => unreachable!(),
            };
            let chunk = if first_bytes.len() == total_len {
                first_bytes
            } else {
                curr_buf.reserve(total_len);
                curr_buf.extend_from_slice(&first_bytes);
                let mut curr_key = start
                    .checked_add(first_bytes.len() as u64)
                    .expect("a cached chunk end must fit in the offset space");
                let end = start
                    .checked_add(total_len as u64)
                    .expect("a cached run end must fit in the offset space");
                while curr_key < end {
                    let bytes = self
                        .cache
                        .remove(&curr_key)
                        .expect("the coalesced run is contiguous in the cache");
                    curr_buf.extend_from_slice(&bytes);
                    curr_key = curr_key
                        .checked_add(bytes.len() as u64)
                        .expect("a cached run end must fit in the offset space");
                }
                curr_buf.split().freeze()
            };
            if need_push {
                let end = start
                    .checked_add(total_len as u64)
                    .expect("a cached run end must fit in the offset space");
                let range = start..end;
                self.cache_size -= total_len;
                // Keep the merged run so a contract-violating remainder can be
                // replaced with the original bytes instead of being trusted.
                let original = chunk.clone();
                if let Err((e, ret_bytes)) = self.inner.push(&range, chunk) {
                    err = Some(e);
                    rebuffer_tail(
                        &mut self.cache,
                        &mut self.cache_size,
                        start,
                        total_len,
                        &original,
                        ret_bytes,
                    );
                }
            } else {
                // The entry at `start` was removed just above, so this insert
                // cannot replace anything and cannot change `cache_size`.
                self.cache.insert(start, chunk);
            }
        }
        err.map_or(Ok(()), Err)
    }
}

impl<P: Pusher> Pusher for CacheMergePusher<P> {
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
    fn test_cache_merge_evicts_contiguous_run() {
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 30, 0);
        // Out-of-order insertion; not yet at watermark.
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(20..30), bb(&"C".repeat(10))).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());
        // This insertion reaches the high watermark and triggers a merge+evict.
        p.push(&(10..20), bb(&"B".repeat(10))).unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, 0..30);
        assert_eq!(pushes[0].1.len(), 30);
        // Merged bytes preserve ascending order: A(0..10) B(10..20) C(20..30).
        assert_eq!(&pushes[0].1[..], b"AAAAAAAAAABBBBBBBBBBCCCCCCCCCC");
        drop(pushes);
    }

    #[test]
    fn test_cache_merge_no_evict_below_watermark() {
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 100, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(10..20), bb(&"B".repeat(10))).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());
        // Explicit flush must drain the buffered run to the inner pusher.
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, 0..20);
        drop(pushes);
    }

    #[test]
    fn test_cache_merge_inner_failure_propagates() {
        let sink = RecordingSink::new();
        sink.fail_next.store(true, Ordering::SeqCst);
        let mut p = CacheMergePusher::new(sink, 10, 0);
        let res = p.push(&(0..10), bb(&"A".repeat(10)));
        assert!(res.is_err());
    }

    #[test]
    fn test_cache_merge_empty_bytes_is_noop() {
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 1, 0);
        p.push(&(0..0), Bytes::new()).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());
    }

    #[test]
    fn test_cache_merge_partial_overwrite_replaces() {
        // A chunk at an already-cached start position replaces the old bytes.
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 100, 0);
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
        check_overlapping_repush(CacheMergePusher::new);
    }

    #[test]
    fn test_cache_merge_set_listener_forwards() {
        // The listener must reach the inner sink.
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 100, 0);
        p.set_listener(Box::new(|_| {}));
        assert!(sink.listener_set.load(Ordering::SeqCst));
    }

    #[test]
    fn test_cache_merge_equal_watermarks_skip_only_the_exact_hit() {
        // With high == low, `evict_until` returns early only while `cache_size` is
        // exactly on the watermark. It is not a permanent no-op: the next push takes
        // the buffer above the watermark and eviction runs normally.
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 10, 10);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        assert!(sink.pushes.lock().unwrap().is_empty());

        p.push(&(10..11), bb("B")).unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, 0..11);
        assert_eq!(&pushes[0].1[..], format!("{}B", "A".repeat(10)).as_bytes());
    }

    #[test]
    fn test_cache_merge_gap_segmentation_and_reinsert() {
        // Covers gap segmentation, multi-chunk merge, and re-inserting a
        // multi-chunk run when eviction stops at the low watermark.
        //
        // Layout at eviction time (high=200, low=70):
        //   runA [0..100)  two chunks  -> 100 bytes (longest)
        //   runB [200..260) two chunks -> 60 bytes
        //   runC [300..340) two chunks -> 40 bytes (multi-chunk, stays buffered)
        //   runD [400..420) one chunk  -> 20 bytes (single, stays buffered)
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 200, 70);
        p.push(&(0..50), bb(&"A".repeat(50))).unwrap();
        p.push(&(50..100), bb(&"A".repeat(50))).unwrap();
        p.push(&(200..230), bb(&"B".repeat(30))).unwrap();
        p.push(&(230..260), bb(&"B".repeat(30))).unwrap();
        p.push(&(300..320), bb(&"C".repeat(20))).unwrap();
        p.push(&(320..340), bb(&"C".repeat(20))).unwrap();
        p.push(&(400..420), bb(&"D".repeat(20))).unwrap();

        let pushes = sink.pushes.lock().unwrap();
        // runA and runB were pushed; runC/runD remain buffered below the low mark.
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..100);
        assert_eq!(pushes[1].0, 200..260);
        drop(pushes);

        // runC was merged back into one 40-byte chunk at its own key, and runD
        // stayed a single 20-byte chunk; the accounting must match the cache.
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![300, 400]);
        assert_eq!(p.cache[&300].len(), 40);
        assert_eq!(&p.cache[&300][..], &[b'C'; 40][..]);
        assert_eq!(p.cache[&400].len(), 20);
        assert_eq!(&p.cache[&400][..], &[b'D'; 20][..]);
        assert_eq!(p.cache_size, 60);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );

        // Flushing drains the re-inserted runC and runD exactly once.
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 4);
        assert_eq!(pushes[2].0, 300..340);
        assert_eq!(&pushes[2].1[..], &[b'C'; 40][..]);
        assert_eq!(pushes[3].0, 400..420);
        assert_eq!(&pushes[3].1[..], &[b'D'; 20][..]);
        drop(pushes);
        assert_eq!(p.cache_size, 0);
    }

    #[test]
    fn test_cache_merge_reaches_low_watermark_stops_single() {
        // once cache_size falls to <= low_watermark, a remaining single-chunk
        // run is `continue`d (left in the cache) rather than pushed.
        let sink = RecordingSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 200, 70);
        p.push(&(0..100), bb(&"A".repeat(100))).unwrap();
        p.push(&(200..240), bb(&"B".repeat(40))).unwrap();
        p.push(&(300..340), bb(&"C".repeat(40))).unwrap();
        p.push(&(400..420), bb(&"D".repeat(20))).unwrap();

        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..100);
        assert_eq!(pushes[1].0, 200..240);
        drop(pushes);
    }

    #[test]
    fn merge_evict_partial_write_rebuffers_merged_tail_at_correct_offset() {
        // A contiguous run of three chunks [0..30) is merged into one 30-byte chunk and
        // evicted; a partial inner write (first 2 bytes persisted, tail returned) must
        // re-buffer the 28-byte tail at offset 2 and retry it on flush.
        let sink = PartialSink::new();
        let mut p = CacheMergePusher::new(sink.clone(), 30, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        p.push(&(10..20), bb(&"B".repeat(10))).unwrap();
        let res = p.push(&(20..30), bb(&"C".repeat(10)));
        assert!(res.is_err());
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..30); // merged run handed to inner
        assert_eq!(pushes[1].0, 2..30); // tail re-buffered at correct offset
        assert_eq!(pushes[1].1.len(), 28);
    }

    #[test]
    fn persistent_failure_keeps_the_cache_bounded() {
        // A sink that fails permanently must not turn every later push into
        // "accepted but buffered": the first chunk is held internally, the rest
        // are handed back to the caller, so the buffered size stays at the
        // watermark instead of growing with the download.
        let mut p = CacheMergePusher::new(FailingSink, 10, 0);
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
        let mut p = CacheMergePusher::new(TricklingSink, 10, 0);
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

        // Each failing flush moves exactly one byte from the lowest cached run;
        // the merged run's remaining bytes are the unwritten suffix (A tail then
        // B) at the shifted offset.
        assert_eq!(p.cache_size, 16);
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![4]);
        assert_eq!(p.cache[&4].len(), 16);
        let mut expected_after_first = vec![b'A'; 6];
        expected_after_first.extend_from_slice(&[b'B'; 10]);
        assert_eq!(&p.cache[&4][..], &expected_after_first[..]);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );

        assert!(p.flush().is_err(), "the sink never accepts a full chunk");
        assert_eq!(p.cache_size, 15);
        assert_eq!(p.cache.keys().copied().collect::<Vec<_>>(), vec![5]);
        assert_eq!(p.cache[&5].len(), 15);
        let mut expected_after_second = vec![b'A'; 5];
        expected_after_second.extend_from_slice(&[b'B'; 10]);
        assert_eq!(&p.cache[&5][..], &expected_after_second[..]);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );
    }

    #[test]
    fn a_failed_run_leaves_the_later_runs_unmerged_for_the_retry() {
        // The first (longest) run fails. Every later run must stay in its
        // original chunk structure: merging it only to put it back would copy
        // the remaining cache on every retry of the failed flush.
        let sink = RecordingSink::new();
        sink.fail_next.store(true, Ordering::SeqCst);
        let mut p = CacheMergePusher::new(sink.clone(), 200, 0);
        p.push(&(0..50), bb(&"A".repeat(50))).unwrap();
        p.push(&(50..100), bb(&"A".repeat(50))).unwrap();
        p.push(&(200..230), bb(&"B".repeat(30))).unwrap();
        p.push(&(230..260), bb(&"B".repeat(30))).unwrap();
        // Reaches the high watermark and starts the eviction, which fails on the
        // first (longest) run.
        let (_, held) = p.push(&(300..340), bb(&"C".repeat(40))).unwrap_err();
        assert!(held.is_empty(), "the buffered chunk is held internally");

        assert_eq!(
            p.cache.keys().copied().collect::<Vec<_>>(),
            vec![0, 200, 230, 300],
            "only the failed run may be re-merged; the later ones keep their chunks"
        );
        assert_eq!(p.cache_size, 200);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );
        assert!(
            sink.pushes.lock().unwrap().is_empty(),
            "the failing push is not recorded by the sink"
        );

        // The retry (the sink has recovered) drains every run in order.
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        let ranges: Vec<_> = pushes.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(ranges, vec![0..100, 200..260, 300..340]);
        drop(pushes);
        assert_eq!(p.cache_size, 0);
    }

    #[test]
    fn merge_evict_overlong_remainder_keeps_the_original_run() {
        // The sink returns more bytes than the merged run (and the remainder is
        // not a suffix). `rebuffer_tail` must keep the original run at its own
        // offset instead of storing the bogus tail.
        use crate::utils::testkit::OverlongRemainderSink;
        let mut p = CacheMergePusher::new(OverlongRemainderSink, 20, 0);
        p.push(&(0..10), bb(&"A".repeat(10))).unwrap();
        // Reaching the watermark starts the eviction, which fails and keeps the
        // merged run internally.
        let (_, held) = p.push(&(10..20), bb(&"B".repeat(10))).unwrap_err();
        assert!(held.is_empty(), "the merged run is held internally");
        assert!(p.flush().is_err(), "the sink never accepts a chunk");
        assert_eq!(
            p.cache.keys().copied().collect::<Vec<_>>(),
            vec![0],
            "the retried run must stay inside its own range"
        );
        assert_eq!(
            &p.cache[&0][..],
            format!("{}{}", "A".repeat(10), "B".repeat(10)).as_bytes(),
            "the original merged run must be kept, not the bogus remainder"
        );
        assert_eq!(p.cache_size, 20);
        assert_eq!(
            p.cache.values().map(Bytes::len).sum::<usize>(),
            p.cache_size,
            "cache_size must equal the cached bytes"
        );
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_length_mismatch() {
        let mut p = CacheMergePusher::new(RecordingSink::new(), 100, 0);
        let _ = p.push(&(0..2), bb("abc"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_a_reversed_range_without_overflowing() {
        let mut p = CacheMergePusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = p.push(&range, bb("ab"));
    }

    #[test]
    #[should_panic(expected = "push content length must equal the range length")]
    fn push_rejects_an_empty_chunk_with_a_reversed_range() {
        let mut p = CacheMergePusher::new(RecordingSink::new(), 100, 0);
        let range = ProgressEntry { start: 5, end: 3 };
        let _ = p.push(&range, Bytes::new());
    }

    #[test]
    #[should_panic(expected = "overflows the offset space")]
    fn push_rejects_a_range_whose_end_overflows() {
        let mut p = CacheMergePusher::new(RecordingSink::new(), 100, 0);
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
        let mut p = CacheMergePusher::new(sink.clone(), 100, 0);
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
        let mut p = CacheMergePusher::new(sink.clone(), 100, 0);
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
        let mut p = CacheMergePusher::new(sink.clone(), 10, 30);
        p.push(&(0..30), bb(&"A".repeat(30))).unwrap();
        assert!(
            sink.pushes.lock().unwrap().is_empty(),
            "nothing may be evicted while the cache is at the low watermark"
        );
        p.push(&(30..31), bb("B")).unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1, "the run is merged into one push");
        assert_eq!(pushes[0].0, 0..31);
        assert_eq!(&pushes[0].1[..], format!("{}B", "A".repeat(30)).as_bytes());
        drop(pushes);
        assert_eq!(p.cache_size, 0, "the pass drains the whole run");
    }

    #[test]
    fn debug_reports_the_watermarks_and_size_but_not_the_payload() {
        let mut p = CacheMergePusher::new(RecordingSink::new(), 100, 0);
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
