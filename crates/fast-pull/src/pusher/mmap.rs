//! Memory-mapped file pusher (feature `file`).

use crate::{ProgressEntry, ProgressListener, Pusher};
use bytes::Bytes;
use memmap2::MmapMut;

/// File pusher using memory-mapped I/O instead of per-write syscalls.
///
/// Delegates writes to the OS via `MmapMut` (each `push` copies its bytes into
/// the mapping). The file size is fixed at
/// construction time via `file.set_len(size)`, which also **truncates or
/// extends** an existing file, so stale bytes past `size` do not survive.
/// On [`flush`](Pusher::flush) the mapping's dirty pages are pushed to the file
/// and the file is `fsync`ed only when `sync_all` was requested at construction;
/// otherwise writeback is left to the OS and no descriptor is kept.
///
/// # The file must not be changed while mapped
///
/// Creating a file-backed mapping carries a precondition this type cannot
/// enforce: **the underlying file must not be modified or truncated by any
/// other handle or process for as long as the pusher is alive.** `memmap2` makes
/// file-backed maps unsafe for exactly that reason; [`new`](Self::new) stays a
/// safe function for API compatibility, so the obligation is on the caller.
///
/// This type guarantees only that it does not write through a second handle of
/// its own: it takes the file by value, never clones or reopens it, and keeps a
/// descriptor only for [`flush`](Pusher::flush)'s `sync_all` when `sync_all` was
/// requested. Any alias another handle obtained with `try_clone` or by reopening
/// the path, and any separate process, is outside its control. If a handle
/// truncates the file while the mapping is alive, touching pages past the new
/// end faults — `SIGBUS` on Unix, an access violation on Windows — which
/// terminates the process; modifying bytes in place through another handle
/// violates the mapping's aliasing contract as well (undefined behaviour per
/// `memmap2`), even when the length is unchanged. Callers must therefore keep
/// exclusive access to the file for as long as the pusher exists.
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
    /// # The file must not change while mapped
    ///
    /// The caller must guarantee that no other handle or process modifies or
    /// truncates the file while the returned pusher is alive; see the
    /// type-level documentation for why. Violating this precondition can crash
    /// the process with `SIGBUS` or an access violation, or cause undefined
    /// behaviour.
    ///
    /// # Errors
    /// 1. Returns an error if `size` does not fit in `usize` (possible on
    ///    32-bit targets).
    /// 2. Returns an error if `fs::set_len` fails.
    /// 3. Returns an error if the file's length is not `size` when the mapping
    ///    is created, for example because another handle changed it after
    ///    `set_len`.
    /// 4. Returns an error if `MmapOptions::map_mut` fails.
    ///
    /// Takes the file by value: the mapping and the later `sync_all` both need
    /// it, and owning it here means a cancelled build future cannot close a
    /// borrowed descriptor while the mapping task is still queued.
    pub async fn new(file: tokio::fs::File, size: u64, sync_all: bool) -> std::io::Result<Self> {
        // Reject a size the address space cannot represent before touching the
        // file. On 64-bit targets this conversion is infallible.
        let len = usize::try_from(size).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("mapped file size {size} does not fit in usize"),
            )
        })?;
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
            // Another handle or process may have changed the file between
            // `set_len` and the map. Refuse to map unless its length still
            // matches `size`, and map exactly `size` rather than whatever
            // length the file happens to have now.
            check_file_len(&file, size)?;
            // SAFETY: the descriptor is owned by this closure and stays open
            // for the whole call. The rest of `memmap2`'s contract is the
            // caller's obligation documented on the type: no other handle or
            // process may modify or truncate the file while the mapping lives,
            // and this type opens no write handle of its own. The mapping does
            // not keep the file object referenced (on Unix it does not), which
            // is why the descriptor is returned and kept for as long as the
            // caller asks for `sync_all`.
            let mmap = unsafe { memmap2::MmapOptions::new().len(len).map_mut(&file) }?;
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

