//! Shared redaction of URLs for logs and error messages.

use url::Url;

/// A URL rendered for logs: scheme, host, port, path, and query parameter names
/// with their values hidden as `<redacted>`.
///
/// Userinfo, query values, and the fragment are credentials in practice: a
/// presigned download URL signs with its query, and a proxy URL can embed
/// `user:password`. The parameter names are kept so a log line still shows the
/// shape of the URL without exposing any value.
pub fn redacted_url(url: &Url) -> String {
    let mut cleaned = url.clone();
    let _ = cleaned.set_username("");
    let _ = cleaned.set_password(None);
    cleaned.set_query(None);
    cleaned.set_fragment(None);
    let base = cleaned.to_string();
    let Some(query) = url.query().filter(|query| !query.is_empty()) else {
        return base;
    };
    let redacted = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) => format!("{name}=<redacted>"),
            None => format!("{pair}=<redacted>"),
        })
        .collect::<Vec<_>>()
        .join("&");
    if redacted.is_empty() {
        base
    } else {
        format!("{base}?{redacted}")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::redacted_url;
    use url::Url;

    #[test]
    fn redacted_url_keeps_query_names_and_hides_values() {
        let url = Url::parse(
            "https://alice:hunter2@example.com:8443/path/file.bin?token=secret&x=1&flag#frag",
        )
        .unwrap();
        let shown = redacted_url(&url);
        assert_eq!(
            shown,
            "https://example.com:8443/path/file.bin?token=<redacted>&x=<redacted>&flag=<redacted>"
        );
        for secret in ["alice", "hunter2", "secret", "frag"] {
            assert!(
                !shown.contains(secret),
                "redacted_url leaked {secret:?}: {shown}"
            );
        }
    }
}
