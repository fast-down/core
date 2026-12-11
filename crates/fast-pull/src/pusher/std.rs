//! Raw `std::fs::File` random-access pusher (feature `file`).

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use std::{
    fs::File,
    io::{Seek, Write},
};
use tokio::io::SeekFrom;

/// File pusher using a raw `std::fs::File` with random-access writes and **no**
/// userspace write buffer.
///
/// Each [`push`](Pusher::push) writes directly to the OS. It seeks only when the
/// chunk does not continue at the file cursor the previous write left (the
/// cursor is tracked in `p`); a contiguous write goes straight to `write`
/// without a syscall for the seek. The OS file cursor is re-synchronised after
/// every partial write, so a chunk that resumes exactly where the last one
/// stopped is the common fast path. It is intended to be wrapped by a buffering
/// decorator such as [`crate::BufWriterPusher`] when syscall batching is
/// desired, or used directly when writes are already large/sequential.
///
/// The `sync_all` flag controls whether `fsync` is called on
/// [`flush`](Pusher::flush). A bare `std::fs::File` has no userspace buffer, so
/// `flush` itself performs no copying — it only issues `fsync` when requested.
pub struct StdFilePusher {
    file: File,
    /// Current OS file cursor, or `None` when it is unknown and the next write
    /// must seek. This is deliberately not a `u64::MAX` sentinel: on a 32-bit
    /// target the offset arithmetic below would truncate it.
    p: Option<u64>,
    /// Size the file was set to at construction (`0` means "not pre-sized").
    /// A push past a non-zero size is refused instead of silently growing the
    /// file.
    size: u64,
    sync_all: bool,
    listener: Option<ProgressListener>,
}

impl std::fmt::Debug for StdFilePusher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdFilePusher")
            .field("p", &self.p)
            .field("size", &self.size)
            .field("sync_all", &self.sync_all)
            .finish_non_exhaustive()
    }
}

impl StdFilePusher {
    /// Create a pusher over `file`, sizing it to exactly `size` bytes.
    ///
    /// The file is **truncated or extended** to `size` (`fs::set_len`), so an
    /// existing file keeps its first `size` bytes and loses everything past it;
    /// `size == 0` empties the file.
    ///
    /// `size == 0` also means "not pre-sized": the file then grows as chunks
    /// land and [`push`](Pusher::push) does not bound the range. With a non-zero
    /// `size`, that size is a hard bound and a push past it is refused (as
    /// [`MmapFilePusher`](crate::MmapFilePusher) refuses one), instead of
    /// silently growing the file.
    ///
    /// Pre-allocating the file (zero-filling it, as the fallback of a fast
    /// allocator does) leaves the OS file cursor at the end of the file, and so
    /// does `SetEndOfFile` on Windows. The cursor is therefore not trusted: `p`
    /// starts unknown, so the first write seeks to its own offset instead of
    /// appending after a pre-allocated size.
    ///
    /// # Errors
    /// Returns an error if `fs::set_len` fails.
    pub async fn new(file: tokio::fs::File, size: u64, sync_all: bool) -> std::io::Result<Self> {
        file.set_len(size).await?;
        let file = file.into_std().await;
        Ok(Self {
            file,
            p: None,
            size,
            sync_all,
            listener: None,
        })
    }

