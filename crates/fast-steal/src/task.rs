//! Cancellable units of work.
//!
//! A [`Task`] stores its remaining work as a single atomic `u128` packing the
//! `start` (high 64 bits) and `end` (low 64 bits) bounds, which lets multiple
//! worker threads advance the same task without locking on targets that provide
//! native 128-bit atomics; `portable-atomic` falls back to a lock where they are
//! missing (`thumbv7em-none-eabi`, for example). Because the crate is `no_std`,
//! only `alloc` is required for the reference-counted state.
//!
//! # Memory ordering
//!
//! Reclaiming a dead worker's range relies on a hand-rolled happens-before chain:
//! the worker's last claim is an `AcqRel` CAS on the packed cursor,
//! [`ArmedTask`]'s `Drop` stores `false` to the alive flag with `Release`, and
//! the queue's sweep reads that flag with `Acquire` before it `take`s the
//! remainder. Weakening any of those orderings -- or reading the cursor before
//! the alive flag -- can lose a claimed-but-unpublished span on a weakly ordered
//! target such as ARM. The contention tests only check that spans never overlap;
//! they cannot observe a missing `Release`/`Acquire` pair on x86, and `loom`
//! cannot model `portable_atomic::AtomicU128`. Re-derive this chain by hand
//! before changing those orderings.
//!
//! The [`ClaimGuard`](crate::ClaimGuard)'s re-queue of an uncommitted span does
//! not touch this chain: it publishes the span back into the queue's `waiting`
//! list under the queue's `Mutex`, whose lock/unlock pair provides the
//! happens-before between the dropping worker and whoever picks the span up.
//! The CAS claim itself is unchanged.

extern crate alloc;
use alloc::sync::Arc;
use core::{
    fmt,
    ops::Range,
    sync::atomic::{AtomicBool, Ordering},
};
use portable_atomic::AtomicU128;

/// A handle to a cancellable, concurrent-safe unit of work tracking a
/// `start..end` range.
///
/// A `Task` is a reference-counted *handle* (`Arc<TaskInner>`): every handle of
/// one unit shares the progress cursor and reads the alive flag of the worker
/// registered against it. Each worker registration owns a **distinct identity**
/// even when two workers speculatively share one progress cursor, so a dead
/// worker is reclaimed without waiting for every handle to be dropped.
///
/// A handle carries no lifetime of its own. `Clone` is cheap and never extends a
/// worker's life: only the [`ArmedTask`] the queue handed to
/// [`Executor::execute`](crate::Executor::execute) owns that worker's lifetime,
/// and dropping that value is what marks the worker dead.
///
/// The range is stored as a single atomic `u128` inside `TaskInner`, allowing
/// lock-free reads and fine-grained progress updates on targets with native
/// 128-bit atomics (`portable-atomic` uses a lock elsewhere). Multiple workers
/// can safely steal sub-ranges from the same task via `split_two`.
///
/// `Task` deliberately implements neither `PartialEq` nor `Eq`: equality had two
/// meanings (same progress cursor, same worker identity) that callers kept
/// confusing. Neither question has a public predicate; compare [`get`](Task::get)
/// snapshots if you need one, keeping in mind that another worker may advance
/// the cursor between the two loads.
#[derive(Clone)]
pub struct Task {
    inner: Arc<TaskInner>,
}

/// The unit of work a registered worker owns: a [`Task`] plus that worker's
/// lifetime, and the only type that can claim from the cursor.
///
/// [`Task`] handles observe progress (and are what the queue registers), but
/// claiming lives here (through
/// [`TaskQueue::claim_guarded`](crate::TaskQueue::claim_guarded)): an observer
/// must not be able to advance a worker's cursor.
///
/// The queue builds one for every worker it starts -- each spawn in
/// [`set_threads`](crate::TaskQueue::set_threads) growth, which is the only place
/// [`Executor::execute`](crate::Executor::execute) is called -- and rebuilds the
/// caller's own value on a [`steal`](crate::TaskQueue::steal) refill, which spawns
/// nothing. Dropping it marks the worker dead, which is what lets the queue's
/// liveness sweep reclaim the range that worker had not claimed.
///
/// Deliberately not `Clone`: `Drop` clears the shared alive flag
/// unconditionally, so with two owners the first one dropped would mark a
/// *live* worker dead -- the sweep would reclaim its unclaimed range and its next
/// claim would come back `Exhausted`. Take an observing
/// [`handle`](ArmedTask::handle) instead.
pub struct ArmedTask {
    task: Task,
}

/// Dropping the owned value marks the worker dead.
///
/// Implemented on the value rather than on a field so the lifetime cannot be
/// dropped, kept, or moved separately from the worker it belongs to.
impl Drop for ArmedTask {
    fn drop(&mut self) {
        self.task.inner.alive.store(false, Ordering::Release);
    }
}

/// Renders the cursor as a plain range plus the worker's liveness, which is what
/// a caller can observe through this handle.
///
/// Hand-written rather than derived: the packed `AtomicU128` state is an
/// implementation detail, and printing it would be both unreadable and a
/// snapshot taken field-by-field *outside* the atomic (it could show a torn
/// range that never existed).
impl fmt::Debug for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task")
            .field("range", &self.get())
            .field("alive", &self.is_alive())
            .finish()
    }
}

