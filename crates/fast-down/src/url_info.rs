//! Resolution of downloadable-resource metadata from an initial HTTP request.
//!
//! An HTTP metadata prefetch (the `http` module's `Prefetch`, not
//! `FastDownPuller`, which only pulls) produces a [`UrlInfo`] describing the
//! resource (size, name, content type, range support)
//! together with a [`FileId`] (derived from the `ETag` / `Last-Modified`
//! headers) used to detect when a previously-downloaded file is still valid for
//! incremental/resumable downloads.

use std::sync::Arc;
use url::Url;

/// Metadata about a downloadable resource, gathered from the initial HTTP request.
///
/// Includes file size, filename, content type, range support, and file identity
/// (`ETag` / `Last-Modified`) for incremental downloads.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone)]
pub struct UrlInfo {
    /// Total size of the resource in bytes.
    ///
    /// Taken from the metadata response's `Content-Length`; when that response
    /// is chunked and declares no length, from the complete length in the range
    /// probe's `Content-Range`. `0` when neither names one.
    pub size: u64,
    /// The suggested filename, exactly as resolved from the response.
    ///
    /// The first non-empty of: the `Content-Disposition` `filename*`, its
    /// `filename`, the percent-decoded last URL path segment, the host with dots
    /// replaced by underscores, and finally the full URL with dots replaced.
    /// Sanitize invalid characters before using it as a path.
    #[cfg_attr(
        feature = "sanitize-filename",
        doc = "Use the [`UrlInfo::filename()`] method to sanitize the filename"
    )]
    #[cfg_attr(
        not(feature = "sanitize-filename"),
        doc = "Enable the `sanitize-filename` feature to use the `filename()` method for sanitization."
    )]
    pub raw_name: String,
    /// What the range probe learned, including the case where it could not
    /// determine range support at all.
    ///
    /// A failed probe is not a "no ranges" answer: a server that ignores ranges
    /// answers the request without a `Content-Range`, while a probe that errors
    /// or times out tells us nothing. Callers that would overwrite resumable
    /// state must therefore treat [`RangeProbe::Unknown`] differently from
    /// [`RangeProbe::Unsupported`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub range_probe: RangeProbe,
    /// Whether the resource can be downloaded with the optimized fast (multi-chunk) path.
    pub fast_download: bool,
    /// The URL the response was actually served from, after any redirects.
    pub final_url: Url,
    /// Stable identity of the file, used to validate incremental/resumable downloads.
    pub file_id: FileId,
    /// The `Content-Type` header value, if the server provided one.
    pub content_type: Option<String>,
}

impl std::fmt::Debug for UrlInfo {
    /// Redacts `final_url` through `crate::redact::redacted_url`: userinfo and
    /// fragment are dropped and query values are hidden (a presigned download URL
    /// carries its signature in the query). The remaining fields are not
    /// credentials and are printed normally.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UrlInfo")
            .field("size", &self.size)
            .field("raw_name", &self.raw_name)
            .field("range_probe", &self.range_probe)
            .field("fast_download", &self.fast_download)
            .field("final_url", &crate::redact::redacted_url(&self.final_url))
            .field("file_id", &self.file_id)
            .field("content_type", &self.content_type)
            .finish()
    }
}

/// The outcome of the `bytes=0-0` range probe.
///
/// The probe only decides whether the multi-chunk fast path and resuming are
/// possible, so a failed probe must not be mistaken for a server that refuses
/// ranges: the former says nothing about the resource, the latter is an answer.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum RangeProbe {
    /// The server answered the ranged request with the `bytes 0-0` value the
    /// probe asked for; the complete length may be omitted.
    Supported,
    /// The server did not answer with a usable ranged body: the answer carried
    /// no `Content-Range`, its range was not the requested `0-0`, or its body
    /// was content-coded and could not serve byte offsets.
    ///
    /// Also reported when the caller disables the probe
    /// (`PrefetchOptions::probe_attempts == 0`): range support was then never
    /// checked, so this is not the server refusing ranges.
    Unsupported,
    /// No attempt produced an answer (transport error, non-success status or
    /// timeout), so range support is unknown.
    #[default]
    Unknown,
}

#[cfg(feature = "sanitize-filename")]
impl UrlInfo {
    /// The suggested filename, sanitized for filesystem use and truncated to 255.
    #[must_use]
    pub fn filename(&self) -> String {
        path_helper::sanitize_filename(&self.raw_name, 255)
    }
}

/// File identity used for incremental and resumable downloads.
///
/// Combines the `ETag` and `Last-Modified` headers into a stable identifier.
/// Two downloads of the same logical file share a [`FileId`] only if neither
/// header changed, which lets the engine resume instead of re-downloading.
///
/// Deliberately **not** `PartialEq`/`Eq`: two identities with the same content
/// but different *presence* of a validator would compare unequal, which is not
/// the question a caller should be asking. Use [`FileId::matches`], which
/// compares a field only when both sides carry it.
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Debug, Clone, Default)]
pub struct FileId {
    /// The `ETag` header value, if present.
    pub etag: Option<Arc<str>>,
    /// The `Last-Modified` header value, if present.
    pub last_modified: Option<Arc<str>>,
}

impl FileId {
    /// Build a [`FileId`] from borrowed header values, copying them into `Arc<str>`.
    pub fn new(etag: Option<&str>, last_modified: Option<&str>) -> Self {
        Self {
            etag: etag.map(Arc::from),
            last_modified: last_modified.map(Arc::from),
        }
    }

