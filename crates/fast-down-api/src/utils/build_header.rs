use reqwest::header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderName, ORIGIN};
use std::{collections::HashMap, str::FromStr};
use url::Url;

/// Build a header map from the configured headers.
///
/// Returns the accepted headers and the names that were rejected (an invalid
/// name or value), so the caller can report them instead of dropping them
/// silently.
pub fn build_header(headers: &HashMap<String, String>) -> (HeaderMap, Vec<String>) {
    let mut result = HeaderMap::with_capacity(headers.len());
    let mut invalid = Vec::new();
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (HeaderName::from_str(k), v.parse()) {
            result.insert(k, v);
        } else {
            invalid.push(k.clone());
        }
    }
    (result, invalid)
}

/// Headers for the download request, without credentials that belong to another
/// origin.
///
/// Prefetch follows redirects through a client that strips `Origin`,
/// `Authorization` and `Cookie` as soon as a hop leaves the caller's origin. The
/// download then talks to the redirect target directly (`final_url`), so
/// rebuilding its client on that URL would make the target look like the first
/// hop and hand it the resource-specific headers the prefetch had just dropped.
/// Passing the URL the caller resolved keeps the same origin rule for the run.
pub fn build_download_header(
    headers: &HashMap<String, String>,
    requested_url: &Url,
    final_url: &Url,
) -> (HeaderMap, Vec<String>) {
    let (mut built, invalid) = build_header(headers);
    if !same_origin(requested_url, final_url) {
        built.remove(ORIGIN);
        built.remove(AUTHORIZATION);
        built.remove(COOKIE);
    }
    (built, invalid)
}

/// Whether both URLs share a scheme, host, and port.
///
/// Compared field by field rather than through [`Url::origin`]: an opaque origin
/// (a non-special scheme) is never equal to another opaque origin, even the same
/// URL's, so a caller using one would lose its credentials on every request.
fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_headers_are_inserted() {
        let mut map = HashMap::new();
        map.insert("User-Agent".to_string(), "test".to_string());
        map.insert("Accept".to_string(), "*/*".to_string());
        let (h, invalid) = build_header(&map);
        assert_eq!(invalid.len(), 0);
        assert_eq!(h.get("user-agent").unwrap(), "test");
        assert_eq!(h.get("accept").unwrap(), "*/*");
    }

    #[test]
    fn invalid_name_is_reported_and_skipped() {
        let mut map = HashMap::new();
        // A space inside the header name makes it invalid.
        map.insert("Invalid Name".to_string(), "x".to_string());
        let (h, invalid) = build_header(&map);
        assert!(h.is_empty());
        assert_eq!(invalid, ["Invalid Name"]);
    }

    #[test]
    fn invalid_value_is_reported_and_skipped() {
        let mut map = HashMap::new();
        // A newline in the value makes it invalid (control char rejected).
        map.insert("X-Test".to_string(), "bad\nvalue".to_string());
        let (h, invalid) = build_header(&map);
        assert!(h.is_empty());
        assert_eq!(invalid, ["X-Test"]);
    }

    #[test]
    fn empty_map_is_empty() {
        let map: HashMap<String, String> = HashMap::new();
        let (h, invalid) = build_header(&map);
        assert!(h.is_empty());
        assert_eq!(invalid.len(), 0);
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    /// Credentials follow the origin they were configured for, not whichever
    /// URL the download happens to be rebuilt on after a redirect.
    #[test]
    fn download_headers_drop_credentials_on_another_origin() {
        let mut map = HashMap::new();
        map.insert("Origin".to_string(), "https://app.example.com".to_string());
        map.insert("Authorization".to_string(), "Bearer token".to_string());
        map.insert("Cookie".to_string(), "session=1".to_string());
        map.insert("Accept".to_string(), "*/*".to_string());

        let (same, invalid) = build_download_header(
            &map,
            &url("https://dl.example.com/a.bin"),
            &url("https://dl.example.com/b.bin"),
        );
        assert_eq!(invalid.len(), 0);
        assert_eq!(
            same.get("authorization").unwrap(),
            "Bearer token",
            "a same-origin redirect keeps its credentials"
        );
        assert_eq!(same.get("cookie").unwrap(), "session=1");
        assert_eq!(
            same.get("origin").unwrap(),
            "https://app.example.com",
            "a same-origin redirect keeps `Origin`"
        );

        for final_url in [
            "https://cdn.example.net/a.bin",     // another host
            "https://dl.example.com:8443/a.bin", // another port
            "http://dl.example.com/a.bin",       // a downgrade
        ] {
            let (stripped, invalid) =
                build_download_header(&map, &url("https://dl.example.com/a.bin"), &url(final_url));
            assert_eq!(invalid.len(), 0);
            assert!(
                !stripped.contains_key("origin"),
                "Origin must not follow the redirect to {final_url}"
            );
            assert!(
                !stripped.contains_key("authorization"),
                "Authorization must not follow the redirect to {final_url}"
            );
            assert!(
                !stripped.contains_key("cookie"),
                "Cookie must not follow the redirect to {final_url}"
            );
            assert_eq!(
                stripped.get("accept").unwrap(),
                "*/*",
                "non-credential headers still apply"
            );
        }
    }
}
