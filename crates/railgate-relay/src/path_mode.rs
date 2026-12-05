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
