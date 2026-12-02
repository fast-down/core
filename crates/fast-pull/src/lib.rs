#![doc = include_str!("../README.md")]

mod base;
mod cache;
mod engine;
pub mod mock;
pub mod multi;
mod pusher;
mod session;
pub mod single;
#[cfg(test)]
mod testkit;
mod util;
pub use base::*;
pub use cache::*;
pub use pusher::*;
pub use session::DownloadResult;