impl ArmedTask {
    /// Builds the unit of work for a `start..end` range.
    ///
    /// # Panics
    /// Panics when `range.start > range.end`, like [`Task::new`].
    #[must_use]
    pub fn new(range: Range<u64>) -> Self {
        assert!(range.start <= range.end);
        Self::armed_on(Arc::new(AtomicU128::new(Task::pack(range))))
    }
    /// Builds a registered identity around the cursor `state`: a fresh
    /// `TaskInner` whose worker counts as alive until this value is dropped.
    ///
    /// Used by [`new`](ArmedTask::new), which also makes a cursor.
    /// [`share_state`](ArmedTask::share_state) does not call this: it keeps the
    /// existing alive flag so the worker's lifetime stays intact.
    fn armed_on(state: Arc<AtomicU128>) -> Self {
        Self {
            task: Task::with_alive(state, Arc::new(AtomicBool::new(true))),
        }
    }
    /// Returns an observing [`Task`] handle for this worker.
    ///
    /// The handle shares the identity, the cursor and the alive flag, but not the
    /// lifetime, so it can neither keep the worker alive nor stand in for the
    /// value the worker owns. This is what the queue registers for a running
    /// worker.
    ///
    /// It snapshots the worker's *binding*, not its progress: until the worker is
    /// refilled, this handle shares the worker's progress cursor, so
    /// [`get`](Task::get) follows every claim the worker makes. A
    /// [`steal`](crate::TaskQueue::steal) refill rebinds the worker to a new
    /// cursor, and a handle taken before the refill keeps the old, usually
    /// exhausted, one. Take a fresh handle after each refill if you need to
    /// observe the worker's current range.
    #[must_use]
    pub fn handle(&self) -> Task {
        self.task.clone()
    }
    /// Returns the current `start..end` range of the unit this worker owns.
    ///
    /// Same atomic snapshot as [`Task::get`]; present here so the worker need not
    /// go through a borrowed handle at all.
    #[must_use]
    pub fn get(&self) -> Range<u64> {
        self.task.get()
    }
    /// Atomically advances `start` to `min(start + bias, end)`, but only if that
    /// makes forward progress; then reports the slice that was claimed.
    ///
    /// This is the only place claiming lives: [`Task`] deliberately has no such
    /// method, so an observing handle cannot advance a worker's cursor.
    ///
    /// Returns [`Claim::Last`] when the claimed slice consumed the rest of the
    /// range and [`Claim::Span`] when work still remains after it. Whether the
    /// end was reached is decided inside the compare-and-swap that produced the
    /// slice, so it describes the end *as of that claim* without a second load
    /// that another worker could have overtaken. Later splits only shrink `end`
    /// to a value not below `span.end`, so a `Last` claim stays the last one.
    ///
    /// Returns [`Claim::Exhausted`] when there is nothing to claim. `start` must
    /// be a cursor value the caller actually observed via [`get`](ArmedTask::get);
    /// a `start` that runs *ahead* of the task's real cursor is refused because
    /// honouring it would skip work no worker ever executed, and a `start` that
    /// would not move the cursor (no progress, a zero bias) is refused because it
    /// would not advance it — neither is an error, the caller simply has nothing
    /// to do.
    /// A *stale* `start` is still accepted, but the returned span then begins at
    /// the real cursor and is shorter than `bias` — always consume the reported
    /// span, never assume `start..start + bias`.
    ///
    /// Crate-internal: outside the crate, claim through
    /// [`TaskQueue::claim_guarded`](crate::TaskQueue::claim_guarded), which pairs
    /// this CAS with a guard that re-queues a span dropped before publication.
    #[must_use]
    pub(crate) fn safe_add_start(&self, start: u64, bias: u64) -> Claim {
        let new_start = start.saturating_add(bias);
        let mut old_state = self.task.inner.state.load(Ordering::Acquire);
        loop {
            let mut range = Task::unpack(old_state);
            if start > range.start {
                // The caller's cursor runs ahead of reality: accepting it would
                // jump over `range.start..start`, silently discarding work.
                break Claim::Exhausted;
            }
            let new_start = new_start.min(range.end);
            if new_start <= range.start {
                break Claim::Exhausted;
            }
            let span = range.start..new_start;
            let last = new_start == range.end;
            range.start = new_start;
            let new_state = Task::pack(range);
            match self.task.inner.state.compare_exchange_weak(
                old_state,
                new_state,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) if last => break Claim::Last(span),
                Ok(_) => break Claim::Span(span),
                Err(x) => old_state = x,
            }
        }
    }
    /// The inner [`Task`] handle, for queue code that compares or borrows it.
    pub(crate) const fn as_task(&self) -> &Task {
        &self.task
    }
    /// Rebinds this worker to `peer`'s progress cursor while keeping its own
    /// lifetime and a task identity of its own.
    ///
    /// Used by speculative sharing in `steal`: this worker's task aliases the
    /// victim's cursor without copying it, yet stays a *separate* registration
    /// that the liveness sweep tracks on its own. The identity is rebuilt around
    /// the peer's cursor, so a [`Task`] handle taken before the share keeps the
    /// old cursor; the queue re-takes [`handle`](ArmedTask::handle) after it.
    pub(crate) fn share_state(&mut self, peer: &Task) {
        self.task = Task::with_alive(peer.inner.state.clone(), self.task.inner.alive.clone());
    }
}

/// Prints what a caller can observe of the owned unit of work: the cursor. The
/// worker is alive for exactly as long as this value, so there is no liveness
/// field to report.
impl fmt::Debug for ArmedTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArmedTask")
            .field("range", &self.task.get())
            .finish_non_exhaustive()
    }
}

/// The identity-bearing inner of `Task`.
///
/// Kept separate from `state` so liveness tracks *worker identity*, not the
/// shared progress cursor. Only the `state` field is shared between speculative
/// twins; each twin still owns its own `TaskInner` allocation and alive flag.
#[derive(Debug)]
struct TaskInner {
    /// Atomic state packing `start` (high 64 bits) and `end` (low 64 bits).
    ///
    /// The only way in is through [`Task`]'s accessors ([`Task::get`]) and the
    /// crate-internal claim, which is what keeps the packed encoding an
    /// implementation detail.
    state: Arc<AtomicU128>,
    /// `true` while the [`ArmedTask`] that owns this identity is alive,
    /// registered or not ([`ArmedTask::new`] builds one before any queue has seen
    /// it); `false` for a [`Task::new`] identity and again once that `ArmedTask`
    /// is dropped.
    alive: Arc<AtomicBool>,
}

