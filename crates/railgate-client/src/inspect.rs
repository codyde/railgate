//! Local traffic inspector: tees HTTP/1.1 bytes to an in-process parser and
//! serves a small dashboard with request replay.
//!
//! The inspector is opt-in per HTTP tunnel. It never buffers the tunnel itself:
//! [`TeeIo`] observes bytes as `copy_bidirectional` moves them and only keeps
//! bounded previews (64 KiB per body) plus the last 500 exchanges.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Number of exchanges kept in memory.
pub const RING_CAPACITY: usize = 500;
/// Per-body preview cap.
pub const MAX_BODY_PREVIEW: usize = 64 * 1024;
/// Header block sanity cap; larger than this disables inspection for a stream.
const MAX_HEADER_BYTES: usize = 1024 * 1024;
/// Chunk-size/trailer line cap.
const MAX_CHUNK_LINE: usize = 8192;
const MAX_HEADERS: usize = 128;
/// Pipelined requests with no responses yet; prevents unbounded pairing state.
const MAX_PENDING: usize = 64;

// ── Exchange model ──────────────────────────────────────────────────────────

/// One captured request/response pair.
#[derive(Debug, Clone)]
pub struct Exchange {
    pub id: u64,
    pub tunnel: String,
    /// Local target the request was forwarded to, used by replay.
    pub target: String,
    /// Unix milliseconds when the request started.
    pub start_ms: u64,
    pub duration_ms: f64,
    pub method: String,
    pub path: String,
    pub request_headers: Vec<(String, String)>,
    pub request_body: Vec<u8>,
    pub request_body_truncated: bool,
    pub request_size: u64,
    pub status: u16,
    pub response_headers: Vec<(String, String)>,
    pub response_body: Vec<u8>,
    pub response_body_truncated: bool,
    pub response_size: u64,
    /// Response body has a non-identity content-encoding and is stored encoded.
    pub encoded: bool,
    pub replay: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeSummary {
    id: u64,
    tunnel: String,
    start: u64,
    duration: f64,
    method: String,
    path: String,
    status: u16,
    request_size: u64,
    response_size: u64,
    replay: bool,
    encoded: bool,
}

impl ExchangeSummary {
    fn from_exchange(exchange: &Exchange) -> Self {
        Self {
            id: exchange.id,
            tunnel: exchange.tunnel.clone(),
            start: exchange.start_ms,
            duration: exchange.duration_ms,
            method: exchange.method.clone(),
            path: exchange.path.clone(),
            status: exchange.status,
            request_size: exchange.request_size,
            response_size: exchange.response_size,
            replay: exchange.replay,
            encoded: exchange.encoded,
        }
    }
}

impl Exchange {
    fn summary(&self) -> ExchangeSummary {
        ExchangeSummary::from_exchange(self)
    }

    fn detail_json(&self) -> Value {
        json!({
            "id": self.id,
            "tunnel": self.tunnel,
            "start": self.start_ms,
            "duration": self.duration_ms,
            "method": self.method,
            "path": self.path,
            "status": self.status,
            "replay": self.replay,
            "request": {
                "headers": headers_json(&self.request_headers),
                "body": body_json(
                    &self.request_body,
                    self.request_body_truncated,
                    self.request_size,
                    false,
                    &self.request_headers,
                ),
            },
            "response": {
                "headers": headers_json(&self.response_headers),
                "body": body_json(
                    &self.response_body,
                    self.response_body_truncated,
                    self.response_size,
                    self.encoded,
                    &self.response_headers,
                ),
            },
        })
    }
}

fn headers_json(headers: &[(String, String)]) -> Value {
    Value::Array(
        headers
            .iter()
            .map(|(name, value)| json!({ "name": name, "value": value }))
            .collect(),
    )
}

fn body_json(
    body: &[u8],
    truncated: bool,
    size: u64,
    encoded: bool,
    headers: &[(String, String)],
) -> Value {
    let text = if !encoded && is_text_body(body, headers) {
        Some(String::from_utf8_lossy(body).into_owned())
    } else {
        None
    };
    let hex = if text.is_none() {
        Some(hex_preview(body))
    } else {
        None
    };
    json!({
        "text": text,
        "hex": hex,
        "truncated": truncated,
        "size": size,
        "encoded": encoded,
    })
}

fn is_text_body(body: &[u8], headers: &[(String, String)]) -> bool {
    if body.is_empty() {
        return true;
    }
    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.to_ascii_lowercase())
        .unwrap_or_default();
    if content_type.starts_with("text/")
        || content_type.contains("json")
        || content_type.contains("xml")
        || content_type.contains("javascript")
        || content_type.contains("x-www-form-urlencoded")
    {
        return true;
    }
    std::str::from_utf8(body).is_ok() && !body.contains(&0)
}