    /// # Errors
    /// Returns an error if `Seek`, `Write`, or `WriteZero` occurs.
    fn write_at(&mut self, start: u64, mut bytes: &[u8]) -> std::io::Result<()> {
        if self.p != Some(start) {
            if let Err(e) = self.file.seek(SeekFrom::Start(start)) {
                self.p = None;
                return Err(e);
            }
            self.p = Some(start);
        }
        let mut pos = start;
        while !bytes.is_empty() {
            match self.file.write(bytes) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write any data",
                    ));
                }
                Ok(n) => {
                    let old = pos;
                    pos += n as u64;
                    // Track every partial write so `push` can derive how much
                    // of the caller's chunk reached the file.
                    self.p = Some(pos);
                    if let Some(l) = &mut self.listener {
                        l(old..pos);
                    }
                    bytes = &bytes[n..];
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Pusher for StdFilePusher {
    type Error = std::io::Error;

    fn set_listener(&mut self, cb: ProgressListener) {
        self.listener = Some(cb);
    }

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        let start = range.start;
        // Mirror `MmapFilePusher`: a range past a known size or whose length
        // disagrees with the payload is a caller contract violation. The engine
        // retries a returned error, so this branch must stay unreachable for
        // ranges derived from the file size. A size of 0 means "not pre-sized",
        // in which case the file grows as chunks land and is not bounded here.
        let len = range.end.saturating_sub(start);
        // One predicate, one failure: the range must be ordered, inside the
        // declared size, and exactly as long as the payload. `usize -> u64`
        // cannot fail, so `is_ok_and` only asks whether the payload covers the
        // claimed range.
        let valid = range.end >= start
            && (self.size == 0 || range.end <= self.size)
            && u64::try_from(bytes.len()).is_ok_and(|n| n == len);
        if !valid {
            return Err((
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "push range does not fit the file",
                ),
                bytes,
            ));
        }
        // A zero-length push is a no-op, like it is for every sink, but only
        // after the range check: an empty payload must not make an invalid
        // (reversed or out-of-file) range acceptable. `MemPusher` checks first
        // too.
        if bytes.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.write_at(start, &bytes) {
            let written_len = match self.p {
                // Compare in `u64` and only then narrow: `(p - start) as usize`
                // would truncate on a 32-bit target before the bounds check.
                Some(p) if p >= start => usize::try_from(p - start)
                    .ok()
                    .filter(|&offset| offset <= bytes.len())
                    .unwrap_or(0),
                _ => 0,
            };
            self.p = None;
            let remaining_bytes = if written_len < bytes.len() {
                bytes.slice(written_len..)
            } else {
                Bytes::new()
            };
            return Err((e, remaining_bytes));
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        if self.sync_all {
            self.file.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::ProgressEntry;
    use std::sync::{Arc, Mutex};
    use std::{
        io::{Read, Seek},
        vec::Vec,
    };
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn test_rand_file_pusher() {
        // Create a temp file for testing
        let temp_file = NamedTempFile::new().unwrap();
        let file_path = temp_file.path();

        // Initialize StdFilePusher with a file size of 10 bytes
        let mut pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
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
    async fn test_debug_impl() {
        // `Debug` impl for `StdFilePusher`.
        let temp_file = NamedTempFile::new().unwrap();
        let pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        let _ = format!("{pusher:?}");
    }

    #[tokio::test]
    async fn test_noncontiguous_write_seeks_and_calls_listener() {
        // `p != start` triggers a `seek` before writing.
        // the listener is invoked from inside `write_at`.
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        let seen = Arc::new(Mutex::new(None::<ProgressEntry>));
        let seen2 = seen.clone();
        pusher.set_listener(Box::new(move |r| {
            *seen2.lock().unwrap() = Some(r);
        }));
        // `p == 0`, `start == 5` -> exercises the seek branch and the listener.
        pusher.push(&(5..8), b"xyz"[..].into()).unwrap();
        assert_eq!(*seen.lock().unwrap(), Some(5..8));
    }

    #[tokio::test]
    async fn test_empty_push_is_noop() {
        // an empty chunk returns `Ok(())` without writing.
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        pusher.push(&(0..0), Bytes::new()).unwrap();
        // An empty payload must not bypass the range check: a reversed or
        // mismatched range is still a contract violation.
        let reversed = ProgressEntry { start: 5, end: 3 };
        assert!(
            pusher.push(&reversed, Bytes::new()).is_err(),
            "a reversed range must be refused even with an empty payload"
        );
        assert!(
            pusher.push(&(0..5), Bytes::new()).is_err(),
            "an empty payload for a non-empty range must be refused"
        );
    }

    #[tokio::test]
    async fn test_sync_all_flush() {
        // the `sync_all == true` branch of `flush`.
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 10, true)
            .await
            .unwrap();
        pusher.push(&(2..5), b"234"[..].into()).unwrap();
        pusher.flush().unwrap();
    }

    /// The regression `new`'s unknown cursor guards against: a pre-allocated file
    /// (zero-filled by the allocator's fallback, which uses the same handle)
    /// leaves the OS cursor at `size`. `new` does not trust it (`p` starts as
    /// `None`), so the first write seeks to its own offset. Had `p` started as
    /// `Some(0)`, this chunk (whose range starts at 0) would be appended and the
    /// file would become `2 * size` bytes with a zero prefix.
    #[tokio::test]
    async fn test_new_resets_cursor_left_at_end_by_preallocation() {
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path().to_path_buf();
        let data: Vec<u8> = (0..16).collect();
        let mut std_file = temp_file.reopen().unwrap();
        // Model the zero-fill fallback: size the file and leave the cursor there.
        std_file.set_len(16).unwrap();
        std_file.seek(SeekFrom::End(0)).unwrap();

        let mut pusher = StdFilePusher::new(tokio::fs::File::from(std_file), 16, false)
            .await
            .unwrap();
        // A single chunk for the whole file. `p` starts as `None`, so this write
        // seeks to 0 instead of continuing from the pre-allocated file's end.
        pusher.push(&(0..16), Bytes::from(data.clone())).unwrap();
        pusher.flush().unwrap();

        let mut content = Vec::new();
        File::open(&path)
            .unwrap()
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content.len(), 16, "the file must not have been appended to");
        assert_eq!(content, data, "the chunk must land at offset 0");
    }

    #[tokio::test]
    async fn test_zero_size_lets_the_file_grow() {
        // `size == 0` is the documented "not pre-sized" mode: the file grows as
        // chunks land, so a range is not a bound there.
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path().to_path_buf();
        let mut pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 0, false)
            .await
            .unwrap();
        pusher.push(&(0..3), Bytes::from_static(b"abc")).unwrap();
        pusher.push(&(10..13), Bytes::from_static(b"xyz")).unwrap();
        pusher.flush().unwrap();
        let content = std::fs::read(&path).unwrap();
        assert_eq!(content.len(), 13, "the file must grow to the written end");
        assert_eq!(&content[..3], b"abc");
        assert_eq!(&content[10..], b"xyz");
    }

    #[tokio::test]
    async fn test_push_rejects_a_range_outside_the_file() {
        // The std pusher must not silently grow the file when a range does not
        // fit a known size, matching `MmapFilePusher`'s refusal instead of
        // writing past the configured size.
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = StdFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        let (err, unwritten) = pusher
            .push(&(8..13), Bytes::from_static(b"abcde"))
            .expect_err("a range past the file size must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(&unwritten[..], b"abcde");
        // A range whose length disagrees with the payload is refused too.
        assert!(pusher.push(&(0..2), Bytes::from_static(b"abc")).is_err());
        // The rejected writes did not touch the file.
        assert_eq!(temp_file.as_file().metadata().unwrap().len(), 10);
    }
}
