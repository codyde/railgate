//! Path-prefix rewriting for path-mode tunnels.
//!
//! When a relay serves a tunnel under a path prefix (e.g. `/_t/abc123`) instead
//! of a dedicated subdomain, an upstream app's root-absolute URLs
//! (`/styles.css`, `Location: /login`, `Set-Cookie: Path=/`) escape the prefix
//! and break. This crate is the Rust replacement for `shared/src/rewrite.ts`.
//!
//! # Streaming, constant-memory HTML rewriting
//!
//! [`HtmlPathRewriter`] is a single-pass, allocation-free-per-token HTML
//! tokenizer combined with a path-rewriting pass. It never buffers the
//! document: the only bytes held back are one incomplete token (a start tag,
//! declaration or raw-text end tag) and, for `<style>` elements, up to
//! [`MAX_STYLE_BUFFER`] bytes of CSS text.
//!
//! Rewriting is purely additive: the rewriter inserts the prefix in front of
//! root-absolute URLs and copies every other byte through unchanged, so
//! entities, whitespace, line endings and invalid UTF-8 are preserved exactly.
//! This matches the TypeScript implementation, which also only inserts bytes
//! into a latin1 view of the document.
//!
//! Two deliberate differences from the TS regex implementation:
//!
//! * markup inside `<script>`, `<textarea>`, comments, etc. is not rewritten
//!   (the TS version ran its regexes over the entire byte stream);
//! * unquoted attribute values are rewritten too (the TS regex required
//!   quotes).
//!
//! ## lol_html backend
//!
//! The `lol-html-backend` cargo feature enables [`lol_html_backend`], an
//! alternative implementation using `lol_html` element content handlers. It is
//! not the default: on element-dense documents `lol_html` constructs a rewriting
//! unit and dispatches a handler for every matched element (~100 ns/element
//! here), which is slower than the regex baseline this crate replaces. On the
//! benchmark corpus the scanner is roughly 7-15x faster than the backend
//! (1.7-2.0 ms vs 30 ms per document).

use std::fmt;
use std::marker::PhantomData;

#[cfg(feature = "lol-html-backend")]
pub mod lol_html_backend;

/// Attributes whose value is treated as a URL and prefixed when it is
/// root-absolute.
pub const REWRITABLE_ATTRS: [&str; 6] = ["href", "src", "action", "formaction", "poster", "data"];

/// Maximum amount of `<style>` text buffered before it is rewritten and
/// flushed mid-element. A single `<style>` block larger than this is unusual;
/// if a `url(` token straddles the flush boundary it will not be rewritten.
pub const MAX_STYLE_BUFFER: usize = 1 << 20;

/// Output is batched up to this many bytes before being handed to the sink.
const OUT_BATCH: usize = 16 * 1024;

/// Maximum size of an incomplete start tag / declaration that is buffered
/// while waiting for its terminating `>`. Beyond this the bytes are passed
/// through verbatim (malformed markup recovery) so memory stays bounded.
const MAX_PENDING_TOKEN: usize = 1 << 20;

/// Error returned by [`HtmlPathRewriter`].
///
/// The scanner has no failure modes; the type exists so callers can write
/// `?` and so the API can grow fallible paths (e.g. the `lol_html` backend)
/// without a breaking change.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct RewriteError {
    _private: (),
}

impl fmt::Display for RewriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("html rewriting failed")
    }
}

impl std::error::Error for RewriteError {}

// ── Header helpers ──────────────────────────────────────────────────────────

/// True if the content type looks like HTML (`text/html` anywhere,
/// case-insensitive), matching the TS implementation.
pub fn is_html_content_type(v: Option<&str>) -> bool {
    match v {
        Some(v) => v.to_ascii_lowercase().contains("text/html"),
        None => false,
    }
}

/// True if the body is content-encoded (gzip/br/etc.) and thus not safely
/// rewritable without decompressing. An empty value or `identity` is not
/// compressed.
pub fn is_compressed(v: Option<&str>) -> bool {
    match v {
        Some(v) => {
            let v = v.trim().to_ascii_lowercase();
            !v.is_empty() && v != "identity"
        }
        None => false,
    }
}

/// Prefix a root-absolute redirect target. Protocol-relative ("//host") and
/// fully-qualified ("https://...") locations are left untouched.
pub fn rewrite_location(value: &str, prefix: &str) -> String {
    if value.starts_with('/') && !value.starts_with("//") {
        format!("{prefix}{value}")
    } else {
        value.to_string()
    }
}

/// Prefix the `Path` attribute of a single `Set-Cookie` value (adding one if
/// missing so the cookie is scoped to the tunnel).
///
/// Mirrors the TS regexes exactly: the attribute name is matched
/// case-insensitively, only the first `Path` attribute is rewritten, and a
/// `Path` value that does not start with `/` is left alone.
pub fn rewrite_set_cookie(value: &str, prefix: &str) -> String {
    // Equivalent of /;\s*path=/i, then /(;\s*path=)(\/[^;]*)/i with no /g.
    match find_cookie_path(value) {
        CookiePath::At(path_start) => {
            let path_end = value[path_start..]
                .find(';')
                .map_or(value.len(), |i| path_start + i);
            let mut out = String::with_capacity(value.len() + prefix.len());
            out.push_str(&value[..path_start]);
            out.push_str(prefix);
            out.push_str(&value[path_start..path_end]);
            out.push_str(&value[path_end..]);
            out
        }
        // A Path attribute exists but its value is not root-absolute; the TS
        // test() matches, the replace() does not, so the header is unchanged.
        CookiePath::Unrewritable => value.to_string(),
        CookiePath::Absent => {
            let mut out = String::with_capacity(value.len() + prefix.len() + 10);
            out.push_str(value);
            out.push_str("; Path=");
            out.push_str(prefix);
            out.push('/');
            out
        }
    }
}