fn hex_preview(body: &[u8]) -> String {
    let shown = body.len().min(256);
    let mut out = String::with_capacity(shown * 3);
    for (index, byte) in body[..shown].iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    if body.len() > shown {
        out.push_str(" …");
    }
    out
}

// ── Ring buffer + live updates ──────────────────────────────────────────────

struct Inner {
    exchanges: VecDeque<Exchange>,
    next_id: u64,
    tx: broadcast::Sender<ExchangeSummary>,
}

/// Bounded exchange store and replay engine.
pub struct Inspector {
    inner: Mutex<Inner>,
    capacity: usize,
}

impl std::fmt::Debug for Inspector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inspector")
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl Inspector {
    pub fn new() -> Arc<Self> {
        Self::with_capacity(RING_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Arc<Self> {
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self {
            inner: Mutex::new(Inner {
                exchanges: VecDeque::new(),
                next_id: 1,
                tx,
            }),
            capacity: capacity.max(1),
        })
    }

    /// Store a new exchange, assigning its id. Returns the assigned id.
    pub fn record(&self, mut exchange: Exchange) -> u64 {
        let (id, summary, sender) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let id = inner.next_id;
            inner.next_id += 1;
            exchange.id = id;
            let summary = exchange.summary();
            inner.exchanges.push_back(exchange);
            while inner.exchanges.len() > self.capacity {
                inner.exchanges.pop_front();
            }
            (id, summary, inner.tx.clone())
        };
        // The broadcast send is outside the lock; receivers are best-effort.
        let _ = sender.send(summary);
        id
    }

    /// Newest first.
    pub fn snapshot(&self) -> Vec<Exchange> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.exchanges.iter().rev().cloned().collect()
    }

    /// Lightweight newest-first summaries for the list API/SSE.
    fn summaries(&self) -> Vec<ExchangeSummary> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .exchanges
            .iter()
            .rev()
            .map(Exchange::summary)
            .collect()
    }

    pub fn get(&self, id: u64) -> Option<Exchange> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .exchanges
            .iter()
            .find(|exchange| exchange.id == id)
            .cloned()
    }

    fn subscribe(&self) -> broadcast::Receiver<ExchangeSummary> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tx
            .subscribe()
    }

    /// Re-send a captured request directly to its local target.
    pub async fn replay(&self, id: u64) -> Result<Exchange, String> {
        let original = self
            .get(id)
            .ok_or_else(|| format!("no request with id {id}"))?;
        if original.request_body_truncated {
            return Err("request body was truncated; replay is unavailable".to_owned());
        }

        let method = Method::from_bytes(original.method.as_bytes())
            .map_err(|err| format!("invalid captured method: {err}"))?;
        let uri: Uri = original
            .path
            .parse()
            .map_err(|err| format!("invalid captured path: {err}"))?;
        let mut builder = Request::builder().method(method).uri(uri);
        let mut has_host = false;
        for (name, value) in &original.request_headers {
            let lower = name.to_ascii_lowercase();
            if HOP_BY_HOP.contains(&lower.as_str()) || lower == "content-length" {
                continue;
            }
            if lower == "host" {
                has_host = true;
            }
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|err| format!("invalid header name {name:?}: {err}"))?;
            let header_value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|err| format!("invalid header value for {name:?}: {err}"))?;
            builder = builder.header(header_name, header_value);
        }
        if !has_host {
            builder = builder.header("host", original.target.as_str());
        }
        if !original.request_body.is_empty() {
            builder = builder.header("content-length", original.request_body.len().to_string());
        }

        let request = builder
            .body(Full::new(Bytes::from(original.request_body.clone())))
            .map_err(|err| format!("could not build replay request: {err}"))?;

        let stream = TcpStream::connect(&original.target)
            .await
            .map_err(|err| format!("could not reach {}: {err}", original.target))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|err| format!("HTTP handshake failed: {err}"))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });

        let started = Instant::now();
        let start_ms = now_ms();
        let response = sender
            .send_request(request)
            .await
            .map_err(|err| format!("replay request failed: {err}"))?;
        let status = response.status().as_u16();
        let response_headers = owned_hyper_headers(response.headers());
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|err| format!("could not read replay response: {err}"))?
            .to_bytes();
        let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
        let truncated = body.len() > MAX_BODY_PREVIEW;
        let preview = body[..body.len().min(MAX_BODY_PREVIEW)].to_vec();
        let encoded = is_encoded(&response_headers);

        let mut replayed = Exchange {
            id: 0,
            tunnel: original.tunnel.clone(),
            target: original.target.clone(),
            start_ms,
            duration_ms,
            method: original.method.clone(),
            path: original.path.clone(),
            request_headers: original.request_headers.clone(),
            request_body: original.request_body.clone(),
            request_body_truncated: false,
            request_size: original.request_size,
            status,
            response_headers,
            response_body: preview,
            response_body_truncated: truncated,
            response_size: body.len() as u64,
            encoded,
            replay: true,
        };
        let new_id = self.record(replayed.clone());
        replayed.id = new_id;
        Ok(replayed)
    }
}

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn owned_hyper_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

