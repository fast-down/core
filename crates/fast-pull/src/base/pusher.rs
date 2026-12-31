//! The [`Pusher`](crate::Pusher) trait: an abstraction over a chunked data sink.

use crate::ProgressEntry;
use bytes::Bytes;

/// A callback invoked whenever bytes reach the destination (disk / memory).
///
/// It reports what was written, not what was accepted: a whole chunk for
/// `MemPusher` and the memory-mapped `MmapFilePusher`, but one call per
/// underlying `write` for `StdFilePusher` (both file pushers are behind the
/// `file` feature). One [`Pusher::push`] may therefore fire it zero, one or
/// several times — before `push` returns, and even when `push` then returns
/// `Err` with the unwritten remainder, because the prefix it reported is really
/// on disk. Consumers that need one report per chunk must merge the ranges
/// themselves rather than assume a single call.
///
/// Leaf sinks store this and call it directly from their writes; wrappers must
/// forward it to the inner sink. The alias exists so the `Box<dyn Fn...>`
/// parameter does not trip `clippy::type_complexity`.
///
/// # Lifetime
///
/// The callback holds a sender for the session's event channel. A sink must
/// drop it when the sink is dropped and must not call it after `push`/`flush`
/// returns: a copy that outlives the session keeps the channel open, so the
/// caller's drain loop never sees the disconnect.
pub type ProgressListener = Box<dyn FnMut(ProgressEntry) + Send + 'static>;

/// Extension trait for push/flush errors, telling a permanent failure from a
/// possibly transient one.
///
/// [`PullerError`](crate::PullerError) is the source-side counterpart. Their
/// defaults deliberately differ: a puller that guesses "permanent" only wastes
/// one attempt (the stream is abandoned and the range is requested again),
/// while a pusher that guesses "permanent" cancels the whole download. This
/// trait therefore defaults to `false` (retry, and let
/// `max_unproductive_pushes`/`stall_timeout` decide), and `PullerError` defaults
/// to `true` (abandon the attempt).
pub trait PushError: std::error::Error + Send + Sync + Unpin + 'static {
    /// Whether repeating the same `push` or `flush` must fail the same way.
    ///
    /// The engine calls this for every push and flush error. Returning `true`
    /// means "the same call would fail with the same error again" — an offset or
    /// length the sink can never accept, a handle that is already dead, a
    /// read-only target. The engine then reports the error once, cancels the
    /// session, skips the final flush and leaves the download aborted; it does
    /// not retry and does not spend the
    /// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes)
    /// budget on it. Returning `false` (the default) means the error may be
    /// transient: a push is retried after
    /// [`retry_gap`](crate::multi::DownloadOptions::retry_gap) and bounded by
    /// the zero-progress bound; a flush is retried after the same gap and
    /// bounded by the zero-progress bound and the stall window. A flush error
    /// classified as permanent is not retried at all — the failed flush is
    /// simply not repeated.
    ///
    /// Implementations classify by the error value itself (its kind, or its own
    /// state), not by external sink state: the trait is on the error, so the
    /// same value answers the same way wherever it surfaces. A custom
    /// [`Pusher::Error`](Pusher::Error) must implement this trait; the default
    /// treats every error as possibly transient.
    fn is_irrecoverable(&self) -> bool {
        false
    }
}

impl PushError for std::io::Error {
    fn is_irrecoverable(&self) -> bool {
        // Only kinds that map reliably to "the same call fails again":
        //
        // * `InvalidInput` — an offset/length contract violation (a range the
        //   file cannot address, a payload whose length disagrees with it).
        // * `Unsupported` — this sink/target cannot perform this write at all.
        // * `ReadOnlyFilesystem` — the target cannot be written while it stays
        //   mounted read-only.
        // * `BrokenPipe` / `NotConnected` — the sink's connection is gone and
        //   retrying the same call cannot re-establish it.
        //
        // Deliberately *not* permanent: `StorageFull` and `PermissionDenied`
        // (external state may change), `TimedOut`/`Interrupted` (transient by
        // definition), `OutOfMemory` (memory pressure may pass; a persistent
        // allocation failure is ended by the zero-progress bound), and the
        // platform errors that land in `Uncategorized`/`Other` (`EBADF`, `EIO`):
        // those cannot be classified reliably, so they are not guessed.
        // Classification is best-effort; termination is guaranteed by the
        // zero-progress bound (`max_unproductive_pushes`), not by this method.
        matches!(
            self.kind(),
            std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::Unsupported
                | std::io::ErrorKind::ReadOnlyFilesystem
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::NotConnected
        )
    }
}

