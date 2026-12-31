use crate::{Event, Tx};
use fast_down::{
    FileId,
    http::HttpError,
    reqwest::{BuildClientError, SmartRedirectClient},
};
use std::fmt;
use std::path::PathBuf;
use url::Url;

/// A URL rendered for logs and error messages: scheme, host, port and path
/// only. Userinfo and query are credentials in practice (a presigned download
/// URL signs with its query; a proxy URL can embed `user:password`).
pub(super) fn redacted_url(url: &Url) -> String {
    let mut cleaned = url.clone();
    let _ = cleaned.set_username("");
    let _ = cleaned.set_password(None);
    cleaned.set_query(None);
    cleaned.set_fragment(None);
    cleaned.to_string()
}

/// Keep only the fixed error-category prefix of a parser message, never a
/// dynamic value.
///
/// TOML's deserialization errors embed the offending value inside quoted or
/// backtick-delimited text (for example `invalid type: string "Bearer secret",
/// expected a map` or `unknown variant ..., expected one of ...`), and a
/// damaged `.fd` can put credentials in those positions. A value containing a
/// stray quote or backtick could close that delimiter early, so treating paired
/// delimiters as safe still leaks whatever follows the injected delimiter.
/// Instead the message is cut before the first quote, backtick or line break:
/// only the fixed category words before any value survive, and the line/column
/// location comes from [`decode_summary`] separately. The crate's own
/// deserializers likewise never interpolate raw field text.
fn sanitize_decode_message(message: &str) -> String {
    let end = message
        .find(['"', '\'', '`', '\n', '\r'])
        .unwrap_or(message.len());
    let mut out = String::with_capacity(end);
    for c in message[..end].chars() {
        out.push(if c.is_control() { ' ' } else { c });
    }
    out.trim_end().to_string()
}

/// A one-line, input-free description of a TOML decode error.
///
/// `toml::de::Error`'s own `Display` prints the offending source line, which
/// can contain credentials from a damaged `.fd` (headers, a presigned URL).
/// Only the location header and a sanitized parser message are safe to show.
fn decode_summary(error: &toml::de::Error) -> String {
    let rendered = error.to_string();
    let message = sanitize_decode_message(error.message());
    let message = message.trim();
    let location = rendered
        .lines()
        .next()
        .filter(|line| line.starts_with("TOML parse error at line "));
    match location {
        Some(location) if !message.is_empty() => format!("{location}: {message}"),
        Some(location) => location.to_string(),
        None => message.to_string(),
    }
}

