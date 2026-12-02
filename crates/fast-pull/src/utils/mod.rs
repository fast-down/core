//! Small helpers with no ties to the download logic.

mod force_send;
/// An in-memory [`Puller`](crate::Puller) for tests and examples.
pub mod mock;

pub use force_send::*;