#[allow(clippy::uninhabited_references)]
impl PushError for std::convert::Infallible {
    fn is_irrecoverable(&self) -> bool {
        match *self {}
    }
}

impl PushError for Box<dyn AnyError> {
    fn is_irrecoverable(&self) -> bool {
        // The erased value kept its original classification through its own
        // `PushError` impl; dyn dispatch reaches it.
        (**self).is_irrecoverable()
    }
}

/// Abstraction over a data sink that receives pushed byte chunks.
///
/// The pusher writes data to its destination and can optionally flush.
///
/// # It must not block indefinitely
///
/// [`push`](Pusher::push) and [`flush`](Pusher::flush) run synchronously on the
/// session's single write thread and cannot be interrupted: [`abort`] stops the
/// workers and the retry wait, but not a call already inside the sink. A sink
/// that never returns keeps the event channel open — the driver owns one of its
/// senders — so draining the result hangs, and neither `stall_timeout` nor
/// `abort` has any effect. Every call must therefore return in bounded time. On
/// a wedged network filesystem that may be impossible; no engine can preempt it,
/// so only the sink's own timeout can.
///
/// [`abort`]: crate::DownloadResult::abort
pub trait Pusher: Send + 'static {
    /// Error produced while pushing.
    ///
    /// A custom error type must implement [`PushError`]; the default treats it
    /// as possibly transient.
    type Error: PushError;
    /// Write `content` covering the given `range` to the destination.
    ///
    /// Returning `Ok(())` means the sink took responsibility for `content`; a
    /// buffering decorator may still hold it in memory until its next `flush`,
    /// provided it guarantees that flush writes it. On failure returns
    /// `Err((error, bytes))` where `bytes` is the part of `content` the caller
    /// still owns: either the bytes to retry, or empty when the decorator kept
    /// them internally for a later flush. A decorator that returns empty must
    /// therefore never drop them silently.
    ///
    /// # Length contract
    ///
    /// **`content.len()` must equal `range.end - range.start`.** Everything below
    /// assumes it: the range is the only record of where the chunk belongs, so a
    /// shorter or longer `content` silently shifts every following byte (or makes
    /// a sink that indexes by the range panic). The engine does not verify this
    /// before calling `push` (it trusts the range it built); the cache
    /// decorators reject a mismatch, a reversed range, or a range whose end
    /// overflows `u64` by panicking in every build, before touching their cache
    /// or calling the inner pusher, so release builds cannot corrupt offsets.
    /// A sink that can afford to should reject the mismatch with an error
    /// instead (as [`MemPusher`](crate::MemPusher) does) rather than writing a
    /// truncated or over-long chunk.
    ///
    /// # What a partial result promises
    ///
    /// The engine derives the written bytes itself (`content.len() - bytes.len()`)
    /// but never trusts a remainder that is longer than, or not a suffix of, the
    /// chunk: it counts such an attempt as zero progress unless the sink's
    /// listener reports a write during that attempt (see below). On failure it
    /// adds the derived prefix to `range.start` and pushes the returned `bytes`
    /// again at the shifted offset, so an implementation must satisfy all of:
    ///
    /// 1. `bytes` is a contiguous **suffix** of `content`; the leading
    ///    `content.len() - bytes.len()` bytes are taken as written.
    /// 2. The destination really holds that prefix at `range.start` before the
    ///    call returns, because the retry resumes at `range.start + written` and
    ///    the engine will never write that prefix again.
    /// 3. An **empty** `bytes` means "the whole chunk was accepted". For a
    ///    decorator that is the promise that its next `flush` writes the data it
    ///    kept; the engine records the range as written and moves on.
    ///
    /// The engine checks the length and suffix parts of requirement 1: a
    /// `bytes` longer than `content`, or one that is not its suffix, is not used
    /// as the next payload. The original chunk is retried at the unchanged
    /// offset and counts as **zero progress**, so a sink that keeps violating
    /// the contract is bounded by
    /// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes)
    /// (when nonzero) or by
    /// [`stall_timeout`](crate::multi::DownloadOptions::stall_timeout); with
    /// both zero it is retried forever. The exception is an attempt that also
    /// fires the progress listener: that report still counts as progress and
    /// resets the zero-progress count (the built-in sinks and decorators never
    /// produce an invalid remainder). Breaking requirement 2 shows up as
    /// missing or duplicated bytes in the destination, not as an error.
    ///
    /// # What the engine does with a failure
    ///
    /// Every error is reported as [`Event::PushError`](crate::Event::PushError)
    /// and then handled according to
    /// [`PushError::is_irrecoverable`](PushError::is_irrecoverable): an error
    /// classified as permanent ends the session at once — no retry, no flush,
    /// the buffered bytes are discarded and the download is reported as aborted.
    /// Any other error is retried after
    /// [`retry_gap`](crate::multi::DownloadOptions::retry_gap), and the engine
    /// separately bounds a run of zero-progress attempts: a sink that rejects
    /// pushes in a row without persisting any byte is given up on after the
    /// session's configured bound —
    /// [`max_unproductive_pushes`](crate::single::DownloadOptions::max_unproductive_pushes)
    /// for the sequential engine,
    /// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes)
    /// for the concurrent one (neither `DownloadOptions` type has a `Default`,
    /// so they have no default of their own). Giving up cancels the
    /// session and skips the flush, so the download is reported as aborted rather
    /// than retried forever. A sink that keeps persisting a prefix and then
    /// failing does not hit that bound: the written prefix counts as progress
    /// (and a leaf sink reports it through the listener), so it is treated as a
    /// slow sink rather than a dead one. The same holds for a cache decorator
    /// that persists a prefix of a *different* cached chunk while evicting: its
    /// listener report resets the count even though the chunk handed to `push`
    /// comes back untouched. The reported range is the one handed to the sink
    /// for that attempt — already shifted past the bytes an earlier attempt
    /// wrote — so a chunk can produce several `Pushing` / `PushError` events, and
    /// with a cache decorator the range that actually failed may lie elsewhere.
    ///
    /// Requirement 3 is the sharp edge: an empty remainder is *reported as an
    /// error* first and then counted as written, so that range's `PushProgress`
    /// arrives later, when the decorator flushes it (possibly merged with
    /// neighbouring ranges). A decorator that dropped the data would turn the
    /// failure into silent corruption. The engine treats the chunk as done and
    /// moves on to the next one; it does not push the accepted chunk again.
    /// This is skipped when [`PushError::is_irrecoverable`](PushError::is_irrecoverable)
    /// returns `true`: the session is cancelled and the accepted chunk is
    /// discarded with the rest of the buffer, exactly like every other
    /// permanent error.
    #[allow(clippy::missing_errors_doc)]
    fn push(&mut self, range: &ProgressEntry, content: Bytes) -> Result<(), (Self::Error, Bytes)>;
    /// Flush any buffered data to the destination.
    ///
    /// The default implementation is a no-op. File-backed pushers use this to
    /// issue `fsync` / `flush` on the underlying file.
    ///
    /// # What a failed flush promises
    ///
    /// The engine retries a failed flush after its
    /// [`retry_gap`](crate::multi::DownloadOptions::retry_gap), never closer than
    /// 1 ms, until it succeeds, the session is cancelled, the zero-progress bound
    /// is exceeded, or the stall window expires. The window starts at the first
    /// failure after the last beat (not at the last progress itself), and every
    /// beat restarts it; an attempt that is already running is waited out and
    /// only its result is judged. A flush error for which
    /// [`PushError::is_irrecoverable`](PushError::is_irrecoverable) returns
    /// `true` is not retried at all: the session is cancelled with the error
    /// reported once.
    ///
    /// When the stall window is disabled, a flush that keeps failing without a
    /// **progress-listener report** (a write the engine cannot see) is still
    /// bounded by
    /// [`max_unproductive_pushes`](crate::multi::DownloadOptions::max_unproductive_pushes):
    /// after that many consecutive failures, the next failure (attempt N+1)
    /// cancels the session (with the same "no flush, aborted" ending as the push
    /// bound). Only with both bounds
    /// disabled (`stall_timeout == 0` and `max_unproductive_pushes == 0`) does a
    /// failing flush retry until the caller aborts. A sink that persists bytes
    /// during a flush should therefore report them through the listener it was
    /// given; a flush that writes without reporting is indistinguishable from
    /// one that wrote nothing.
    ///
    /// A permanent flush error ends the run on the attempt that reported it,
    /// without reporting `Stalled` even if the stall window has already elapsed.
    ///
    /// The classification is best-effort: platform errors that cannot be mapped
    /// reliably (for example `EBADF` or `EIO` on a removed device) are left as
    /// transient, and the zero-progress bound is what guarantees termination.
    /// `Err` carries no remainder, so everything not written must stay buffered
    /// for the next call, and a later `Ok` must mean that everything left the
    /// pusher; a partial flush that forgot its tail would lose it silently.
    /// Returning `Ok` when nothing is buffered is always fine.
    #[allow(clippy::missing_errors_doc)]
    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    /// Install a callback that fires whenever bytes reach the destination.
    ///
    /// This is the per-write report described on [`ProgressListener`], not a
    /// per-chunk or per-`push` notification: it may fire several times while one
    /// chunk is written, and before a `push` that later returns `Err`. The
    /// default implementation is a no-op. Leaf sinks override this to store the
    /// callback; every wrapper **must** override this to forward it to its inner
    /// pusher, otherwise progress events are silently dropped.
    ///
    /// A sink must drop the callback when the sink is dropped and must not call
    /// it after `push`/`flush` returns; see [`ProgressListener`].
    #[allow(clippy::needless_pass_by_value)]
    #[allow(unused_variables)]
    fn set_listener(&mut self, cb: ProgressListener) {}
}

