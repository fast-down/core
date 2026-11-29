//! Parser for the HTTP `Content-Disposition` header.
//!
//! Used during prefetch to derive a suggested filename for a downloaded
//! resource. [`ContentDisposition::parse`] handles both the quoted `filename`
//! form and the RFC 5987 `filename*` (UTF-8, percent-encoded) form, with the
//! latter taking precedence when both are present.

use std::{iter::Peekable, str::Chars};

/// Parsed `Content-Disposition` header, extracting the `filename` parameter.
///
/// Supports both `filename="..."` (quoted) and `filename*=UTF-8''...` (RFC 5987)
/// encoding. When both are present, a non-empty `filename*` takes precedence;
/// an empty one names nothing and leaves `filename` in place.
#[derive(Debug, PartialEq, Eq)]
pub struct ContentDisposition {
    /// The filename parameter, if the header carried one.
    pub filename: Option<String>,
}
impl ContentDisposition {
    /// Parse a `Content-Disposition` header value.
    #[must_use]
    pub fn parse(header_value: &str) -> Self {
        let mut filename = None;
        let mut filename_star = None;
        // 1. Skip the disposition-type (e.g. "attachment")
        // If there's no semicolon, there are no parameters
        let rest = match header_value.find(';') {
            Some(idx) => &header_value[idx + 1..],
            None => return Self { filename: None },
        };
        let mut chars = rest.chars().peekable();
        while chars.peek().is_some() {
            Self::consume_whitespace(&mut chars);
            // Read the key
            let key = Self::read_key(&mut chars);
            if key.is_empty() {
                // Handle consecutive semicolons (e.g. ";;"), and recover from an
                // empty key before `=` (`attachment;=x; filename=ok.txt`) instead
                // of abandoning the rest of the header: the `filename` after it is
                // still valid.
                match chars.peek() {
                    Some(';') => {
                        chars.next();
                    }
                    _ => Self::skip_until(&mut chars, ';'),
                }
                continue;
            }
            // Check for the separator after the key
            match chars.peek() {
                Some('=') => {
                    chars.next(); // consume '='
                }
                Some(';') => {
                    // Key is immediately followed by `;`, so it's a flag parameter (e.g. "hidden;")
                    // Skip this parameter and continue to the next one
                    chars.next();
                    continue;
                }
                None => break, // end of string
                _ => {
                    // Invalid character encountered; skip to the next semicolon to recover
                    Self::skip_until(&mut chars, ';');
                    continue;
                }
            }
            Self::consume_whitespace(&mut chars);
            // Read the value
            let value = match chars.peek() {
                Some('"') => {
                    chars.next(); // consume the opening quote
                    Self::read_quoted_string(&mut chars)
                }
                _ => Self::read_token(&mut chars),
            };
            // Consume the semicolon if it follows the value
            // Note: if read_token stopped due to whitespace, skip spaces to find the semicolon
            Self::consume_whitespace(&mut chars);
            if matches!(chars.peek(), Some(';')) {
                chars.next();
            }
            // Match the key
            if key.eq_ignore_ascii_case("filename") {
                filename = Some(value);
            } else if key.eq_ignore_ascii_case("filename*") {
                filename_star = Self::parse_filename_star(&value);
            }
        }
        Self {
            // An empty `filename*` names nothing, so it must not discard a valid
            // `filename` (`UTF-8''` with no text is valid syntax).
            filename: filename_star.filter(|name| !name.is_empty()).or(filename),
        }
    }

    fn consume_whitespace(chars: &mut Peekable<Chars<'_>>) {
        while let Some(c) = chars.peek()
            && c.is_whitespace()
        {
            chars.next();
        }
    }

    /// Read a key, stopping at `=` or `;`
    fn read_key(chars: &mut Peekable<Chars<'_>>) -> String {
        let mut s = String::new();
        while let Some(&c) = chars.peek()
            && c != '='
            && c != ';'
        {
            s.push(c);
            chars.next();
        }
        s.trim().to_string()
    }

    /// Read an unquoted token (value)
    /// Stops at `=` or `;` or **whitespace**
    fn read_token(chars: &mut Peekable<Chars<'_>>) -> String {
        let mut s = String::new();
        while let Some(&c) = chars.peek()
            && c != '='
            && c != ';'
            && !c.is_whitespace()
        {
            s.push(c);
            chars.next();
        }
        s
    }

