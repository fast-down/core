#![doc = include_str!("../README.md")]
// `unreachable_pub` and `clippy::redundant_pub_crate` disagree inside a private
// module: a module-level `pub(crate)` is what the former wants and exactly what
// the latter calls redundant, and no spelling satisfies both. This crate keeps
// plain `pub` inside its private modules and pins the public surface with the
// explicit re-exports below, so the boundary lives in one place instead of on
// every item.

mod base;
mod cache;
mod engine;
mod pusher;
mod session;
mod utils;

pub use base::event::{Event, WorkerId};
pub use base::invert::{InvertIter, invert};
pub use base::merge::Merge;
pub use base::progress::{ProgressEntry, Total};
pub use base::puller::{PullResult, PullStream, Puller, PullerError};
pub use base::pusher::{AnyError, BoxPusher, ProgressListener, PushError, Pusher};

pub use cache::buf_writer::BufWriterPusher;
pub use cache::direct::CacheDirectPusher;
pub use cache::merge::CacheMergePusher;
pub use cache::seq::CacheSeqPusher;

pub use engine::{multi, single};

#[cfg(feature = "file")]
pub use pusher::cache_file::CacheFilePusher;
pub use pusher::mem::MemPusher;
#[cfg(feature = "file")]
pub use pusher::mmap::MmapFilePusher;
#[cfg(feature = "file")]
pub use pusher::std::StdFilePusher;

pub use session::result::DownloadResult;
#[doc(hidden)]
pub use session::shutdown::ShutdownFlag;

pub use utils::mock;
