//! Pusher cache that merges each flush run into a single contiguous buffer.

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::{Bytes, BytesMut};
use std::collections::{BTreeMap, btree_map::Entry};

use super::util::{rebuffer_tail, runs_longest_first};

/// Pusher wrapper that buffers chunks and merges each flush run into a single [`Bytes`].
///
/// Not used by the built-in file pipeline, which uses [`crate::CacheSeqPusher`].
///
/// Out-of-order chunks are stored in a `BTreeMap`. When a contiguous run reaches
/// the high watermark, all chunks in that run are coalesced into one contiguous
/// [`BytesMut`] before being pushed. This minimizes write calls to the inner pusher
/// at the cost of an extra memory copy.
///
/// A failed eviction is retried before the next chunk is accepted: that chunk is
/// handed back to the caller instead of being buffered, so a sink that keeps
/// failing cannot grow the cache to more than the high watermark plus the chunk
/// being accepted (a single chunk larger than the watermark is buffered whole,
/// so it is its own bound). The retry happens whatever the buffered size is,
/// because an eviction that fails halfway leaves fewer bytes buffered than it
/// started with (only the unwritten tail is put back), which would otherwise
/// drop the cache below the watermark and let the next push through.
#[derive(Debug)]
pub struct CacheMergePusher<P> {
    inner: P,
    cache: BTreeMap<u64, Bytes>,
    cache_size: usize,
    high_watermark: usize,
    low_watermark: usize,
    /// Set when an eviction failed part-way, cleared once one succeeds. While
    /// set, every push retries the eviction first, so a sink that keeps failing
    /// after writing a prefix cannot grow the cache past the high watermark plus
    /// the chunk being accepted.
    stuck: bool,
}

impl<P: Pusher> CacheMergePusher<P> {
    /// Wrap `inner` with the given `high_watermark` / `low_watermark` (in bytes).
    ///
    /// Eviction to the inner pusher triggers once the buffered size reaches
    /// `high_watermark`, and stops once it falls back to `low_watermark`.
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
            stuck: false,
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
            let need_push = err.is_none() && self.cache_size > target_size;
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
                let mut curr_key = start + first_bytes.len() as u64;
                let end = start + total_len as u64;
                while curr_key < end {
                    let bytes = self.cache.remove(&curr_key).unwrap();
                    curr_buf.extend_from_slice(&bytes);
                    curr_key += bytes.len() as u64;
                }
                curr_buf.split().freeze()
            };
            if need_push {
                let end = start + total_len as u64;
                let range = start..end;
                self.cache_size -= total_len;
                if let Err((e, ret_bytes)) = self.inner.push(&range, chunk) {
                    err = Some(e);
                    rebuffer_tail(
                        &mut self.cache,
                        &mut self.cache_size,
                        start,
                        total_len,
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
        if bytes.is_empty() {
            return Ok(());
        }

        // Retry a stuck eviction *before* accepting more data. A failing sink
        // used to look accepted (the engine counts an empty remainder as
        // written) while the chunk stayed buffered, so every further push added
        // another chunk to a cache that could not drain and the high watermark
        // stopped bounding memory. Returning the caller's chunk instead keeps
        // the cache where it is and hands the failure back to the engine, which
        // retries it with its own backoff. `stuck` makes this independent of the
        // buffered size: a partial write leaves only the unwritten tail behind,
        // which can sit below the high watermark while the sink is still failing.
        if (self.stuck || self.cache_size >= self.high_watermark)
            && let Err(e) = self.evict_until(self.low_watermark)
        {
            self.stuck = true;
            return Err((e, bytes));
        }
        self.stuck = false;

        self.cache_size += bytes.len();
        if let Some(old_bytes) = self.cache.insert(range.start, bytes) {
            self.cache_size -= old_bytes.len();
        }

        if self.cache_size >= self.high_watermark
            && let Err(e) = self.evict_until(self.low_watermark)
        {
            self.stuck = true;
            return Err((e, Bytes::new()));
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.evict_until(0)?;
        self.stuck = false;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::testkit::{FailingSink, PartialSink, RecordingSink, TricklingSink, bb};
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
    fn partial_persistent_failure_keeps_the_cache_bounded() {
        // A sink that fails *after* writing a prefix used to slip past the
        // pre-eviction gate: the failed eviction re-buffers only the unwritten
        // tail, so `cache_size` falls below the high watermark and the next push
        // was buffered instead of retried.
        let mut p = CacheMergePusher::new(TricklingSink, 10, 0);
        // The chunk is buffered, evicted, and only its unwritten tail comes back.
        let (_, held) = p.push(&(0..10), bb(&"A".repeat(10))).unwrap_err();
        assert!(held.is_empty(), "the accepted chunk is held internally");
        assert_eq!(p.cache_size, 9);

        // The next push must not be accepted: the failed eviction is retried
        // even though the cache now sits below the high watermark.
        let (_, ret) = p.push(&(10..20), bb(&"B".repeat(10))).unwrap_err();
        assert_eq!(
            ret.len(),
            10,
            "the chunk must not be buffered behind a failing sink"
        );
        assert_eq!(p.cache_size, 8, "the retried eviction persisted one byte");

        assert!(p.flush().is_err(), "the sink never accepts a full chunk");
    }
}