enum CookiePath {
    /// No `; path=` attribute at all.
    Absent,
    /// A `; path=` attribute whose value does not start with `/`.
    Unrewritable,
    /// Byte offset of the root-absolute path value.
    At(usize),
}

/// Locate the start of the path value of the first `; ... path=` attribute.
fn find_cookie_path(value: &str) -> CookiePath {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b';' {
            let mut j = i + 1;
            while j < bytes.len() {
                let c = value[j..].chars().next().unwrap();
                if c.is_whitespace() {
                    j += c.len_utf8();
                } else {
                    break;
                }
            }
            if value[j..]
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("path="))
            {
                let path_start = j + 5;
                if value[path_start..].starts_with('/') {
                    return CookiePath::At(path_start);
                }
                return CookiePath::Unrewritable;
            }
        }
        i += 1;
    }
    CookiePath::Absent
}

// ── CSS / srcset rewriting (byte-level, insertion-only) ─────────────────────

fn is_ascii_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn is_css_space(b: u8) -> bool {
    // ASCII whitespace plus latin1 NBSP (JS `\s` matches U+00A0).
    is_ascii_space(b) || b == 0xa0
}

/// Collect byte offsets (relative to `value`, offset by `base`) of root-absolute
/// `srcset` candidates. Equivalent to the TS `(^|,\s*)\/(?!\/)`.
fn collect_srcset_inserts(value: &[u8], base: usize, inserts: &mut Vec<usize>) {
    let mut after_comma = false;
    for (i, &b) in value.iter().enumerate() {
        if b == b'/' && (i == 0 || after_comma) && value.get(i + 1) != Some(&b'/') {
            inserts.push(base + i);
        }
        after_comma = match b {
            b',' => true,
            b if is_ascii_space(b) => after_comma,
            _ => false,
        };
    }
}

/// Collect byte offsets of root-absolute CSS `url(...)` references. Equivalent
/// to the TS `/url\(\s*(["']?)\/(?!\/)/gi`, except that whitespace between
/// `url(` and the URL is preserved (the TS replacement dropped it).
fn collect_css_inserts(value: &[u8], base: usize, inserts: &mut Vec<usize>) {
    let mut i = 0;
    while i + 4 <= value.len() {
        let Some(p) = memchr::memchr2(b'u', b'U', &value[i..]) else {
            break;
        };
        let at = i + p;
        if at + 4 <= value.len()
            && value[at + 1].eq_ignore_ascii_case(&b'r')
            && value[at + 2].eq_ignore_ascii_case(&b'l')
            && value[at + 3] == b'('
        {
            let mut j = at + 4;
            while j < value.len() && is_css_space(value[j]) {
                j += 1;
            }
            if j < value.len() && (value[j] == b'"' || value[j] == b'\'') {
                j += 1;
            }
            if j < value.len() && value[j] == b'/' && value.get(j + 1) != Some(&b'/') {
                inserts.push(base + j);
                i = j + 1;
                continue;
            }
        }
        i = at + 1;
    }
}

/// Write `tag` to `out`, inserting `prefix` at each (ascending) offset.
fn append_with_inserts(out: &mut Vec<u8>, tag: &[u8], inserts: &[usize], prefix: &[u8]) {
    if inserts.is_empty() || prefix.is_empty() {
        out.extend_from_slice(tag);
        return;
    }
    if inserts.len() == 1 {
        let pos = inserts[0];
        out.reserve(tag.len() + prefix.len());
        out.extend_from_slice(&tag[..pos]);
        out.extend_from_slice(prefix);
        out.extend_from_slice(&tag[pos..]);
        return;
    }
    out.reserve(tag.len() + inserts.len() * prefix.len());
    let mut last = 0;
    for &pos in inserts {
        out.extend_from_slice(&tag[last..pos]);
        out.extend_from_slice(prefix);
        last = pos;
    }
    out.extend_from_slice(&tag[last..]);
}

/// Insert `prefix` at each (ascending) offset in `inserts`, right to left.
fn apply_inserts(buf: &mut Vec<u8>, inserts: &[usize], prefix: &[u8]) {
    let plen = prefix.len();
    for &pos in inserts.iter().rev() {
        debug_assert!(pos <= buf.len());
        let old_len = buf.len();
        buf.resize(old_len + plen, 0);
        buf.copy_within(pos..old_len, pos + plen);
        buf[pos..pos + plen].copy_from_slice(prefix);
    }
}

/// Prefix root-absolute URLs in CSS `url(...)` references.
pub fn rewrite_css_urls<'a>(s: &'a str, prefix: &str) -> std::borrow::Cow<'a, str> {
    let mut inserts = Vec::new();
    collect_css_inserts(s.as_bytes(), 0, &mut inserts);
    if inserts.is_empty() {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = s.as_bytes().to_vec();
    apply_inserts(&mut out, &inserts, prefix.as_bytes());
    std::borrow::Cow::Owned(String::from_utf8(out).expect("prefix insertion preserves UTF-8"))
}

/// Prefix root-absolute `srcset` candidates.
pub fn rewrite_srcset<'a>(s: &'a str, prefix: &str) -> std::borrow::Cow<'a, str> {
    let mut inserts = Vec::new();
    collect_srcset_inserts(s.as_bytes(), 0, &mut inserts);
    if inserts.is_empty() {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = s.as_bytes().to_vec();
    apply_inserts(&mut out, &inserts, prefix.as_bytes());
    std::borrow::Cow::Owned(String::from_utf8(out).expect("prefix insertion preserves UTF-8"))
}

