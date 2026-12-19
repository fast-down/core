//! High-level file pusher combining caching, buffering, and standard file I/O.

use crate::{
    BufWriterPusher, CacheSeqPusher, ProgressEntry, ProgressListener, Pusher, StdFilePusher,
};
use bytes::Bytes;

/// File pusher combining [`CacheSeqPusher`] with [`BufWriterPusher`] and
/// [`StdFilePusher`].
///
/// Provides out-of-order reordering on top of standard file I/O.
///
/// The size and sync-all flag go to [`StdFilePusher::new`], which truncates or
/// extends the file to exactly `size`; the write buffer size goes to
/// [`BufWriterPusher`] and the watermarks to [`CacheSeqPusher`]. The three size
/// knobs are validated by [`CacheFilePusher::new`].
#[derive(Debug)]
pub struct CacheFilePusher {
    inner: CacheSeqPusher<BufWriterPusher<StdFilePusher>>,
}

/// Largest value accepted for a watermark knob before the arithmetic checks.
///
/// `usize::MAX / 2` is `isize::MAX` on every Rust target, and keeping every
/// watermark at or below it also keeps `buf.len() + bytes.len()` from
/// overflowing. The write buffer has its own allocatability check in
/// [`BufWriterPusher::try_new`], but it shares this ceiling so a mistyped value
/// is rejected with the same message as the watermarks.
const MAX_TUNING: usize = usize::MAX / 2;

/// Reject tuning values that would degrade silently or fail much later.
///
/// A zero write buffer silently turns the buffer into a pass-through, a zero
/// high watermark evicts on every push, and a watermark above [`MAX_TUNING`]
/// overflows the size arithmetic. All of them are configuration mistakes, so
/// they are reported at construction instead of much later (or not at all).
/// A write buffer within the ceiling can still be unallocatable; that is
/// reported by [`BufWriterPusher::try_new`] and surfaced by
/// [`CacheFilePusher::new`].
fn validate_tuning(
    high_watermark: usize,
    low_watermark: usize,
    buffer_size: usize,
) -> std::io::Result<()> {
    let invalid = |message: String| {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            message,
        ))
    };
    if buffer_size == 0 {
        return invalid("the write buffer size must be at least 1 byte".to_owned());
    }
    if buffer_size > MAX_TUNING {
        return invalid(format!(
            "the write buffer size {buffer_size} exceeds the largest supported value {MAX_TUNING}"
        ));
    }
    if high_watermark == 0 {
        return invalid("the cache high watermark must be at least 1 byte".to_owned());
    }
    if high_watermark > MAX_TUNING {
        return invalid(format!(
            "the cache high watermark {high_watermark} exceeds the largest supported value {MAX_TUNING}"
        ));
    }
    if low_watermark > high_watermark {
        return invalid(format!(
            "the cache low watermark {low_watermark} must not exceed the high watermark \
             {high_watermark}"
        ));
    }
    Ok(())
}

impl CacheFilePusher {
    /// # Errors
    /// 1. Returns an error if `fs::set_len` fails.
    /// 2. Returns an error if [`StdFilePusher`] initialization fails.
    /// 3. Returns [`ErrorKind::InvalidInput`](std::io::ErrorKind::InvalidInput)
    ///    if a tuning value is unusable: `buffer_size` or `high_watermark` is
    ///    zero, either exceeds `isize::MAX`, `buffer_size` cannot be allocated,
    ///    or `low_watermark > high_watermark`.
    ///
    /// The buffer is allocated **before** the file is touched, so a failure in
    /// (3) leaves an existing `.part` unchanged; `StdFilePusher::new` would
    /// otherwise have truncated or extended it already. Only this constructor's
    /// allocation is fallible: a later failed flush can still allocate while it
    /// puts an unwritten remainder back (see [`BufWriterPusher::try_new`]).
    pub async fn new(
        file: tokio::fs::File,
        size: u64,
        sync_all: bool,
        high_watermark: usize,
        low_watermark: usize,
        buffer_size: usize,
    ) -> std::io::Result<Self> {
        validate_tuning(high_watermark, low_watermark, buffer_size)?;
        // Allocate the buffer before wrapping the file: `StdFilePusher::new`
        // truncates or extends the file to `size`, so a `write_buffer_size` that
        // cannot be allocated must fail without resizing a `.part` (`size == 0`
        // would empty an existing one). `BytesMut::with_capacity` would abort the
        // process on a large but representable value, so the fallible allocation
        // is what turns a mistyped `write_buffer_size` into `InvalidInput`.
        let buffer = crate::cache::buf_writer::try_allocate(buffer_size).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("the write buffer size {buffer_size} cannot be allocated: {e}"),
            )
        })?;
        let file_pusher = StdFilePusher::new(file, size, sync_all).await?;
        let file_pusher = BufWriterPusher::with_buffer(file_pusher, buffer, buffer_size);
        let inner = CacheSeqPusher::new(file_pusher, high_watermark, low_watermark);
        Ok(Self { inner })
    }
}