/// Errors from loading, probing, or persisting a `.fd` state file.
///
/// `Debug` and `Display` are written by hand so that a damaged `.fd` cannot
/// leak its source text or credentials through the error, and so that URLs in
/// [`StateError::UrlChanged`] are shown without userinfo or query.
#[non_exhaustive]
pub enum StateError {
    /// No `.fd` state file exists at the given path.
    NotFound(PathBuf),
    /// The `.fd` exists but could not be read.
    Open(std::io::Error),
    /// The `.fd` could not be written.
    Save(std::io::Error),
    /// A completed run's `.fd` could not be removed.
    Remove(std::io::Error),
    /// The `.fd` contents are not valid TOML.
    ///
    /// The stored [`toml::de::Error`] is kept for API compatibility, but
    /// `Debug`/`Display` only show its location and a sanitized error category
    /// (never the source line or dynamic values), and
    /// [`std::error::Error::source`] returns `None` for it.
    Decode(toml::de::Error),
    /// The record could not be serialized to TOML.
    Encode(toml::ser::Error),
    /// The remote no longer matches the recorded identity.
    ///
    /// `local_file_size` is the size recorded in the `.fd`, except for a
    /// same-size record whose progress reaches past the remote size: there it
    /// is the highest recorded progress end, so the mismatch reports the
    /// oversized extent and [`StateError::force_safe`] stays false.
    FileChanged {
        /// Identity recorded in the `.fd`.
        local_file_id: FileId,
        /// Size recorded in the `.fd`, or the recorded progress end when it
        /// exceeds the recorded size.
        local_file_size: u64,
        /// Identity of the freshly prefetched remote.
        remote_file_id: FileId,
        /// Size of the freshly prefetched remote.
        remote_file_size: u64,
    },
    /// The recorded URL identifies a different resource than the requested URL.
    ///
    /// Scheme, host, port and path must match; the fragment is always ignored
    /// and the query is ignored too so a refreshed presigned URL can still
    /// resume. A different path, host, port or scheme cannot be resumed even
    /// when the remote size and identity headers happen to match.
    ///
    /// The URLs are redacted in `Display` and `Debug` (no userinfo or query).
    UrlChanged {
        /// URL recorded in the `.fd`.
        recorded: Url,
        /// URL the caller asked to resolve.
        requested: Url,
    },
    /// The `.part` file is shorter than the recorded progress.
    Truncated {
        /// Actual `.part` size on disk.
        actual_size: u64,
        /// Size implied by the recorded progress.
        recorded_size: u64,
    },
    /// The `.part` file is longer than the recorded progress when the run is
    /// about to be published.
    ///
    /// Only finalisation raises it: a completed run's recorded ranges cover the
    /// whole file, so the file's length must equal the highest recorded offset.
    /// A longer file holds bytes no chunk accounted for (something wrote to the
    /// `.part` while the session was open); renaming it would publish the
    /// trailing garbage as part of the download. A resume probe never reports
    /// this: in a partial run a pre-sized `.part` is legitimately longer than
    /// the recorded progress.
    PartGrew {
        /// Actual `.part` size on disk.
        actual_size: u64,
        /// Size implied by the recorded progress.
        recorded_size: u64,
    },
    /// The `.part` could not be measured, so its recorded progress cannot be
    /// verified.
    ///
    /// Not [`StateError::Truncated`] and not "nothing to continue": the file may
    /// still hold every recorded byte, and the failure is usually transient
    /// (permissions, a network share that went away, a sharing violation). The
    /// run refuses and keeps the state, so a later retry can resume from it
    /// instead of downloading the file again.
    PartUnreadable {
        /// Path of the `.part` that could not be measured.
        path: PathBuf,
        /// Why the metadata call failed.
        error: std::io::Error,
    },
    /// The server does not support ranged requests, so resume is impossible.
    NotResumable,
    /// The range probe never answered, so whether the server can resume is
    /// unknown.
    ///
    /// This is not [`StateError::NotResumable`]: the server may well serve
    /// ranges and the probe merely failed. Starting over would replace state
    /// that is probably still resumable, so what happens is the caller's policy
    /// ([`StartPolicy::probe_unknown`](crate::StartPolicy)).
    RangeProbeUnknown,
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => write!(f, ".fd not found: {}", path.display()),
            Self::Open(error) => write!(f, "failed to read .fd: {error}"),
            Self::Save(error) => write!(f, "failed to save .fd: {error}"),
            Self::Remove(error) => write!(f, "failed to remove .fd: {error}"),
            Self::Decode(error) => write!(f, "failed to decode .fd: {}", decode_summary(error)),
            Self::Encode(error) => write!(f, "failed to encode .fd: {error}"),
            Self::FileChanged {
                local_file_id,
                local_file_size,
                remote_file_id,
                remote_file_size,
            } => write!(
                f,
                "remote file changed, cannot resume\n  local:  size={local_file_size}, id={local_file_id:?}\n  remote: size={remote_file_size}, id={remote_file_id:?}"
            ),
            Self::UrlChanged {
                recorded,
                requested,
            } => write!(
                f,
                "the download URL changed, cannot resume\n  recorded:  {}\n  requested: {}",
                redacted_url(recorded),
                redacted_url(requested)
            ),
            Self::Truncated {
                actual_size,
                recorded_size,
            } => write!(
                f,
                "the .part was truncated: holds {actual_size} bytes, state records {recorded_size}"
            ),
            Self::PartGrew {
                actual_size,
                recorded_size,
            } => write!(
                f,
                "the .part is longer than the recorded progress: holds {actual_size} bytes, state records {recorded_size}"
            ),
            Self::PartUnreadable { path, error } => write!(
                f,
                "the .part could not be read ({error}), so its recorded progress cannot be verified: {}",
                path.display()
            ),
            Self::NotResumable => write!(f, "server does not support resumable (range) requests"),
            Self::RangeProbeUnknown => write!(
                f,
                "the server's range support could not be probed, so the recorded state may still be resumable"
            ),
        }
    }
}