// ── Streaming tokenizer ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Ordinary markup / text.
    Normal,
    /// Inside `<!-- ... -->`.
    Comment,
    /// Inside `<![CDATA[ ... ]]>`.
    Cdata,
    /// Inside a `<!...>` declaration (doctype).
    Decl,
    /// Inside a `<?...>` processing instruction / bogus comment.
    Pi,
    /// Inside a raw-text element such as `<script>`.
    RawText(RawKind),
    /// Inside `<style>`: text is buffered and CSS-rewritten.
    Style,
    /// Inside `<plaintext>`: everything is literal text.
    Plaintext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawKind {
    Script,
    Textarea,
    Title,
    Xmp,
    Iframe,
    Noembed,
    Noframes,
}

impl RawKind {
    fn name(self) -> &'static [u8] {
        match self {
            Self::Script => b"script",
            Self::Textarea => b"textarea",
            Self::Title => b"title",
            Self::Xmp => b"xmp",
            Self::Iframe => b"iframe",
            Self::Noembed => b"noembed",
            Self::Noframes => b"noframes",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The state machine consumed `n` bytes and can continue.
    Consumed(usize),
    /// The remaining bytes are an incomplete token; wait for more input.
    Wait,
}

/// Streaming HTML path rewriter: feed chunks with [`write`](Self::write) and
/// receive rewritten output through the sink passed to [`new`](Self::new).
///
/// The rewriter never buffers the document; see the crate docs.
pub struct HtmlPathRewriter<'a, F: FnMut(&[u8])> {
    prefix: Box<[u8]>,
    sink: F,
    /// Bytes fed in but not yet resolved into complete tokens.
    pending: Vec<u8>,
    /// Batched output buffer flushed to the sink between tokens.
    out: Vec<u8>,
    /// Reusable list of insertion offsets (relative to `scratch` / style text).
    inserts: Vec<usize>,
    /// Buffered `<style>` text (bounded by [`MAX_STYLE_BUFFER`]).
    style_buf: Vec<u8>,
    mode: Mode,
    _prefix: PhantomData<&'a str>,
}

impl<'a, F: FnMut(&[u8])> HtmlPathRewriter<'a, F> {
    /// Create a rewriter for `prefix`. The prefix is copied, so the returned
    /// rewriter does not borrow from `prefix`.
    pub fn new(prefix: &str, sink: F) -> Self {
        Self {
            prefix: prefix.as_bytes().into(),
            sink,
            pending: Vec::new(),
            out: Vec::with_capacity(OUT_BATCH),
            inserts: Vec::new(),
            style_buf: Vec::new(),
            mode: Mode::Normal,
            _prefix: PhantomData,
        }
    }