/// What one claim got out of the range; produced by
/// [`TaskQueue::claim_guarded`](crate::TaskQueue::claim_guarded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// Claimed this slice; work may still remain after it.
    Span(Range<u64>),
    /// Claimed this slice, which consumed the rest of the range.
    Last(Range<u64>),
    /// Nothing was claimable: the cursor is already at the end, `start` ran ahead
    /// of it, or the call asked for no forward progress (a zero bias, or a `start`
    /// far enough behind the cursor that `start + bias` does not pass it).
    Exhausted,
}

impl Task {
    #[allow(clippy::inline_always)]
    #[inline(always)]
    const fn pack(range: Range<u64>) -> u128 {
        ((range.start as u128) << 64) | (range.end as u128)
    }
    #[allow(clippy::inline_always)]
    #[inline(always)]
    const fn unpack(state: u128) -> Range<u64> {
        #[allow(clippy::cast_possible_truncation)]
        let end = state as u64;
        (state >> 64) as u64..end
    }

    /// # Panics
    /// Panics when `range.start > range.end`
    #[must_use]
    pub fn new(range: Range<u64>) -> Self {
        assert!(range.start <= range.end);
        Self::with_alive(
            Arc::new(AtomicU128::new(Self::pack(range))),
            Arc::new(AtomicBool::new(false)),
        )
    }
    /// Builds an identity around `state` whose alive flag is `alive`.
    ///
    /// The flag is shared with the [`ArmedTask`] that owns this identity, whose
    /// `Drop` clears it, so dropping that value is visible through every handle.
    fn with_alive(state: Arc<AtomicU128>, alive: Arc<AtomicBool>) -> Self {
        Self {
            inner: Arc::new(TaskInner { state, alive }),
        }
    }
    /// Builds a handle whose packed cursor is inverted (`start > end`), a state
    /// the constructors refuse to produce.
    ///
    /// [`split_two`](Task::split_two) and [`take`](Task::take) are the only call
    /// sites with a defensive branch: debug builds assert on the impossible
    /// range, release builds answer `None` without touching the state.
    /// [`safe_add_start`](ArmedTask::safe_add_start) also reads the packed state,
    /// but its `start > range.start` and no-progress checks make it answer
    /// [`Exhausted`](Claim::Exhausted) without touching the state, so it needs no
    /// branch of its own. The tests use this to pin both sides without putting an
    /// `unsafe` write in the production path.
    #[cfg(test)]
    fn new_inverted(start: u64, end: u64) -> Self {
        debug_assert!(start > end, "the test helper needs an inverted range");
        Self::with_alive(
            Arc::new(AtomicU128::new(Self::pack(start..end))),
            Arc::new(AtomicBool::new(false)),
        )
    }
    /// Returns `true` while the worker registered against this identity is alive.
    ///
    /// The flag starts `false` for an unregistered identity (every [`Task::new`]
    /// and every handle of one) and is `true` for every handle of the
    /// [`ArmedTask`] a worker owns; dropping that `ArmedTask` clears it again.
    #[must_use]
    pub(crate) fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }
    /// Returns the current `start..end` range, loaded atomically with `Acquire`
    /// ordering.
    #[must_use]
    pub fn get(&self) -> Range<u64> {
        let state = self.inner.state.load(Ordering::Acquire);
        Self::unpack(state)
    }
    /// Returns the current start of the work range (the high 64 bits of the atomic
    /// state).
    ///
    /// Loads independently of [`end`](Task::end): combining the two
    /// (`task.end() - task.start()`) can observe a torn snapshot under
    /// concurrency. Use `get` or `remain` when a
    /// consistent view of both bounds is required.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn start(&self) -> u64 {
        (self.inner.state.load(Ordering::Acquire) >> 64) as u64
    }
    /// Returns the current end of the work range (the low 64 bits of the atomic
    /// state).
    ///
    /// Loads independently of [`start`](Task::start); see that method for the
    /// torn-snapshot caveat when combining the two.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn end(&self) -> u64 {
        #[allow(clippy::cast_possible_truncation)]
        let end = self.inner.state.load(Ordering::Acquire) as u64;
        end
    }
    /// Returns `end - start` (saturating), i.e. how much work is left.
    #[must_use]
    pub(crate) fn remain(&self) -> u64 {
        let range = self.get();
        range.end.saturating_sub(range.start)
    }
    /// Answers whether a packed range is inverted, the one state the constructors
    /// and the compare-and-swaps never produce.
    ///
    /// `ASSERT` is `cfg!(debug_assertions)` at both production call sites, so a
    /// debug build asserts on the impossible state while a release build refuses
    /// it with `None`. The tests also pass `false`, which runs the release side in
    /// a debug build -- `cargo test` builds no release binary, so otherwise that
    /// branch would never be exercised.
    #[inline]
    fn inverted<const ASSERT: bool>(range: &Range<u64>) -> bool {
        if range.start <= range.end {
            return false;
        }
        if ASSERT {
            debug_assert!(false, "packed range is inverted");
        }
        true
    }
    /// Splits the work range in half, handing `mid..end` back to the caller as a
    /// new task and keeping `start..mid` in `self`.
    ///
    /// The split only proceeds when both halves are at least `min_chunk_size`,
    /// i.e. `remain / 2 >= min_chunk_size`. That test runs *inside* the
    /// compare-and-swap loop against the same atomic snapshot the commit
    /// observes, so a concurrent claimant advancing `start` between the call and
    /// the commit cannot leak a half smaller than `min_chunk_size`. When the
    /// range is too small to split under `min_chunk_size`, returns `None` without
    /// modifying `self`.
    ///
    /// The threshold is `remain / 2 < min` rather than `remain < min * 2`: the
    /// latter doubles `min` and saturates for `min > u64::MAX / 2`, which made
    /// the test vacuous for every `remain` below `u64::MAX` and let a range of
    /// `u64::MAX` split into halves far below `min`.
    ///
    /// `min_chunk_size == 0` is refused with the same `None`: a zero minimum
    /// makes the size test vacuous, and on an empty range `midpoint` collapses to
    /// `start`, so the split would report success while returning the empty
    /// `start..start` and leaving `self` unchanged — a
    /// `while task.split_two(0).is_some() {}` drain loop would never terminate.
    /// The refusal is unconditional for `0` so that "a reported split always
    /// consumed something" stays a property of the whole API; callers that want to
    /// split down to single items pass `1`.
    ///
    /// An inverted packed range (`start > end`) is unreachable: the state is only
    /// written by the constructors and by the compare-and-swaps in this module,
    /// all of which keep `start <= end`. Debug builds assert on it; release
    /// builds answer `None` instead of splitting a range that does not exist.
    pub(crate) fn split_two(&self, min_chunk_size: u64) -> Option<Range<u64>> {
        let mut old_state = self.inner.state.load(Ordering::Acquire);
        loop {
            let range = Self::unpack(old_state);
            if Self::inverted::<{ cfg!(debug_assertions) }>(&range) {
                return None;
            }
            if min_chunk_size == 0 {
                return None;
            }
            if (range.end - range.start) / 2 < min_chunk_size {
                return None;
            }
            let mid = range.start.midpoint(range.end);
            let new_state = Self::pack(range.start..mid);
            match self.inner.state.compare_exchange_weak(
                old_state,
                new_state,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(mid..range.end),
                Err(x) => old_state = x,
            }
        }
    }
    /// Atomically claims and returns the entire remaining range `start..end`,
    /// emptying this task by moving `end` back to `start`.
    ///
    /// Returns `None` when the task is already empty, without modifying it. An
    /// inverted packed range is unreachable — the state is only written by the
    /// constructors and by the compare-and-swaps in this module, all of which
    /// keep `start <= end` — so debug builds assert on it and release builds
    /// answer `None`.
    pub(crate) fn take(&self) -> Option<Range<u64>> {
        let mut old_state = self.inner.state.load(Ordering::Acquire);
        loop {
            let range = Self::unpack(old_state);
            if Self::inverted::<{ cfg!(debug_assertions) }>(&range) {
                return None;
            }
            if range.start == range.end {
                return None;
            }
            let new_state = Self::pack(range.start..range.start);
            match self.inner.state.compare_exchange_weak(
                old_state,
                new_state,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(range),
                Err(x) => old_state = x,
            }
        }
    }
    /// An opaque key for the progress cursor, comparable across handles.
    ///
    /// Two handles yield the same key exactly when
    /// [`same_cursor`](Task::same_cursor) holds, which lets the queue ask "does
    /// any live registration still own this cursor?" with one `BTreeSet` lookup
    /// instead of comparing every pair. The number is a pointer value: it orders
    /// keys and means nothing else, and it must not be stored past the cursors it
    /// was taken from, because a freed address can be reused. A sweep only uses
    /// keys while it holds the handles that own those cursors.
    #[must_use]
    pub(crate) fn cursor_key(&self) -> usize {
        Arc::as_ptr(&self.inner.state) as usize
    }

    /// Returns `true` when both handles drive the same progress cursor.
    ///
    /// Every clone, and every [`ArmedTask::handle`], shares its owner's cursor; a
    /// speculative twin shares a *peer's* cursor while keeping an identity of its
    /// own (see [`same_identity`](Task::same_identity)). The question this answers
    /// is "would one handle observe a claim made through the other", which is what
    /// the queue's reclaim and speculative-sharing rules key off.
    #[must_use]
    pub(crate) fn same_cursor(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner.state, &other.inner.state)
    }
    /// Returns `true` when both handles point at the same worker identity rather
    /// than merely sharing a progress cursor.
    ///
    /// [`same_cursor`](Task::same_cursor) answers the weaker question and treats
    /// a speculative twin as equal to its peer. This is the stricter one a
    /// registration asks: is this the exact handle the queue handed to that
    /// worker? A clone — or an [`ArmedTask::handle`] — shares the identity; a
    /// twin does not.
    #[must_use]
    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}
