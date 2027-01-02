//! The session handle and the background machinery that keeps it alive:
//! end-state control, progress clock, shared assembly and panic guards.

pub mod assembly;
pub mod clock;
pub mod control;
pub mod panic;
pub mod result;
pub mod shutdown;