    /// Feed a chunk of the document.
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), RewriteError> {
        if self.pending.is_empty() {
            // Fast path: process the caller's chunk in place, no copy/drain.
            let consumed = self.consume_input(chunk, false);
            if consumed < chunk.len() {
                self.pending.extend_from_slice(&chunk[consumed..]);
            }
        } else {
            let mut pending = std::mem::take(&mut self.pending);
            pending.extend_from_slice(chunk);
            let consumed = self.consume_input(&pending, false);
            if consumed < pending.len() {
                pending.drain(..consumed);
                self.pending = pending;
            }
        }
        Ok(())
    }

    /// Finish the document and flush any remaining output.
    pub fn end(mut self) -> Result<(), RewriteError> {
        let pending = std::mem::take(&mut self.pending);
        if !pending.is_empty() {
            self.consume_input(&pending, true);
        }
        // Defensive: process(true) flushes style mode, but never lose bytes.
        self.flush_style();
        self.flush_out();
        Ok(())
    }

    // ── emission helpers ──

    fn emit(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= OUT_BATCH {
            // Large run (typically inter-tag text): pass through without a
            // copy so a multi-megabyte text node does not accumulate.
            self.flush_out();
            (self.sink)(bytes);
        } else {
            self.out.extend_from_slice(bytes);
            if self.out.len() >= OUT_BATCH {
                self.flush_out();
            }
        }
    }

    fn flush_out(&mut self) {
        if !self.out.is_empty() {
            {
                let out = &self.out;
                (self.sink)(out);
            }
            self.out.clear();
        }
    }

    /// Run the state machine over `buf`, returning the number of bytes
    /// consumed. Unconsumed bytes are an incomplete token to carry over.
    fn consume_input(&mut self, buf: &[u8], last: bool) -> usize {
        let mut pos = 0;
        while pos < buf.len() {
            let rest = &buf[pos..];
            let step = match self.mode {
                Mode::Normal => self.step_normal(rest, last),
                Mode::Comment => self.step_comment(rest, last),
                Mode::Cdata => self.step_cdata(rest, last),
                Mode::Decl => self.step_decl(rest, last, true),
                Mode::Pi => self.step_decl(rest, last, false),
                Mode::RawText(kind) => self.step_raw_text(rest, kind, last),
                Mode::Style => self.step_style(rest, last),
                Mode::Plaintext => {
                    self.emit(rest);
                    Step::Consumed(rest.len())
                }
            };
            match step {
                Step::Consumed(n) => {
                    if n == 0 {
                        break;
                    }
                    pos += n;
                }
                Step::Wait => break,
            }
        }
        pos
    }

    fn step_normal(&mut self, buf: &[u8], last: bool) -> Step {
        let lt = if buf[0] == b'<' {
            0
        } else {
            // Most inter-tag text runs are a few bytes long; scanning the
            // first few bytes avoids a memchr call for them.
            let probe = buf.len().min(4);
            let mut k = 1;
            while k < probe && buf[k] != b'<' {
                k += 1;
            }
            if k < probe {
                k
            } else if probe == buf.len() {
                self.emit(buf);
                return Step::Consumed(buf.len());
            } else {
                match memchr::memchr(b'<', &buf[probe..]) {
                    Some(p) => probe + p,
                    None => {
                        self.emit(buf);
                        return Step::Consumed(buf.len());
                    }
                }
            }
        };
        if lt > 0 {
            self.emit(&buf[..lt]);
            return Step::Consumed(lt);
        }

        // buf[0] == b'<'
        if buf.len() < 2 {
            if last {
                self.emit(buf);
                return Step::Consumed(buf.len());
            }
            return Step::Wait;
        }

        match buf[1] {
            b'!' => self.step_bang(buf, last),
            b'?' => {
                self.emit(&buf[..2]);
                self.mode = Mode::Pi;
                Step::Consumed(2)
            }
            b'/' => {
                // End tags need no rewriting, so don't parse them: emit the
                // end tag together with the following text up to the next '<'.
                // The output is byte-identical and this saves a token scan.
                let next = memchr::memchr(b'<', &buf[2..]).map(|p| p + 2);
                match next {
                    Some(p) => {
                        self.emit(&buf[..p]);
                        Step::Consumed(p)
                    }
                    None => {
                        self.emit(buf);
                        Step::Consumed(buf.len())
                    }
                }
            }
            b if b.is_ascii_alphabetic() => self.step_start_tag(buf, last),
            // A lone '<' that does not begin a tag is literal text.
            _ => {
                self.emit(&buf[..1]);
                Step::Consumed(1)
            }
        }
    }

    fn step_bang(&mut self, buf: &[u8], last: bool) -> Step {
        if buf.len() < 4 {
            if last {
                self.emit(buf);
                return Step::Consumed(buf.len());
            }
            return Step::Wait;
        }
        if &buf[2..4] == b"--" {
            self.emit(&buf[..4]);
            self.mode = Mode::Comment;
            return Step::Consumed(4);
        }
        if buf.len() < 9 {
            if last {
                self.emit(buf);
                return Step::Consumed(buf.len());
            }
            return Step::Wait;
        }
        if &buf[2..9] == b"[CDATA[" {
            self.emit(&buf[..9]);
            self.mode = Mode::Cdata;
            Step::Consumed(9)
        } else {
            // Declaration (doctype). Emit the opener and scan for '>'.
            self.emit(&buf[..2]);
            self.mode = Mode::Decl;
            Step::Consumed(2)
        }
    }

    fn step_start_tag(&mut self, buf: &[u8], last: bool) -> Step {
        self.inserts.clear();
        let Some(parsed) = parse_start_tag(buf, &mut self.inserts) else {
            if last || buf.len() > MAX_PENDING_TOKEN {
                // Malformed giant/truncated tag: pass it through verbatim.
                self.emit(buf);
                self.mode = Mode::Normal;
                return Step::Consumed(buf.len());
            }
            return Step::Wait;
        };
        let tag = &buf[..parsed.end];
        append_with_inserts(&mut self.out, tag, &self.inserts, &self.prefix);
        if self.out.len() >= OUT_BATCH {
            self.flush_out();
        }
        self.mode = parsed.mode;
        if parsed.is_style {
            self.style_buf.clear();
        }
        Step::Consumed(parsed.end)
    }

    fn step_comment(&mut self, buf: &[u8], last: bool) -> Step {
        // HTML's "abrupt closing of empty comment" forms `<!-->` and `<!--->`.
        if buf[0] == b'>' {
            self.emit(&buf[..1]);
            self.mode = Mode::Normal;
            return Step::Consumed(1);
        }
        if buf.len() >= 2 && buf[0] == b'-' && buf[1] == b'>' {
            self.emit(&buf[..2]);
            self.mode = Mode::Normal;
            return Step::Consumed(2);
        }
        if let Some(p) = memchr::memmem::find(buf, b"-->") {
            self.emit(&buf[..p + 3]);
            self.mode = Mode::Normal;
            return Step::Consumed(p + 3);
        }
        if last {
            self.emit(buf);
            self.mode = Mode::Normal;
            return Step::Consumed(buf.len());
        }
        if buf.len() > 2 {
            let n = buf.len() - 2;
            self.emit(&buf[..n]);
            return Step::Consumed(n);
        }
        Step::Wait
    }

    fn step_cdata(&mut self, buf: &[u8], last: bool) -> Step {
        if let Some(p) = memchr::memmem::find(buf, b"]]>") {
            self.emit(&buf[..p + 3]);
            self.mode = Mode::Normal;
            return Step::Consumed(p + 3);
        }
        if last {
            self.emit(buf);
            self.mode = Mode::Normal;
            return Step::Consumed(buf.len());
        }
        if buf.len() > 2 {
            let n = buf.len() - 2;
            self.emit(&buf[..n]);
            return Step::Consumed(n);
        }
        Step::Wait
    }

    fn step_decl(&mut self, buf: &[u8], last: bool, quote_aware: bool) -> Step {
        let found = if quote_aware {
            find_gt_quoted(buf, 0)
        } else {
            memchr::memchr(b'>', buf)
        };
        if let Some(p) = found {
            self.emit(&buf[..p + 1]);
            self.mode = Mode::Normal;
            return Step::Consumed(p + 1);
        }
        if last || buf.len() > MAX_PENDING_TOKEN {
            self.emit(buf);
            self.mode = Mode::Normal;
            return Step::Consumed(buf.len());
        }
        Step::Wait
    }

    fn step_raw_text(&mut self, buf: &[u8], kind: RawKind, last: bool) -> Step {
        let name = kind.name();
        if let Some(tag_start) = find_raw_text_end(buf, name) {
            if tag_start > 0 {
                self.emit(&buf[..tag_start]);
                return Step::Consumed(tag_start);
            }
            // buf starts with "</kind"; find the tag's '>'.
            match memchr::memchr(b'>', &buf[1..]) {
                Some(p) => {
                    let end = 1 + p + 1;
                    self.emit(&buf[..end]);
                    self.mode = Mode::Normal;
                    Step::Consumed(end)
                }
                None => {
                    if last {
                        self.emit(buf);
                        self.mode = Mode::Normal;
                        Step::Consumed(buf.len())
                    } else {
                        Step::Wait
                    }
                }
            }
        } else {
            // Keep a tail long enough to contain a split "</kind".
            let keep = name.len() + 3;
            if buf.len() > keep {
                let n = buf.len() - keep;
                self.emit(&buf[..n]);
                Step::Consumed(n)
            } else if last {
                self.emit(buf);
                self.mode = Mode::Normal;
                Step::Consumed(buf.len())
            } else {
                Step::Wait
            }
        }
    }

    fn step_style(&mut self, buf: &[u8], last: bool) -> Step {
        if let Some(tag_start) = find_raw_text_end(buf, b"style") {
            if tag_start > 0 {
                self.style_buf.extend_from_slice(&buf[..tag_start]);
                self.maybe_flush_style();
                return Step::Consumed(tag_start);
            }
            self.flush_style();
            match memchr::memchr(b'>', &buf[1..]) {
                Some(p) => {
                    let end = 1 + p + 1;
                    self.emit(&buf[..end]);
                    self.mode = Mode::Normal;
                    Step::Consumed(end)
                }
                None => {
                    if last {
                        self.emit(buf);
                        self.mode = Mode::Normal;
                        Step::Consumed(buf.len())
                    } else {
                        Step::Wait
                    }
                }
            }
        } else {
            // "</style" is 8 bytes; keep enough tail for a split match.
            let keep = 9;
            if buf.len() > keep {
                let n = buf.len() - keep;
                self.style_buf.extend_from_slice(&buf[..n]);
                self.maybe_flush_style();
                Step::Consumed(n)
            } else if last {
                self.style_buf.extend_from_slice(buf);
                self.flush_style();
                self.mode = Mode::Normal;
                Step::Consumed(buf.len())
            } else {
                Step::Wait
            }
        }
    }

    fn maybe_flush_style(&mut self) {
        if self.style_buf.len() >= MAX_STYLE_BUFFER {
            self.flush_style();
        }
    }

    /// Rewrite buffered `<style>` text and emit it.
    fn flush_style(&mut self) {
        if self.style_buf.is_empty() {
            return;
        }
        self.inserts.clear();
        collect_css_inserts(&self.style_buf, 0, &mut self.inserts);
        if !self.inserts.is_empty() && !self.prefix.is_empty() {
            apply_inserts(&mut self.style_buf, &self.inserts, &self.prefix);
        }
        let style = std::mem::take(&mut self.style_buf);
        self.emit(&style);
    }
}