    fn read_quoted_string(chars: &mut Peekable<Chars<'_>>) -> String {
        let mut s = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        s.push(escaped);
                    }
                }
                _ => s.push(c),
            }
        }
        s
    }

    fn skip_until(chars: &mut Peekable<Chars<'_>>, target: char) {
        for c in chars.by_ref() {
            if c == target {
                break;
            }
        }
    }

    fn parse_filename_star(val: &str) -> Option<String> {
        let mut parts = val.splitn(3, '\'');
        let charset = parts.next()?;
        parts.next()?;
        let encoded_text = parts.next()?;
        if charset.eq_ignore_ascii_case("UTF-8") {
            urlencoding::decode(encoded_text)
                .ok()
                .map(|s| s.to_string())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;

    #[test]
    fn test_multiple_params_no_semicolon() {
        let s = "attachment; filename=foo.txt size=10";
        let cd = ContentDisposition::parse(s);
        assert_eq!(cd.filename.unwrap(), "foo.txt");
    }

    #[test]
    fn test_quoted_with_spaces() {
        let s = r#"attachment; filename="foo\" bar.txt"; size=10"#;
        let cd = ContentDisposition::parse(s);
        assert_eq!(cd.filename.unwrap(), "foo\" bar.txt");
    }

    #[test]
    fn test_flag_parameter() {
        let s = r#"attachment; hidden; filename="test.txt""#;
        let cd = ContentDisposition::parse(s);
        assert_eq!(cd.filename.unwrap(), "test.txt");
    }

    #[test]
    fn test_complex_filename_star() {
        let s = "attachment; filename*=UTF-8''%E6%B5%8B%E8%AF%95.txt";
        let cd = ContentDisposition::parse(s);
        assert_eq!(cd.filename.unwrap(), "测试.txt");
        let s = r#"attachment; filename=";;;"; filename*=UTF-8''%E6%B5%8B%E8%AF%95.txt"#;
        let cd = ContentDisposition::parse(s);
        assert_eq!(cd.filename.unwrap(), "测试.txt");
    }

    #[test]
    fn test_empty_values() {
        let s = r#"attachment; filename=";\";;"; filename*=""#; // invalid filename* will be ignored
        let cd = ContentDisposition::parse(s);
        assert_eq!(cd.filename.unwrap(), ";\";;");
    }

    #[test]
    fn test_no_semicolon_is_none() {
        assert_eq!(ContentDisposition::parse("attachment").filename, None);
    }

    #[test]
    fn test_empty_header() {
        assert_eq!(ContentDisposition::parse("").filename, None);
        assert_eq!(ContentDisposition::parse("   ").filename, None);
    }

    #[test]
    fn test_filename_star_non_utf8_ignored() {
        // A non-UTF-8 charset is unsupported, so `filename*` is dropped.
        let s = "attachment; filename*=ISO-8859-1''%A3.txt";
        assert_eq!(ContentDisposition::parse(s).filename, None);
    }

    #[test]
    fn test_filename_star_wins_over_filename() {
        let s = r#"attachment; filename="old.txt"; filename*=UTF-8''%E6%B5%8B.txt"#;
        assert_eq!(ContentDisposition::parse(s).filename.unwrap(), "测.txt");
    }

    #[test]
    fn test_unquoted_token_stops_at_space() {
        let s = "attachment; filename=foo bar.txt";
        assert_eq!(ContentDisposition::parse(s).filename.unwrap(), "foo");
    }

    #[test]
    fn test_consecutive_semicolons() {
        let s = "attachment;;; filename=foo.txt";
        assert_eq!(ContentDisposition::parse(s).filename.unwrap(), "foo.txt");
    }

    #[test]
    fn test_quoted_with_escaped_quote() {
        let s = r#"attachment; filename="a\"b.txt""#;
        assert_eq!(ContentDisposition::parse(s).filename.unwrap(), "a\"b.txt");
    }

    #[test]
    fn test_empty_key_followed_by_equals_recovers() {
        // `attachment;=x`: after the `;`, `read_key` yields an empty key and the
        // next character is `=`, which is malformed. The parser skips that
        // parameter instead of abandoning the header, so a valid `filename`
        // after it is still extracted.
        assert_eq!(ContentDisposition::parse("attachment;=x").filename, None);
        assert_eq!(
            ContentDisposition::parse("attachment;=x; filename=ok.txt")
                .filename
                .as_deref(),
            Some("ok.txt")
        );
    }

    #[test]
    fn filename_star_raw_non_ascii_single_char_is_preserved() {
        // A single literal CJK char is valid UTF-8; `urlencoding::decode`
        // passes it through unchanged (the parser no longer truncates
        // non-ASCII bytes to their low byte).
        let s = "attachment; filename*=UTF-8''测";
        assert_eq!(ContentDisposition::parse(s).filename.as_deref(), Some("测"));
    }

    #[test]
    fn filename_star_literal_cjk_is_preserved() {
        // `filename*` is not fully percent-encoded (literal CJK instead of
        // `%XX`), which is non-standard per RFC 5987. The parser preserves the
        // literal UTF-8 text via `urlencoding::decode` (compatibility fix for
        // non-standard servers), so the value is kept rather than dropped.
        let s = "attachment; filename*=UTF-8''测试";
        assert_eq!(
            ContentDisposition::parse(s).filename,
            Some("测试".to_string())
        );
    }

    #[test]
    fn filename_star_empty_value_falls_back_to_filename() {
        // `filename*=UTF-8''` (empty encoded text) names nothing, so it must not
        // discard the valid `filename` beside it.
        let s = r#"attachment; filename="fallback.txt"; filename*=UTF-8''"#;
        assert_eq!(
            ContentDisposition::parse(s).filename.as_deref(),
            Some("fallback.txt")
        );
        // With no `filename` to fall back to there is no name at all.
        assert_eq!(
            ContentDisposition::parse("attachment; filename*=UTF-8''").filename,
            None
        );
    }

    #[test]
    fn test_filename_star_single_decode_is_correct() {
        // The parser percent-decodes `filename*` exactly once: `%25100`
        // (the server-intended literal "%100") decodes to "%100".
        // `prefetch::get_filename` does not decode the parsed value again.
        let s = "attachment; filename*=UTF-8''%25100";
        assert_eq!(
            ContentDisposition::parse(s).filename,
            Some("%100".to_string())
        );
    }

    #[test]
    fn test_filename_star_mixed_percent_and_literal_preserved() {
        // Mixing a percent-encoded byte with a literal non-ASCII char: `%41`
        // decodes to "A" and the literal "é" is preserved by
        // `urlencoding::decode`. The parser keeps the whole value (compatibility
        // fix for non-standard input).
        let s = "attachment; filename*=UTF-8''%41é";
        assert_eq!(ContentDisposition::parse(s).filename.as_deref(), Some("Aé"));
    }
}
