//! Shared redaction of URLs for logs and error messages.

use url::Url;

/// A URL rendered for logs: scheme, host, port, path, and query parameter names
/// with their values hidden as `<redacted>`.
///
/// Userinfo, query values, and the fragment are credentials in practice: a
/// presigned download URL signs with its query, and a proxy URL can embed
/// `user:password`. The parameter names are kept so a log line still shows the
/// shape of the URL without exposing any value; a query segment without `=`
/// has no parameter name to keep, so it is replaced as a whole (it is often a
/// bare token).
pub fn redacted_url(url: &Url) -> String {
    // An opaque URL (for example `user:password@host:port`, which `Url::parse`
    // reads as a scheme named after the user) or a URL without an authority
    // has no userinfo or query component the URL API can rewrite; rendering it
    // could only echo the original string, where the credential lives. Refuse
    // to print anything from such a URL instead of leaking it.
    if url.host_str().is_none_or(str::is_empty) || url.cannot_be_a_base() {
        return "<redacted>".to_string();
    }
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
        .split(['&', ';'])
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) if is_query_param_name(name) => format!("{name}=<redacted>"),
            // A fragment whose name is not a plain parameter name (it can hide
            // a bare token or another URL glued with `?`) is replaced whole so
            // no part of the value leaks as a "name".
            _ => "<redacted>".to_string(),
        })
        .collect::<Vec<_>>()
        .join("&");
    if redacted.is_empty() {
        base
    } else {
        format!("{base}?{redacted}")
    }
}

/// Whether `name` looks like a plain query parameter name worth keeping in a
/// redacted URL. Only a conservative ASCII parameter-name shape is accepted;
/// anything with URL/query delimiters or whitespace is treated as a value.
fn is_query_param_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~[]%".contains(&byte))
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
            "https://example.com:8443/path/file.bin?token=<redacted>&x=<redacted>&<redacted>"
        );
        for secret in ["alice", "hunter2", "secret", "frag", "flag"] {
            assert!(
                !shown.contains(secret),
                "redacted_url leaked {secret:?}: {shown}"
            );
        }
    }

    #[test]
    fn redacted_url_hides_a_bare_query_token() {
        let url = Url::parse("https://example.com/file.bin?SECRET_TOKEN").unwrap();
        let shown = redacted_url(&url);
        assert_eq!(shown, "https://example.com/file.bin?<redacted>");
        assert!(
            !shown.contains("SECRET_TOKEN"),
            "a bare query token must not stay in the log line: {shown}"
        );

        let mixed = Url::parse("https://example.com/f?token=secret&BARE_TOKEN").unwrap();
        let shown = redacted_url(&mixed);
        assert_eq!(shown, "https://example.com/f?token=<redacted>&<redacted>");
        assert!(!shown.contains("secret") && !shown.contains("BARE_TOKEN"));
    }

    #[test]
    fn redacted_url_hides_opaque_and_hostless_urls() {
        // `Url::parse` reads `proxyuser:hunter2@127.0.0.1:8080` as an opaque URL
        // whose scheme is `proxyuser`; there is no userinfo to clear, so the
        // whole URL must be replaced by a fixed placeholder.
        let opaque = Url::parse("proxyuser:hunter2@127.0.0.1:8080").unwrap();
        assert!(
            opaque.cannot_be_a_base() && opaque.host_str().is_none(),
            "precondition: the credential-like proxy string parses as opaque"
        );
        assert_eq!(redacted_url(&opaque), "<redacted>");

        for raw in [
            "foo:secret@host",
            "data:text/plain,hunter2",
            "mailto:alice:hunter2@example.com?token=hunter2",
            "file:///secret/path/token?token=hunter2",
        ] {
            let url = Url::parse(raw).unwrap();
            let shown = redacted_url(&url);
            assert_eq!(shown, "<redacted>", "hostless URL {raw:?} was not replaced");
            assert!(
                !shown.contains("hunter2") && !shown.contains("secret") && !shown.contains("alice"),
                "redacted_url leaked content from {raw:?}: {shown}"
            );
        }
    }

    #[test]
    fn redacted_url_splits_semicolon_queries_and_rejects_odd_names() {
        let url = Url::parse("https://example.com/f?SECRET_TOKEN;foo=bar").unwrap();
        let shown = redacted_url(&url);
        assert_eq!(
            shown, "https://example.com/f?<redacted>&foo=<redacted>",
            "a `;`-separated bare token must not be read as part of a name"
        );
        assert!(
            !shown.contains("SECRET_TOKEN"),
            "the bare token leaked: {shown}"
        );

        let glued = Url::parse("https://example.com/f?SECRET_TOKEN?x=1").unwrap();
        let shown = redacted_url(&glued);
        assert!(
            !shown.contains("SECRET_TOKEN") && !shown.contains("?x=1"),
            "a second `?` glued into the query must not leak as a parameter name: {shown}"
        );

        let normal = Url::parse("https://example.com/f?token=secret&x=1;y=2").unwrap();
        let shown = redacted_url(&normal);
        assert_eq!(
            shown, "https://example.com/f?token=<redacted>&x=<redacted>&y=<redacted>",
            "normal parameter names stay visible while values are hidden"
        );
        assert!(!shown.contains("secret"));
    }
}
