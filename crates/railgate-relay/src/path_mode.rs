//! Path-mode response rewriting.
//!
//! Headers and streaming HTML bodies are rewritten by `railgate-rewrite`; this
//! module only adapts its push-based [`railgate_rewrite::HtmlPathRewriter`] to
//! the `http_body::Body` model used by hyper. No body is buffered.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use railgate_rewrite::HtmlPathRewriter;

// Header helpers come straight from the rewriter crate (no duplicated logic).
pub(crate) use railgate_rewrite::{
    is_compressed, is_html_content_type, rewrite_location, rewrite_set_cookie,
};

type Sink = Box<dyn FnMut(&[u8]) + Send + Sync>;

/// Streaming HTML rewriter for one path-mode response body.
pub(crate) struct HtmlRewrite {
    output: Arc<Mutex<Vec<u8>>>,
    rewriter: Option<HtmlPathRewriter<'static, Sink>>,
}

impl HtmlRewrite {
    pub(crate) fn new(prefix: impl AsRef<str>) -> Self {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink_output = output.clone();
        let sink: Sink = Box::new(move |chunk: &[u8]| {
            sink_output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(chunk);
        });
        let rewriter = HtmlPathRewriter::new(prefix.as_ref(), sink);
        Self {
            output,
            rewriter: Some(rewriter),
        }
    }

    /// Feed one upstream body chunk and return whatever the rewriter produced
    /// for it. May be empty while an incomplete tag is held back.
    pub(crate) fn push(&mut self, chunk: Bytes) -> Bytes {
        let Some(rewriter) = self.rewriter.as_mut() else {
            return chunk;
        };
        // The sink appends into `output`; clear anything left from a previous
        // call before writing.
        self.output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        // The scanner has no failure modes; `RewriteError` exists for API
        // growth. Never drop a chunk on an unexpected error.
        if rewriter.write(&chunk).is_err() {
            self.rewriter = None;
            return chunk;
        }
        self.take_output()
    }

    /// Finish the document and return any trailing rewritten bytes.
    pub(crate) fn finish(&mut self) -> Option<Bytes> {
        let rewriter = self.rewriter.take()?;
        let _ = rewriter.end();
        let tail = self.take_output();
        if tail.is_empty() {
            None
        } else {
            Some(tail)
        }
    }

    fn take_output(&self) -> Bytes {
        let mut buffer = self
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Bytes::from(std::mem::take(&mut *buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streamed(input: &[u8], prefix: &str, chunk_size: usize) -> Vec<u8> {
        let mut rewriter = HtmlRewrite::new(prefix);
        let mut out = Vec::new();
        for chunk in input.chunks(chunk_size) {
            out.extend_from_slice(&rewriter.push(Bytes::copy_from_slice(chunk)));
        }
        if let Some(tail) = rewriter.finish() {
            out.extend_from_slice(&tail);
        }
        out
    }

    #[test]
    fn streaming_matches_one_shot_across_chunk_boundaries() {
        let input = br#"<html><head><link href="/style.css"></head><body>
            <a href="/one">1</a><img src='/two' srcset="/a 1x, /b 2x">
            <form action="/post"></form><style>body{background:url(/bg.png)}</style>
            <a href="//cdn.example/x">cdn</a><a href="https://example.com/y">abs</a>
            </body></html>"#;
        let expected = railgate_rewrite::rewrite_html(input, "/_t/abc");
        for chunk_size in [1, 2, 3, 5, 7, 16, 64, 4096] {
            assert_eq!(
                streamed(input, "/_t/abc", chunk_size),
                expected,
                "chunk size {chunk_size}"
            );
        }
    }

    #[test]
    fn headers_come_from_the_rewriter_crate() {
        assert_eq!(rewrite_location("/login", "/_t/abc"), "/_t/abc/login");
        assert_eq!(rewrite_location("//cdn/x", "/_t/abc"), "//cdn/x");
        assert_eq!(
            rewrite_set_cookie("sid=1; Path=/; HttpOnly", "/_t/abc"),
            "sid=1; Path=/_t/abc/; HttpOnly"
        );
        assert!(is_html_content_type(Some("text/html; charset=utf-8")));
        assert!(!is_compressed(Some("identity")));
        assert!(is_compressed(Some("gzip")));
    }
}
