//! Experimental HTTP/1.1 fast path (`RAILGATE_FASTPATH=1`, default off).
//!
//! The normal relay runs a hyper HTTP/1.1 client over every tunnel connection.
//! For the common bodyless request we only need to write one request head,
//! parse one response head, and stream the response body. This module does
//! exactly that with `httparse`, keeping the visitor-side hyper server (so
//! upgrades, metrics, access control and RequestLogs are unchanged).
//!
//! Anything unusual falls back to the hyper path in [`crate::forward`]:
//! WebSocket upgrades, path mode, request bodies, `Expect`, trailers, HTTP/1.0
//! and `CONNECT`. A malformed upstream response becomes a 502; the parser
//! never panics.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use http::header::{CONNECTION, CONTENT_LENGTH, TRANSFER_ENCODING};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, Version};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use railgate_proto::{write_frame, MuxStream, StreamOpen};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tokio::time::timeout;

use crate::body::{AccessLogContext, BodyFinish, BoxError, RespBody};
use crate::config::RelayConfig;
use crate::forward::{strip_hop_by_hop, text_response, ForwardRequest};
use crate::metrics::Metrics;
use crate::state::{InflightGuard, PendingGuard, SharedState, Tunnel};

const READ_CHUNK: usize = 16 * 1024;
const MAX_HEAD: usize = 64 * 1024;
const MAX_CHUNK_LINE: usize = 8 * 1024;
const MAX_TRAILERS: usize = 64 * 1024;
/// Test hook: number of requests that entered the fast path.
static FASTPATH_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn fastpath_hits() -> u64 {
    FASTPATH_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

const MAX_IDLE_PER_TUNNEL: usize = 64;
const IDLE_TTL: Duration = Duration::from_secs(30);

/// A pooled tunnel connection for the fast path: the yamux stream plus its
/// read buffer. It carries one HTTP/1.1 exchange at a time.
pub(crate) struct FastConn {
    stream: MuxStream,
    buf: BytesMut,
}

impl FastConn {
    fn new(stream: MuxStream) -> Self {
        Self {
            stream,
            buf: BytesMut::with_capacity(READ_CHUNK),
        }
    }

    /// Read more bytes into the buffer. Returns the number of bytes read
    /// (0 = EOF).
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.buf.spare_capacity_mut().is_empty() {
            self.buf.reserve(READ_CHUNK);
        }
        let dst = self.buf.spare_capacity_mut();
        let mut read = ReadBuf::uninit(dst);
        ready!(Pin::new(&mut self.stream).poll_read(cx, &mut read))?;
        let n = read.filled().len();
        // SAFETY: `poll_read` initialized exactly `n` bytes of `dst`.
        unsafe { self.buf.advance_mut(n) };
        Poll::Ready(Ok(n))
    }
}

// ── Pool ────────────────────────────────────────────────────────────────────

struct IdleFast {
    conn: FastConn,
    since: Instant,
}

pub(crate) struct FastPool {
    idle: Mutex<Vec<IdleFast>>,
}

impl FastPool {
    pub(crate) fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
        }
    }

    fn checkout(&self) -> Option<FastConn> {
        let mut idle = self.idle.lock().unwrap();
        while let Some(entry) = idle.pop() {
            if entry.since.elapsed() <= IDLE_TTL {
                return Some(entry.conn);
            }
        }
        None
    }

    fn checkin(&self, conn: FastConn) {
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < MAX_IDLE_PER_TUNNEL {
            idle.push(IdleFast {
                conn,
                since: Instant::now(),
            });
        }
    }

    pub(crate) fn clear(&self) {
        self.idle.lock().unwrap().clear();
    }
}

// ── Eligibility ─────────────────────────────────────────────────────────────

/// Whether this request can use the fast path. Only bodyless HTTP/1.1
/// requests in non-path mode qualify; everything else keeps the hyper path.
pub(crate) fn eligible(cfg: &RelayConfig, req: &ForwardRequest) -> bool {
    if !cfg.fastpath || req.version != Version::HTTP_11 || req.path_prefix.is_some() {
        return false;
    }
    if req.method == Method::CONNECT {
        return false;
    }
    for name in [
        "upgrade",
        "connection",
        "expect",
        "trailer",
        "transfer-encoding",
    ] {
        if req.headers.contains_key(name) {
            return false;
        }
    }
    match req
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    {
        Some(0) | None => true,
        Some(_) => false,
    }
}