/// Verify that the file still has the length `new` asked for before mapping
/// it, so the mapping is never sized from a changed file.
fn check_file_len(file: &std::fs::File, size: u64) -> std::io::Result<()> {
    let actual = file.metadata()?.len();
    if actual != size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file length changed while mapping: expected {size} bytes, found {actual}"),
        ));
    }
    Ok(())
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
    /// stays off a per-flush syscall and keeps no descriptor open. A
    /// zero-length mapping has no pages to sync, so only `sync_all` runs.
    fn flush(&mut self) -> Result<(), Self::Error> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        // `msync` of zero bytes is not portable across Unix targets; an empty
        // mapping has nothing to write back, and memmap2 already skips the view
        // flush on Windows. The file still gets its `sync_all`.
        if !self.mmap.is_empty() {
            self.mmap.flush()?;
        }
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
        // An empty download (size == 0) must construct and flush a usable
        // pusher whether or not `sync_all` was requested: `MmapOptions::len(0)`
        // yields an empty mapping, `flush` must succeed, the empty payload for
        // the empty range is valid, and every other range or payload length is
        // rejected as `InvalidInput`.
        for sync_all in [false, true] {
            let temp_file = NamedTempFile::new().unwrap();
            let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 0, sync_all)
                .await
                .unwrap_or_else(|err| {
                    panic!("zero-length pusher (sync_all={sync_all}) failed: {err}")
                });
            pusher.flush().unwrap_or_else(|err| {
                panic!("zero-length flush (sync_all={sync_all}) failed: {err}")
            });
            pusher.push(&(0..0), Bytes::new()).unwrap();
            let reversed = ProgressEntry { start: 1, end: 0 };
            let (err, _) = pusher
                .push(&reversed, Bytes::new())
                .expect_err("a reversed range must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let (err, _) = pusher
                .push(&(0..1), Bytes::new())
                .expect_err("a range past the empty mapping must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            let (err, unwritten) = pusher
                .push(&(0..0), Bytes::from_static(b"x"))
                .expect_err("a non-empty payload for an empty range must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(&unwritten[..], b"x");
        }
    }

    #[tokio::test]
    async fn test_mmap_pusher_truncates_existing_file_to_size() {
        // `new` fixes both the file and the mapping at `size`: bytes past it
        // from a longer pre-existing file are cut off, and ranges are bounded
        // by `size`, not by the file's old length.
        let temp_file = NamedTempFile::new().unwrap();
        let file_path = temp_file.path().to_path_buf();
        std::fs::write(&file_path, vec![b'x'; 32]).unwrap();
        let mut pusher = MmapFilePusher::new(temp_file.reopen().unwrap().into(), 10, false)
            .await
            .unwrap();
        assert_eq!(std::fs::metadata(&file_path).unwrap().len(), 10);
        assert_eq!(std::fs::read(&file_path).unwrap(), vec![b'x'; 10]);
        let (err, _) = pusher
            .push(&(8..11), Bytes::from_static(b"abc"))
            .expect_err("a range past the new size must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        pusher.push(&(2..5), Bytes::from_static(b"234")).unwrap();
        pusher.flush().unwrap();
        assert_eq!(std::fs::read(&file_path).unwrap(), b"xx234xxxxx");
    }

    #[test]
    fn test_mmap_pusher_rejects_file_length_mismatch() {
        // The pre-map check inside the blocking closure returns `InvalidData`
        // if another handle changed the file between `set_len` and the map.
        let temp_file = NamedTempFile::new().unwrap();
        temp_file.as_file().set_len(9).unwrap();
        let err = check_file_len(temp_file.as_file(), 10)
            .expect_err("a shorter file must be rejected before mapping");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        temp_file.as_file().set_len(10).unwrap();
        check_file_len(temp_file.as_file(), 10).unwrap();
    }
}