impl fmt::Debug for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(path) => f.debug_tuple("NotFound").field(path).finish(),
            Self::Open(error) => f.debug_tuple("Open").field(error).finish(),
            Self::Save(error) => f.debug_tuple("Save").field(error).finish(),
            Self::Remove(error) => f.debug_tuple("Remove").field(error).finish(),
            Self::Decode(error) => f
                .debug_tuple("Decode")
                .field(&decode_summary(error))
                .finish(),
            Self::Encode(error) => f.debug_tuple("Encode").field(error).finish(),
            Self::FileChanged {
                local_file_id,
                local_file_size,
                remote_file_id,
                remote_file_size,
            } => f
                .debug_struct("FileChanged")
                .field("local_file_id", local_file_id)
                .field("local_file_size", local_file_size)
                .field("remote_file_id", remote_file_id)
                .field("remote_file_size", remote_file_size)
                .finish(),
            Self::UrlChanged {
                recorded,
                requested,
            } => f
                .debug_struct("UrlChanged")
                .field("recorded", &redacted_url(recorded))
                .field("requested", &redacted_url(requested))
                .finish(),
            Self::Truncated {
                actual_size,
                recorded_size,
            } => f
                .debug_struct("Truncated")
                .field("actual_size", actual_size)
                .field("recorded_size", recorded_size)
                .finish(),
            Self::PartGrew {
                actual_size,
                recorded_size,
            } => f
                .debug_struct("PartGrew")
                .field("actual_size", actual_size)
                .field("recorded_size", recorded_size)
                .finish(),
            Self::PartUnreadable { path, error } => f
                .debug_struct("PartUnreadable")
                .field("path", path)
                .field("error", error)
                .finish(),
            Self::NotResumable => f.write_str("NotResumable"),
            Self::RangeProbeUnknown => f.write_str("RangeProbeUnknown"),
        }
    }
}

impl From<toml::de::Error> for StateError {
    fn from(error: toml::de::Error) -> Self {
        Self::Decode(error)
    }
}

impl From<toml::ser::Error> for StateError {
    fn from(error: toml::ser::Error) -> Self {
        Self::Encode(error)
    }
}

impl From<std::io::Error> for StateError {
    fn from(error: std::io::Error) -> Self {
        Self::Open(error)
    }
}

impl std::error::Error for StateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(error)
            | Self::Save(error)
            | Self::Remove(error)
            | Self::PartUnreadable { error, .. } => Some(error),
            Self::Encode(error) => Some(error),
            // Do not expose the toml error: its Display carries the offending
            // `.fd` line, which may contain credentials.
            Self::Decode(_)
            | Self::NotFound(_)
            | Self::FileChanged { .. }
            | Self::UrlChanged { .. }
            | Self::Truncated { .. }
            | Self::PartGrew { .. }
            | Self::NotResumable
            | Self::RangeProbeUnknown => None,
        }
    }
}

impl StateError {
    /// Whether a forced resume ([`StartMode::Forced`](crate::StartMode::Forced))
    /// would be sound for this mismatch.
    ///
    /// A forced resume continues from the recorded ranges while ignoring a
    /// change in the remote's identity headers. That is safe only when the
    /// remote still has the **same size**: the byte layout is then unchanged, so
    /// the recorded ranges still describe the same bytes. This includes the
    /// recorded progress staying within that size: a record whose progress runs
    /// past a matching remote size reports the larger progress end as
    /// `local_file_size`, so it is not force-safe either.
    ///
    /// It is `false` for every other mismatch — a URL change, a size change
    /// (including a recorded size of 0 against a known remote size), a
    /// truncated `.part`, a server without range support, or an unreadable
    /// `.fd` — where continuing could splice two different files together or
    /// refetch the wrong span.
    #[must_use]
    pub const fn force_safe(&self) -> bool {
        matches!(
            self,
            Self::FileChanged {
                local_file_size,
                remote_file_size,
                ..
            } if *local_file_size == *remote_file_size
        )
    }
}

/// Errors from resolving a download plan ([`crate::State::build`]).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PlanError {
    /// The HTTP client could not be built.
    #[error("failed to build HTTP client: {0}")]
    BuildClient(#[from] BuildClientError),
    /// The prefetch request exhausted its retries.
    #[error(transparent)]
    Prefetch(HttpError<SmartRedirectClient>),
    /// The output path could not be computed.
    #[error(transparent)]
    GenPath(std::io::Error),
    /// A new download has nowhere to write: `save_dir` is empty and there is no
    /// `.fd` whose directory could be reused. Resuming a pinned state file does
    /// not need one.
    #[error(
        "save_dir is empty: a new download needs an output directory, while a \
         resumed .fd resolves its destination next to itself"
    )]
    MissingSaveDir,
    /// The `.fd` path is invalid (empty or without a file name), or names the
    /// same file as its `.part` or as the output.
    ///
    /// The `.part` is derived from the state path with `with_extension`, so a
    /// state path already ending in `.part` is its own partial file; and a
    /// `filename` equal to the `.fd`'s name makes the output the state file. The
    /// run would then overwrite its state with the download (or the finished
    /// file with its own `.fd`), so the plan is refused up front.
    #[error("{}", bad_state_path_message(.0))]
    BadStatePath(PathBuf),
}