fn is_encoded(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-encoding")
            && !value.trim().is_empty()
            && !value.trim().eq_ignore_ascii_case("identity")
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

// ── Incremental HTTP/1 parser ───────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
struct PartialMessage {
    start_ms: u64,
    started: Option<Instant>,
    finished: Option<Instant>,
    method: String,
    path: String,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    body_size: u64,
    truncated: bool,
    encoded: bool,
    upgrade: bool,
}

impl PartialMessage {
    fn append_body(&mut self, data: &[u8]) {
        self.body_size = self.body_size.saturating_add(data.len() as u64);
        if self.body.len() < MAX_BODY_PREVIEW {
            let room = MAX_BODY_PREVIEW - self.body.len();
            self.body.extend_from_slice(&data[..data.len().min(room)]);
        }
    }

    fn finish(mut self) -> Self {
        self.truncated = self.body_size > self.body.len() as u64;
        self.finished = Some(Instant::now());
        self
    }
}

enum Phase {
    Headers,
    Body(u64),
    Chunked(ChunkedDecoder),
}

struct MessageParser {
    request: bool,
    buf: Vec<u8>,
    current: Option<PartialMessage>,
    phase: Phase,
    fatal: bool,
}

impl MessageParser {
    fn new(request: bool) -> Self {
        Self {
            request,
            buf: Vec::new(),
            current: None,
            phase: Phase::Headers,
            fatal: false,
        }
    }

    fn feed(&mut self, data: &[u8]) {
        if self.fatal {
            return;
        }
        if matches!(self.phase, Phase::Headers) && self.buf.len() + data.len() > MAX_HEADER_BYTES {
            self.fatal = true;
            return;
        }
        self.buf.extend_from_slice(data);
    }

    fn try_parse(&mut self, head_request: bool) -> Result<Option<PartialMessage>, ()> {
        if self.fatal {
            return Err(());
        }
        loop {
            match std::mem::replace(&mut self.phase, Phase::Headers) {
                Phase::Headers => {
                    if self.current.is_none() {
                        if self.buf.is_empty() {
                            return Ok(None);
                        }
                        let parsed = if self.request {
                            parse_request_head(&self.buf)?
                        } else {
                            parse_response_head(&self.buf)?
                        };
                        let Some(parsed) = parsed else {
                            return Ok(None);
                        };
                        self.buf.drain(..parsed.consumed);
                        let headers = parsed.headers;
                        let encoded = !self.request && is_encoded(&headers);
                        let mut message = PartialMessage {
                            start_ms: now_ms(),
                            started: Some(Instant::now()),
                            method: parsed.method,
                            path: parsed.path,
                            status: parsed.status,
                            headers,
                            encoded,
                            ..PartialMessage::default()
                        };
                        if !self.request && message.status == 101 {
                            message.upgrade = true;
                            self.current = Some(message);
                            self.phase = Phase::Headers;
                            return Ok(self.take_finished());
                        }
                        let mode =
                            body_mode(&message.headers, self.request, message.status, head_request);
                        self.current = Some(message);
                        match mode {
                            BodyMode::None => {
                                self.phase = Phase::Headers;
                                return Ok(self.take_finished());
                            }
                            BodyMode::Length(0) => {
                                self.phase = Phase::Headers;
                                return Ok(self.take_finished());
                            }
                            BodyMode::Length(length) => {
                                self.phase = Phase::Body(length);
                                continue;
                            }
                            BodyMode::Chunked => {
                                self.phase = Phase::Chunked(ChunkedDecoder::new());
                                continue;
                            }
                        }
                    }
                    return Ok(None);
                }
                Phase::Body(remaining) => {
                    if self.buf.is_empty() {
                        self.phase = Phase::Body(remaining);
                        return Ok(None);
                    }
                    let take = self
                        .buf
                        .len()
                        .min(remaining.min(usize::MAX as u64) as usize);
                    let current = self.current.as_mut().ok_or(())?;
                    let data = &self.buf[..take];
                    current.append_body(data);
                    self.buf.drain(..take);
                    let left = remaining - take as u64;
                    if left == 0 {
                        self.phase = Phase::Headers;
                        return Ok(self.take_finished());
                    }
                    self.phase = Phase::Body(left);
                    return Ok(None);
                }
                Phase::Chunked(mut decoder) => {
                    let current = self.current.as_mut().ok_or(())?;
                    let done = decoder.consume(&mut self.buf, current)?;
                    if done {
                        self.phase = Phase::Headers;
                        return Ok(self.take_finished());
                    }
                    self.phase = Phase::Chunked(decoder);
                    return Ok(None);
                }
            }
        }
    }

    fn take_finished(&mut self) -> Option<PartialMessage> {
        self.current.take().map(PartialMessage::finish)
    }
}

struct ParsedHead {
    consumed: usize,
    method: String,
    path: String,
    status: u16,
    headers: Vec<(String, String)>,
}

fn parse_request_head(buf: &[u8]) -> Result<Option<ParsedHead>, ()> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    match request.parse(buf) {
        Ok(httparse::Status::Partial) => Ok(None),
        Ok(httparse::Status::Complete(consumed)) => Ok(Some(ParsedHead {
            consumed,
            method: request.method.unwrap_or("").to_owned(),
            path: request.path.unwrap_or("").to_owned(),
            status: 0,
            headers: owned_httparse_headers(request.headers),
        })),
        Err(_) => Err(()),
    }
}

