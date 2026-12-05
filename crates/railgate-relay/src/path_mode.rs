//! Path-mode response rewriting.
//!
//! Only responses served under `/_t/<name>/...` are rewritten. Header
//! rewriting is the same behaviour as `shared/src/rewrite.ts`; the HTML body
//! pass is a **pass-through hook** for `railgate-rewrite`.
//!
//! // TODO(railgate-rewrite): replace [`HtmlRewrite`] with the streaming
//! // `lol_html` implementation from `crates/railgate-rewrite`.

use bytes::Bytes;

/// Prefix a root-absolute redirect target. Protocol-relative (`//host`) and
/// fully-qualified locations are left alone.
pub(crate) fn rewrite_location(value: &str, prefix: &str) -> String {
    if value.starts_with('/') && !value.starts_with("//") {
        format!("{prefix}{value}")
    } else {
        value.to_string()
    }
}

/// Prefix the `Path` attribute of a `Set-Cookie` value (adding one when it is
/// missing so the cookie is scoped to the tunnel).
pub(crate) fn rewrite_set_cookie(value: &str, prefix: &str) -> String {
    if let Some(idx) = find_path_attribute(value) {
        format!("{}{}{}", &value[..idx], prefix, &value[idx..])
    } else {
        format!("{value}; Path={prefix}/")
    }
}