/// The one description of an invalid or colliding `.fd`/`.part`/output triple.
///
/// Shared by [`PlanError`]'s `Display` and the [`Event::GenPathError`] that
/// [`PlanError::emit`] sends, so the two can never drift apart.
fn bad_state_path_message(path: &std::path::Path) -> String {
    format!(
        "the .fd path is invalid or collides with its .part or the output: {}",
        path.display()
    )
}

impl PlanError {
    /// Emit the [`Event`] that corresponds to this planning failure, so an
    /// observer sees the same `*Error` event it would during a resolve.
    ///
    /// The match is exhaustive on purpose: `PlanError` is `#[non_exhaustive]`
    /// only for downstream crates, so adding a variant fails to compile until it
    /// is mapped to an event here.
    pub fn emit(self, tx: &Tx) {
        let _ = match self {
            Self::BuildClient(e) => tx.send(Event::BuildClientError(e)),
            Self::Prefetch(e) => tx.send(Event::PrefetchError(e)),
            Self::GenPath(e) => tx.send(Event::GenPathError(e)),
            Self::MissingSaveDir => tx.send(Event::MissingSaveDir),
            // No dedicated event: a colliding `.fd`/`.part`/output is another
            // way of failing to resolve those paths, which is what
            // `GenPathError` reports.
            Self::BadStatePath(path) => tx.send(Event::GenPathError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                bad_state_path_message(&path),
            ))),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_changed(local_size: u64, remote_size: u64) -> StateError {
        StateError::FileChanged {
            local_file_id: fast_down::FileId::default(),
            local_file_size: local_size,
            remote_file_id: fast_down::FileId::default(),
            remote_file_size: remote_size,
        }
    }

    #[test]
    fn force_safe_only_when_identity_changed_but_size_matched() {
        assert!(
            file_changed(100, 100).force_safe(),
            "same size means the byte layout is unchanged, so a forced resume is sound"
        );
    }

    #[test]
    fn force_is_unsafe_when_the_size_changed() {
        assert!(
            !file_changed(100, 200).force_safe(),
            "a size change would splice two different files together"
        );
    }

    #[test]
    fn force_is_unsafe_for_every_other_mismatch() {
        assert!(
            !StateError::Truncated {
                actual_size: 1,
                recorded_size: 2
            }
            .force_safe()
        );
        assert!(!StateError::NotResumable.force_safe());
        assert!(
            !StateError::PartUnreadable {
                path: std::path::PathBuf::from("out.part"),
                error: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            }
            .force_safe(),
            "an unmeasurable .part cannot be proven to hold the recorded bytes"
        );
        assert!(!StateError::NotFound(std::path::PathBuf::from("x.fd")).force_safe());
        assert!(
            !StateError::UrlChanged {
                recorded: Url::parse("https://example.com/a.bin").unwrap(),
                requested: Url::parse("https://example.com/b.bin").unwrap(),
            }
            .force_safe(),
            "a different URL is a different resource, never force-resumable"
        );
    }

    #[test]
    fn url_changed_redacts_credentials_in_display_and_debug() {
        let recorded =
            Url::parse("https://alice:recorded-pass@example.com/a.bin?signature=old-sig").unwrap();
        let requested =
            Url::parse("https://bob:requested-pass@example.com/b.bin?signature=new-sig").unwrap();
        let error = StateError::UrlChanged {
            recorded,
            requested,
        };
        for rendered in [error.to_string(), format!("{error:?}")] {
            for secret in [
                "alice",
                "bob",
                "recorded-pass",
                "requested-pass",
                "old-sig",
                "new-sig",
            ] {
                assert!(
                    !rendered.contains(secret),
                    "URL credentials leaked as {secret}: {rendered}"
                );
            }
            assert!(rendered.contains("example.com/a.bin"), "{rendered}");
            assert!(rendered.contains("example.com/b.bin"), "{rendered}");
        }
    }