/// Creates a [`Task`] from a `start..end` range.
///
/// # Panics
/// Panics (via [`Task::new`]) if `range.start > range.end`.
impl From<Range<u64>> for Task {
    fn from(value: Range<u64>) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    extern crate std;
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::vec::Vec;

    #[test]
    fn test_new_task() {
        let task = Task::new(10..20);
        assert_eq!(task.start(), 10);
        assert_eq!(task.end(), 20);
        assert_eq!(task.remain(), 10);
    }

    #[test]
    fn test_remain() {
        let task = Task::new(10..25);
        assert_eq!(task.remain(), 15);
    }

    #[test]
    fn test_split_two() {
        let task = Task::new(1..6); // 1, 2, 3, 4, 5
        let range = task.split_two(1).unwrap();
        assert_eq!(task.start(), 1);
        assert_eq!(task.end(), 3);
        assert_eq!(range.start, 3);
        assert_eq!(range.end, 6);
    }

    #[test]
    fn test_split_empty() {
        let task = Task::new(1..1);
        let range = task.split_two(1);
        assert_eq!(task.start(), 1);
        assert_eq!(task.end(), 1);
        assert_eq!(range, None);
    }

    #[test]
    fn test_split_one() {
        let task = Task::new(1..2);
        let range = task.split_two(1);
        assert_eq!(task.start(), 1);
        assert_eq!(task.end(), 2);
        assert_eq!(range, None);
    }

