//! One normalization behind every "is this the same file?" question.
//!
//! Two places need to decide it: the `.fd` claim (does another run already own
//! this pair?) and plan validation (do the `.fd`, its `.part` and the output
//! name three different files?). They must agree, so they share one key.

use path_helper::comparable;
use std::path::{Path, PathBuf};

/// Normalize `path` into the key that every spelling of one location shares.
///
/// `soft_canonicalize` folds `.`/`..` and resolves symlinks in the part of the
/// path that exists, without requiring the whole path to exist. Windows and
/// macOS compare paths case-insensitively by default, so the key is lowercased
/// there too: `./out.fd`, `dir/../out.fd` and `OUT.FD` name one pair and share
/// one lock. On macOS the key is additionally Unicode-normalized to NFC
/// (through CoreFoundation, since no extra crate dependency is added), so
/// canonically equivalent composed/decomposed names share one key too.
///
/// Its answer still has two Windows spellings: verbatim (`\\?\C:\…`), or
/// simplified without the prefix when the `dunce` feature is on — and that
/// feature is not ours to hold still, since a crate that depends on us can switch
/// it on for the whole build. `comparable` folds both spellings onto one, so the
/// key, and the lock name hashed from it, does not depend on how the dependency
/// happened to be built.
pub fn path_key(path: &Path) -> PathBuf {
    let resolved =
        soft_canonicalize::soft_canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key = comparable(&resolved);
    // Windows and macOS compare paths case-insensitively by default, so `OUT.FD`
    // and `out.fd` name the same pair and must share one lock.
    #[cfg(windows)]
    let key = PathBuf::from(key.to_string_lossy().to_lowercase());
    // macOS file systems also treat canonically equivalent Unicode spellings
    // (NFC vs NFD) as the same name.
    #[cfg(target_os = "macos")]
    let key = {
        let lowered = key.to_string_lossy().to_lowercase();
        PathBuf::from(normalize_nfc(&lowered))
    };
    key
}

/// Canonical Unicode normalization (NFC) through CoreFoundation on macOS.
#[cfg(target_os = "macos")]
fn normalize_nfc(text: &str) -> String {
    use std::ffi::c_void;
    use std::os::raw::c_long;

    type CFAllocatorRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFMutableStringRef = *mut c_void;

    #[repr(C)]
    struct CFRange {
        location: c_long,
        length: c_long,
    }

    const UTF8: u32 = 0x0800_0100;
    const NFC: c_long = 2;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: c_long,
            encoding: u32,
            is_external: u8,
        ) -> CFStringRef;
        fn CFStringCreateMutableCopy(
            alloc: CFAllocatorRef,
            max_length: c_long,
            string: CFStringRef,
        ) -> CFMutableStringRef;
        fn CFStringNormalize(string: CFMutableStringRef, form: c_long);
        fn CFStringGetLength(string: CFStringRef) -> c_long;
        fn CFStringGetMaximumSizeForEncoding(length: c_long, encoding: u32) -> c_long;
        fn CFStringGetBytes(
            string: CFStringRef,
            range: CFRange,
            encoding: u32,
            loss_byte: u8,
            is_external: u8,
            buffer: *mut u8,
            max_buf_len: c_long,
            used_buf_len: *mut c_long,
        ) -> c_long;
        fn CFRelease(cf: *const c_void);
    }

    let Ok(input_len) = c_long::try_from(text.len()) else {
        return text.to_string();
    };
    // SAFETY: pointers come from CoreFoundation calls and are checked for null;
    // buffers are sized from CFStringGetMaximumSizeForEncoding before writing.
    unsafe {
        let cf = CFStringCreateWithBytes(std::ptr::null(), text.as_ptr(), input_len, UTF8, 0);
        if cf.is_null() {
            return text.to_string();
        }
        let mutable = CFStringCreateMutableCopy(std::ptr::null(), 0, cf);
        CFRelease(cf);
        if mutable.is_null() {
            return text.to_string();
        }
        CFStringNormalize(mutable, NFC);
        let length = CFStringGetLength(mutable);
        if length == 0 {
            CFRelease(mutable.cast_const());
            return String::new();
        }
        let max_len = CFStringGetMaximumSizeForEncoding(length, UTF8);
        if max_len <= 0 {
            CFRelease(mutable.cast_const());
            return text.to_string();
        }
        let mut buffer = vec![0u8; max_len as usize];
        let mut used = 0;
        let converted = CFStringGetBytes(
            mutable,
            CFRange {
                location: 0,
                length,
            },
            UTF8,
            0,
            0,
            buffer.as_mut_ptr(),
            max_len,
            &mut used,
        );
        CFRelease(mutable.cast_const());
        if converted == 0 {
            return text.to_string();
        }
        let used = usize::try_from(used).unwrap_or(0);
        buffer.truncate(used.min(buffer.len()));
        String::from_utf8(buffer).unwrap_or_else(|_| text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key must not carry the extended-length prefix: with the `dunce`
    /// feature on, `soft_canonicalize` answers `C:\…` instead, and a caller can
    /// turn that feature on for us.
    #[cfg(windows)]
    #[test]
    fn verbatim_and_plain_spellings_share_one_key() {
        assert_eq!(
            path_key(Path::new(r"\\?\C:\dl\a.fd")),
            path_key(Path::new(r"C:\dl\a.fd"))
        );
    }

    /// Dot segments are folded before the key is formed, so a roundabout spelling
    /// cannot open a second pair.
    #[test]
    fn dot_segments_share_one_key() {
        let dir = std::env::temp_dir().join("fd_path_key_dot");
        assert_eq!(
            path_key(&dir.join(".").join("a.fd")),
            path_key(&dir.join("a.fd"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unicode_composition_variants_share_one_key() {
        // "é" as precomposed U+00E9 versus "e" + U+0301.
        let composed = std::path::Path::new("caf\u{00e9}.fd");
        let decomposed = std::path::Path::new("cafe\u{0301}.fd");
        assert_eq!(path_key(composed), path_key(decomposed));
    }
}
