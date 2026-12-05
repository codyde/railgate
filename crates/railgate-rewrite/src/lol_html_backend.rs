//! Alternative HTML rewriter built on `lol_html` element content handlers.
//!
//! Enabled with the `lol-html-backend` cargo feature. It implements the same
//! semantics as the default scanner (modulo `lol_html`'s parser normalisation
//! of markup it re-serialises) and is kept as a reference/fallback.
//!
//! It is **not** the default because `lol_html` constructs a rewriting unit
//! and dispatches a handler for every matched element. On element-dense
//! documents that costs roughly 100-150 ns per element, which is slower than
//! the regex baseline this crate replaces. See the crate-level docs.

use std::borrow::Cow;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;

use lol_html::html_content::{ContentType, DocumentEnd, Element, EndTag, TextChunk};
use lol_html::{
    AsciiCompatibleEncoding, DocumentContentHandlers, ElementContentHandlers, HtmlRewriter,
    Selector, Settings,
};

use crate::{rewrite_css_urls, rewrite_srcset, MAX_STYLE_BUFFER, REWRITABLE_ATTRS};

/// Streaming HTML path rewriter backed by `lol_html`.
pub struct LolHtmlPathRewriter<'a, F: FnMut(&[u8])> {
    inner: HtmlRewriter<'static, F>,
    _prefix: PhantomData<&'a str>,
}

impl<'a, F: FnMut(&[u8])> LolHtmlPathRewriter<'a, F> {
    /// Create a rewriter for `prefix`. The prefix is copied.
    pub fn new(prefix: &str, sink: F) -> Self {
        let prefix: Rc<str> = Rc::from(prefix);
        let style_buf: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));

        let mut settings = Settings::new()
            // windows-1252 round-trips every byte, keeping non-UTF-8 input
            // byte-safe. The inserted prefix is pure ASCII.
            .with_encoding(
                AsciiCompatibleEncoding::new(encoding_rs::WINDOWS_1252)
                    .expect("windows-1252 is ASCII-compatible"),
            )
            .with_strict(false);

        for name in REWRITABLE_ATTRS {
            let prefix = Rc::clone(&prefix);
            let selector = format!("[{name}]");
            settings = settings.append_element_content_handler((
                Cow::Owned(selector.parse::<Selector>().expect("valid selector")),
                ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
                    if let Some(value) = el.get_attribute(name) {
                        if value.starts_with('/') && !value.starts_with("//") {
                            el.set_attribute(name, &format!("{prefix}{value}"))?;
                        }
                    }
                    Ok(())
                }),
            ));
        }

        {
            let prefix = Rc::clone(&prefix);
            settings = settings.append_element_content_handler((
                Cow::Owned("[srcset]".parse::<Selector>().expect("valid selector")),
                ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
                    if let Some(value) = el.get_attribute("srcset") {
                        if let Cow::Owned(new) = rewrite_srcset(&value, &prefix) {
                            el.set_attribute("srcset", &new)?;
                        }
                    }
                    Ok(())
                }),
            ));
        }

        {
            let prefix = Rc::clone(&prefix);
            settings = settings.append_element_content_handler((
                Cow::Owned("[style]".parse::<Selector>().expect("valid selector")),
                ElementContentHandlers::default().element(move |el: &mut Element<'_, '_>| {
                    if let Some(value) = el.get_attribute("style") {
                        if let Cow::Owned(new) = rewrite_css_urls(&value, &prefix) {
                            el.set_attribute("style", &new)?;
                        }
                    }
                    Ok(())
                }),
            ));
        }

        {
            let el_prefix = Rc::clone(&prefix);
            let el_buf = Rc::clone(&style_buf);
            let text_prefix = Rc::clone(&prefix);
            let text_buf = Rc::clone(&style_buf);
            settings = settings.append_element_content_handler((
                Cow::Owned("style".parse::<Selector>().expect("valid selector")),
                ElementContentHandlers::default()
                    .element(move |el: &mut Element<'_, '_>| {
                        let buf = Rc::clone(&el_buf);
                        let prefix = Rc::clone(&el_prefix);
                        el.on_end_tag(Box::new(move |end: &mut EndTag<'_>| {
                            let mut buf = buf.borrow_mut();
                            if !buf.is_empty() {
                                let out = rewrite_css_urls(&buf, &prefix).into_owned();
                                buf.clear();
                                end.before(&out, ContentType::Text);
                            }
                            Ok(())
                        }))?;
                        Ok(())
                    })
                    .text(move |text: &mut TextChunk<'_>| {
                        let mut buf = text_buf.borrow_mut();
                        buf.push_str(text.as_str());
                        if buf.len() >= MAX_STYLE_BUFFER {
                            let out = rewrite_css_urls(&buf, &text_prefix).into_owned();
                            buf.clear();
                            text.replace(&out, ContentType::Text);
                        } else {
                            text.remove();
                        }
                        Ok(())
                    }),
            ));
        }

        // Flush a buffered but unterminated <style> at end of document.
        {
            let buf = Rc::clone(&style_buf);
            let prefix = Rc::clone(&prefix);
            settings =
                settings.append_document_content_handler(DocumentContentHandlers::default().end(
                    Box::new(move |end: &mut DocumentEnd<'_>| {
                        let mut buf = buf.borrow_mut();
                        if !buf.is_empty() {
                            let out = rewrite_css_urls(&buf, &prefix).into_owned();
                            buf.clear();
                            end.append(&out, ContentType::Text);
                        }
                        Ok(())
                    }),
                ));
        }

        Self {
            inner: HtmlRewriter::new(settings, sink),
            _prefix: PhantomData,
        }
    }

    /// Feed a chunk of the document.
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), lol_html::errors::RewritingError> {
        self.inner.write(chunk)
    }

    /// Finish the document and flush any remaining output.
    pub fn end(self) -> Result<(), lol_html::errors::RewritingError> {
        self.inner.end()
    }
}

/// Convenience helper: rewrite a complete HTML document with the `lol_html`
/// backend.
pub fn rewrite_html(input: &[u8], prefix: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 8 + 32);
    {
        let mut rewriter =
            LolHtmlPathRewriter::new(prefix, |chunk: &[u8]| out.extend_from_slice(chunk));
        rewriter
            .write(input)
            .expect("in-memory html rewriting is infallible");
        rewriter
            .end()
            .expect("in-memory html rewriting is infallible");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "/_t/abc123";

    #[test]
    fn backend_matches_scanner_on_fixture() {
        let html = concat!(
            "<!doctype html><html><head>",
            r#"<link href="/s.css"><style>.a{background:url(/bg.png)}</style>"#,
            "</head><body>",
            r#"<a href="/x">x</a><img src="/i.png" srcset="/a.png 1x, /b.png 2x">"#,
            r#"<div style="background:url('/q.png')" data="/d">héllo</div>"#,
            r#"<form action="/go"><input formaction="/f"></form>"#,
            r#"<img src="//cdn/x.png"><a href="https://x.com/y">"#,
            "</body></html>",
        );
        let scanner = crate::rewrite_html(html.as_bytes(), PREFIX);
        let backend = rewrite_html(html.as_bytes(), PREFIX);
        assert_eq!(
            String::from_utf8(scanner).unwrap(),
            String::from_utf8(backend).unwrap()
        );
    }
}
