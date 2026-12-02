//! The session handle and the background machinery that keeps it alive:
//! shared state, progress clock, stall watchdog and panic guard.

pub mod clock;
pub mod panic;
pub mod result;
pub mod watch;

pub use result::DownloadResult;