fn parse_response_head(buf: &[u8]) -> Result<Option<ParsedHead>, ()> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut response = httparse::Response::new(&mut headers);
    match response.parse(buf) {
        Ok(httparse::Status::Partial) => Ok(None),
        Ok(httparse::Status::Complete(consumed)) => Ok(Some(ParsedHead {
            consumed,
            method: String::new(),
            path: String::new(),
            status: response.code.unwrap_or(0),
            headers: owned_httparse_headers(response.headers),
        })),
        Err(_) => Err(()),
    }
}

fn owned_httparse_headers(headers: &[httparse::Header<'_>]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|header| {
            (
                header.name.to_owned(),
                String::from_utf8_lossy(header.value).trim().to_owned(),
            )
        })
        .collect()
}

enum BodyMode {
    None,
    Length(u64),
    Chunked,
}

fn body_mode(
    headers: &[(String, String)],
    request: bool,
    status: u16,
    head_request: bool,
) -> BodyMode {
    if !request && ((100..200).contains(&status) || status == 204 || status == 304 || head_request)
    {
        return BodyMode::None;
    }
    if has_chunked(headers) {
        return BodyMode::Chunked;
    }
    if let Some(length) = content_length(headers) {
        return BodyMode::Length(length);
    }
    BodyMode::None
}

fn has_chunked(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
    })
}