struct ParsedTag {
    end: usize,
    mode: Mode,
    is_style: bool,
}

/// Parse a complete start tag in one pass: locate its `>`, classify the tag
/// for raw-text handling, and collect prefix-insertion offsets for URL-bearing
/// attributes. Returns `None` when the buffer ends before the tag is complete.
fn parse_start_tag(buf: &[u8], inserts: &mut Vec<usize>) -> Option<ParsedTag> {
    let len = buf.len();
    let mut i = 1; // skip '<'
    let name_start = i;
    while i < len && !is_tag_space(buf[i]) && buf[i] != b'>' && buf[i] != b'/' {
        i += 1;
    }
    if i >= len {
        return None;
    }
    let name = &buf[name_start..i];
    let (mode, is_style) = mode_for_tag(name);

    while i < len {
        // Skip whitespace / stray slashes between attributes.
        while i < len && (is_tag_space(buf[i]) || buf[i] == b'/') {
            i += 1;
        }
        if i >= len {
            return None;
        }
        if buf[i] == b'>' {
            return Some(ParsedTag {
                end: i + 1,
                mode,
                is_style,
            });
        }

        let attr_start = i;
        while i < len && !is_tag_space(buf[i]) && buf[i] != b'=' && buf[i] != b'>' && buf[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &buf[attr_start..i];

        // Look ahead over whitespace for '=' without consuming it in `i`, so
        // a boolean attribute simply continues the outer loop.
        let mut j = i;
        while j < len && is_tag_space(buf[j]) {
            j += 1;
        }
        if j >= len {
            return None;
        }
        if buf[j] != b'=' {
            // Boolean attribute.
            continue;
        }
        i = j + 1;
        while i < len && is_tag_space(buf[i]) {
            i += 1;
        }
        if i >= len {
            return None;
        }

        let (vstart, vend) = if buf[i] == b'"' || buf[i] == b'\'' {
            let quote = buf[i];
            i += 1;
            let start = i;
            while i < len && buf[i] != quote {
                i += 1;
            }
            if i >= len {
                return None;
            }
            let end = i;
            i += 1; // closing quote
            (start, end)
        } else {
            let start = i;
            while i < len && !is_tag_space(buf[i]) && buf[i] != b'>' {
                i += 1;
            }
            if i >= len {
                return None;
            }
            (start, i)
        };

        let value = &buf[vstart..vend];
        if is_url_attr(attr_name) {
            if value.starts_with(b"/") && !value.starts_with(b"//") {
                inserts.push(vstart);
            }
        } else if attr_name.eq_ignore_ascii_case(b"srcset") {
            collect_srcset_inserts(value, vstart, inserts);
        } else if attr_name.eq_ignore_ascii_case(b"style") {
            collect_css_inserts(value, vstart, inserts);
        }
    }
    None
}

/// Mode to enter after a start tag, and whether it is a `<style>` element.
fn mode_for_tag(name: &[u8]) -> (Mode, bool) {
    if name.eq_ignore_ascii_case(b"style") {
        return (Mode::Style, true);
    }
    if name.eq_ignore_ascii_case(b"plaintext") {
        return (Mode::Plaintext, false);
    }
    for (raw_name, kind) in [
        (&b"script"[..], RawKind::Script),
        (&b"textarea"[..], RawKind::Textarea),
        (&b"title"[..], RawKind::Title),
        (&b"xmp"[..], RawKind::Xmp),
        (&b"iframe"[..], RawKind::Iframe),
        (&b"noembed"[..], RawKind::Noembed),
        (&b"noframes"[..], RawKind::Noframes),
    ] {
        if name.eq_ignore_ascii_case(raw_name) {
            return (Mode::RawText(kind), false);
        }
    }
    (Mode::Normal, false)
}

fn is_tag_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn is_url_attr(name: &[u8]) -> bool {
    REWRITABLE_ATTRS
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n.as_bytes()))
}

