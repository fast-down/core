//! Iterator and helper for computing the *gaps* (not-yet-downloaded ranges)
//! from a set of [`ProgressEntry`](crate::ProgressEntry)s.

use crate::ProgressEntry;

/// Iterator that yields the *gaps* (non-downloaded ranges) from a list of [`ProgressEntry`]s.
///
/// Entries shorter than `window` are merged into adjacent gaps to reduce fragmentation:
/// such a short entry is treated as *missing* and included in a gap, so it is
/// downloaded again in one piece instead of resuming from (and issuing a request
/// for) every tiny fragment. Entries at or above `window` are kept as downloaded.
/// Any entry that begins exactly where the last kept range ends (no gap
/// immediately before it) is kept whatever `window` says: it continues a run
/// already on disk, there is no adjacent gap it could be merged into, and
/// treating it as missing would only re-fetch bytes already there. `window`
/// therefore bounds fragmentation for entries preceded by a gap, not the size of
/// the leading run or of a contiguous continuation. Gaps themselves are never
/// filtered by `window`.
///
/// # Preconditions
///
/// The input entries must be **sorted by `start` and non-overlapping**, as produced by
/// [`Merge::merge_progress`](crate::Merge::merge_progress). Unsorted or overlapping input
/// makes the iterator emit nonsensical reversed gaps; a `debug_assert` catches it in
/// debug builds. Reversed entries (`start > end`) and entries clamped to nothing past
/// `total_size` cover no bytes and are skipped, so the output never leaves
/// `0..total_size`. As long as the ordering precondition holds, its gaps never
/// overlap either; unsorted input can still make `gap_start` move backwards and
/// emit overlapping gaps.
///
/// The iterator is fused even when `I` is not: once it returns `None` it keeps
/// returning `None`, so a late item from a non-fused inner iterator cannot
/// produce a gap past `total_size`.
#[derive(Debug)]
pub struct InvertIter<I: Iterator<Item = ProgressEntry>> {
    /// Iterator over the already-downloaded (sorted) ranges.
    iter: I,
    /// End offset of the last range consumed from `iter`.
    prev_end: u64,
    /// Total size of the source.
    total_size: u64,
    /// Merge entries shorter than this into the surrounding gap.
    window: u64,
    /// Set once the scan has reached the end of the source.
    ///
    /// [`InvertIter`] implements [`FusedIterator`](std::iter::FusedIterator)
    /// for every inner iterator, so it must keep returning `None` even when the
    /// inner one is not fused and yields more items after its first `None`.
    /// Without this latch the next call would resume scanning that iterator and
    /// could emit a gap past `total_size`. Once set, `next` returns `None`
    /// without touching the input.
    done: bool,
}

impl<I> Iterator for InvertIter<I>
where
    I: Iterator<Item = ProgressEntry>,
{
    type Item = ProgressEntry;
    fn next(&mut self) -> Option<Self::Item> {
        // A non-fused inner iterator may produce more items after its first
        // `None`; once the scan has ended the output stays `None`, so a late
        // item cannot fabricate a gap beyond `total_size`.
        if self.done {
            return None;
        }
        let mut gap_start = self.prev_end;
        let mut last_end = gap_start;
        for range in self.iter.by_ref() {
            // A `.fd` written for a larger file (or a hand-built range) may run
            // past the source. Clamping both ends keeps every emitted gap inside
            // `0..total_size`, so a worker never requests a range the server
            // cannot satisfy.
            let start = range.start.min(self.total_size);
            let end = range.end.min(self.total_size);
            // A reversed entry covers nothing, and neither does one that clamps
            // to an empty range past `total_size`. Skip both before checking the
            // ordering precondition or touching the cursor: a reversed entry is
            // a tolerated no-op (even when its `start` is below the previous
            // range's end), and with `window == 0` the zero length used to pass
            // `len >= window` and move the cursor *backwards*, emitting gaps
            // that overlap each other and re-download bytes already on disk.
            if start >= end {
                continue;
            }
            // Only ranges that cover bytes are subject to the ordering
            // precondition.
            debug_assert!(
                range.start >= last_end,
                "InvertIter requires sorted, non-overlapping ranges, but got {range:?} \
                 after a range ending at {last_end}; merge the input first"
            );
            last_end = range.end;
            if start == gap_start {
                gap_start = end;
                continue;
            }
            let len = end - start;
            if len >= self.window {
                self.prev_end = end;
                if gap_start < start {
                    return Some(gap_start..start);
                }
                // The range contributed nothing new (it was entirely beyond the
                // file), so there is no gap to hand out.
                gap_start = end;
            }
        }
        // Every path ends the iteration here, so the cursor always reaches the
        // end: a later `next` must not fabricate a gap from a stale `prev_end`.
        self.done = true;
        self.prev_end = self.total_size;
        if gap_start < self.total_size {
            Some(gap_start..self.total_size)
        } else {
            None
        }
    }
}