fn content_length(headers: &[(String, String)]) -> Option<u64> {
    headers.iter().find_map(|(name, value)| {
        if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

enum ChunkPhase {
    Size,
    Data(u64),
    DataCrlf,
    Trailers,
}

struct ChunkedDecoder {
    phase: ChunkPhase,
    line: Vec<u8>,
    crlf_seen: u8,
}

impl ChunkedDecoder {
    fn new() -> Self {
        Self {
            phase: ChunkPhase::Size,
            line: Vec::new(),
            crlf_seen: 0,
        }
    }

    fn consume(&mut self, buf: &mut Vec<u8>, message: &mut PartialMessage) -> Result<bool, ()> {
        let mut index = 0;
        let mut done = false;
        loop {
            match self.phase {
                ChunkPhase::Size => {
                    if index >= buf.len() {
                        break;
                    }
                    let byte = buf[index];
                    index += 1;
                    if byte == b'\n' {
                        let line = trim_cr(&self.line);
                        if line.is_empty() {
                            return Err(());
                        }
                        let size_text = line.split(|byte| *byte == b';').next().unwrap_or(&line);
                        let size_text = std::str::from_utf8(size_text).map_err(|_| ())?;
                        let size = u64::from_str_radix(size_text.trim(), 16).map_err(|_| ())?;
                        self.line.clear();
                        self.phase = if size == 0 {
                            ChunkPhase::Trailers
                        } else {
                            ChunkPhase::Data(size)
                        };
                    } else {
                        self.line.push(byte);
                        if self.line.len() > MAX_CHUNK_LINE {
                            return Err(());
                        }
                    }
                }
                ChunkPhase::Data(left) => {
                    let available = buf.len() - index;
                    if available == 0 {
                        break;
                    }
                    let take = available.min(left.min(usize::MAX as u64) as usize);
                    message.append_body(&buf[index..index + take]);
                    index += take;
                    let remaining = left - take as u64;
                    self.phase = if remaining == 0 {
                        ChunkPhase::DataCrlf
                    } else {
                        ChunkPhase::Data(remaining)
                    };
                }
                ChunkPhase::DataCrlf => {
                    if index >= buf.len() {
                        break;
                    }
                    let byte = buf[index];
                    index += 1;
                    if self.crlf_seen == 0 {
                        if byte != b'\r' {
                            return Err(());
                        }
                        self.crlf_seen = 1;
                    } else {
                        if byte != b'\n' {
                            return Err(());
                        }
                        self.crlf_seen = 0;
                        self.phase = ChunkPhase::Size;
                    }
                }
                ChunkPhase::Trailers => {
                    if index >= buf.len() {
                        break;
                    }
                    let byte = buf[index];
                    index += 1;
                    if byte == b'\n' {
                        let line = trim_cr(&self.line);
                        if line.is_empty() {
                            done = true;
                            break;
                        }
                        self.line.clear();
                    } else {
                        self.line.push(byte);
                        if self.line.len() > MAX_CHUNK_LINE {
                            return Err(());
                        }
                    }
                }
            }
        }
        buf.drain(..index);
        Ok(done)
    }
}

fn trim_cr(line: &[u8]) -> Vec<u8> {
    let mut line = line.to_vec();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    line
}

// ── Per-stream pairing ──────────────────────────────────────────────────────

pub(crate) struct StreamInspector {
    inspector: Arc<Inspector>,
    tunnel: String,
    target: String,
    state: Mutex<StreamState>,
}

struct StreamState {
    request: MessageParser,
    response: MessageParser,
    pending: VecDeque<PartialMessage>,
    disabled: bool,
}

impl StreamInspector {
    pub(crate) fn new(inspector: Arc<Inspector>, tunnel: String, target: String) -> Self {
        Self {
            inspector,
            tunnel,
            target,
            state: Mutex::new(StreamState {
                request: MessageParser::new(true),
                response: MessageParser::new(false),
                pending: VecDeque::new(),
                disabled: false,
            }),
        }
    }

    pub(crate) fn feed_request(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.disabled {
            return;
        }
        state.request.feed(bytes);
        loop {
            match state.request.try_parse(false) {
                Ok(Some(message)) => {
                    state.pending.push_back(message);
                    if state.pending.len() > MAX_PENDING {
                        state.disabled = true;
                        state.pending.clear();
                        break;
                    }
                }
                Ok(None) => break,
                Err(()) => {
                    state.disabled = true;
                    break;
                }
            }
        }
    }

    pub(crate) fn feed_response(&self, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.disabled {
            return;
        }
        state.response.feed(bytes);
        loop {
            let head_request = state
                .pending
                .front()
                .map(|request| request.method.eq_ignore_ascii_case("HEAD"))
                .unwrap_or(false);
            match state.response.try_parse(head_request) {
                Ok(Some(response)) => {
                    if (100..200).contains(&response.status) && response.status != 101 {
                        continue;
                    }
                    if let Some(request) = state.pending.pop_front() {
                        let exchange =
                            build_exchange(&self.tunnel, &self.target, request, response.clone());
                        self.inspector.record(exchange);
                    }
                    if response.upgrade {
                        state.disabled = true;
                        break;
                    }
                }
                Ok(None) => break,
                Err(()) => {
                    state.disabled = true;
                    break;
                }
            }
        }
    }
}

fn build_exchange(
    tunnel: &str,
    target: &str,
    request: PartialMessage,
    response: PartialMessage,
) -> Exchange {
    let duration_ms = match (request.started, response.finished) {
        (Some(start), Some(finish)) => finish.duration_since(start).as_secs_f64() * 1000.0,
        _ => 0.0,
    };
    Exchange {
        id: 0,
        tunnel: tunnel.to_owned(),
        target: target.to_owned(),
        start_ms: request.start_ms,
        duration_ms,
        method: request.method,
        path: request.path,
        request_headers: request.headers,
        request_body: request.body,
        request_body_truncated: request.truncated,
        request_size: request.body_size,
        status: response.status,
        response_headers: response.headers,
        response_body: response.body,
        response_body_truncated: response.truncated,
        response_size: response.body_size,
        encoded: response.encoded,
        replay: false,
    }
}

// ── Tee IO ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
pub(crate) enum Tap {
    Request,
    Response,
}

/// Pass-through I/O wrapper that observes reads without changing them.
pub(crate) struct TeeIo<T> {
    inner: T,
    stream: Arc<StreamInspector>,
    tap: Tap,
}

impl<T> TeeIo<T> {
    pub(crate) fn new(inner: T, stream: Arc<StreamInspector>, tap: Tap) -> Self {
        Self { inner, stream, tap }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for TeeIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let data = &buf.filled()[before..];
                if !data.is_empty() {
                    match this.tap {
                        Tap::Request => this.stream.feed_request(data),
                        Tap::Response => this.stream.feed_response(data),
                    }
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TeeIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

// ── HTTP server ─────────────────────────────────────────────────────────────

type RespBody = BoxBody<Bytes, Infallible>;

/// Running inspector server. Drop does not stop the task; call
/// [`InspectorHandle::shutdown`] for an orderly stop (CLI processes can simply
/// drop it and exit).
pub struct InspectorHandle {
    addr: SocketAddr,
    inspector: Arc<Inspector>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl InspectorHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn inspector(&self) -> Arc<Inspector> {
        self.inspector.clone()
    }

    pub async fn shutdown(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

/// Bind and serve the inspector dashboard.
pub async fn start(addr: SocketAddr) -> anyhow::Result<InspectorHandle> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| anyhow::anyhow!("could not bind inspector on {addr}: {err}"))?;
    let addr = listener.local_addr()?;
    let inspector = Inspector::new();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let serve_inspector = inspector.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _peer)) => {
                        let inspector = serve_inspector.clone();
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let service = service_fn(move |request| {
                                handle_request(request, inspector.clone())
                            });
                            let _ = server_http1::Builder::new()
                                .serve_connection(io, service)
                                .await;
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    });

    Ok(InspectorHandle {
        addr,
        inspector,
        shutdown,
        task,
    })
}

async fn handle_request(
    request: Request<hyper::body::Incoming>,
    inspector: Arc<Inspector>,
) -> Result<Response<RespBody>, Infallible> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = match (method, path.as_str()) {
        (Method::GET, "/") => text_response("text/html; charset=utf-8", INSPECTOR_HTML),
        (Method::GET, "/api/requests") => {
            let list = inspector.summaries();
            json_response(
                StatusCode::OK,
                serde_json::to_value(list).unwrap_or(Value::Array(Vec::new())),
            )
        }
        (Method::GET, "/api/stream") => return Ok(sse_response(inspector.subscribe())),
        (Method::GET, path) if path.starts_with("/api/requests/") => {
            match path.trim_start_matches("/api/requests/").parse::<u64>() {
                Ok(id) => match inspector.get(id) {
                    Some(exchange) => json_response(StatusCode::OK, exchange.detail_json()),
                    None => json_response(
                        StatusCode::NOT_FOUND,
                        json!({"error": format!("no request with id {id}")}),
                    ),
                },
                Err(_) => json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "request id must be a number"}),
                ),
            }
        }
        (Method::POST, path) if path.ends_with("/replay") => {
            let id = path
                .trim_start_matches("/api/requests/")
                .trim_end_matches("/replay")
                .parse::<u64>();
            match id {
                Ok(id) => match inspector.replay(id).await {
                    Ok(exchange) => json_response(StatusCode::OK, exchange.detail_json()),
                    Err(err) => json_response(StatusCode::CONFLICT, json!({"error": err})),
                },
                Err(_) => json_response(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "request id must be a number"}),
                ),
            }
        }
        _ => json_response(StatusCode::NOT_FOUND, json!({"error": "not found"})),
    };
    Ok(response)
}