    #[test]
    fn test_safe_add_start_no_progress() {
        let task = ArmedTask::new(10..20);
        // bias 0 -> start does not advance
        assert_eq!(task.safe_add_start(10, 0), Claim::Exhausted);
        // bias would not exceed current start
        assert_eq!(task.safe_add_start(8, 2), Claim::Exhausted);
    }

    #[test]
    fn test_safe_add_start_claims_span() {
        let task = ArmedTask::new(10..20);
        let claim = task.safe_add_start(10, 5);
        assert_eq!(claim, Claim::Span(10..15));
        assert_eq!(task.get(), 15..20);
    }

    #[test]
    fn test_safe_add_start_capped_at_end() {
        let task = ArmedTask::new(10..12);
        let claim = task.safe_add_start(10, 100);
        assert_eq!(claim, Claim::Last(10..12));
        assert_eq!(task.get(), 12..12);
        // `Last` really consumed the rest: nothing is left to split, take or
        // claim, so no later operation can hand the same range out again.
        assert_eq!(task.as_task().split_two(1), None);
        assert_eq!(task.as_task().take(), None);
        assert_eq!(task.safe_add_start(12, 1), Claim::Exhausted);
    }

    #[test]
    fn test_take_empties() {
        let task = Task::new(5..9);
        assert_eq!(task.take(), Some(5..9));
        assert_eq!(task.take(), None);
        assert_eq!(task.remain(), 0);
    }

