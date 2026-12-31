//! Helpers shared by the cache decorators.

use crate::ProgressEntry;
use bytes::Bytes;
use std::collections::BTreeMap;

/// Validate a push's length contract and range bounds in every build.
///
/// `content.len()` must equal `range.end - range.start`, and the range end
/// `range.start + content.len()` must fit in `u64`. The cache decorators cannot
/// build an arbitrary inner `P::Error`, so they refuse a contract violation by
/// panicking before touching their cache; this replaces the old debug-only
/// assertion and keeps release builds from overflowing the offset arithmetic.
pub(super) fn validate_push(range: &ProgressEntry, len: usize) {
    let Ok(len_u64) = u64::try_from(len) else {
        panic!("push content length {len} does not fit in u64");
    };
    let Some(end) = range.start.checked_add(len_u64) else {
        panic!("push range {range:?} with {len} bytes overflows the offset space");
    };
    assert_eq!(
        range.end, end,
        "push content length must equal the range length"
    );
}

/// Group the buffered chunks into contiguous runs, longest first.
///
/// Each entry is `(start, len)`; the order decides which run a watermark-driven
/// eviction drains first. Runs of equal length are ordered by `start`, so the
/// result is deterministic rather than dependent on the sort's tie-breaking.
pub fn runs_longest_first(cache: &BTreeMap<u64, Bytes>) -> Vec<(u64, usize)> {
    let mut runs: Vec<(u64, usize)> = Vec::with_capacity(cache.len());
    let mut curr_start = None;
    let mut curr_len: usize = 0;
    let mut expected_next: u64 = 0;

    for (&start, bytes) in cache {
        let len = bytes.len();
        if let Some(c_start) = curr_start {
            if start == expected_next {
                curr_len = curr_len
                    .checked_add(len)
                    .expect("a cached run length must fit in usize");
                expected_next = expected_next
                    .checked_add(len as u64)
                    .expect("a cached run end must fit in the offset space");
            } else {
                runs.push((c_start, curr_len));
                curr_start = Some(start);
                curr_len = len;
                expected_next = start
                    .checked_add(len as u64)
                    .expect("a cached chunk end must fit in the offset space");
            }
        } else {
            curr_start = Some(start);
            curr_len = len;
            expected_next = start
                .checked_add(len as u64)
                .expect("a cached chunk end must fit in the offset space");
        }
    }
    if let Some(c_start) = curr_start {
        runs.push((c_start, curr_len));
    }
    runs.sort_unstable_by_key(|&(start, len)| (std::cmp::Reverse(len), start));
    runs
}

/// Insert `bytes` at `start`, clipping every cached entry it overlaps.
///
/// The cache is keyed by the chunk start, so a plain `insert` only replaces a
/// chunk with the same start: a chunk that overlaps a cached one at a different
/// offset would leave both in the map, and the eviction order would then decide
/// which bytes reach the sink — possibly the stale ones. This helper keeps the
/// map free of overlaps instead:
///
/// * an entry fully inside the new chunk is dropped;
/// * an entry that starts before `start` is truncated there;
/// * the part of an entry that reaches past the new chunk's end is re-inserted
///   under that offset, as a [`Bytes::slice`] so no byte is copied;
/// * an entry with the same start is replaced, keeping any tail past the new
///   chunk's end.
///
/// `cache_size` stays equal to the sum of the cached lengths. A chunk with no
/// bytes is a no-op.
pub(super) fn insert_chunk(
    cache: &mut BTreeMap<u64, Bytes>,
    cache_size: &mut usize,
    start: u64,
    bytes: Bytes,
) {
    if bytes.is_empty() {
        return;
    }
    let Some(end) = start.checked_add(bytes.len() as u64) else {
        panic!(
            "cached chunk at {start} with {} bytes overflows the offset space",
            bytes.len()
        );
    };

    // Entries never overlap and are keyed by their start, so everything that
    // intersects `[start, end)` has a key below `end`. Walking backwards stops
    // at the first entry that ends at or before `start`: every earlier entry
    // ends even earlier, so nothing before it can intersect. The entries in
    // between need not be contiguous — gaps are fine and are left alone — so the
    // walk must not stop at the first gap. Each intersecting entry contributes
    // the pieces outside the new chunk; the rest is replaced.
    let mut covered = Vec::new();
    let mut keep = Vec::new();
    for (&k, piece) in cache.range(..end).rev() {
        let len = piece.len() as u64;
        let piece_end = k
            .checked_add(len)
            .expect("a cached chunk end must fit in the offset space");
        if piece_end <= start {
            break;
        }
        covered.push(k);
        if k < start {
            let keep_len =
                usize::try_from(start - k).expect("an overlapping cached prefix must fit in usize");
            keep.push((k, piece.slice(..keep_len)));
        }
        if piece_end > end {
            let tail_at = usize::try_from(end - k)
                .expect("an overlapping cached tail offset must fit in usize");
            keep.push((end, piece.slice(tail_at..)));
        }
    }

    for k in covered {
        if let Some(old) = cache.remove(&k) {
            *cache_size -= old.len();
        }
    }
    for (k, piece) in keep {
        *cache_size += piece.len();
        cache.insert(k, piece);
    }
    *cache_size += bytes.len();
    cache.insert(start, bytes);
}