fn text_response(content_type: &str, body: &str) -> Response<RespBody> {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .body(full_body(Bytes::from(body.to_owned())))
        .expect("static response")
}

fn json_response(status: StatusCode, value: Value) -> Response<RespBody> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(full_body(Bytes::from(body)))
        .expect("json response")
}

fn full_body(body: Bytes) -> RespBody {
    Full::new(body).map_err(|never| match never {}).boxed()
}

fn sse_response(receiver: broadcast::Receiver<ExchangeSummary>) -> Response<RespBody> {
    let stream = futures::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(summary) => {
                    let json = serde_json::to_string(&summary).unwrap_or_default();
                    let frame = Frame::data(Bytes::from(format!("data: {json}\n\n")));
                    return Some((Ok::<_, Infallible>(frame), receiver));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .header("connection", "keep-alive")
        .body(BodyExt::boxed(StreamBody::new(stream)))
        .expect("sse response")
}

/// Self-contained dark dashboard. No external assets.
const INSPECTOR_HTML: &str = include_str!("inspect_ui.html");

#[cfg(test)]
mod tests {
    use super::*;

    fn inspector() -> Arc<Inspector> {
        Inspector::with_capacity(500)
    }

    fn request(path: &str, body: &str) -> Vec<u8> {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n{body}").into_bytes()
    }

    fn response(status: u16, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn pairs_content_length_exchange() {
        let inspector = inspector();
        let stream = StreamInspector::new(
            inspector.clone(),
            "web".to_owned(),
            "localhost:3000".to_owned(),
        );
        stream.feed_request(
            b"POST /hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello",
        );
        stream.feed_response(
            b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\nContent-Type: text/plain\r\n\r\nok",
        );
        let exchanges = inspector.snapshot();
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].method, "POST");
        assert_eq!(exchanges[0].path, "/hello");
        assert_eq!(exchanges[0].status, 201);
        assert_eq!(exchanges[0].request_body, b"hello");
        assert_eq!(exchanges[0].response_body, b"ok");
    }

    #[test]
    fn decodes_chunked_response_body() {
        let inspector = inspector();
        let stream = StreamInspector::new(
            inspector.clone(),
            "web".to_owned(),
            "localhost:3000".to_owned(),
        );
        stream.feed_request(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.feed_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
        );
        let exchanges = inspector.snapshot();
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].response_body, b"hello world");
        assert_eq!(exchanges[0].response_size, 11);
    }

    #[test]
    fn pairs_three_pipelined_keep_alive_requests() {
        let inspector = inspector();
        let stream = StreamInspector::new(
            inspector.clone(),
            "web".to_owned(),
            "localhost:3000".to_owned(),
        );
        let mut requests = Vec::new();
        for path in ["/a", "/b", "/c"] {
            requests.extend_from_slice(&request(path, ""));
        }
        stream.feed_request(&requests);
        let mut responses = Vec::new();
        for body in ["1", "2", "3"] {
            responses.extend_from_slice(&response(200, body));
        }
        stream.feed_response(&responses);
        let exchanges = inspector.snapshot();
        assert_eq!(exchanges.len(), 3);
        assert_eq!(exchanges[2].path, "/a");
        assert_eq!(exchanges[0].path, "/c");
        assert_eq!(exchanges[2].response_body, b"1");
    }

    #[test]
    fn upgrade_stops_inspection_without_breaking() {
        let inspector = inspector();
        let stream = StreamInspector::new(
            inspector.clone(),
            "web".to_owned(),
            "localhost:3000".to_owned(),
        );
        stream.feed_request(
            b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        );
        stream.feed_response(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\nraw-bytes",
        );
        assert_eq!(inspector.snapshot().len(), 1);
        stream.feed_request(b"GET /ignored HTTP/1.1\r\n\r\n");
        stream.feed_response(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(inspector.snapshot().len(), 1);
    }

    #[test]
    fn garbage_disables_inspection_not_the_stream() {
        let inspector = inspector();
        let stream = StreamInspector::new(
            inspector.clone(),
            "web".to_owned(),
            "localhost:3000".to_owned(),
        );
        stream.feed_request(b"not http at all\r\n\r\n");
        stream.feed_response(b"also not http\r\n\r\n");
        assert!(inspector.snapshot().is_empty());
        // Further bytes are ignored rather than panicking.
        stream.feed_request(b"GET / HTTP/1.1\r\n\r\n");
        assert!(inspector.snapshot().is_empty());
    }

    #[test]
    fn truncates_large_bodies_and_marks_encoded_responses() {
        let inspector = inspector();
        let stream = StreamInspector::new(
            inspector.clone(),
            "web".to_owned(),
            "localhost:3000".to_owned(),
        );
        let body = vec![b'x'; MAX_BODY_PREVIEW + 100];
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(&body);
        stream.feed_request(b"GET /big HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.feed_response(&response);
        let exchanges = inspector.snapshot();
        assert_eq!(exchanges.len(), 1);
        assert!(exchanges[0].response_body_truncated);
        assert_eq!(exchanges[0].response_body.len(), MAX_BODY_PREVIEW);
        assert_eq!(exchanges[0].response_size, body.len() as u64);
        assert!(exchanges[0].encoded);
        let json = exchanges[0].detail_json();
        assert_eq!(json["response"]["body"]["text"], Value::Null);
        assert!(json["response"]["body"]["hex"].as_str().is_some());
    }

    #[test]
    fn ring_buffer_is_bounded() {
        let inspector = Inspector::with_capacity(500);
        for index in 0..501 {
            inspector.record(sample_exchange(&format!("/{index}")));
        }
        let snapshot = inspector.snapshot();
        assert_eq!(snapshot.len(), 500);
        assert_eq!(snapshot[0].path, "/500");
        assert_eq!(snapshot[499].path, "/1");
    }

    fn sample_exchange(path: &str) -> Exchange {
        Exchange {
            id: 0,
            tunnel: "web".to_owned(),
            target: "127.0.0.1:1".to_owned(),
            start_ms: 0,
            duration_ms: 1.0,
            method: "GET".to_owned(),
            path: path.to_owned(),
            request_headers: vec![("host".to_owned(), "localhost".to_owned())],
            request_body: Vec::new(),
            request_body_truncated: false,
            request_size: 0,
            status: 200,
            response_headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            response_body: b"ok".to_vec(),
            response_body_truncated: false,
            response_size: 2,
            encoded: false,
            replay: false,
        }
    }

    #[tokio::test]
    async fn replay_sends_the_captured_request_to_the_local_target() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 4096];
            let read = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer)
                .await
                .unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            assert!(request.starts_with("POST /echo HTTP/1.1"));
            assert!(request.ends_with("hello"));
            use tokio::io::AsyncWriteExt;
            socket
                .write_all(
                    b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n{\"k\":1}",
                )
                .await
                .unwrap();
        });

        let inspector = inspector();
        let mut exchange = sample_exchange("/echo");
        exchange.target = addr.to_string();
        exchange.method = "POST".to_owned();
        exchange.request_body = b"hello".to_vec();
        exchange.request_size = 5;
        exchange.request_headers = vec![
            ("host".to_owned(), "localhost".to_owned()),
            ("content-type".to_owned(), "text/plain".to_owned()),
        ];
        let id = inspector.record(exchange);
        let replayed = inspector.replay(id).await.unwrap();
        assert!(replayed.replay);
        assert_eq!(replayed.status, 202);
        assert_eq!(replayed.response_body, b"{\"k\":1}");
        assert_eq!(inspector.snapshot().len(), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn replay_http_endpoint_records_a_replay_exchange() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(String::from_utf8_lossy(&buffer[..read]).starts_with("GET /echo HTTP/1.1"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let handle = start("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let mut exchange = sample_exchange("/echo");
        exchange.target = upstream_addr.to_string();
        let id = handle.inspector().record(exchange);

        let mut client = TcpStream::connect(handle.addr()).await.unwrap();
        let request = format!(
            "POST /api/requests/{id}/replay HTTP/1.1\r\nHost: inspector\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"replay\":true"), "{response}");

        let snapshot = handle.inspector().snapshot();
        assert_eq!(snapshot.len(), 2);
        assert!(snapshot[0].replay);
        handle.shutdown().await;
        upstream.await.unwrap();
    }
}