/// Trait for type-erased error types.
///
/// Carries [`PushError`] along, so boxing a pusher keeps the permanent-failure
/// classification: [`Box<dyn AnyError>`] forwards
/// [`is_irrecoverable`](PushError::is_irrecoverable) to the stored value.
pub trait AnyError: std::error::Error + Send + Sync + Unpin + 'static + PushError {}
impl<T: PushError> AnyError for T {}

impl std::error::Error for Box<dyn AnyError> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // Without this the erased box reports no cause at all, hiding the chain
        // (`io::Error` -> ...) that `BoxPusher::new` just wrapped.
        (**self).source()
    }
}

/// A type-erased pusher that boxes both the pusher and its error type.
///
/// Useful for FFI boundaries or heterogeneous collections of pushers.
#[allow(missing_debug_implementations)]
pub struct BoxPusher {
    /// The boxed, type-erased inner pusher.
    pub pusher: Box<dyn Pusher<Error = Box<dyn AnyError>>>,
}
impl Pusher for BoxPusher {
    type Error = Box<dyn AnyError>;
    fn set_listener(&mut self, cb: ProgressListener) {
        self.pusher.set_listener(cb);
    }
    fn push(&mut self, range: &ProgressEntry, content: Bytes) -> Result<(), (Self::Error, Bytes)> {
        self.pusher.push(range, content)
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.pusher.flush()
    }
}

