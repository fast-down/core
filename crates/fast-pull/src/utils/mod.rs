//! Small helpers with no ties to the download logic.

mod force_send;
/// An in-memory [`Puller`](crate::Puller) for tests and examples.
pub mod mock;
/// Recording sinks and pullers for this crate's tests.
#[cfg(test)]
pub mod testkit;

pub use force_send::ForceSend;
