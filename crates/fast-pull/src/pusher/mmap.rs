//! Memory-mapped file pusher (feature `file`).

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use memmap2::MmapMut;

/// File pusher using memory-mapped I/O for zero-copy writes.
///
/// Delegates writes to the OS via `MmapMut`. The file size is fixed at
/// construction time via `file.set_len(size)`, which also **truncates or
/// extends** an existing file, so stale bytes past `size` do not survive.
/// On [`flush`](Pusher::flush) the mapping's dirty pages are pushed to the file
/// and the file is `fsync`ed only when `sync_all` was requested at construction;
/// otherwise writeback is left to the OS and no descriptor is kept.
///
/// # A full disk cannot be reported
///
/// `set_len` sets the file's length, not its allocated blocks. A later write to
/// a page the filesystem cannot back because the volume is full fails inside
/// the kernel, not in this pusher: on Unix the fault is a **`SIGBUS`** that
/// kills the process, and on Windows the allocation failure only surfaces during
/// deferred writeback. [`push`](Pusher::push) has no error path for either (its
/// only error is a range outside the mapping), and without `sync_all` the
/// [`flush`](Pusher::flush) is a no-op, so a run can finish believing it wrote
/// bytes that were never stored. Treat the mapped `size` as trusted — reserve it
/// first, or choose [`StdFilePusher`](crate::StdFilePusher), whose writes report
/// `ENOSPC` as a normal error — whenever the size or the free space cannot be
/// relied on.
pub struct MmapFilePusher {
    /// Must drop before `file`: the mapping releases its view of the file's
    /// pages, and closing the descriptor first would be the wrong order on
    /// Windows.
    mmap: MmapMut,
    /// The file the mapping belongs to, kept only when `sync_all` opted in to
    /// a per-flush `fsync`. Without it the mapping still holds the pages, so no
    /// descriptor is needed and none is retained.
    file: Option<std::fs::File>,
    listener: Option<ProgressListener>,
}