// ── Response head ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    None,
    Length(u64),
    Chunked,
    Close,
}

struct ResponseHead {
    status: StatusCode,
    headers: HeaderMap,
    body: BodyKind,
    keep_alive: bool,
}

/// Parse one complete response head (ending at `\r\n\r\n`).
fn parse_head(head: &[u8], head_request: bool) -> Option<ResponseHead> {
    let mut slots = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Response::new(&mut slots);
    match parsed.parse(head) {
        Ok(httparse::Status::Complete(consumed)) if consumed == head.len() => {}
        _ => return None,
    }
    let status = StatusCode::from_u16(parsed.code?).ok()?;
    if status == StatusCode::SWITCHING_PROTOCOLS {
        return None;
    }
    let mut headers = HeaderMap::with_capacity(parsed.headers.len());
    for header in parsed.headers {
        let name = HeaderName::from_bytes(header.name.as_bytes()).ok()?;
        let value = HeaderValue::from_bytes(header.value).ok()?;
        headers.append(name, value);
    }
    let (body, keep_alive) = classify(&headers, status, parsed.version, head_request);
    // A close-delimited body is only valid when the head carries no framing
    // headers; ambiguous framing (duplicate lengths, unknown transfer codings)
    // is a protocol error.
    if body == BodyKind::Close
        && (headers.contains_key(CONTENT_LENGTH) || headers.contains_key(TRANSFER_ENCODING))
    {
        return None;
    }
    Some(ResponseHead {
        status,
        headers,
        body,
        keep_alive,
    })
}

fn classify(
    headers: &HeaderMap,
    status: StatusCode,
    version: Option<u8>,
    head_request: bool,
) -> (BodyKind, bool) {
    let connection_close = header_has_token(headers, CONNECTION, "close");
    let connection_keep_alive = header_has_token(headers, CONNECTION, "keep-alive");
    let keep_alive = match version {
        Some(1) => !connection_close,
        _ => connection_keep_alive && !connection_close,
    };
    let no_body = head_request
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status.is_informational();
    if no_body {
        return (BodyKind::None, keep_alive);
    }
    if header_has_token(headers, TRANSFER_ENCODING, "chunked") {
        return (BodyKind::Chunked, keep_alive);
    }
    if headers.contains_key(TRANSFER_ENCODING) {
        return (BodyKind::Close, false);
    }
    let mut lengths = headers.get_all(CONTENT_LENGTH).iter();
    if let Some(value) = lengths.next() {
        let parsed = value
            .to_str()
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok());
        let consistent = lengths.all(|other| other.as_bytes() == value.as_bytes());
        if let (Some(len), true) = (parsed, consistent) {
            return (BodyKind::Length(len), keep_alive);
        }
        return (BodyKind::Close, false);
    }
    (BodyKind::Close, keep_alive)
}

fn header_has_token(headers: &HeaderMap, name: http::header::HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().any(|value| {
        value.to_str().ok().is_some_and(|text| {
            text.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
    })
}

// ── Request head ────────────────────────────────────────────────────────────

fn write_request_head(out: &mut BytesMut, method: &Method, path: &str, headers: &HeaderMap) {
    out.extend_from_slice(method.as_str().as_bytes());
    out.extend_from_slice(b" ");
    out.extend_from_slice(path.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\n");
    for (name, value) in headers {
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

// ── Exchange ────────────────────────────────────────────────────────────────

enum ExchangeError {
    Timeout,
    Failed,
}

async fn open_conn(tunnel: &Arc<Tunnel>, peer: Option<SocketAddr>) -> io::Result<FastConn> {
    let mut stream = tunnel
        .mux
        .open()
        .await
        .map_err(|err| io::Error::other(err.to_string()))?;
    write_frame(
        &mut stream,
        &StreamOpen::Http {
            tunnel: tunnel.id.clone(),
            peer: peer.map(|p| p.to_string()),
        },
    )
    .await
    .map_err(|err| io::Error::other(err.to_string()))?;
    Ok(FastConn::new(stream))
}

/// Send one bodyless request and read its (final) response head.
async fn exchange(
    conn: &mut FastConn,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> io::Result<ResponseHead> {
    let mut out = BytesMut::with_capacity(512);
    write_request_head(&mut out, method, path, headers);
    conn.stream.write_all(&out).await?;
    conn.stream.flush().await?;
    loop {
        let end = match find_head(&conn.buf) {
            Some(end) => end,
            None => {
                if conn.buf.len() > MAX_HEAD {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "response head too large",
                    ));
                }
                if futures::future::poll_fn(|cx| conn.poll_fill(cx)).await? == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "upstream closed before response",
                    ));
                }
                continue;
            }
        };
        let head_bytes = conn.buf.split_to(end).freeze();
        let Some(parsed) = parse_head(&head_bytes, method == Method::HEAD) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed upstream response",
            ));
        };
        if parsed.status.is_informational() {
            continue;
        }
        return Ok(parsed);
    }
}