/// Re-buffer the tail an inner `push` refused, at the offset just past the
/// bytes it did write. `total_len` is the length of the chunk that was pushed,
/// and `original` is that chunk itself.
///
/// The remainder is trusted only when it is a suffix of `original` (and no
/// longer than it): that is the trait contract. Anything else — an over-long
/// remainder, or one that is not a suffix — cannot describe what the sink
/// wrote. `written` is then zero and the **original** chunk is re-buffered at
/// `start`, so the retry rewrites the chunk instead of storing bogus bytes over
/// the following range. Slicing by `Bytes` keeps a valid remainder zero-copy.
pub fn rebuffer_tail(
    cache: &mut BTreeMap<u64, Bytes>,
    cache_size: &mut usize,
    start: u64,
    total_len: usize,
    original: &Bytes,
    rem: Bytes,
) {
    assert_eq!(
        total_len,
        original.len(),
        "the chunk length must describe the chunk it is compared against"
    );
    if rem.is_empty() {
        return;
    }
    let rem = if rem.len() <= total_len && original.ends_with(&rem) {
        rem
    } else {
        // Contract violation: nothing can be assumed written, so keep the
        // whole chunk at its original offset.
        original.clone()
    };
    // `total_len - rem.len()` is the bytes the sink persisted. Slicing by
    // `Bytes` keeps the remainder zero-copy, and keeping it <= the chunk's own
    // length is what stops it from reaching into the next cached chunk.
    let written = total_len - rem.len();
    let tail_start = start
        .checked_add(written as u64)
        .expect("the re-buffered tail offset must not overflow");
    // The tail is just another chunk at the shifted offset: routing it through
    // `insert_chunk` clips any cached entry it lands on instead of leaving two
    // entries over the same offsets (which an eviction order would then decide
    // between, and which `cache_size` would count twice).
    insert_chunk(cache, cache_size, tail_start, rem);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::testkit::bb;

    #[test]
    fn equal_length_runs_are_ordered_by_start() {
        // Three runs of the same length, inserted in a different order. The
        // order decides which run an eviction drains first, so it must not
        // depend on the sort's tie-breaking.
        let mut cache = BTreeMap::new();
        cache.insert(400, Bytes::from_static(b"dddd"));
        cache.insert(100, Bytes::from_static(b"aaaa"));
        cache.insert(300, Bytes::from_static(b"cccc"));
        assert_eq!(
            runs_longest_first(&cache),
            vec![(100, 4), (300, 4), (400, 4)]
        );
    }

    #[test]
    fn longer_runs_come_before_shorter_ones() {
        let mut cache = BTreeMap::new();
        cache.insert(0, Bytes::from_static(b"aa"));
        cache.insert(10, Bytes::from_static(b"bbbb"));
        cache.insert(100, Bytes::from_static(b"c"));
        assert_eq!(runs_longest_first(&cache), vec![(10, 4), (0, 2), (100, 1)]);
    }

    /// The cached lengths must add up to `cache_size` after every insert.
    fn assert_accounted(cache: &BTreeMap<u64, Bytes>, cache_size: usize) {
        let total: usize = cache.values().map(Bytes::len).sum();
        assert_eq!(total, cache_size, "cache_size must equal the cached bytes");
    }

    #[test]
    fn insert_chunk_clips_the_entry_it_lands_inside() {
        // A re-pushed range must not leave the old bytes behind: the map would
        // then hold two copies of the same offsets and the eviction order would
        // decide which one reaches the sink.
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 0, bb(&"a".repeat(100)));
        insert_chunk(&mut cache, &mut cache_size, 20, bb(&"b".repeat(40)));

        assert_eq!(
            cache.keys().copied().collect::<Vec<_>>(),
            vec![0, 20, 60],
            "the old chunk is split around the new one"
        );
        assert_eq!(cache[&0].len(), 20);
        assert_eq!(cache[&20].len(), 40);
        assert_eq!(cache[&60].len(), 40);
        assert!(cache[&0].iter().all(|&b| b == b'a'));
        assert!(cache[&20].iter().all(|&b| b == b'b'));
        assert!(cache[&60].iter().all(|&b| b == b'a'));
        assert_eq!(cache_size, 100);
        assert_accounted(&cache, cache_size);
    }

    #[test]
    fn insert_chunk_drops_every_entry_a_larger_chunk_covers() {
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 0, bb(&"a".repeat(100)));
        insert_chunk(&mut cache, &mut cache_size, 20, bb(&"b".repeat(40)));
        insert_chunk(&mut cache, &mut cache_size, 0, bb(&"c".repeat(200)));

        assert_eq!(cache.len(), 1, "the new chunk covers every cached offset");
        assert_eq!(cache[&0].len(), 200);
        assert_eq!(cache_size, 200);
        assert_accounted(&cache, cache_size);
    }

    #[test]
    fn insert_chunk_keeps_the_tail_of_the_chunk_it_starts_in() {
        // Same start, shorter chunk: the bytes past the new end stay cached
        // instead of being dropped with the replaced entry.
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 0, bb(&"a".repeat(100)));
        insert_chunk(&mut cache, &mut cache_size, 0, bb(&"b".repeat(40)));

        assert_eq!(cache.keys().copied().collect::<Vec<_>>(), vec![0, 40]);
        assert_eq!(cache[&0].len(), 40);
        assert!(cache[&0].iter().all(|&b| b == b'b'));
        assert!(cache[&40].iter().all(|&b| b == b'a'));
        assert_eq!(cache_size, 100);
        assert_accounted(&cache, cache_size);
    }

    #[test]
    fn insert_chunk_is_a_noop_for_an_empty_chunk() {
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 10, Bytes::new());
        assert!(cache.is_empty());
        assert_eq!(cache_size, 0);
    }

    #[test]
    fn rebuffer_tail_cannot_leave_two_entries_over_one_offset() {
        // A pusher that returns a remainder longer than the chunk it was pushed
        // with is outside the trait contract (the engine reads that as zero
        // progress and retries). The cache must not store the bogus tail: the
        // original chunk is kept at its own offset, so eviction can never write
        // the over-long bytes over the following chunk.
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 0, bb("abcd"));
        insert_chunk(&mut cache, &mut cache_size, 4, bb("efgh"));
        let original = bb("abcd");
        rebuffer_tail(&mut cache, &mut cache_size, 0, 4, &original, bb("zzzzzz"));

        assert_eq!(
            cache.keys().copied().collect::<Vec<_>>(),
            vec![0, 4],
            "the over-long tail must not reach into the adjacent entry"
        );
        assert_eq!(cache[&0].len(), 4);
        assert_eq!(
            &cache[&0][..],
            b"abcd",
            "an untrusted remainder must not replace the original chunk"
        );
        assert_eq!(&cache[&4][..], b"efgh", "the next chunk must stay intact");
        assert_accounted(&cache, cache_size);
        assert_eq!(cache_size, 8);
    }

    #[test]
    fn rebuffer_tail_replaces_a_non_suffix_remainder_with_the_original_chunk() {
        // A remainder of the right length that is not a suffix cannot describe
        // what the sink wrote. The cache keeps the original chunk instead of
        // writing the bogus bytes over it.
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 10, bb("wxyz"));
        insert_chunk(&mut cache, &mut cache_size, 20, bb("QRST"));
        let original = bb("wxyz");
        rebuffer_tail(&mut cache, &mut cache_size, 10, 4, &original, bb("0123"));

        assert_eq!(
            cache.keys().copied().collect::<Vec<_>>(),
            vec![10, 20],
            "the untrusted tail must stay inside [10, 14)"
        );
        assert_eq!(
            &cache[&10][..],
            b"wxyz",
            "a non-suffix remainder must not replace the original chunk"
        );
        assert_eq!(&cache[&20][..], b"QRST");
        assert_accounted(&cache, cache_size);
        assert_eq!(cache_size, 8);
    }

    #[test]
    fn rebuffer_tail_keeps_a_valid_suffix_at_the_shifted_offset() {
        // The contract-abiding case: the first two bytes were written, so only
        // the two-byte tail is re-buffered at offset 2. (The evicted chunk is no
        // longer in the cache, which is why no prefix entry remains.)
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        let original = bb("abcd");
        rebuffer_tail(&mut cache, &mut cache_size, 0, 4, &original, bb("cd"));

        assert_eq!(cache.keys().copied().collect::<Vec<_>>(), vec![2]);
        assert_eq!(&cache[&2][..], b"cd");
        assert_accounted(&cache, cache_size);
        assert_eq!(cache_size, 2);
    }

    #[test]
    fn rebuffer_tail_is_a_noop_for_an_empty_remainder() {
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, 0, bb("abcd"));
        let original = bb("abcd");
        rebuffer_tail(&mut cache, &mut cache_size, 0, 4, &original, Bytes::new());
        assert_eq!(cache_size, 4);
        assert_accounted(&cache, cache_size);
    }

    #[test]
    #[should_panic(expected = "the chunk length must describe the chunk it is compared against")]
    fn rebuffer_tail_rejects_a_length_mismatch() {
        // The explicit check runs in release builds too; without it
        // `total_len - rem.len()` could underflow or shift the tail.
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        let original = bb("abcd");
        rebuffer_tail(&mut cache, &mut cache_size, 0, 3, &original, bb("cd"));
    }

    #[test]
    #[should_panic(expected = "overflows the offset space")]
    fn insert_chunk_rejects_an_overflowing_end() {
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        insert_chunk(&mut cache, &mut cache_size, u64::MAX, bb("a"));
    }

    #[test]
    fn insert_chunk_accepts_a_chunk_ending_at_u64_max() {
        // The legal maximum boundary: `start + len == u64::MAX` fits in the
        // offset space and must be accepted, not treated like the overflowing
        // `u64::MAX..u64::MAX + 1` case rejected above.
        let mut cache = BTreeMap::new();
        let mut cache_size = 0;
        let start = u64::MAX - 1;
        insert_chunk(&mut cache, &mut cache_size, start, bb("z"));

        assert_eq!(cache.keys().copied().collect::<Vec<_>>(), vec![start]);
        assert_eq!(&cache[&start][..], b"z");
        assert_eq!(cache_size, 1);
        assert_accounted(&cache, cache_size);
        assert_eq!(runs_longest_first(&cache), vec![(start, 1)]);
    }
}