struct PusherAdapter<P: Pusher> {
    inner: P,
}
impl<P: Pusher> Pusher for PusherAdapter<P> {
    type Error = Box<dyn AnyError>;
    fn set_listener(&mut self, cb: ProgressListener) {
        self.inner.set_listener(cb);
    }
    fn push(&mut self, range: &ProgressEntry, content: Bytes) -> Result<(), (Self::Error, Bytes)> {
        self.inner
            .push(range, content)
            .map_err(|(e, b)| (BoxPusher::upcast(e), b))
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush().map_err(|e| BoxPusher::upcast(e))
    }
}

impl BoxPusher {
    /// Box a concrete [`Pusher`], erasing its error type.
    ///
    /// If `pusher` already has `Error = Box<dyn AnyError>` (for example another
    /// [`BoxPusher`]), this adds a second box around the error; use
    /// [`from_boxed`](Self::from_boxed) instead when composing such pushers.
    pub fn new<P: Pusher>(pusher: P) -> Self {
        Self {
            pusher: Box::new(PusherAdapter { inner: pusher }),
        }
    }

    /// Box a pusher whose error type is already erased, without adding a second
    /// `Box<dyn AnyError>` layer.
    ///
    /// Use this instead of [`new`](Self::new) when `pusher` is itself a
    /// [`BoxPusher`] (or any pusher with `Error = Box<dyn AnyError>`). The
    /// single-layer form keeps the concrete error reachable by one box unwrap
    /// when downcasting; `new` still works when a caller unwraps nested
    /// `Box<dyn AnyError>` layers, but it costs an extra allocation and an
    /// extra level to walk.
    #[must_use]
    pub fn from_boxed(pusher: Box<dyn Pusher<Error = Box<dyn AnyError>>>) -> Self {
        Self { pusher }
    }