fn find_head(buf: &[u8]) -> Option<usize> {
    memchr::memmem::find(buf, b"\r\n\r\n").map(|pos| pos + 4)
}

async fn acquire(
    state: &SharedState,
    tunnel: &Arc<Tunnel>,
    method: &Method,
    path: &str,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<(FastConn, ResponseHead), ExchangeError> {
    let pooled_conn = tunnel.fast_pool.checkout();
    let mut pooled = pooled_conn.is_some();
    let mut conn = match pooled_conn {
        Some(conn) => conn,
        None => open_conn(tunnel, peer)
            .await
            .map_err(|_| ExchangeError::Failed)?,
    };
    loop {
        let attempt = timeout(
            state.cfg.request_timeout,
            exchange(&mut conn, method, path, headers),
        )
        .await;
        match attempt {
            Ok(Ok(head)) => return Ok((conn, head)),
            Err(_) => return Err(ExchangeError::Timeout),
            Ok(Err(err)) => {
                // A pooled connection may have been closed by the local app
                // between requests. Bodyless requests are safe to retry once
                // on a fresh connection.
                if pooled {
                    tracing::debug!(error = %err, "fast path retry on fresh connection");
                    pooled = false;
                    conn = open_conn(tunnel, peer)
                        .await
                        .map_err(|_| ExchangeError::Failed)?;
                    continue;
                }
                tracing::debug!(error = %err, "fast path exchange failed");
                return Err(ExchangeError::Failed);
            }
        }
    }
}

// ── Entry point ─────────────────────────────────────────────────────────────

pub(crate) struct FastRequest {
    pub method: Method,
    pub method_str: String,
    pub path: String,
    pub headers: HeaderMap,
    pub peer: Option<SocketAddr>,
    pub started: Instant,
    pub metrics: Arc<Metrics>,
    pub access_log: Option<AccessLogContext>,
    pub pending: PendingGuard,
    pub inflight: InflightGuard,
}

pub(crate) async fn forward(
    state: SharedState,
    tunnel: Arc<Tunnel>,
    req: FastRequest,
) -> Response<RespBody> {
    FASTPATH_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match acquire(
        &state,
        &tunnel,
        &req.method,
        &req.path,
        req.peer,
        &req.headers,
    )
    .await
    {
        Ok((conn, head)) => finish_response(&tunnel, req, conn, head),
        Err(ExchangeError::Timeout) => {
            text_response(StatusCode::GATEWAY_TIMEOUT, "Tunnel request timed out\n")
        }
        Err(ExchangeError::Failed) => {
            text_response(StatusCode::BAD_GATEWAY, "Tunnel request failed\n")
        }
    }
}

fn finish_response(
    tunnel: &Arc<Tunnel>,
    req: FastRequest,
    conn: FastConn,
    head: ResponseHead,
) -> Response<RespBody> {
    let ResponseHead {
        status,
        mut headers,
        body,
        keep_alive,
    } = head;

    // Hop-by-hop headers are regenerated by the visitor-side hyper server.
    strip_hop_by_hop(&mut headers, false);
    if body == BodyKind::Chunked {
        headers.remove(CONTENT_LENGTH);
    }

    let expected_len = match body {
        BodyKind::None => Some(0),
        BodyKind::Length(len) => Some(len),
        _ => None,
    };
    // A close-delimited body means the tunnel connection cannot be reused.
    let reuse = keep_alive && body != BodyKind::Close;
    let finish = BodyFinish {
        tunnel: tunnel.id.clone(),
        method: req.method_str,
        path: req.path,
        status: status.as_u16(),
        started: req.started,
        bytes_in: Arc::new(AtomicU64::new(0)),
        control: tunnel.control_tx.clone(),
        metrics: req.metrics,
        access_log: req.access_log,
        _pending: req.pending,
        checkin: None,
        _inflight: req.inflight,
    };
    let body = FastBody::new(
        conn,
        tunnel.fast_pool.clone(),
        reuse,
        body,
        expected_len,
        finish,
    )
    .boxed();
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

// ── Response body ───────────────────────────────────────────────────────────

enum ChunkState {
    Size,
    Data(u64),
    DataCrlf,
    Trailers(usize),
    Done,
}

pub(crate) struct FastBody {
    conn: Option<FastConn>,
    pool: Arc<FastPool>,
    reuse: bool,
    mode: BodyKind,
    chunk: ChunkState,
    finish: Option<BodyFinish>,
    bytes_out: u64,
    expected: Option<u64>,
    done: bool,
}

impl FastBody {
    fn new(
        conn: FastConn,
        pool: Arc<FastPool>,
        reuse: bool,
        mode: BodyKind,
        expected: Option<u64>,
        finish: BodyFinish,
    ) -> Self {
        Self {
            conn: Some(conn),
            pool,
            reuse,
            mode,
            chunk: ChunkState::Size,
            finish: Some(finish),
            bytes_out: 0,
            expected,
            done: matches!(mode, BodyKind::None),
        }
    }

    fn conn(&mut self) -> &mut FastConn {
        self.conn.as_mut().expect("fast body connection")
    }

    fn complete(&mut self) {
        let Some(finish) = self.finish.take() else {
            return;
        };
        if self.reuse {
            if let Some(conn) = self.conn.take() {
                if conn.buf.is_empty() {
                    self.pool.checkin(conn);
                }
            }
        }
        finish.complete(self.bytes_out);
    }

    fn is_complete(&self) -> bool {
        self.done
            || self
                .expected
                .map(|expected| self.bytes_out >= expected)
                .unwrap_or(false)
    }

    /// Read more data into the buffer; EOF mid-body is an error.
    fn read_more(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.conn().poll_fill(cx) {
            Poll::Ready(Ok(0)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream closed mid-body",
            ))),
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_line(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Bytes>> {
        loop {
            if let Some(pos) = memchr::memmem::find(&self.conn().buf, b"\r\n") {
                let line = self.conn().buf.split_to(pos).freeze();
                self.conn().buf.advance(2);
                return Poll::Ready(Ok(line));
            }
            if self.conn().buf.len() > MAX_CHUNK_LINE {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chunk line too long",
                )));
            }
            ready!(self.read_more(cx))?;
        }
    }

    fn chunk_size(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let line = ready!(self.poll_line(cx))?;
        let text = std::str::from_utf8(&line)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "chunk size"))?;
        let size = text.split(';').next().unwrap_or("").trim();
        match u64::from_str_radix(size, 16) {
            Ok(0) => {
                self.chunk = ChunkState::Trailers(0);
                Poll::Ready(Ok(()))
            }
            Ok(n) => {
                self.chunk = ChunkState::Data(n);
                Poll::Ready(Ok(()))
            }
            Err(_) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "chunk size",
            ))),
        }
    }

    fn poll_chunked(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        loop {
            match self.chunk {
                ChunkState::Size => match ready!(self.chunk_size(cx)) {
                    Ok(()) => continue,
                    Err(err) => return Poll::Ready(Some(Err(Box::new(err)))),
                },
                ChunkState::Data(remaining) => {
                    if self.conn().buf.is_empty() {
                        match ready!(self.read_more(cx)) {
                            Ok(()) => {}
                            Err(err) => return Poll::Ready(Some(Err(Box::new(err)))),
                        }
                    }
                    let n = (self.conn().buf.len() as u64).min(remaining) as usize;
                    let data = self.conn().buf.split_to(n).freeze();
                    self.bytes_out += n as u64;
                    let left = remaining - n as u64;
                    self.chunk = if left == 0 {
                        ChunkState::DataCrlf
                    } else {
                        ChunkState::Data(left)
                    };
                    return Poll::Ready(Some(Ok(Frame::data(data))));
                }
                ChunkState::DataCrlf => {
                    while self.conn().buf.len() < 2 {
                        match ready!(self.read_more(cx)) {
                            Ok(()) => {}
                            Err(err) => return Poll::Ready(Some(Err(Box::new(err)))),
                        }
                    }
                    if &self.conn().buf[..2] != b"\r\n" {
                        return Poll::Ready(Some(Err(Box::new(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "chunk terminator",
                        )))));
                    }
                    self.conn().buf.advance(2);
                    self.chunk = ChunkState::Size;
                }
                ChunkState::Trailers(read) => {
                    let line = match ready!(self.poll_line(cx)) {
                        Ok(line) => line,
                        Err(err) => return Poll::Ready(Some(Err(Box::new(err)))),
                    };
                    if line.is_empty() {
                        self.chunk = ChunkState::Done;
                        continue;
                    }
                    let total = read + line.len() + 2;
                    if total > MAX_TRAILERS {
                        return Poll::Ready(Some(Err(Box::new(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "trailers too large",
                        )))));
                    }
                    self.chunk = ChunkState::Trailers(total);
                }
                ChunkState::Done => {
                    self.done = true;
                    return Poll::Ready(None);
                }
            }
        }
    }
}