/// Byte offset of the `/` that starts an existing `Path=` attribute.
fn find_path_attribute(value: &str) -> Option<usize> {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b';' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j + 4 <= bytes.len() && bytes[j..j + 4].eq_ignore_ascii_case(b"path") {
                let mut k = j + 4;
                if k < bytes.len() && bytes[k] == b'=' {
                    k += 1;
                    if k < bytes.len() && bytes[k] == b'/' {
                        return Some(k);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

pub(crate) fn is_html_content_type(value: Option<&str>) -> bool {
    value
        .map(|v| v.to_ascii_lowercase().contains("text/html"))
        .unwrap_or(false)
}

/// Content-encoded (gzip/br/…) bodies are not safely rewritable.
pub(crate) fn is_compressed(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(v) => {
            let v = v.trim().to_ascii_lowercase();
            !v.is_empty() && v != "identity"
        }
    }
}

/// One-shot equivalent of `shared/src/rewrite.ts`'s `rewriteHtmlPaths`.
///
/// Prefixes root-absolute `href/src/action/formaction/poster/data`
/// attributes, `srcset` entries, and CSS `url(...)` targets. Bytes are handled
/// directly (the prefix is ASCII), so UTF-8 content survives untouched.
pub(crate) fn rewrite_html_paths(input: &[u8], prefix: &str) -> Vec<u8> {
    let prefixed = rewrite_attributes(input, prefix);
    let prefixed = rewrite_srcsets(&prefixed, prefix);
    rewrite_css_urls(&prefixed, prefix)
}

const URL_ATTRIBUTES: [&[u8]; 6] = [
    b"href",
    b"src",
    b"action",
    b"formaction",
    b"poster",
    b"data",
];

fn eq_ignore_ascii(a: u8, b: u8) -> bool {
    a.eq_ignore_ascii_case(&b)
}

fn starts_ignore_ascii(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack[..needle.len()]
            .iter()
            .zip(needle)
            .all(|(a, b)| eq_ignore_ascii(*a, *b))
}

/// If `input[pos]` begins `\s(attr)\s*=\s*["']/`, return the byte offset of the
/// `/` that starts the value.
fn match_root_attribute(input: &[u8], pos: usize) -> Option<usize> {
    if pos >= input.len() || !input[pos].is_ascii_whitespace() {
        return None;
    }
    let mut i = pos;
    while i < input.len() && input[i].is_ascii_whitespace() {
        i += 1;
    }
    for attr in URL_ATTRIBUTES {
        if !starts_ignore_ascii(&input[i..], attr) {
            continue;
        }
        let mut j = i + attr.len();
        while j < input.len() && input[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= input.len() || input[j] != b'=' {
            continue;
        }
        j += 1;
        while j < input.len() && input[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= input.len() || (input[j] != b'"' && input[j] != b'\'') {
            continue;
        }
        j += 1;
        if j + 1 < input.len() && input[j] == b'/' && input[j + 1] != b'/' {
            return Some(j);
        }
    }
    None
}

fn rewrite_attributes(input: &[u8], prefix: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + 32);
    let mut i = 0;
    while i < input.len() {
        if let Some(value_start) = match_root_attribute(input, i) {
            out.extend_from_slice(&input[i..value_start]);
            out.extend_from_slice(prefix.as_bytes());
            i = value_start;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

fn match_srcset(input: &[u8], pos: usize) -> Option<(usize, u8)> {
    if pos >= input.len() || !input[pos].is_ascii_whitespace() {
        return None;
    }
    let mut i = pos;
    while i < input.len() && input[i].is_ascii_whitespace() {
        i += 1;
    }
    if !starts_ignore_ascii(&input[i..], b"srcset") {
        return None;
    }
    let mut j = i + b"srcset".len();
    while j < input.len() && input[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= input.len() || input[j] != b'=' {
        return None;
    }
    j += 1;
    while j < input.len() && input[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= input.len() || (input[j] != b'"' && input[j] != b'\'') {
        return None;
    }
    Some((j + 1, input[j]))
}

fn rewrite_srcsets(input: &[u8], prefix: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + 32);
    let mut i = 0;
    while i < input.len() {
        if let Some((value_start, quote)) = match_srcset(input, i) {
            let mut end = value_start;
            while end < input.len() && input[end] != quote {
                end += 1;
            }
            if end < input.len() {
                out.extend_from_slice(&input[i..value_start]);
                let mut at_start = true;
                let mut j = value_start;
                while j < end {
                    let byte = input[j];
                    if at_start {
                        if byte.is_ascii_whitespace() {
                            out.push(byte);
                            j += 1;
                            continue;
                        }
                        if byte == b'/' && input.get(j + 1) != Some(&b'/') {
                            out.extend_from_slice(prefix.as_bytes());
                        }
                        at_start = false;
                        out.push(byte);
                        j += 1;
                        continue;
                    }
                    if byte == b',' {
                        at_start = true;
                    }
                    out.push(byte);
                    j += 1;
                }
                i = end;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn rewrite_css_urls(input: &[u8], prefix: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + 32);
    let mut i = 0;
    while i < input.len() {
        if starts_ignore_ascii(&input[i..], b"url(") {
            let mut j = i + 4;
            while j < input.len() && input[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < input.len() && (input[j] == b'"' || input[j] == b'\'') {
                j += 1;
            }
            if j < input.len() && input[j] == b'/' && input.get(j + 1) != Some(&b'/') {
                out.extend_from_slice(&input[i..j]);
                out.extend_from_slice(prefix.as_bytes());
                i = j;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

/// Streaming HTML rewriter hook.
///
/// The real implementation will feed `lol_html` here; today every chunk is
/// passed through unchanged.
pub(crate) struct HtmlRewrite {
    #[allow(dead_code)]
    prefix: String,
}

impl HtmlRewrite {
    pub(crate) fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
        }
    }

    /// Rewrite one body chunk. // TODO(railgate-rewrite)
    pub(crate) fn push(&mut self, chunk: Bytes) -> Bytes {
        chunk
    }

    /// Flush any trailing bytes. // TODO(railgate-rewrite)
    pub(crate) fn finish(&mut self) -> Option<Bytes> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_prefixing() {
        assert_eq!(rewrite_location("/login", "/_t/abc"), "/_t/abc/login");
        assert_eq!(rewrite_location("//cdn/x", "/_t/abc"), "//cdn/x");
        assert_eq!(rewrite_location("https://x/y", "/_t/abc"), "https://x/y");
    }

    #[test]
    fn html_root_urls_are_rewritten() {
        let input = br#"<a href="/x">x</a><img src='/y' srcset="/a 1x, /b 2x"><style>body{background:url(/z)}</style>"#;
        let out = rewrite_html_paths(input, "/_t/abc");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(r#"href="/_t/abc/x""#));
        assert!(text.contains(r#"src='/_t/abc/y'"#));
        assert!(text.contains("/_t/abc/a 1x"));
        assert!(text.contains("/_t/abc/b 2x"));
        assert!(text.contains("url(/_t/abc/z)"));
        // Protocol-relative and absolute URLs are untouched.
        let untouched = rewrite_html_paths(br#"<a href="//cdn/x">"#, "/_t/abc");
        assert_eq!(untouched, br#"<a href="//cdn/x">"#.to_vec());
    }

    #[test]
    fn cookie_path_rewriting() {
        assert_eq!(
            rewrite_set_cookie("sid=1; Path=/; HttpOnly", "/_t/abc"),
            "sid=1; Path=/_t/abc/; HttpOnly"
        );
        assert_eq!(
            rewrite_set_cookie("sid=1", "/_t/abc"),
            "sid=1; Path=/_t/abc/"
        );
        assert_eq!(
            rewrite_set_cookie("sid=1; path=/app", "/_t/abc"),
            "sid=1; path=/_t/abc/app"
        );
    }
}