    /// Box an error into the type-erased `AnyError` form used by [`BoxPusher`].
    pub fn upcast<E: AnyError>(e: E) -> Box<dyn AnyError> {
        Box::new(e)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// A `Pusher` that does not override the default `set_listener` / `flush`.
    struct DummyPusher;
    impl Pusher for DummyPusher {
        type Error = std::io::Error;
        fn push(
            &mut self,
            _range: &ProgressEntry,
            _content: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            Ok(())
        }
    }

    #[test]
    fn io_error_is_classified_by_kind() {
        // The single classification shared by every sink that uses `io::Error`.
        // Only kinds that map reliably to "the same call fails again" are
        // permanent; `OutOfMemory` and the platform errors that land in
        // `Uncategorized`/`Other` (EBADF, EIO) are left to the zero-progress
        // bound.
        let permanent = [
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::Unsupported,
            std::io::ErrorKind::ReadOnlyFilesystem,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::NotConnected,
        ];
        for kind in permanent {
            assert!(
                std::io::Error::new(kind, "permanent").is_irrecoverable(),
                "{kind:?} must be classified as irrecoverable"
            );
        }
        let transient = [
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::OutOfMemory,
            std::io::ErrorKind::Other,
        ];
        for kind in transient {
            assert!(
                !std::io::Error::new(kind, "transient").is_irrecoverable(),
                "{kind:?} must stay recoverable"
            );
        }
    }

    #[test]
    fn default_set_listener_is_noop() {
        // Exercises the default `Pusher::set_listener` body and the
        // default-`flush` `DummyPusher::push` path.
        let mut p = DummyPusher;
        p.set_listener(Box::new(|_| {}));
        p.push(&(0..0), Bytes::new()).unwrap();
    }

    #[test]
    fn upcast_boxes_any_error() {
        // Exercises `BoxPusher::upcast`.
        let boxed: Box<dyn AnyError> = BoxPusher::upcast(std::io::Error::other("boom"));
        let _ = boxed;
    }

    #[test]
    fn boxed_any_error_forwards_its_source_chain() {
        // A type-erased error must still expose its cause; an empty `Error` impl
        // reported `source() == None` and hid the chain.
        use std::error::Error as _;
        #[derive(Debug)]
        struct Inner;
        impl std::fmt::Display for Inner {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("inner")
            }
        }
        impl std::error::Error for Inner {}
        #[derive(Debug)]
        struct Outer(Inner);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("outer")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        impl PushError for Outer {}
        let boxed: Box<dyn AnyError> = BoxPusher::upcast(Outer(Inner));
        let source = boxed.source().expect("the cause must survive erasure");
        assert_eq!(source.to_string(), "inner");
    }