impl<I> std::iter::FusedIterator for InvertIter<I> where I: Iterator<Item = ProgressEntry> {}

/// `window`: when a [`ProgressEntry`] length is less than `window`, it is merged into the gap to reduce progress fragmentation.
pub const fn invert<I>(progress: I, total_size: u64, window: u64) -> InvertIter<I>
where
    I: Iterator<Item = ProgressEntry>,
{
    InvertIter {
        iter: progress,
        prev_end: 0,
        total_size,
        window,
        done: false,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::single_range_in_vec_init)]
    use super::*;

    fn invert_vec(progress: &[ProgressEntry], total_size: u64, window: u64) -> Vec<ProgressEntry> {
        invert(progress.iter().cloned(), total_size, window).collect()
    }

    #[test]
    fn test_windowed_invert() {
        assert_eq!(invert_vec(&[10..20], 30, 1), [0..10, 20..30]);
        assert_eq!(invert_vec(&[10..12], 30, 5), [0..30]);
        assert_eq!(invert_vec(&[10..20, 25..27], 30, 5), [0..10, 20..30]);
        assert_eq!(invert_vec(&[10..14, 25..27, 30..32], 50, 5), [0..50]);
        assert_eq!(invert_vec(&[10..14, 25..49], 50, 5), [0..25, 49..50]);
        assert_eq!(invert_vec(&[2..4, 6..8, 10..12], 15, 5), [0..15]);
        assert_eq!(invert_vec(&[0..2, 10..20], 30, 5), [2..10, 20..30]);
    }

    #[test]
    fn a_short_entry_continuing_any_kept_run_is_kept_even_after_an_earlier_gap() {
        // The exception is not limited to the leading prefix: any entry starting
        // exactly where the last kept range ends has no gap immediately before it
        // and is kept whatever the window says. `20..30` is kept (10 >= 5), the
        // gap `10..20` is returned, and `30..32` continues the kept run even
        // though it is shorter than the window.
        assert_eq!(
            invert_vec(&[0..10, 20..30, 30..32], 40, 5),
            [10..20, 32..40]
        );
    }

    #[test]
    fn test_invert_empty_progress() {
        // Nothing downloaded of a 50-byte file -> one gap spanning everything.
        assert_eq!(invert_vec(&[], 50, 1), [0..50]);
    }

    #[test]
    fn test_invert_zero_total_size() {
        // total_size 0 -> no gaps, even if progress is present.
        assert_eq!(invert_vec(&[0..5], 0, 1), []);
    }

    #[test]
    fn test_invert_full_cover_no_gaps() {
        assert_eq!(invert_vec(&[0..30], 30, 1), []);
    }

    #[test]
    fn test_invert_window_zero_keeps_small_entries() {
        #![allow(clippy::single_range_in_vec_init)]
        // window=0 means every entry (even tiny) is kept, so small entries are
        // not merged into the surrounding gap.
        assert_eq!(invert_vec(&[10..12], 30, 0), [0..10, 12..30]);
    }

    #[test]
    fn test_invert_trailing_gap_only() {
        assert_eq!(invert_vec(&[0..20], 30, 1), [20..30]);
    }

    #[test]
    fn test_invert_leading_gap_only() {
        assert_eq!(invert_vec(&[10..30], 30, 1), [0..10]);
    }

    #[test]
    fn test_invert_contiguous_then_gap() {
        #![allow(clippy::single_range_in_vec_init)]
        assert_eq!(invert_vec(&[0..10, 10..20], 30, 1), [20..30]);
    }

    #[test]
    fn test_invert_reversed_range_is_safe_and_ignored() {
        // A reversed entry (start > end) must not underflow the length
        // computation. It gets length 0 and is absorbed into the surrounding
        // gap, so it is harmlessly ignored instead of corrupting the output.
        let reversed = core::ops::Range { start: 30, end: 5 };
        assert_eq!(invert_vec(&[reversed], 50, 1), [0..50]);
    }

    #[test]
    fn invert_window_boundary_len_equals_window_is_emitted() {
        // The window test is `len >= window`, so a length exactly equal to the
        // window keeps the entry and the surrounding gaps stay separate.
        assert_eq!(invert_vec(&[0..5, 10..15], 20, 5), [5..10, 15..20]);
    }

    #[test]
    fn invert_window_boundary_len_below_window_is_absorbed() {
        // One byte below the window is merged into the surrounding gap.
        assert_eq!(invert_vec(&[0..5, 10..14], 20, 5), [5..20]);
    }

    #[test]
    fn invert_window_does_not_merge_small_gaps_between_large_ranges() {
        // `window` only suppresses short *downloaded* entries; it never swallows
        // a gap. Two large entries separated by a 2-byte gap still yield that
        // gap, because those 2 bytes genuinely are missing.
        assert_eq!(invert_vec(&[0..10, 12..22], 22, 5), [10..12]);
    }

    #[test]
    fn invert_trailing_gap_emitted_regardless_of_window() {
        // A trailing gap is real missing data, so it is emitted even when it is
        // far shorter than the window.
        assert_eq!(invert_vec(&[0..28], 30, 5), [28..30]);
        assert_eq!(invert_vec(&[0..28], 30, 100), [28..30]);
    }

    #[test]
    fn invert_multiple_gaps_across_next_calls() {
        // Each `next()` yields at most one gap, so `prev_end` must carry over
        // correctly between calls.
        let mut it = invert([0..5, 10..20, 25..30].iter().cloned(), 30, 1);
        assert_eq!(it.next(), Some(5..10));
        assert_eq!(it.next(), Some(20..25));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn invert_stays_none_after_exhaustion() {
        // `InvertIter` is fused: once exhausted it keeps returning `None`.
        let mut it = invert([0..10, 21..30].iter().cloned(), 30, 1);
        assert_eq!(it.next(), Some(10..21));
        assert_eq!(it.next(), None);
        assert_eq!(it.next(), None);
    }

    #[test]
    fn invert_full_cover_is_fused() {
        // Regression: with everything downloaded `prev_end` used to stay at 0,
        // so a call after the first `None` fabricated a whole-file gap.
        let mut it = invert(std::iter::once(0..30), 30, 1);
        assert_eq!(it.next(), None);
        assert_eq!(it.next(), None);
    }

    /// An iterator that breaks the fused contract on purpose: after its first
    /// `None` it yields another range.
    struct NonFusedRanges {
        calls: usize,
    }

    impl Iterator for NonFusedRanges {
        type Item = ProgressEntry;
        fn next(&mut self) -> Option<Self::Item> {
            self.calls += 1;
            match self.calls {
                1 => Some(0..10),
                2 => None,
                _ => Some(40..50),
            }
        }
    }

    #[test]
    fn invert_ignores_items_a_non_fused_inner_yields_after_none() {
        // `InvertIter` is `FusedIterator` for every inner iterator, so it must
        // stay exhausted instead of resuming a non-fused inner and emitting the
        // out-of-range gap 30..40.
        let mut it = invert(NonFusedRanges { calls: 0 }, 30, 1);
        assert_eq!(it.next(), Some(10..30));
        assert_eq!(it.next(), None);
        assert_eq!(it.next(), None);
        assert_eq!(it.next(), None);
    }

    #[test]
    fn invert_small_entry_contiguous_to_prior_is_not_a_gap() {
        // A short entry touching the previous one counts as downloaded rather
        // than being turned into a gap.
        assert_eq!(invert_vec(&[0..10, 10..12], 30, 5), [12..30]);
    }

    #[test]
    fn invert_reversed_entry_in_middle_is_ignored() {
        // Reversed entries are tolerated anywhere in the stream, not just first.
        let reversed = core::ops::Range { start: 30, end: 5 };
        assert_eq!(invert_vec(&[0..10, reversed], 50, 1), [10..50]);
    }

    #[test]
    fn invert_reversed_entry_starting_before_the_cursor_is_still_tolerated() {
        // A reversed no-op must be skipped before the ordering assertion: its
        // `start` can be below the previous range's end even though it covers
        // nothing.
        let reversed = core::ops::Range { start: 5, end: 3 };
        assert_eq!(invert_vec(&[0..10, reversed], 20, 1), [10..20]);
        let reversed = core::ops::Range { start: 5, end: 3 };
        assert_eq!(invert_vec(&[0..10, reversed], 20, 0), [10..20]);

        // Clamped-empty entries past `total_size` are skipped for the same
        // reason, even when their raw `start` falls below the previous raw end.
        assert_eq!(invert_vec(&[0..30, 25..28], 20, 1), []);
        assert_eq!(invert_vec(&[0..30, 25..28], 20, 0), []);
    }

    #[test]
    fn invert_reversed_entry_with_zero_window_does_not_move_the_cursor_back() {
        // `window == 0` makes a zero-length entry pass the `len >= window` gate,
        // so a reversed entry used to reset the cursor to its `end` and emit
        // overlapping gaps: [0..10, 30..5] produced [10..30, 5..100] and pulled
        // already-downloaded bytes again.
        let reversed = core::ops::Range { start: 30, end: 5 };
        assert_eq!(invert_vec(&[0..10, reversed], 100, 0), [10..100]);
        let reversed = core::ops::Range { start: 30, end: 5 };
        assert_eq!(invert_vec(&[reversed], 100, 0), [0..100]);
        // The same holds when the reversed entry starts exactly at the cursor.
        let cursor = core::ops::Range { start: 10, end: 5 };
        assert_eq!(invert_vec(&[0..10, cursor], 100, 0), [10..100]);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic)]
    #[allow(clippy::should_panic_without_expect)]
    fn invert_overlapping_input_fails_fast() {
        // Overlapping input violates the precondition and would otherwise emit a
        // reversed gap silently; the debug assertion turns it into a panic.
        let _ = invert_vec(&[0..10, 5..15], 20, 1);
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic)]
    #[allow(clippy::should_panic_without_expect)]
    fn invert_unsorted_input_fails_fast() {
        // Same for unsorted input.
        let _ = invert_vec(&[10..20, 0..5], 20, 1);
    }

    #[test]
    fn invert_clamps_entries_past_total_size() {
        // A `.fd` recorded against a larger file: the trailing range runs past
        // the end. The gap before it must still be emitted, and no gap past
        // `total_size` may be produced.
        assert_eq!(invert_vec(&[0..10, 40..50], 30, 1), [10..30]);
        // An entry entirely past the end covers nothing, so the whole file is
        // still a gap.
        assert_eq!(invert_vec(&[40..50], 30, 1), [0..30]);
        // A short entry past the end must not swallow the real gap either.
        assert_eq!(invert_vec(&[40..42], 30, 5), [0..30]);
    }

    #[test]
    fn invert_clamped_entry_touching_total_size_is_absorbed() {
        // The entry reaches exactly to `total_size`: the gap before it is real,
        // and the trailing gap is empty rather than reversed.
        let mut it = invert([0..10, 25..40].iter().cloned(), 30, 1);
        assert_eq!(it.next(), Some(10..25));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn invert_total_size_u64_max() {
        // Endpoints at the very top of the range must not overflow.
        assert_eq!(invert_vec(&[0..10], u64::MAX, 1), [10..u64::MAX]);
        assert_eq!(invert_vec(&[0..u64::MAX], u64::MAX, 1), []);
        assert_eq!(
            invert_vec(&[u64::MAX - 5..u64::MAX], u64::MAX, 1),
            [0..u64::MAX - 5]
        );
    }
}
