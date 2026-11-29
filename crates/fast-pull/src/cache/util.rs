//! Helpers shared by the cache decorators.

use bytes::Bytes;
use std::collections::BTreeMap;

/// Group the buffered chunks into contiguous runs, longest first.
///
/// Each entry is `(start, len)`; the order decides which run a watermark-driven
/// eviction drains first. Runs of equal length are ordered by `start`, so the
/// result is deterministic rather than dependent on the sort's tie-breaking.
pub(super) fn runs_longest_first(cache: &BTreeMap<u64, Bytes>) -> Vec<(u64, usize)> {
    let mut runs: Vec<(u64, usize)> = Vec::with_capacity(cache.len());
    let mut curr_start = None;
    let mut curr_len = 0;
    let mut expected_next = 0;

    for (&start, bytes) in cache {
        let len = bytes.len();
        if let Some(c_start) = curr_start {
            if start == expected_next {
                curr_len += len;
                expected_next += len as u64;
            } else {
                runs.push((c_start, curr_len));
                curr_start = Some(start);
                curr_len = len;
                expected_next = start + len as u64;
            }
        } else {
            curr_start = Some(start);
            curr_len = len;
            expected_next = start + len as u64;
        }
    }
    if let Some(c_start) = curr_start {
        runs.push((c_start, curr_len));
    }
    runs.sort_unstable_by_key(|&(start, len)| (std::cmp::Reverse(len), start));
    runs
}

/// Re-buffer the tail an inner `push` refused, at the offset just past the
/// bytes it did write. `total_len` is the length of the chunk that was pushed.
pub(super) fn rebuffer_tail(
    cache: &mut BTreeMap<u64, Bytes>,
    cache_size: &mut usize,
    start: u64,
    total_len: usize,
    rem: Bytes,
) {
    if rem.is_empty() {
        return;
    }
    let written = total_len.saturating_sub(rem.len());
    *cache_size += rem.len();
    if let Some(old) = cache.insert(start + written as u64, rem) {
        *cache_size -= old.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
