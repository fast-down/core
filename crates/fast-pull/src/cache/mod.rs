//! Pusher decorators that buffer out-of-order chunks before writing.
//!
//! [`CacheDirectPusher`](crate::CacheDirectPusher),
//! [`CacheMergePusher`](crate::CacheMergePusher) and
//! [`CacheSeqPusher`](crate::CacheSeqPusher) absorb out-of-order writes in a
//! `BTreeMap` keyed by `range.start`, flushing runs to the inner sink once a
//! watermark is reached. They differ in how runs are emitted:
//! [`CacheDirectPusher`](crate::CacheDirectPusher) flushes each chunk as-is,
//! [`CacheMergePusher`](crate::CacheMergePusher) coalesces each run into one
//! contiguous buffer, and [`CacheSeqPusher`](crate::CacheSeqPusher) writes in
//! ascending offset order across gaps and finishes the contiguous run it is on.
//! Only `CacheSeqPusher` is used by the built-in file pipeline
//! (`CacheFilePusher`, available with the `file` feature).
//! [`BufWriterPusher`](crate::BufWriterPusher) instead mimics
//! `std::io::BufWriter` with a fixed-size contiguous `BytesMut`: it coalesces
//! only writes that continue the buffered run and flushes on a gap or overflow.
//!
//! Eviction is run-based for `CacheDirectPusher` and `CacheMergePusher`: whole
//! contiguous runs are written, never split to hit the low watermark exactly, so
//! the buffered size can end up below it. `CacheSeqPusher` is offset-based
//! instead: each pass starts at the lowest buffered offset, writes chunks in
//! ascending order (crossing gaps while the buffered size is still above the low
//! watermark), and also finishes the contiguous run it is on. No pass cuts a
//! run: a run left behind a gap is untouched and the next pass starts again at
//! its lowest offset, writing the whole run; only a partial write failure can
//! leave a smaller tail as the new lowest buffered chunk. In every case a
//! sequential download is one contiguous run, so reaching the high watermark
//! empties the cache.
//!
//! A chunk that overlaps cached entries at other offsets (a re-pushed range)
//! replaces the overlapped bytes: the entries are clipped or dropped before the
//! insert, so the cache never holds two copies of the same offsets. Without
//! that, the eviction order would decide which copy reaches the sink and a
//! stale one could overwrite a newer one.
//!
//! # Dropping
//!
//! A decorator can hold up to `high_watermark` bytes plus one accepted chunk:
//! a push below the watermark is buffered even if eviction then runs, and a
//! chunk larger than the watermark is buffered whole (with the documented
//! `low_watermark <= high_watermark`; a larger `low_watermark` stops eviction
//! there instead, so the bound becomes `low_watermark` plus one chunk).
//! Dropping it discards the
//! buffered bytes without an error, exactly as
//! [`BufWriterPusher`](crate::BufWriterPusher) discards its buffer: the `Drop`
//! impl of neither type flushes. A caller that manages the sink itself must call
//! [`flush`](crate::Pusher::flush) before dropping it; the engines do that on
//! their normal path.

pub mod buf_writer;
pub mod direct;
pub mod merge;
pub mod seq;
pub mod util;
