//! The [`Puller`](crate::Puller) trait: an abstraction over a chunked data source.

use crate::ProgressEntry;
use bytes::Bytes;
use core::time::Duration;
use futures::TryStream;

/// A pull stream that yields [`Bytes`] chunks.
///
/// Each chunk is accompanied by an optional retry delay on error.
pub trait PullStream<E>:
    TryStream<Ok = Bytes, Error = (E, Option<Duration>)> + Send + Unpin
{
}
impl<E, T> PullStream<E> for T where
    T: TryStream<Ok = Bytes, Error = (E, Option<Duration>)> + Send + Unpin
{
}
/// Result type returned by pulling operations.
///
/// On error, returns the error alongside an optional retry-after duration.
pub type PullResult<T, E> = Result<T, (E, Option<Duration>)>;

/// Abstraction over a data source that can be pulled (downloaded) in chunks.
///
/// Implementors produce a [`PullStream`] of bytes, optionally restricted to a
/// specific byte range.
///
/// Cloning is how the engine rebuilds after a failed or stalled attempt, and how
/// workers are spawned and work is stolen, so a clone must be cheap, safe to use
/// concurrently, and **independently usable**: for a network source, a fresh
/// client and, where applicable, the next local source address — not a handle
/// that shares the failed attempt's state. Rebuilding through `clone` is the
/// engine's only way to leave a rejected or wedged client behind, so an
/// implementation that always aliases one will retry the same broken path
/// forever. (`Clone` cannot report a failure; an implementation whose rebuild can
/// fail must fall back to something usable, accepting exactly that retry
/// behaviour.)
///
/// `clone` runs on the worker-spawning path, and `fast-pull` spawns through
/// `fast-steal`, so the clone happens **while the work queue's lock is held**. It
/// must therefore be cheap and non-blocking, must not call back into the download
/// session or its queue, and must not panic.
pub trait Puller: Send + Sync + Clone + 'static {
    /// Error produced while pulling.
    type Error: PullerError;
    /// The prefetched response this puller may hand to one pull, if any.
    ///
    /// An implementation that never prefetches uses `()`.
    type Prefetched: Send + 'static;
    /// Pull a (sub)range of the source as a stream of byte chunks.
    ///
    /// Passing `None` for `range` requests the entire source. `prefetched` is
    /// the value the engine received for this pull, if any: a response that was
    /// opened ahead of time and can replace the request. Only a pull for the
    /// whole source (`range == None`) or one whose `range` starts at offset 0 can
    /// consume it; any other pull must drop it instead of returning a body rooted
    /// at the wrong offset. The engine owns the value until it hands it to one
    /// pull, and drops it as soon as no task can consume it (at the latest when
    /// the session ends). The returned
    /// [`PullStream`] yields [`Bytes`] chunks; each error carries an optional
    /// retry delay that the engine honors via its retry backoff. Implementors
    /// must be `Clone` so workers can be spawned and work can be stolen/retried.
    ///
    /// # Contracts the engines rely on
    ///
    /// * The returned future may be **dropped before it completes**: once
    ///   [`pull_timeout`](crate::multi::DownloadOptions::pull_timeout) elapses
    ///   the engine abandons the request without waiting for the stream, so
    ///   dropping it has to cancel the request cleanly and leave nothing behind
    ///   that assumes a matching completion.
    /// * The same `range` may be **requested more than once** — back-to-back
    ///   after a failed or abandoned attempt, and concurrently when workers
    ///   steal or speculate on each other's ranges. Every call must start at the
    ///   beginning of `range` and must not depend on state left by an earlier,
    ///   abandoned call.
    /// * A clean end (`Ok(None)`) means the requested range has been **delivered
    ///   in full** (for `range == None`, that the source itself ended). A short
    ///   body must report an error instead, because
    ///   [`download_single`](crate::single::download_single) treats `Ok(None)` as
    ///   the end of the download; only a stream that stopped short of the
    ///   furthest byte an *earlier* attempt reached is caught and restarted.
    /// * An error with [`is_irrecoverable() == false`](PullerError::is_irrecoverable)
    ///   must **not have skipped any bytes**: the stream has to continue exactly
    ///   at the byte after the last chunk it delivered. The engine writes every
    ///   chunk it receives directly after the last delivered byte, so a puller
    ///   that drops a span and keeps yielding silently shifts the rest of the
    ///   range.
    fn pull(
        &mut self,
        range: Option<&ProgressEntry>,
        prefetched: Option<Self::Prefetched>,
    ) -> impl Future<Output = PullResult<impl PullStream<Self::Error>, Self::Error>> + Send;
}