    /// Records every push and listener install; can be told to fail the next
    /// `push`/`flush` so the `BoxPusher` (and its `PusherAdapter`) error paths
    /// are exercised.
    #[derive(Clone)]
    struct RecordingPusher {
        pushes: Arc<Mutex<Vec<(ProgressEntry, Bytes)>>>,
        fail_push: Arc<AtomicBool>,
        fail_flush: Arc<AtomicBool>,
        listener_set: Arc<AtomicBool>,
        listener: Arc<Mutex<Option<ProgressListener>>>,
    }
    impl RecordingPusher {
        fn new() -> Self {
            Self {
                pushes: Arc::new(Mutex::new(Vec::new())),
                fail_push: Arc::new(AtomicBool::new(false)),
                fail_flush: Arc::new(AtomicBool::new(false)),
                listener_set: Arc::new(AtomicBool::new(false)),
                listener: Arc::new(Mutex::new(None)),
            }
        }
    }
    impl Pusher for RecordingPusher {
        type Error = std::io::Error;
        fn set_listener(&mut self, cb: ProgressListener) {
            self.listener_set.store(true, Ordering::SeqCst);
            *self.listener.lock().unwrap() = Some(cb);
        }
        fn push(
            &mut self,
            range: &ProgressEntry,
            bytes: Bytes,
        ) -> Result<(), (Self::Error, Bytes)> {
            if self.fail_push.swap(false, Ordering::SeqCst) {
                return Err((std::io::Error::other("push"), bytes));
            }
            if let Some(cb) = self.listener.lock().unwrap().as_mut() {
                cb(range.clone());
            }
            self.pushes.lock().unwrap().push((range.clone(), bytes));
            Ok(())
        }
        fn flush(&mut self) -> Result<(), Self::Error> {
            if self.fail_flush.swap(false, Ordering::SeqCst) {
                Err(std::io::Error::other("flush"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn box_pusher_forwards_push_flush_and_listener() {
        // Covers `BoxPusher`/`PusherAdapter` success forwarding.
        let inner = RecordingPusher::new();
        let mut bp = BoxPusher::new(inner.clone());
        bp.set_listener(Box::new(|_| {}));
        assert!(inner.listener_set.load(Ordering::SeqCst));
        bp.push(&(0..3), Bytes::copy_from_slice(b"abc")).unwrap();
        bp.flush().unwrap();
        let pushes = inner.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, 0..3);
        drop(pushes);
    }

    #[test]
    fn box_pusher_upcasts_push_error() {
        // Covers `PusherAdapter::push`'s `map_err`/upcast path.
        let inner = RecordingPusher::new();
        inner.fail_push.store(true, Ordering::SeqCst);
        let mut bp = BoxPusher::new(inner);
        let res = bp.push(&(0..3), Bytes::copy_from_slice(b"abc"));
        assert!(res.is_err());
        let _ = res.unwrap_err();
    }

    #[test]
    fn box_pusher_upcasts_flush_error() {
        // Covers `PusherAdapter::flush`'s `map_err`/upcast path.
        let inner = RecordingPusher::new();
        inner.fail_flush.store(true, Ordering::SeqCst);
        let mut bp = BoxPusher::new(inner);
        assert!(bp.flush().is_err());
    }

    #[test]
    fn box_pusher_listener_fires_on_successful_push() {
        // End-to-end progress path: the listener is forwarded down to the leaf
        // sink, and firing it is tied to a successful write, with the correct
        // range reported.
        let inner = RecordingPusher::new();
        let seen = Arc::new(Mutex::new(Vec::<ProgressEntry>::new()));
        let seen2 = seen.clone();
        let mut bp = BoxPusher::new(inner);
        bp.set_listener(Box::new(move |r| seen2.lock().unwrap().push(r)));
        bp.push(&(0..3), Bytes::copy_from_slice(b"abc")).unwrap();
        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0], 0..3);
    }

    #[test]
    fn box_pusher_push_error_preserves_unwritten_bytes() {
        // On failure the unwritten bytes must survive `PusherAdapter`'s `map_err`
        // untouched; swallowing them would leave the engine unable to retry that
        // chunk, silently losing data.
        let inner = RecordingPusher::new();
        inner.fail_push.store(true, Ordering::SeqCst);
        let mut bp = BoxPusher::new(inner);
        let payload = Bytes::copy_from_slice(b"hello");
        let res = bp.push(&(0..5), payload.clone());
        let (_, unwritten) = res.unwrap_err();
        assert_eq!(unwritten, payload);
    }

    #[test]
    fn box_pusher_default_flush_is_ok() {
        // `DummyPusher` does not override `flush`, so the default no-op runs and
        // must still succeed after being forwarded through `BoxPusher`.
        let mut bp = BoxPusher::new(DummyPusher);
        assert!(bp.flush().is_ok());
    }
}