impl Pusher for CacheFilePusher {
    type Error = std::io::Error;

    fn set_listener(&mut self, cb: ProgressListener) {
        self.inner.set_listener(cb);
    }

    #[inline]
    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        self.inner.push(range, bytes)
    }

    #[inline]
    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::{fs::File, io::Read, vec::Vec};
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn test_cache_file_pusher() {
        let temp_file = NamedTempFile::new().unwrap();
        let file_path = temp_file.path();

        // Initialize the wrapper:
        // cache size = 1MB, watermark = 512KB, BufWriter = 8KB
        let mut pusher = CacheFilePusher::new(
            temp_file.reopen().unwrap().into(),
            10,
            false,
            1024 * 1024,
            512 * 1024,
            8 * 1024,
        )
        .await
        .unwrap();

        // Write data
        let data = b"234";
        let range = 2..5;
        pusher.push(&range, data[..].into()).unwrap();
        pusher.flush().unwrap();

        // Verify file content
        let mut file_content = Vec::new();
        File::open(file_path)
            .unwrap()
            .read_to_end(&mut file_content)
            .unwrap();
        assert_eq!(file_content, b"\0\x00234\0\0\0\0\0");
    }

    #[tokio::test]
    async fn test_cache_file_pusher_rejects_unusable_tuning() {
        // Zero degrades silently (unbuffered writes / eviction on every push),
        // an out-of-range value panics inside `BytesMut::with_capacity`, and a
        // low watermark above the high one disables high-watermark eviction.
        // All of them must be rejected at construction instead.
        let cases: &[(usize, usize, usize, &str)] = &[
            (1024, 512, 0, "zero write buffer"),
            (1024, 512, usize::MAX, "huge write buffer"),
            (0, 0, 1024, "zero high watermark"),
            (usize::MAX, 0, 1024, "huge high watermark"),
            (1024, 2048, 1024, "low above high"),
        ];
        for &(high, low, buffer, what) in cases {
            let temp_file = NamedTempFile::new().unwrap();
            let err = CacheFilePusher::new(
                temp_file.reopen().unwrap().into(),
                10,
                false,
                high,
                low,
                buffer,
            )
            .await
            .expect_err(what);
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{what} must be rejected"
            );
        }

        // `usize::MAX / 2` is `isize::MAX` (~8 EiB) on a 64-bit target and is
        // certainly unallocatable; on 32-bit it is 2 GiB−1, which an
        // overcommitting allocator may grant, so the case is only portable
        // where it is guaranteed to fail.
        #[cfg(target_pointer_width = "64")]
        {
            let temp_file = NamedTempFile::new().unwrap();
            let err = CacheFilePusher::new(
                temp_file.reopen().unwrap().into(),
                10,
                false,
                1024,
                512,
                usize::MAX / 2,
            )
            .await
            .expect_err("representable but unallocatable write buffer");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
    }

    /// Every rejected tuning value must leave an existing `.part` unchanged:
    /// validation runs before `StdFilePusher::new` (which truncates or extends
    /// the file to `size`). This covers the validation branches on every target,
    /// not only the unallocatable-buffer path that needs 64-bit pointers.
    #[tokio::test]
    async fn rejected_tuning_leaves_an_existing_file_untouched() {
        let cases: &[(usize, usize, usize, &str)] = &[
            (1024, 512, 0, "zero write buffer"),
            (1024, 512, usize::MAX, "huge write buffer"),
            (0, 0, 1024, "zero high watermark"),
            (usize::MAX, 0, 1024, "huge high watermark"),
            (1024, 2048, 1024, "low above high"),
        ];
        for &(high, low, buffer, what) in cases {
            let temp_file = NamedTempFile::new().unwrap();
            let path = temp_file.path().to_path_buf();
            std::fs::write(&path, b"existing-part").unwrap();
            let err = CacheFilePusher::new(
                temp_file.reopen().unwrap().into(),
                // A zero size would empty the file if the file pusher were built.
                0,
                false,
                high,
                low,
                buffer,
            )
            .await
            .expect_err(what);
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{what} must be rejected"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                b"existing-part",
                "{what} must leave the existing file untouched"
            );
        }
    }

    /// The buffer is allocated before `StdFilePusher::new`, which truncates or
    /// extends the file to `size`. A rejected buffer must leave an existing
    /// `.part` untouched instead of emptying it with `set_len(0)`.
    #[cfg(target_pointer_width = "64")]
    #[tokio::test]
    async fn an_unallocatable_buffer_does_not_resize_the_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path().to_path_buf();
        std::fs::write(&path, b"0123456789").unwrap();
        let err = CacheFilePusher::new(
            temp_file.reopen().unwrap().into(),
            0,
            false,
            1024,
            512,
            usize::MAX / 2,
        )
        .await
        .expect_err("the unallocatable buffer must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"0123456789",
            "a rejected buffer must leave the existing file untouched"
        );
    }

    #[test]
    fn the_seq_and_buf_writer_clipping_layers_compose() {
        // The production stack puts `BufWriterPusher` inside `CacheSeqPusher`,
        // but each layer's remainder clipping was only tested alone. A partial
        // write from the inner sink must be clipped by `BufWriterPusher` (it
        // keeps the unwritten tail) and then retried at the same offset, so
        // every byte ends up written exactly once.
        use crate::utils::testkit::PartialSink;
        let sink = PartialSink::new();
        let mut p = CacheSeqPusher::new(BufWriterPusher::new(sink.clone(), 64), 1024, 0);
        p.push(&(0..10), Bytes::from_static(b"0123456789")).unwrap();
        // The seq layer hands the chunk to the buffered writer, which holds it
        // until the flush. The first flush attempt persists two bytes and hands
        // the eight-byte tail back.
        assert!(p.flush().is_err());
        // The retry writes exactly the tail at the shifted offset.
        p.flush().unwrap();
        let pushes = sink.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].0, 0..10);
        assert_eq!(&pushes[0].1[..], b"0123456789");
        assert_eq!(pushes[1].0, 2..10);
        assert_eq!(&pushes[1].1[..], b"23456789");
        drop(pushes);
    }

    #[tokio::test]
    async fn debug_reports_the_stack_but_not_the_payload() {
        // The production stack's `Debug` must stay payload-free all the way
        // down; `CacheSeqPusher` and `BufWriterPusher` both hide their bytes.
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = CacheFilePusher::new(
            temp_file.reopen().unwrap().into(),
            32,
            false,
            1024,
            512,
            1024,
        )
        .await
        .unwrap();
        pusher
            .push(&(0..13), Bytes::from_static(b"secretpayload"))
            .unwrap();
        let text = format!("{pusher:?}");
        assert!(text.contains("CacheFilePusher"), "missing type: {text}");
        assert!(
            !text.contains("secretpayload"),
            "Debug must not print the buffered payload: {text}"
        );
        assert!(
            !text.contains("115, 101, 99"),
            "Debug must not print a byte list either: {text}"
        );
    }

    #[tokio::test]
    async fn test_cache_file_pusher_truncates_an_existing_file() {
        // `size` is authoritative: an existing file is cut to it rather than
        // keeping stale bytes past the end.
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path().to_path_buf();
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        let pusher = CacheFilePusher::new(
            temp_file.reopen().unwrap().into(),
            4,
            false,
            1024,
            512,
            1024,
        )
        .await
        .unwrap();
        drop(pusher);
        assert_eq!(std::fs::read(&path).unwrap().len(), 4);
    }
}