impl Body for FastBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.as_mut().get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        match this.mode {
            BodyKind::None => {
                this.done = true;
                Poll::Ready(None)
            }
            BodyKind::Length(remaining) => {
                let left = remaining.saturating_sub(this.bytes_out);
                if left == 0 {
                    this.done = true;
                    return Poll::Ready(None);
                }
                if this.conn().buf.is_empty() {
                    match ready!(this.read_more(cx)) {
                        Ok(()) => {}
                        Err(err) => return Poll::Ready(Some(Err(Box::new(err)))),
                    }
                }
                let n = (this.conn().buf.len() as u64).min(left) as usize;
                let data = this.conn().buf.split_to(n).freeze();
                this.bytes_out += n as u64;
                if this.bytes_out >= remaining {
                    this.done = true;
                }
                Poll::Ready(Some(Ok(Frame::data(data))))
            }
            BodyKind::Chunked => this.poll_chunked(cx),
            BodyKind::Close => loop {
                if !this.conn().buf.is_empty() {
                    let data = this.conn().buf.split().freeze();
                    this.bytes_out += data.len() as u64;
                    return Poll::Ready(Some(Ok(Frame::data(data))));
                }
                match this.conn().poll_fill(cx) {
                    Poll::Ready(Ok(0)) => {
                        this.done = true;
                        return Poll::Ready(None);
                    }
                    Poll::Ready(Ok(_)) => continue,
                    Poll::Ready(Err(err)) => {
                        return Poll::Ready(Some(Err(Box::new(err))));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            },
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self.mode {
            BodyKind::None => SizeHint::with_exact(0),
            BodyKind::Length(len) => SizeHint::with_exact(len.saturating_sub(self.bytes_out)),
            _ => SizeHint::default(),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.done
    }
}

impl Drop for FastBody {
    fn drop(&mut self) {
        if self.finish.is_some() {
            if self.is_complete() {
                self.complete();
            } else {
                // Never reuse a connection whose body was not fully consumed.
                self.conn.take();
                if let Some(finish) = self.finish.take() {
                    finish.aborted(self.bytes_out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_content_length() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nContent-Type: text/plain\r\n\r\n";
        let parsed = parse_head(head, false).expect("head");
        assert_eq!(parsed.status, StatusCode::OK);
        assert_eq!(parsed.body, BodyKind::Length(12));
        assert!(parsed.keep_alive);
    }

    #[test]
    fn parses_chunked_and_close() {
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(parse_head(chunked, false).unwrap().body, BodyKind::Chunked);
        let close = b"HTTP/1.0 200 OK\r\n\r\n";
        let parsed = parse_head(close, false).unwrap();
        assert_eq!(parsed.body, BodyKind::Close);
        assert!(!parsed.keep_alive);
    }

    #[test]
    fn rejects_malformed() {
        assert!(parse_head(b"garbage\r\n\r\n", false).is_none());
        assert!(parse_head(b"HTTP/1.1 abc\r\n\r\n", false).is_none());
        assert!(parse_head(b"HTTP/1.1 101 Switching\r\n\r\n", false).is_none());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n", false).is_none());
        assert!(parse_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
            false
        )
        .is_none());
    }

    #[test]
    fn status_without_body() {
        let head = b"HTTP/1.1 204 No Content\r\n\r\n";
        assert_eq!(parse_head(head, false).unwrap().body, BodyKind::None);
        let head = b"HTTP/1.1 304 Not Modified\r\nContent-Length: 10\r\n\r\n";
        assert_eq!(parse_head(head, false).unwrap().body, BodyKind::None);
    }

    #[test]
    fn head_request_has_no_body() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n";
        assert_eq!(parse_head(head, true).unwrap().body, BodyKind::None);
    }
}
