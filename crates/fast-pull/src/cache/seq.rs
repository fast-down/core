//! Pusher cache that reorders out-of-order chunks into sequential order.

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use std::collections::BTreeMap;

use super::util::rebuffer_tail;

/// Pusher wrapper that reorders out-of-order chunks into sequential order.
///
/// Buffers chunks in a `BTreeMap` keyed by offset. Eviction starts once the buffered
/// size reaches `high_watermark` and hands chunks to the inner pusher in ascending
/// offset order — across gaps if need be, so memory stays bounded while a gap is
/// still unfilled — until the size falls back to `low_watermark`. Within that
/// single eviction pass it then keeps going for as long as the next chunk
/// continues the one just written, so a contiguous run is not cut in half by that
/// pass. The continuation position is local to a pass, though: a later pass starts
/// over from the lowest buffered offset, so a run that survives across passes can
/// still be split at a pass boundary. `flush` drains the whole buffer.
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
pub struct CacheSeqPusher<P> {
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

impl<P: Pusher> CacheSeqPusher<P> {
    /// Wrap `inner` with the given `high_watermark` / `low_watermark` (in bytes).
    ///
    /// Eviction to the inner pusher triggers once the buffered size reaches
    /// `high_watermark`, and stops once it falls back to `low_watermark`.
    ///
    /// `low_watermark` is normally below `high_watermark`. A `low_watermark`
    /// above it does not make `high_watermark` irrelevant: eviction is still
    /// *triggered* at `high_watermark`, and once a pass starts it keeps draining
    /// the run that continues the chunk it just wrote (see the struct docs), so
    /// the larger watermarks only leave the non-contiguous remainder behind.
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
        let mut expected = None;
        while let Some(entry) = self.cache.first_entry() {
            let start = *entry.key();
            if self.cache_size <= target_size && Some(start) != expected {
                break;
            }
            let chunk = entry.remove();
            let chunk_len = chunk.len();
            let next_pos = start + chunk_len as u64;
            self.cache_size -= chunk_len;
            if let Err((e, ret)) = self.inner.push(&(start..next_pos), chunk) {
                rebuffer_tail(&mut self.cache, &mut self.cache_size, start, chunk_len, ret);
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
    fn partial_persistent_failure_keeps_the_cache_bounded() {
        // A sink that fails *after* writing a prefix used to slip past the
        // pre-eviction gate: the failed eviction re-buffers only the unwritten
        // tail, so `cache_size` falls below the high watermark and the next push
        // was buffered instead of retried.
        let mut p = CacheSeqPusher::new(TricklingSink, 10, 0);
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
}