/// Find the `>` that closes a start tag / declaration starting at `start`,
/// skipping quoted attribute values (and quoted doctype literals).
fn find_gt_quoted(buf: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote = 0u8;
    while i < buf.len() {
        let p = memchr::memchr3(b'>', b'"', b'\'', &buf[i..])?;
        let at = i + p;
        let b = buf[at];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'>' {
            return Some(at);
        } else {
            quote = b;
        }
        i = at + 1;
    }
    None
}

/// Find `</name` followed by whitespace, `/` or `>` (case-insensitive).
fn find_raw_text_end(buf: &[u8], name: &[u8]) -> Option<usize> {
    let mut from = 0;
    while from + 2 + name.len() <= buf.len() {
        let p = memchr::memchr(b'<', &buf[from..])?;
        let at = from + p;
        if at + 2 + name.len() <= buf.len()
            && buf[at + 1] == b'/'
            && buf[at + 2..at + 2 + name.len()].eq_ignore_ascii_case(name)
        {
            let next = at + 2 + name.len();
            if next >= buf.len()
                || is_tag_space(buf[next])
                || buf[next] == b'>'
                || buf[next] == b'/'
            {
                return Some(at);
            }
        }
        from = at + 1;
    }
    None
}

/// Convenience helper: rewrite a complete HTML document into a new buffer.
///
/// For large bodies prefer [`HtmlPathRewriter`] with a streaming sink; this
/// helper allocates the whole output.
pub fn rewrite_html(input: &[u8], prefix: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 8 + 32);
    {
        let mut rewriter =
            HtmlPathRewriter::new(prefix, |chunk: &[u8]| out.extend_from_slice(chunk));
        rewriter
            .write(input)
            .expect("streaming rewrite is infallible");
        rewriter.end().expect("streaming rewrite is infallible");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: &str = "/_t/abc123";

    fn rewrite(input: &str) -> String {
        String::from_utf8(rewrite_html(input.as_bytes(), PREFIX)).expect("valid utf-8 output")
    }

    fn rewrite_streaming(input: &[u8], chunk_sizes: &[usize]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut rw = HtmlPathRewriter::new(PREFIX, |c: &[u8]| out.extend_from_slice(c));
            let mut pos = 0;
            let mut i = 0;
            while pos < input.len() {
                let n = chunk_sizes[i % chunk_sizes.len()].max(1);
                let end = (pos + n).min(input.len());
                rw.write(&input[pos..end]).unwrap();
                pos = end;
                i += 1;
            }
            rw.end().unwrap();
        }
        out
    }

    // ── ported from shared/src/rewrite.test.ts ──

    #[test]
    fn prefixes_a_root_absolute_redirect() {
        assert_eq!(rewrite_location("/login", PREFIX), "/_t/abc123/login");
    }

    #[test]
    fn leaves_protocol_relative_and_absolute_locations_untouched() {
        assert_eq!(
            rewrite_location("//cdn.example.com/x", PREFIX),
            "//cdn.example.com/x"
        );
        assert_eq!(
            rewrite_location("https://example.com/x", PREFIX),
            "https://example.com/x"
        );
    }

    #[test]
    fn leaves_relative_redirects_untouched() {
        assert_eq!(rewrite_location("next", PREFIX), "next");
    }

    #[test]
    fn prefixes_an_existing_cookie_path() {
        assert_eq!(
            rewrite_set_cookie("sid=1; Path=/; HttpOnly", PREFIX),
            "sid=1; Path=/_t/abc123/; HttpOnly"
        );
    }

    #[test]
    fn adds_a_scoped_cookie_path_when_absent() {
        assert_eq!(
            rewrite_set_cookie("sid=1; HttpOnly", PREFIX),
            "sid=1; HttpOnly; Path=/_t/abc123/"
        );
    }

    #[test]
    fn rewrites_each_cookie_in_an_array() {
        let out: Vec<String> = ["a=1; Path=/", "b=2; Path=/app"]
            .into_iter()
            .map(|v| rewrite_set_cookie(v, PREFIX))
            .collect();
        assert_eq!(
            out,
            vec!["a=1; Path=/_t/abc123/", "b=2; Path=/_t/abc123/app"]
        );
    }

    #[test]
    fn prefixes_root_absolute_href_src_action() {
        let html =
            r#"<link href="/styles.css"><script src="/app.js"></script><form action="/submit">"#;
        let out = rewrite(html);
        assert!(out.contains(r#"href="/_t/abc123/styles.css""#), "{out}");
        assert!(out.contains(r#"src="/_t/abc123/app.js""#), "{out}");
        assert!(out.contains(r#"action="/_t/abc123/submit""#), "{out}");
    }

    #[test]
    fn leaves_protocol_relative_and_absolute_urls_untouched() {
        let html = r#"<img src="//cdn/x.png"><a href="https://x.com/y">"#;
        let out = rewrite(html);
        assert!(out.contains(r#"src="//cdn/x.png""#), "{out}");
        assert!(out.contains(r#"href="https://x.com/y""#), "{out}");
    }

    #[test]
    fn rewrites_srcset_entries_and_css_url() {
        let html = r#"<img srcset="/a.png 1x, /b.png 2x"><div style="background:url(/bg.png)">"#;
        let out = rewrite(html);
        assert!(
            out.contains("/_t/abc123/a.png 1x, /_t/abc123/b.png 2x"),
            "{out}"
        );
        assert!(out.contains("url(/_t/abc123/bg.png)"), "{out}");
    }

    #[test]
    fn preserves_multibyte_utf8_content() {
        let html = r#"<a href="/x">café — 日本語</a>"#;
        let out = rewrite_html(html.as_bytes(), PREFIX);
        let out = String::from_utf8(out).expect("valid utf-8");
        assert!(out.contains("café — 日本語"), "{out}");
        assert!(out.contains(r#"href="/_t/abc123/x""#), "{out}");
    }

    #[test]
    fn detects_html() {
        assert!(is_html_content_type(Some("text/html; charset=utf-8")));
        assert!(!is_html_content_type(Some("application/json")));
        assert!(!is_html_content_type(None));
    }

    #[test]
    fn detects_compression() {
        assert!(is_compressed(Some("gzip")));
        assert!(!is_compressed(Some("identity")));
        assert!(!is_compressed(None));
    }

    // ── additional parity / robustness tests ──

    #[test]
    fn rewrites_other_url_attributes() {
        let out = rewrite(
            r#"<button formaction="/go"></button><video poster="/p.jpg"></video><div data="/d"></div>"#,
        );
        assert!(out.contains(r#"formaction="/_t/abc123/go""#), "{out}");
        assert!(out.contains(r#"poster="/_t/abc123/p.jpg""#), "{out}");
        assert!(out.contains(r#"data="/_t/abc123/d""#), "{out}");
    }

    #[test]
    fn set_cookie_parity_edges() {
        // Case-insensitive attribute name, prefix inserted before the path.
        assert_eq!(
            rewrite_set_cookie("sid=1; path=/x; Secure", PREFIX),
            "sid=1; path=/_t/abc123/x; Secure"
        );
        // TS test() succeeds but its replace regex requires a leading '/',
        // so a relative Path is left untouched.
        assert_eq!(
            rewrite_set_cookie("sid=1; Path=app", PREFIX),
            "sid=1; Path=app"
        );
        // Only the first Path attribute is rewritten.
        assert_eq!(
            rewrite_set_cookie("sid=1; Path=/a; Path=/b", PREFIX),
            "sid=1; Path=/_t/abc123/a; Path=/b"
        );
    }

    #[test]
    fn srcset_parity() {
        assert_eq!(
            rewrite_srcset("/a.png 1x, /b.png 2x", PREFIX),
            "/_t/abc123/a.png 1x, /_t/abc123/b.png 2x"
        );
        // Not after a comma+whitespace boundary.
        assert_eq!(
            rewrite_srcset("/a.png 1x,//cdn/b.png 2x", PREFIX),
            "/_t/abc123/a.png 1x,//cdn/b.png 2x"
        );
        assert_eq!(
            rewrite_srcset("/a.png 1x , /b.png 2x", PREFIX),
            "/_t/abc123/a.png 1x , /_t/abc123/b.png 2x"
        );
        assert_eq!(rewrite_srcset("foo /bar 1x", PREFIX), "foo /bar 1x");
    }

    #[test]
    fn css_url_parity() {
        assert_eq!(
            rewrite_css_urls("a{background:url(/bg.png)}", PREFIX),
            "a{background:url(/_t/abc123/bg.png)}"
        );
        assert_eq!(
            rewrite_css_urls(r#"a{background:url( "/bg.png")}"#, PREFIX),
            r#"a{background:url( "/_t/abc123/bg.png")}"#
        );
        assert_eq!(
            rewrite_css_urls("a{background:url('//cdn/x')}", PREFIX),
            "a{background:url('//cdn/x')}"
        );
        assert_eq!(
            rewrite_css_urls("url(/a) URL(/b)", PREFIX),
            "url(/_t/abc123/a) URL(/_t/abc123/b)"
        );
    }

    #[test]
    fn exact_output_for_common_markup() {
        let html = r#"<link href="/s.css"><img srcset="/a.png 1x, /b.png 2x"><div style="background:url(/bg.png)" data="/d">"#;
        let expected = r#"<link href="/_t/abc123/s.css"><img srcset="/_t/abc123/a.png 1x, /_t/abc123/b.png 2x"><div style="background:url(/_t/abc123/bg.png)" data="/_t/abc123/d">"#;
        assert_eq!(rewrite(html), expected);
    }

    #[test]
    fn preserves_entities_line_endings_and_invalid_bytes() {
        let input = b"<a\r\n href=\"/x?a=1&amp;b=2\">caf\xc3\xa9 \xff\xfe</a>";
        let out = rewrite_html(input, PREFIX);
        let expected = b"<a\r\n href=\"/_t/abc123/x?a=1&amp;b=2\">caf\xc3\xa9 \xff\xfe</a>";
        assert_eq!(out, expected);
    }

    #[test]
    fn does_not_rewrite_script_style_comments_or_textareas() {
        let html = concat!(
            r#"<script>var a = "/x"; var b = 'url(/x)'</script>"#,
            r#"<textarea><a href="/x"></textarea>"#,
            r#"<!-- <a href="/x"> -->"#,
            r#"<p>href="/x" and url(/x)</p>"#,
        );
        let out = rewrite(html);
        assert_eq!(out, html);
    }

    #[test]
    fn style_text_is_rewritten_across_chunks() {
        let html = r#"<style>a{background:url(  "/bg.png")}</style>"#;
        let out = rewrite_streaming(html.as_bytes(), &[1]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(r#"url(  "/_t/abc123/bg.png")"#), "{out}");
    }

    #[test]
    fn raw_text_end_tag_across_chunks() {
        // The `</script>` terminator is split across single-byte writes.
        let html = r#"<script>var s = "</scr"#.to_owned() + r#"ipt>;</script><a href="/y">"#;
        let out = rewrite_streaming(html.as_bytes(), &[1]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(r#"href="/_t/abc123/y""#), "{out}");
    }

    #[test]
    fn uppercase_tag_and_attributes_and_unquoted_values() {
        let out = rewrite(r#"<A HREF=/x SRC='/i.png' Href="/h">"#);
        assert!(out.contains("HREF=/_t/abc123/x"), "{out}");
        assert!(out.contains("SRC='/_t/abc123/i.png'"), "{out}");
        assert!(out.contains(r#"Href="/_t/abc123/h""#), "{out}");
    }

    #[test]
    fn attribute_value_containing_angle_bracket() {
        let html = r#"<a title="a > b" href="/x">x</a>"#;
        assert_eq!(
            rewrite(html),
            r#"<a title="a > b" href="/_t/abc123/x">x</a>"#
        );
    }

    #[test]
    fn large_style_text_flushes_within_buffer_bound() {
        let mut html = String::from("<style>");
        html.push_str(&"x".repeat(MAX_STYLE_BUFFER + 100));
        html.push_str("a{background:url(/bg.png)}</style>");
        let out = rewrite(&html);
        assert!(out.contains("url(/_t/abc123/bg.png)"), "missing rewrite");
        assert_eq!(out.len(), html.len() + PREFIX.len());
    }

    #[test]
    fn one_byte_at_a_time_matches_whole_document() {
        let html = concat!(
            "<!doctype html><html><head>",
            r#"<link href="/s.css"><style>.a{background:url(/bg.png)}</style>"#,
            "</head><body>",
            r#"<a href="/x">x</a><img src="/i.png" srcset="/a.png 1x, /b.png 2x">"#,
            r#"<div style="background:url('/q.png')" data="/d">héllo</div>"#,
            "<!-- comment --><script>var u = '/not';</script>",
            "</body></html>"
        );
        let whole = rewrite_html(html.as_bytes(), PREFIX);
        let bytewise = rewrite_streaming(html.as_bytes(), &[1]);
        assert_eq!(whole, bytewise);
    }

    #[test]
    fn random_chunk_sizes_match_whole_document() {
        let html = concat!(
            "<!doctype html><html><body>",
            r#"<a href="/x">x</a>"#,
            r#"<style>@font-face{src:url(/f.woff2)} a{color:red}</style>"#,
            r#"<img srcset="/a.png 1x, /b.png 2x">"#,
            r#"<form action="/go"><input formaction="/f"></form>"#,
            "<script>if (a < b) { x = '</scrip'; }</script>",
            "</body></html>"
        );
        let whole = rewrite_html(html.as_bytes(), PREFIX);

        let mut seed = 0x1234_5678_9abc_def0u64;
        for _ in 0..64 {
            let mut sizes = Vec::new();
            for _ in 0..64 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                sizes.push((seed % 23) as usize + 1);
            }
            let chunked = rewrite_streaming(html.as_bytes(), &sizes);
            assert_eq!(whole, chunked);
        }
    }

    #[test]
    fn streams_50mb_without_accumulating_output() {
        // ~64 KiB of markup, repeated 800 times ≈ 52 MB. Only the byte count
        // is kept by the sink, so the test itself is constant-memory too.
        const UNIT: &[u8] = b"<a href=\"/x\">x</a>";
        const REPEATS: usize = 65531 / 19; // 3449, ≈ 64 KiB
        const CHUNKS: usize = 800;

        let mut chunk = Vec::with_capacity(REPEATS * UNIT.len());
        for _ in 0..REPEATS {
            chunk.extend_from_slice(UNIT);
        }

        let per_chunk_out = rewrite_html(&chunk, PREFIX).len();
        let expected = per_chunk_out * CHUNKS;

        let mut total = 0usize;
        let mut max_sink_chunk = 0usize;
        let mut sink_calls = 0usize;
        {
            let mut rw = HtmlPathRewriter::new(PREFIX, |c: &[u8]| {
                total += c.len();
                max_sink_chunk = max_sink_chunk.max(c.len());
                if !c.is_empty() {
                    sink_calls += 1;
                }
            });
            for _ in 0..CHUNKS {
                rw.write(&chunk).unwrap();
            }
            rw.end().unwrap();
        }

        assert_eq!(total, expected);
        assert!(sink_calls > 1, "expected incremental sink output");
        assert!(
            max_sink_chunk < 2 * 1024 * 1024,
            "sink chunk too large: {max_sink_chunk}"
        );
    }

    #[test]
    fn abrupt_empty_comments_end() {
        assert_eq!(
            rewrite(r#"<!--><a href="/x">"#),
            r#"<!--><a href="/_t/abc123/x">"#
        );
        assert_eq!(
            rewrite(r#"<!---><a href="/x">"#),
            r#"<!---><a href="/_t/abc123/x">"#
        );
    }

    #[test]
    fn plaintext_disables_rewriting() {
        let html = r#"<plaintext><a href="/x">"#;
        assert_eq!(rewrite(html), html);
    }

    #[test]
    fn stray_end_tags_are_passed_through() {
        assert_eq!(
            rewrite(r#"</a><a href="/x">"#),
            r#"</a><a href="/_t/abc123/x">"#
        );
    }

    #[test]
    fn malformed_markup_does_not_panic_and_chunks_match() {
        let docs: [&[u8]; 6] = [
            b"<",
            b"<a href=\"/unterminated",
            b"<a href=\"/x\"",
            b"<!-- unterminated",
            b"<style>url(/x",
            b"<a href=\"/x\">\xff<",
        ];
        for doc in docs {
            let whole = rewrite_html(doc, PREFIX);
            for size in 1..=7 {
                assert_eq!(whole, rewrite_streaming(doc, &[size]), "size {size}");
            }
        }
    }

    #[test]
    fn unterminated_style_text_is_not_lost() {
        let out = rewrite(r#"<style>a{background:url(/bg.png)}"#);
        assert!(out.contains("url(/_t/abc123/bg.png)"), "{out}");
    }
}