    #[test]
    fn decode_errors_redact_values_in_type_and_custom_messages() {
        let cases = [
            (
                "headers type",
                "url = \"https://example.com/f\"\n[config]\nheaders = \"Bearer header-secret\"\n",
                "header-secret",
                "invalid type",
            ),
            (
                "proxy type",
                "url = \"https://example.com/f\"\n[config]\nproxy = \"http://user:proxy-secret@example.com:8080\"\n",
                "proxy-secret",
                "unknown variant",
            ),
            (
                "downloaded_chunk",
                "url = \"https://example.com/f\"\n[config]\ndownloaded_chunk = \"token secret-range\"\n",
                "secret-range",
                "invalid range",
            ),
        ];
        for (name, text, secret, category) in cases {
            let toml_error =
                toml::from_str::<crate::Record>(text).expect_err("damaged .fd must fail to decode");
            let error = StateError::Decode(toml_error);
            let display = error.to_string();
            let debug = format!("{error:?}");
            for rendered in [&display, &debug] {
                assert!(
                    !rendered.contains(secret),
                    "{name} leaked {secret}: {rendered}"
                );
                assert!(
                    !rendered.contains("user"),
                    "{name} leaked a URL userinfo: {rendered}"
                );
                assert!(
                    rendered.contains(category),
                    "{name} lost its error category: {rendered}"
                );
                assert!(
                    rendered.contains("line "),
                    "{name} lost its line/column location: {rendered}"
                );
            }
        }
    }

    /// A backtick inside a field value can close the backticked span early.
    /// Truncating at the first delimiter keeps the category and location while
    /// hiding everything after the injected backtick, whether it came from a
    /// custom range error or serde's unknown-variant message.
    #[test]
    fn decode_errors_cannot_be_bypassed_with_backtick_injection() {
        let cases = [
            (
                "downloaded_chunk backtick",
                "url = \"https://example.com/f\"\n[config]\ndownloaded_chunk = \"0-1`SECRET\"\n",
                "invalid range",
            ),
            (
                "proxy backtick",
                "url = \"https://example.com/f\"\n[config]\nproxy = \"http://example.com:8080`SECRET\"\n",
                "unknown variant",
            ),
            (
                "write_method backtick",
                "url = \"https://example.com/f\"\n[config]\nwrite_method = \"Mmap`SECRET\"\n",
                "unknown variant",
            ),
        ];
        for (name, text, category) in cases {
            let toml_error =
                toml::from_str::<crate::Record>(text).expect_err("damaged .fd must fail to decode");
            let error = StateError::Decode(toml_error);
            let display = error.to_string();
            let debug = format!("{error:?}");
            for rendered in [&display, &debug] {
                assert!(
                    !rendered.contains("SECRET"),
                    "{name} leaked injected text: {rendered}"
                );
                assert!(
                    rendered.contains(category),
                    "{name} lost its error category: {rendered}"
                );
                assert!(
                    rendered.contains("line "),
                    "{name} lost its line/column location: {rendered}"
                );
            }
        }
    }

    #[test]
    fn damaged_fd_with_credentials_does_not_leak_source_in_error_output() {
        let damaged = "url = \"https://user:url-secret@example.com/f?token=query-secret\"\n\
                       [config]\nheaders = { Authorization = \"Bearer header-secret\"\n";
        let toml_error =
            toml::from_str::<toml::Value>(damaged).expect_err("damaged TOML must fail to parse");
        let error = StateError::Decode(toml_error);
        let display = error.to_string();
        let debug = format!("{error:?}");
        for rendered in [&display, &debug] {
            for secret in [
                "url-secret",
                "query-secret",
                "header-secret",
                "Authorization",
            ] {
                assert!(
                    !rendered.contains(secret),
                    "damaged .fd leaked {secret}: {rendered}"
                );
            }
            assert!(
                rendered.contains("line "),
                "error should still carry a line/column location: {rendered}"
            );
        }
        assert!(
            std::error::Error::source(&error).is_none(),
            "source() must not expose the toml error that carries the source text"
        );
    }

    /// `Display` and the event a plan failure emits describe the collision with
    /// the same words, from one helper.
    #[tokio::test]
    async fn bad_state_path_has_one_message() {
        let path = std::path::PathBuf::from("dir/out.part");
        let expected = bad_state_path_message(&path);
        assert_eq!(
            PlanError::BadStatePath(path.clone()).to_string(),
            expected,
            "the error and its event must agree"
        );

        let (tx, rx) = crate::create_channel();
        PlanError::BadStatePath(path).emit(&tx);
        drop(tx);
        if let Ok(Event::GenPathError(e)) = rx.recv().await {
            assert_eq!(e.to_string(), expected);
        } else {
            panic!("a colliding path must be reported as GenPathError");
        }
    }
}
