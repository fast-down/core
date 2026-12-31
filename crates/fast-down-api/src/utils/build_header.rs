use crate::config::is_sensitive_header_name;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use std::{collections::HashMap, str::FromStr};
use url::Url;

/// Build a header map from the configured headers.
///
/// Returns the accepted headers and the names that were rejected (an invalid
/// name or value, or a duplicate header name that differs only in case), so the
/// caller can report them instead of dropping them silently.
///
/// Entries are visited in a deterministic order (case-insensitive name, then
/// the original spelling), so a map holding e.g. both `X-Dup` and `x-dup`
/// always keeps the same one and reports the other.
pub fn build_header(headers: &HashMap<String, String>) -> (HeaderMap, Vec<String>) {
    let mut entries: Vec<_> = headers.iter().collect();
    entries.sort_by(|a, b| {
        let a_lower = a.0.to_ascii_lowercase();
        let b_lower = b.0.to_ascii_lowercase();
        a_lower.cmp(&b_lower).then_with(|| a.0.cmp(b.0))
    });
    let mut result = HeaderMap::with_capacity(entries.len());
    let mut invalid = Vec::new();
    for (key, value) in entries {
        match (HeaderName::from_str(key), HeaderValue::from_str(value)) {
            (Ok(name), Ok(value)) => {
                if result.contains_key(&name) {
                    // Same header name in another casing: reject the later
                    // spelling deterministically instead of letting HashMap
                    // iteration order pick the value.
                    invalid.push(key.clone());
                } else {
                    result.insert(name, value);
                }
            }
            _ => invalid.push(key.clone()),
        }
    }
    (result, invalid)
}

/// Headers for the download request, without credentials that belong to another
/// origin.
///
/// Prefetch follows redirects through a client that strips resource-specific
/// headers as soon as a hop leaves the caller's origin. The download then talks
/// to the redirect target directly (`final_url`), so rebuilding its client on
/// that URL would make the target look like the first hop and hand it the
/// resource-specific headers the prefetch had just dropped. Passing the URL the
/// caller resolved keeps the same origin rule for the run.
///
/// On a cross-origin hop (including an HTTPS → HTTP downgrade) this removes
/// `Origin`, `Referer`, and every header whose name matches the credential
/// rules shared with [`Headers`](crate::Headers)' redacting `Debug`
/// (`Authorization`, `Cookie`, `X-Api-Key`, names containing `token`,
/// `secret`, `auth`, `key`, `signature`, `session` or `password`).
pub fn build_download_header(
    headers: &HashMap<String, String>,
    requested_url: &Url,
    final_url: &Url,
) -> (HeaderMap, Vec<String>) {
    let (mut built, invalid) = build_header(headers);
    if !same_origin(requested_url, final_url)
        || is_https_to_http_downgrade(requested_url, final_url)
    {
        let remove: Vec<HeaderName> = built
            .keys()
            .filter(|name| {
                let name = name.as_str();
                name == "origin" || name == "referer" || is_sensitive_header_name(name)
            })
            .cloned()
            .collect();
        for name in remove {
            built.remove(&name);
        }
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

/// Whether `a` is HTTPS and `b` is plain HTTP.
fn is_https_to_http_downgrade(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case("https") && b.scheme().eq_ignore_ascii_case("http")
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

    #[test]
    fn duplicate_header_names_differing_in_case_are_deterministic() {
        let mut map = HashMap::new();
        map.insert("X-Dup".to_string(), "upper".to_string());
        map.insert("x-dup".to_string(), "lower".to_string());
        map.insert("X-DUP".to_string(), "shout".to_string());
        for _ in 0..8 {
            let (h, invalid) = build_header(&map);
            assert_eq!(
                h.get("x-dup").unwrap(),
                "shout",
                "the deterministic sort keeps the first spelling (X-DUP)"
            );
            assert_eq!(
                invalid,
                ["X-Dup", "x-dup"],
                "duplicates are reported in order"
            );
        }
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
        map.insert(
            "Referer".to_string(),
            "https://app.example.com/page".to_string(),
        );
        map.insert("Authorization".to_string(), "Bearer token".to_string());
        map.insert("Cookie".to_string(), "session=1".to_string());
        map.insert("X-Api-Key".to_string(), "api-key".to_string());
        map.insert("X-Auth-Token".to_string(), "auth-token".to_string());
        map.insert("X-Custom-Secret".to_string(), "custom-secret".to_string());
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
        assert_eq!(
            same.get("referer").unwrap(),
            "https://app.example.com/page",
            "a same-origin redirect keeps `Referer`"
        );
        assert_eq!(same.get("x-api-key").unwrap(), "api-key");

        for final_url in [
            "https://cdn.example.net/a.bin",     // another host
            "https://dl.example.com:8443/a.bin", // another port
            "http://dl.example.com/a.bin",       // a downgrade
        ] {
            let (stripped, invalid) =
                build_download_header(&map, &url("https://dl.example.com/a.bin"), &url(final_url));
            assert_eq!(invalid.len(), 0);
            for removed in [
                "origin",
                "referer",
                "authorization",
                "cookie",
                "x-api-key",
                "x-auth-token",
                "x-custom-secret",
            ] {
                assert!(
                    !stripped.contains_key(removed),
                    "{removed} must not follow the redirect to {final_url}"
                );
            }
            assert_eq!(
                stripped.get("accept").unwrap(),
                "*/*",
                "non-credential headers still apply"
            );
        }
    }

    #[test]
    fn downgrade_removes_referer_even_for_the_same_host() {
        let mut map = HashMap::new();
        map.insert(
            "Referer".to_string(),
            "https://example.com/page".to_string(),
        );
        map.insert("X-Trace".to_string(), "ok".to_string());
        let (headers, invalid) = build_download_header(
            &map,
            &url("https://example.com/a.bin"),
            &url("http://example.com/a.bin"),
        );
        assert_eq!(invalid, Vec::<String>::new());
        assert!(
            !headers.contains_key("referer"),
            "Referer must not follow an HTTPS to HTTP downgrade"
        );
        assert_eq!(headers.get("x-trace").unwrap(), "ok");
    }
}