impl std::fmt::Debug for MmapFilePusher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MmapFilePusher")
            .field("sync_all", &self.file.is_some())
            .finish_non_exhaustive()
    }
}
impl MmapFilePusher {
    /// # Errors
    /// 1. Returns an error if `fs::set_len` fails.
    /// 2. Returns an error if `MmapMut::map_mut` fails.
    ///
    /// Takes the file by value: the mapping and the later `sync_all` both need
    /// it, and owning it here means a cancelled build future cannot close a
    /// borrowed descriptor while the mapping task is still queued.
    pub async fn new(file: tokio::fs::File, size: u64, sync_all: bool) -> std::io::Result<Self> {
        file.set_len(size).await?;
        // Convert before the blocking hop: `spawn_blocking` cannot await, and
        // `set_len` has already flushed any pending async write state.
        let file = file.into_std().await;
        // The file is moved into the blocking closure and comes back out with
        // the mapping. The mapping does not own the descriptor (on Unix it is a
        // plain view of the file's pages), so the `File` is returned alongside
        // it: `flush` can then call `sync_all` on the very file that was mapped,
        // and the descriptor stays open until this function decides whether to
        // keep it.
        let (mmap, file) = tokio::task::spawn_blocking(move || {
            // SAFETY: the file is owned by this closure and stays open for the
            // whole call; the mapping is created while that descriptor is alive.
            // The mapping itself does not keep the file object referenced (on
            // Unix it does not), which is why the descriptor is returned and
            // kept for as long as the caller asks for `sync_all`.
            let mmap = unsafe { MmapMut::map_mut(&file) }?;
            Ok::<_, std::io::Error>((mmap, file))
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(Self {
            mmap,
            // Keep the descriptor only when a per-flush `fsync` was asked for;
            // the mapping alone keeps the pages reachable otherwise.
            file: sync_all.then_some(file),
            listener: None,
        })
    }
}

impl Pusher for MmapFilePusher {
    type Error = std::io::Error;

    fn set_listener(&mut self, cb: ProgressListener) {
        self.listener = Some(cb);
    }

    fn push(&mut self, range: &ProgressEntry, bytes: Bytes) -> Result<(), (Self::Error, Bytes)> {
        // Convert once, then let `get_mut` answer the bounds question: a range
        // past `usize` (a 32-bit target), reversed, or past the mapping is all
        // `None`. The payload length is the one check left.
        let slice = usize::try_from(range.start)
            .ok()
            .zip(usize::try_from(range.end).ok())
            .and_then(|(start, end)| self.mmap.get_mut(start..end))
            .filter(|slice| slice.len() == bytes.len());
        let Some(slice) = slice else {
            // A caller-supplied range is a contract violation, not a transient
            // write failure: the engine retries a returned error, so this branch
            // must stay unreachable for ranges derived from the mapped size.
            return Err((
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "push range does not match the mapped file",
                ),
                bytes,
            ));
        };
        // A zero-length push is a no-op, like it is for every sink, but only
        // after the range check: an empty payload must not make an invalid
        // range acceptable. `MemPusher` checks first too.
        if bytes.is_empty() {
            return Ok(());
        }
        slice.copy_from_slice(&bytes);
        if let Some(l) = &mut self.listener {
            l(range.clone());
        }
        Ok(())
    }
    /// With `sync_all` the dirty pages are `msync`ed and the file `fsync`ed, so
    /// the bytes survive a crash. Without it this is a no-op, as before:
    /// writeback is left to the OS, the data is visible through the page cache
    /// either way, and a rename does not need it on disk — so the common path
    /// stays off a per-flush syscall and keeps no descriptor open.
    fn flush(&mut self) -> Result<(), Self::Error> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        self.mmap.flush()?;
        file.sync_all()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::{fs::File, io::Read, vec::Vec};
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn test_rand_file_pusher() {
        // Create a temp file for testing
        let temp_file = NamedTempFile::new().unwrap();
        let file_path = temp_file.path();

        // Initialize MmapFilePusher with a file size of 10 bytes
        let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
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
    async fn test_debug_and_sync_all_flush() {
        // The `Debug` impl and the `sync_all == true` branch of `flush`.
        let temp_file = NamedTempFile::new().unwrap();
        let file_path = temp_file.path().to_path_buf();
        let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 10, true)
            .await
            .unwrap();
        let _ = format!("{pusher:?}");
        pusher.push(&(2..5), b"234"[..].into()).unwrap();
        pusher.flush().unwrap();
        let mut file_content = Vec::new();
        File::open(&file_path)
            .unwrap()
            .read_to_end(&mut file_content)
            .unwrap();
        assert_eq!(file_content, b"\0\x00234\0\0\0\0\0");
    }

    #[tokio::test]
    async fn test_listener_invoked_on_push() {
        // `set_listener` stores the callback and `push` invokes it.
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        let seen = Arc::new(Mutex::new(None::<ProgressEntry>));
        let seen2 = seen.clone();
        pusher.set_listener(Box::new(move |r| {
            *seen2.lock().unwrap() = Some(r);
        }));
        pusher.push(&(2..5), b"234"[..].into()).unwrap();
        assert_eq!(*seen.lock().unwrap(), Some(2..5));
    }

    #[tokio::test]
    async fn test_mmap_pusher_rejects_a_range_outside_the_mapping() {
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        let (err, unwritten) = pusher
            .push(&(8..13), Bytes::from_static(b"abcde"))
            .expect_err("a range past the mapping must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(&unwritten[..], b"abcde", "the caller keeps its bytes");

        // A range whose length disagrees with the payload is refused too.
        assert!(pusher.push(&(0..2), Bytes::from_static(b"abc")).is_err());
    }

    #[tokio::test]
    async fn test_empty_push_is_a_noop_but_validates_the_range() {
        let temp_file = NamedTempFile::new().unwrap();
        let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        pusher.push(&(0..0), Bytes::new()).unwrap();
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
    async fn test_mmap_pusher_zero_length_file() {
        // An empty download (size == 0) must still construct a usable
        // pusher. `MmapMut::map_mut` on a zero-length file returns EINVAL on Unix,
        // so this probes whether `new(0)` is a latent break for 0-byte resources.
        let temp_file = NamedTempFile::new().unwrap();
        let result = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 0, false).await;
        assert!(
            result.is_ok(),
            "zero-length download should construct an mmap pusher, got: {result:?}"
        );
    }
}