    /// The packed range is only written by the constructors and the CAS loops, all
    /// of which keep `start <= end`, so an inverted state is unreachable through
    /// the API. The defensive branch still has to answer `None` in release builds
    /// instead of splitting a range that does not exist; debug builds assert.
    /// This pins the end-to-end behaviour; the release side of the guard also runs
    /// in a debug build through
    /// [`inverted_guard_pins_the_release_side_in_a_debug_build`].
    #[test]
    fn split_two_refuses_an_inverted_packed_range() {
        let task = Task::new_inverted(10, 5);
        if cfg!(debug_assertions) {
            let panicked =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.split_two(1)))
                    .is_err();
            assert!(panicked, "debug builds assert on the impossible range");
        } else {
            assert_eq!(task.split_two(1), None);
            let inverted = core::ops::Range { start: 10, end: 5 };
            assert_eq!(task.get(), inverted, "a refused split changes nothing");
        }
    }

    /// Same release/debug split for `take`: a release build must not claim-and-
    /// invert a range that cannot exist.
    #[test]
    fn take_refuses_an_inverted_packed_range() {
        let task = Task::new_inverted(10, 5);
        if cfg!(debug_assertions) {
            let panicked =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| task.take())).is_err();
            assert!(panicked, "debug builds assert on the impossible range");
        } else {
            assert_eq!(task.take(), None);
            let inverted = core::ops::Range { start: 10, end: 5 };
            assert_eq!(task.get(), inverted, "a refused take changes nothing");
        }
    }

    /// The inverted-range guard has two sides: a debug build asserts, a release
    /// build answers `None`. `cargo test` only ever builds the debug side, so the
    /// guard is a parameterised helper and this test passes `ASSERT = false`
    /// explicitly to run the release side in a debug build. The production call
    /// sites pass `cfg!(debug_assertions)`, which the two tests above exercise
    /// end-to-end.
    #[test]
    fn inverted_guard_pins_the_release_side_in_a_debug_build() {
        let inverted = core::ops::Range { start: 10, end: 5 };
        let valid = 0..10;
        assert!(!Task::inverted::<false>(&valid));
        assert!(!Task::inverted::<true>(&valid));
        assert!(
            Task::inverted::<false>(&inverted),
            "the release side must refuse an inverted range instead of asserting"
        );
        if cfg!(debug_assertions) {
            let panicked = std::panic::catch_unwind(|| Task::inverted::<true>(&inverted)).is_err();
            assert!(panicked, "debug builds assert on the impossible range");
        } else {
            assert!(Task::inverted::<true>(&inverted));
        }
    }

    /// `safe_add_start` reads the packed state without a defensive inverted
    /// branch: its `start > range.start` and no-progress checks answer `Exhausted`
    /// without touching the state for every input.
    #[test]
    fn safe_add_start_refuses_an_inverted_packed_range() {
        let inverted = Task::new_inverted(10, 5);
        let armed = ArmedTask::armed_on(inverted.inner.state.clone());
        let expected = core::ops::Range { start: 10, end: 5 };
        assert_eq!(armed.get(), expected, "the helper really is inverted");
        for (start, bias) in [(0, 1), (10, 1), (11, 1), (0, u64::MAX)] {
            assert_eq!(
                armed.safe_add_start(start, bias),
                Claim::Exhausted,
                "safe_add_start({start}, {bias}) must refuse an inverted range"
            );
            assert_eq!(
                armed.get(),
                expected,
                "a refused claim must not modify the inverted state"
            );
        }
    }

    /// Only the owned value keeps the worker alive: a handle reports the same
    /// alive flag but cannot extend the worker's lifetime, because it does not
    /// own it.
    #[test]
    fn armed_marks_only_the_value_that_carries_the_lifetime() {
        let armed = ArmedTask::new(1..10);
        let observer = armed.handle();
        assert!(armed.as_task().is_alive());
        assert!(observer.is_alive(), "a handle shares the identity's flag");
        drop(armed);
        assert!(
            !observer.is_alive(),
            "dropping the armed value clears the shared flag"
        );
        assert_eq!(observer.get(), 1..10, "the observer keeps the cursor");
    }

    #[test]
    fn test_same_cursor_by_ptr() {
        let a = Task::new(1..10);
        let b = a.clone();
        assert!(a.same_cursor(&b));
        let c = Task::new(1..10);
        assert!(!a.same_cursor(&c));
    }

    #[test]
    fn test_split_two_halves() {
        let task = Task::new(0..100);
        let range = task.split_two(1).unwrap();
        assert_eq!(range, 50..100);
        assert_eq!(task.get(), 0..50);
    }

    #[test]
    fn split_two_respects_min_chunk_size() {
        // `remain == 2 * min - 1` cannot yield two halves each >= min.
        let task = Task::new(0..(2 * 8 - 1)); // remain = 15, min = 8
        assert_eq!(task.split_two(8), None);
        assert_eq!(task.get(), 0..15); // unchanged on refusal

        // `remain == 2 * min` splits into exactly two `min`-sized halves.
        let task = Task::new(0..16);
        let range = task.split_two(8).unwrap();
        assert_eq!(range, 8..16);
        assert_eq!(task.get(), 0..8);

        // A chunk smaller than `min` is never handed out.
        let task = Task::new(0..10);
        assert_eq!(task.split_two(8), None);
    }

    /// A zero `min_chunk_size` is refused instead of "succeeding" with an empty
    /// half. Before the guard, the `remain < min * 2` threshold was vacuous
    /// (`min * 2 == 0`), so an empty range returned `Some(start..start)` while
    /// leaving `self` unchanged -- and `while task.split_two(0).is_some() {}`
    /// spun forever. The queue hid this behind its own `.max(1)`; the public API
    /// must terminate on its own.
    #[test]
    fn split_two_refuses_a_zero_min_chunk_size() {
        // The sharp case: an empty range, where `midpoint` collapses to `start`.
        let task = Task::new(5..5);
        assert_eq!(task.split_two(0), None);
        assert_eq!(
            task.get(),
            5..5,
            "a refused split leaves the task untouched"
        );

        // A non-empty range is refused too, so the outcome never depends on
        // whether the range happens to be empty.
        let task = Task::new(0..100);
        assert_eq!(task.split_two(0), None);
        assert_eq!(task.get(), 0..100);

        let task = Task::new(0..1);
        assert_eq!(task.split_two(0), None);

        // Termination itself is the contract: this loop must end immediately.
        let task = Task::new(7..7);
        let mut rounds = 0u32;
        while task.split_two(0).is_some() {
            rounds += 1;
            assert!(rounds < 4, "split_two(0) kept reporting a successful split");
        }
    }

    #[test]
    fn safe_add_start_survives_contention() {
        // Contention forces the CAS in `safe_add_start` to fail and retry. Each
        // thread owns its own `ArmedTask` -- the only thing that may claim --
        // while all of them share the same progress cursor through
        // `share_state`, exactly like speculative twins.
        let cursor = Task::new(0..2_000);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let mut t = ArmedTask::new(0..0);
            t.share_state(&cursor);
            handles.push(thread::spawn(move || {
                let mut spans = Vec::new();
                loop {
                    let s = t.get().start;
                    if s >= 2_000 {
                        break;
                    }
                    match t.safe_add_start(s, 1) {
                        Claim::Span(span) | Claim::Last(span) => spans.push(span),
                        // Lost the race; read the cursor again and retry.
                        Claim::Exhausted => {}
                    }
                }
                spans
            }));
        }
        let mut spans: Vec<_> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        spans.sort_unstable_by_key(|span| span.start);
        // Reaching 2000 proves nothing on its own: an implementation that skips a
        // unit or claims one twice still ends there. The returned spans must tile
        // `0..2000` with no gap and no overlap.
        let mut next = 0;
        for span in spans {
            assert_eq!(span.start, next, "a span was skipped or claimed twice");
            assert!(
                span.end > span.start,
                "an empty span was reported as claimed"
            );
            next = span.end;
        }
        assert_eq!(next, 2_000, "the claims must cover the whole range");
        assert_eq!(cursor.get(), 2_000..2_000);
        assert_eq!(cursor.remain(), 0);
    }

    #[test]
    fn split_two_survives_contention() {
        // Contention exercises `split_two`'s CAS-failure branch. A minimum of 2
        // puts the refusal boundary where it matters: the loop stops with a
        // 2-or-3-wide remainder, so the final `split_two` is refused *because a
        // half would fall below the minimum*, not merely because the range is
        // empty.
        let task = Arc::new(Task::new(0..2_000));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let t = task.clone();
            handles.push(thread::spawn(move || while t.split_two(2).is_some() {}));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Repeated halving of 2000: 1000, 500, 250, 125, 62, 31, 15, 7, 3, and
        // then `3 / 2 < 2` refuses. The refused piece is exactly 3 wide.
        assert_eq!(task.remain(), 3);
        assert_eq!(task.split_two(2), None);
    }

    #[test]
    fn take_survives_contention() {
        // Contention exercises `take`'s CAS-failure branch.
        let task = Arc::new(Task::new(0..2_000));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let t = task.clone();
            handles.push(thread::spawn(move || while t.take().is_some() {}));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(task.remain(), 0);
    }

    /// `safe_add_start`, `split_two` and `take` all compare-and-swap the same
    /// packed cursor. The per-operation contention tests above never mix them,
    /// so a retry branch that reused a stale snapshot after another operation
    /// committed would go unnoticed. Three threads race all three operations on
    /// one cursor; a handshake guarantees each operation succeeds at least once
    /// (the splitter contributes the high half, the claimer one unit, the taker
    /// the remainder) before all of them drain; whatever they return must be
    /// pairwise disjoint and together tile the original range.
    #[test]
    fn mixed_cursor_operations_partition_the_range() {
        use std::sync::mpsc;

        const END: u64 = 10_000;
        let cursor = Task::new(0..END);
        let mut claim_armed = ArmedTask::new(0..0);
        claim_armed.share_state(&cursor);

        // Handshake channels: splitter -> taker, claimer -> taker, taker ->
        // claimer. Each sender is dropped if its thread exits early (or panics),
        // so `recv` fails instead of deadlocking.
        let (split_done_tx, split_done_rx) = mpsc::channel();
        let (claim_done_tx, claim_done_rx) = mpsc::channel();
        let (take_done_tx, take_done_rx) = mpsc::channel();

        let claimer = thread::spawn(move || {
            let mut spans = Vec::new();
            // Claim once and report it, then hold off until the taker has run:
            // an un-gated claimer could drain the cursor before `take` executes.
            loop {
                let range = claim_armed.get();
                if range.start >= range.end {
                    break;
                }
                if let Claim::Span(span) | Claim::Last(span) =
                    claim_armed.safe_add_start(range.start, 1)
                {
                    spans.push(span);
                    break;
                }
            }
            let _ = claim_done_tx.send(());
            let _ = take_done_rx.recv();
            loop {
                let range = claim_armed.get();
                if range.start >= range.end {
                    break;
                }
                match claim_armed.safe_add_start(range.start, 1) {
                    Claim::Span(span) | Claim::Last(span) => spans.push(span),
                    Claim::Exhausted => {}
                }
            }
            spans
        });

        let split_task = cursor.clone();
        let splitter = thread::spawn(move || {
            let mut spans = Vec::new();
            // Splitting never empties the cursor (with min 2 it leaves 2 or 3
            // units), so the first split is guaranteed and the taker still finds
            // work afterwards. Report the first split immediately so the taker
            // cannot be starved by a splitter that runs ahead.
            if let Some(high) = split_task.split_two(2) {
                spans.push(high);
            }
            let _ = split_done_tx.send(());
            while let Some(high) = split_task.split_two(2) {
                spans.push(high);
            }
            spans
        });

        let take_task = cursor.clone();
        let taker = thread::spawn(move || {
            let _ = claim_done_rx.recv();
            let _ = split_done_rx.recv();
            let spans: Vec<_> = take_task.take().into_iter().collect();
            let _ = take_done_tx.send(());
            spans
        });

        let claimer_spans = claimer.join().unwrap();
        let splitter_spans = splitter.join().unwrap();
        let taker_spans = taker.join().unwrap();
        assert!(
            !claimer_spans.is_empty(),
            "the claimer must claim at least one unit"
        );
        assert!(
            splitter_spans.contains(&(END / 2..END)),
            "the splitter must contribute a high half: {splitter_spans:?}"
        );
        assert_eq!(
            taker_spans.len(),
            1,
            "the taker must take the remaining range: {taker_spans:?}"
        );

        let mut spans: Vec<_> = claimer_spans
            .into_iter()
            .chain(splitter_spans)
            .chain(taker_spans)
            .collect();
        spans.sort_unstable_by_key(|span| span.start);
        let mut next = 0;
        for span in spans {
            assert_eq!(
                span.start, next,
                "a span was skipped or returned twice: next expected {next}, got {span:?}"
            );
            assert!(
                span.end > span.start,
                "an empty span was reported as claimed"
            );
            next = span.end;
        }
        assert_eq!(next, END, "the mixed operations must cover 0..{END}");
        let rest = cursor.get();
        assert_eq!(
            rest.start, rest.end,
            "the cursor must be empty after every span was handed out"
        );
    }

    /// `Task::new` panics on an inverted range.
    #[test]
    #[should_panic(expected = "assertion failed")]
    fn new_panics_when_start_gt_end() {
        // Inline `10..5` would trip `clippy::reversed_empty_ranges`.
        let _ = Task::new(core::ops::Range { start: 10, end: 5 });
    }

    /// `From` inherits `new`'s panic contract; `TaskQueue::new` funnels user
    /// ranges through it.
    #[test]
    #[should_panic(expected = "assertion failed")]
    fn from_range_panics_when_start_gt_end() {
        let _ = Task::from(core::ops::Range { start: 10, end: 5 });
    }

    /// The `From<Range<u64>>` happy path.
    #[test]
    fn from_range_builds_equivalent_task() {
        let t = Task::from(3..9);
        assert_eq!(t.get(), 3..9);
        let t2: Task = (0..0).into();
        assert_eq!(t2.get(), 0..0);
        assert_eq!(t2.remain(), 0);
    }

    /// Packing round-trips at the `u64` bounds, where a sloppy shift or truncate
    /// would corrupt the range.
    #[test]
    fn pack_unpack_round_trips_at_u64_bounds() {
        for range in [
            0..0,
            0..u64::MAX,
            u64::MAX..u64::MAX,
            (u64::MAX - 1)..u64::MAX,
        ] {
            let t = Task::new(range.clone());
            assert_eq!(t.get(), range, "round-trip lost bits");
            assert_eq!(t.start(), range.start);
            assert_eq!(t.end(), range.end);
        }
        assert_eq!(Task::new(0..u64::MAX).remain(), u64::MAX);
    }

    /// An overflowing bias saturates to `u64::MAX` and is clamped by `min(end)`,
    /// so it claims the whole remaining range.
    #[test]
    fn safe_add_start_saturates_on_u64_overflow() {
        let task = ArmedTask::new(0..u64::MAX);
        let claim = task.safe_add_start(0, u64::MAX);
        assert_eq!(claim, Claim::Last(0..u64::MAX));
        assert_eq!(task.get(), u64::MAX..u64::MAX);

        // Saturation at a non-zero cursor still clamps at `end`, never beyond.
        let task = ArmedTask::new((u64::MAX - 5)..u64::MAX);
        let claim = task.safe_add_start(u64::MAX - 5, u64::MAX);
        assert_eq!(claim, Claim::Last((u64::MAX - 5)..u64::MAX));
        assert_eq!(task.get(), u64::MAX..u64::MAX);
    }

    /// A `start` ahead of the real cursor is rejected and leaves the task
    /// untouched, so no work is silently skipped.
    #[test]
    fn safe_add_start_rejects_caller_start_ahead_of_cursor() {
        let task = ArmedTask::new(0..100);
        // Caller asks to advance 1 step "from 50", but the cursor is at 0.
        assert_eq!(task.safe_add_start(50, 1), Claim::Exhausted);
        assert_eq!(task.get(), 0..100, "a rejected call must not mutate state");
        // Even a start beyond `end` is refused rather than clamped by `min`.
        assert_eq!(task.safe_add_start(500, 1), Claim::Exhausted);
        assert_eq!(task.get(), 0..100);
        // One step ahead is still ahead.
        assert_eq!(task.safe_add_start(0, 10), Claim::Span(0..10)); // cursor -> 10
        assert_eq!(task.safe_add_start(11, 1), Claim::Exhausted);
        assert_eq!(task.get(), 10..100);
        // ...while the exact cursor keeps working.
        assert_eq!(task.safe_add_start(10, 1), Claim::Span(10..11));
    }

    /// The mirror case, which *is* the intended usage: a caller whose `start`
    /// is stale still succeeds if `start + bias` overtakes the real cursor, but
    /// the returned span begins at the real cursor and is therefore shorter
    /// than `bias`. Callers must use the returned span, never assume
    /// `start..start + bias`.
    #[test]
    fn safe_add_start_span_shrinks_when_caller_start_is_stale() {
        let task = ArmedTask::new(0..100);
        assert_eq!(task.safe_add_start(0, 5), Claim::Span(0..5)); // cursor -> 5
        let claim = task.safe_add_start(3, 5); // stale 3, target 8
        assert_eq!(
            claim,
            Claim::Span(5..8),
            "span must start at the real cursor, not the stale one"
        );
        assert_eq!(task.get(), 8..100);
    }

    /// `is_alive` follows the worker's own lifetime, independent of how many
    /// twins share the cursor.
    #[test]
    fn is_alive_tracks_the_worker_not_the_cursor() {
        let armed = ArmedTask::new(0..10);
        let observer = armed.handle();
        assert!(observer.is_alive());

        // A speculative twin owns its own lifetime, so the victim's death does
        // not flip the twin's flag.
        let victim = ArmedTask::new(0..10);
        let mut twin = ArmedTask::new(0..0);
        twin.share_state(victim.as_task());
        let twin_observer = twin.handle();
        drop(victim);
        assert!(
            twin_observer.is_alive(),
            "the twin owns a separate lifetime and identity"
        );

        drop(armed);
        assert!(
            !observer.is_alive(),
            "dropping the armed value marks its worker dead"
        );
    }

    /// `mid = start + (end - start) / 2` must not overflow at the top of the
    /// u64 range, where the naive `(start + end) / 2` would wrap.
    #[test]
    fn split_two_handles_u64_extremes_without_overflow() {
        let task = Task::new(0..u64::MAX);
        let hi = task.split_two(1).unwrap();
        assert_eq!(hi, (u64::MAX / 2)..u64::MAX);
        assert_eq!(task.get(), 0..(u64::MAX / 2));

        let task = Task::new((u64::MAX - 3)..u64::MAX);
        let hi = task.split_two(1).unwrap();
        assert_eq!(hi, (u64::MAX - 2)..u64::MAX);
        assert_eq!(task.get(), (u64::MAX - 3)..(u64::MAX - 2));
    }

    /// A `min_chunk_size` above half of `u64::MAX` must still be honoured.
    ///
    /// The old `remain < min * 2` threshold saturated at `u64::MAX`, making the
    /// test vacuous: a `u64::MAX` range split into halves far below `min`.
    #[test]
    fn split_two_honours_a_min_chunk_size_above_half_the_range() {
        let big_min = u64::MAX / 2 + 1;
        let task = Task::new(0..u64::MAX);
        assert_eq!(task.split_two(big_min), None);
        assert_eq!(task.get(), 0..u64::MAX, "a refused split changes nothing");

        // Exactly half is the boundary: both halves are at least `min`.
        let task = Task::new(0..u64::MAX);
        let hi = task.split_two(u64::MAX / 2).unwrap();
        assert_eq!(hi.start, u64::MAX / 2);
        assert!(hi.end - hi.start >= u64::MAX / 2);
        assert!(task.remain() >= u64::MAX / 2);
    }

    /// `ArmedTask::new` builds the cursor and the worker's lifetime in one step:
    /// same range, marked alive, and a drop that clears it.
    #[test]
    fn armed_task_new_builds_the_cursor_and_marks_the_worker_alive() {
        let armed = ArmedTask::new(3..9);
        assert_eq!(armed.get(), 3..9);
        assert!(armed.as_task().is_alive());

        let observer = armed.handle();
        assert!(observer.is_alive());
        drop(armed);
        assert!(
            !observer.is_alive(),
            "dropping the armed value marks the worker dead"
        );
        assert_eq!(observer.get(), 3..9, "the cursor survives the drop");
    }

    /// `ArmedTask::new` inherits `Task::new`'s panic contract.
    #[test]
    #[should_panic(expected = "assertion failed")]
    fn armed_task_new_panics_on_an_inverted_range() {
        let _ = ArmedTask::new(core::ops::Range { start: 10, end: 5 });
    }

    /// `Debug` shows the observable cursor and liveness instead of the packed
    /// `AtomicU128` state.
    #[test]
    fn debug_shows_the_range_not_the_packed_state() {
        use std::format;
        let armed = ArmedTask::new(3..9);
        let handle = armed.handle();
        let text = format!("{armed:?}");
        assert!(text.contains("ArmedTask"), "type missing from {text}");
        assert!(text.contains("3..9"), "range missing from {text}");
        assert!(
            !text.contains("AtomicU128") && !text.contains("state"),
            "the packed state leaked into Debug: {text}"
        );
        let text = format!("{handle:?}");
        assert!(text.contains("alive: true"), "liveness missing from {text}");
        drop(armed);
        assert!(
            format!("{handle:?}").contains("alive: false"),
            "a handle after the armed value is dropped must report the worker dead"
        );
    }
}
