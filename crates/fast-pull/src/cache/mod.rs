//! Pusher decorators that buffer out-of-order chunks before writing.
//!
//! Each decorator in this module wraps an inner [`Pusher`](crate::Pusher) and
//! absorbs out-of-order writes using a `BTreeMap` keyed by `range.start`,
//! flushing runs to the inner sink once a watermark is reached. Variants differ
//! in how runs are emitted: [`CacheDirectPusher`](crate::CacheDirectPusher) flushes
//! each chunk as-is, [`CacheMergePusher`](crate::CacheMergePusher) coalesces each
//! run into one contiguous buffer, and [`CacheSeqPusher`](crate::CacheSeqPusher)
//! reorders runs into sequential order. [`BufWriterPusher`](crate::BufWriterPusher)
//! instead mimics `std::io::BufWriter` with a fixed-size contiguous buffer.
//!
//! Eviction is run-based: whole contiguous runs are written, never split to hit
//! the low watermark exactly, so the buffered size can end up below it — a
//! sequential download, whose buffer is a single run, is emptied once it reaches
//! the high watermark.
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