    /// Whether this identity can still describe the same resource as `other`.
    ///
    /// Neither header has to appear on every response: a server may send
    /// `Last-Modified` on the metadata `200` and omit it from the ranged `206`
    /// replies, or send no validator at all. A field is therefore compared only
    /// when both sides carry one — an absent value says nothing about the
    /// resource while a present one that differs says it changed. When neither
    /// field exists on both sides there is nothing to compare, so the two
    /// identities match.
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        fn field_matches(left: Option<&Arc<str>>, right: Option<&Arc<str>>) -> bool {
            match (left, right) {
                (Some(left), Some(right)) => left == right,
                _ => true,
            }
        }
        field_matches(self.etag.as_ref(), other.etag.as_ref())
            && field_matches(self.last_modified.as_ref(), other.last_modified.as_ref())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn file_id_new() {
        let f = FileId::new(Some("abc"), Some("def"));
        assert_eq!(f.etag, Some(Arc::from("abc")));
        assert_eq!(f.last_modified, Some(Arc::from("def")));
    }

    #[test]
    fn file_id_none_fields() {
        let f = FileId::new(None, None);
        assert_eq!(f.etag, None);
        assert_eq!(f.last_modified, None);
    }

    #[test]
    fn file_id_matches_compares_only_the_fields_both_sides_carry() {
        // A validator present on one side only says nothing about the resource:
        // servers routinely send `Last-Modified` on the `200` and omit it from the
        // ranged `206` replies.
        assert!(FileId::new(None, Some("lm")).matches(&FileId::new(None, None)));
        assert!(FileId::new(None, None).matches(&FileId::new(Some("v1"), None)));
        // A field both sides carry must be equal.
        assert!(FileId::new(Some("v1"), Some("lm")).matches(&FileId::new(Some("v1"), None)));
        assert!(!FileId::new(Some("v1"), None).matches(&FileId::new(Some("v2"), None)));
        assert!(
            !FileId::new(Some("v1"), Some("lm")).matches(&FileId::new(Some("v1"), Some("lm2")))
        );
        // With no validator on either side there is nothing to compare, so the
        // identities match.
        assert!(FileId::new(None, None).matches(&FileId::new(None, None)));
        // It is symmetric.
        assert!(FileId::new(None, Some("lm")).matches(&FileId::new(None, None)));
        assert!(FileId::new(None, None).matches(&FileId::new(None, Some("lm"))));
    }

    #[test]
    fn url_info_filename_sanitizes() {
        #![allow(unused_variables)]
        let info = UrlInfo {
            size: 10,
            raw_name: "a/b:c*?.txt".to_string(),
            range_probe: RangeProbe::Supported,
            fast_download: true,
            final_url: Url::parse("http://example.com/x").unwrap(),
            file_id: FileId::default(),
            content_type: Some("text/plain".to_string()),
        };
        #[cfg(feature = "sanitize-filename")]
        {
            let name = info.filename();
            assert_ne!(name, "");
            assert!(!name.contains(['/', ':', '*', '?']));
        }
    }

    /// Verifies that truncating a long multi-byte (UTF-8) filename never splits
    /// a character: `path_helper::sanitize_filename` truncates by UTF-16 units on
    /// Windows and by bytes with a char-boundary fallback on Unix, so the result
    /// stays valid UTF-8, keeps the extension, and contains no replacement char.
    #[test]
    #[cfg(feature = "sanitize-filename")]
    fn filename_long_utf8_is_not_split() {
        let info = UrlInfo {
            size: 0,
            raw_name: format!("{}.mp4", "中文文件名".repeat(100)),
            range_probe: RangeProbe::Unsupported,
            fast_download: false,
            final_url: Url::parse("http://example.com/x").unwrap(),
            file_id: FileId::default(),
            content_type: None,
        };
        let name = info.filename();
        assert!(
            std::path::Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")),
            "extension lost: {name}"
        );
        assert_ne!(name, "");
        assert!(
            !name.contains('\u{fffd}'),
            "replacement char indicates a split code point: {name}"
        );
    }

    #[test]
    fn debug_redacts_final_url_credentials_but_keeps_host_and_path() {
        let info = UrlInfo {
            size: 42,
            raw_name: "file.bin".to_string(),
            range_probe: RangeProbe::Supported,
            fast_download: true,
            final_url: Url::parse(
                "https://alice:hunter2@example.com:8443/path/file.bin?X-Amz-Signature=secret",
            )
            .unwrap(),
            file_id: FileId::new(Some("etag"), None),
            content_type: Some("application/octet-stream".to_string()),
        };
        let shown = format!("{info:?}");
        assert!(
            !shown.contains("?X-Amz-Signature=secret") && !shown.contains("secret"),
            "Debug leaked the URL query value: {shown}"
        );
        assert!(
            !shown.contains("alice") && !shown.contains("hunter2"),
            "Debug leaked the URL userinfo: {shown}"
        );
        assert!(
            shown.contains("example.com") && shown.contains("/path/file.bin"),
            "Debug lost the host or path: {shown}"
        );
        assert!(
            shown.contains("file.bin") && shown.contains("42"),
            "non-URL fields must still be shown: {shown}"
        );
    }

    /// Documents the current behavior for an empty `raw_name`: `filename()`
    /// returns an empty string. In practice `prefetch::get_filename` always falls
    /// back to the URL host/string so `raw_name` is non-empty, but `filename()`
    /// itself performs no non-empty guarantee.
    #[test]
    #[cfg(feature = "sanitize-filename")]
    fn filename_empty_raw_name_yields_empty() {
        let info = UrlInfo {
            size: 0,
            raw_name: String::new(),
            range_probe: RangeProbe::Unsupported,
            fast_download: false,
            final_url: Url::parse("http://example.com/x").unwrap(),
            file_id: FileId::default(),
            content_type: None,
        };
        assert_eq!(info.filename(), "");
    }
}