/// Extension trait for pull errors, distinguishing recoverable failures from ones
/// that leave the current stream unusable.
pub trait PullerError: std::error::Error + Send + Sync + Unpin + 'static {
    /// Whether the error makes the current attempt's stream unusable.
    ///
    /// This does **not** end the session and does **not** mean the error is
    /// "fatal". The engine responds by abandoning the current attempt — it drops
    /// the stream and rebuilds the puller (fresh client, next local source IP) —
    /// and then requests the range again after the configured backoff, exactly
    /// as it does for a recoverable error. The difference is only that the
    /// broken stream is discarded instead of being polled again.
    ///
    /// There is no attempt limit on that path in the concurrent engine: a puller
    /// that fails forever keeps being retried until the session is cancelled.
    /// A source that delivers nothing is also stopped by the stall watchdog
    /// ([`stall_timeout`](crate::multi::DownloadOptions::stall_timeout)); a
    /// delivered prefix advances the range's cursor, so it still completes.
    /// [`download_single`](crate::single::download_single) additionally bounds
    /// consecutive restarts that do not beat the furthest byte reached
    /// ([`max_unproductive_attempts`](crate::single::DownloadOptions::max_unproductive_attempts)).
    ///
    /// The default (`true`) is deliberately the safe direction: an implementor
    /// that forgets to override it abandons the current stream after the backoff
    /// instead of polling a stream that may already be broken. Implementors that
    /// know a particular failure leaves the stream usable must override this to
    /// return `false`.
    fn is_irrecoverable(&self) -> bool {
        true
    }
}

impl PullerError for std::convert::Infallible {
    fn is_irrecoverable(&self) -> bool {
        #[allow(clippy::uninhabited_references)]
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A `PullerError` that relies on the default `is_irrecoverable` impl.
    #[derive(Debug)]
    struct DefaultErr;
    impl std::fmt::Display for DefaultErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("default error")
        }
    }
    impl std::error::Error for DefaultErr {}
    impl PullerError for DefaultErr {}

    #[test]
    fn default_is_irrecoverable_is_true() {
        // The default must be the safe direction: an implementor that forgets to
        // override it abandons a possibly broken stream instead of polling it
        // forever.
        assert!(DefaultErr.is_irrecoverable());
        assert_eq!(format!("{DefaultErr}"), "default error");
    }

    /// A `PullerError` that overrides `is_irrecoverable` to report that the
    /// current stream is unusable.
    #[derive(Debug)]
    struct FatalErr;
    impl std::fmt::Display for FatalErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("fatal error")
        }
    }
    impl std::error::Error for FatalErr {}
    impl PullerError for FatalErr {
        fn is_irrecoverable(&self) -> bool {
            true
        }
    }

    #[test]
    fn override_is_irrecoverable_is_true() {
        // An error that overrides the method reports `true`, which tells the
        // engine to drop the current stream instead of polling it again.
        assert!(FatalErr.is_irrecoverable());
        assert!(DefaultErr.is_irrecoverable());
    }

    #[test]
    fn irrecoverable_contract_allows_dynamic_decision() {
        // The answer may depend on the error's own state; it is not required to
        // be a compile-time constant per type.
        #[derive(Debug)]
        struct StatefulErr {
            fatal: bool,
        }
        impl std::fmt::Display for StatefulErr {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("stateful")
            }
        }
        impl std::error::Error for StatefulErr {}
        impl PullerError for StatefulErr {
            fn is_irrecoverable(&self) -> bool {
                self.fatal
            }
        }
        assert!(!StatefulErr { fatal: false }.is_irrecoverable());
        assert!(StatefulErr { fatal: true }.is_irrecoverable());
    }
}
