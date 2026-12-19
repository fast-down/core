//! Crate-owned wrapper errors that keep third-party error types out of the
//! public API.
//!
//! The engine is built on `reqwest` (and the pulled-in worker errors). No
//! public struct field or error type is foreign; the one `reqwest` type that
//! stays public is [`Response`](fast_down::reqwest::Response), re-exported as
//! the return type of the `resp` accessor on [`Ready`](crate::Ready) — exposing
//! its *error* types would force every consumer to depend on the exact same
//! version. [`TaskError`] holds
//! the foreign error as a private boxed trait object and forwards
//! [`Display`](std::fmt::Display) / [`Error::source`](std::error::Error::source),
//! so callers can still render and inspect the cause without naming the crate.
//! Client-construction failures use the engine's own
//! [`BuildClientError`](fast_down::reqwest::BuildClientError), which is already
//! opaque.

use std::error::Error;

/// A failure from a download worker (network, decode, or write).
///
/// Wraps an opaque boxed error so no foreign error type appears in the public
/// API. Use [`downcast_ref`](Self::downcast_ref) to recover a concrete cause.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct TaskError(Box<dyn Error + Send + Sync + 'static>);

impl TaskError {
    /// Wrap a worker error, erasing its concrete type.
    pub fn new(error: impl Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }

    /// Wrap a worker error that is already boxed as `fast_down`'s `AnyError`.
    ///
    /// [`new`](Self::new) also keeps the concrete cause reachable, because
    /// [`downcast_ref`](Self::downcast_ref) unwraps nested `AnyError` boxes;
    /// taking the box as-is just saves one allocation and one level of traversal.
    #[must_use]
    pub fn from_boxed(error: Box<dyn fast_down::AnyError>) -> Self {
        Self(error)
    }

    /// Attempt to recover the concrete error this wraps.
    ///
    /// Nested `Box<dyn AnyError>` layers (a [`BoxPusher`](fast_down::BoxPusher)
    /// wrapped in another `BoxPusher`, say) are unwrapped until the concrete
    /// error is reached, so a cause behind more than one box is still found.
    #[must_use]
    pub fn downcast_ref<T: Error + 'static>(&self) -> Option<&T> {
        let mut error: &(dyn Error + 'static) = &*self.0;
        loop {
            if let Some(found) = error.downcast_ref::<T>() {
                return Some(found);
            }
            let boxed = error.downcast_ref::<Box<dyn fast_down::AnyError>>()?;
            error = &**boxed;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use fast_down::Pusher;
    use std::fmt;

    #[derive(Debug)]
    struct Boom;
    impl fmt::Display for Boom {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("boom")
        }
    }
    impl Error for Boom {}

    #[test]
    fn task_error_forwards_display_and_downcasts() {
        let err = TaskError::new(Boom);
        assert_eq!(err.to_string(), "boom");
        assert!(err.downcast_ref::<Boom>().is_some());
        assert!(err.downcast_ref::<std::io::Error>().is_none());
    }

    #[test]
    fn task_error_source_is_forwarded() {
        let err = TaskError::new(Boom);
        // `Boom` has no source of its own.
        assert!(Error::source(&err).is_none());
    }

    /// The pusher's own error type is already a box, and the box implements
    /// `Error`: wrapping it with `new` hid the concrete `io::Error` from
    /// `downcast_ref` (callers could not tell a full disk from a permission
    /// failure). `from_boxed` keeps that cause reachable.
    #[test]
    fn a_boxed_worker_error_keeps_its_concrete_type() {
        let boxed: Box<dyn fast_down::AnyError> =
            fast_down::BoxPusher::upcast(std::io::Error::other("disk full"));
        let err = TaskError::from_boxed(boxed);
        assert!(err.downcast_ref::<std::io::Error>().is_some());
        assert!(err.downcast_ref::<Boom>().is_none());
    }

    /// `BoxPusher::new(BoxPusher)` boxes the error a second time. The concrete
    /// cause must still be reachable through the nested boxes, or a caller
    /// forwarding an `io::Error` through the API could not tell a full disk from
    /// a permission failure.
    #[test]
    fn a_nested_boxed_worker_error_keeps_its_concrete_type() {
        let inner: Box<dyn fast_down::AnyError> =
            fast_down::BoxPusher::upcast(std::io::Error::other("disk full"));
        let outer: Box<dyn fast_down::AnyError> = Box::new(inner);
        let err = TaskError::from_boxed(outer);
        assert!(err.downcast_ref::<std::io::Error>().is_some());
        assert!(err.downcast_ref::<Boom>().is_none());
    }

    /// `BoxPusher::from_boxed` is the single-layer composition path: it must
    /// forward pushes and keep the concrete cause reachable.
    #[test]
    fn box_pusher_from_boxed_avoids_the_second_box() {
        let inner = fast_down::BoxPusher::new(fast_down::MemPusher::new());
        let mut outer = fast_down::BoxPusher::from_boxed(Box::new(inner));
        outer
            .push(&(0..2), bytes::Bytes::from_static(b"hi"))
            .unwrap();
        outer.flush().unwrap();
    }

    /// The real `BoxPusher::new(BoxPusher)` path, not a hand-built
    /// `Box<dyn AnyError>`: `PusherAdapter` wraps the inner pusher's already
    /// boxed error in a second box, which is the shape the recursive downcast
    /// exists for.
    #[test]
    fn box_pusher_new_nested_error_keeps_its_concrete_type() {
        let mut outer =
            fast_down::BoxPusher::new(fast_down::BoxPusher::new(fast_down::MemPusher::new()));
        // A length mismatch is the sink's permanent `InvalidInput`.
        let (err, _) = outer
            .push(&(0..5), bytes::Bytes::from_static(b"abc"))
            .expect_err("the mismatched push must be rejected");
        let task = TaskError::from_boxed(err);
        assert!(
            task.downcast_ref::<std::io::Error>().is_some(),
            "the concrete cause must survive `new`'s second box"
        );
    }

    /// `from_boxed`'s error path: the single box is forwarded unchanged, so a
    /// push failure still reaches its concrete cause.
    #[test]
    fn box_pusher_from_boxed_error_keeps_its_concrete_type() {
        let inner = fast_down::BoxPusher::new(fast_down::MemPusher::new());
        let mut outer = fast_down::BoxPusher::from_boxed(Box::new(inner));
        let (err, _) = outer
            .push(&(0..5), bytes::Bytes::from_static(b"abc"))
            .expect_err("the mismatched push must be rejected");
        let task = TaskError::from_boxed(err);
        assert!(
            task.downcast_ref::<std::io::Error>().is_some(),
            "`from_boxed` must not hide the concrete cause"
        );
    }
}
