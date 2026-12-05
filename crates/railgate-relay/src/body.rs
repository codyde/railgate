//! Body types used by the relay.
//!
//! Both directions stream without buffering:
//! * [`LimitedBody`] counts/enforces the request body limit while it is
//!   forwarded to the tunnel.
//! * [`ProxyBody`] streams the tunnel's response, records the `RequestLog`
//!   when the body finishes, and returns the HTTP/1.1 connection to the
//!   tunnel's idle pool for reuse.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use http_body_util::{combinators::BoxBody, BodyExt, Empty, Full};
use hyper::body::Incoming;
use railgate_proto::{RelayControl, RequestLog};
use tokio::sync::mpsc;

use crate::path_mode::HtmlRewrite;
use crate::pool::PoolCheckin;
use crate::state::PendingGuard;

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync>;
/// Request body the relay's HTTP/1.1 client sends into a tunnel.
pub(crate) type ReqBody = BoxBody<Bytes, BoxError>;
/// Response body the relay's HTTP server sends to the visitor.
pub(crate) type RespBody = BoxBody<Bytes, BoxError>;

pub(crate) fn empty() -> RespBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

pub(crate) fn full(bytes: impl Into<Bytes>) -> RespBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

#[derive(Debug)]
struct BodyTooLarge;

impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request body too large")
    }
}
impl std::error::Error for BodyTooLarge {}

/// Wraps the visitor's request body: counts bytes and fails past `max`.
pub(crate) struct LimitedBody {
    inner: Incoming,
    max: u64,
    total: u64,
    counter: Arc<AtomicU64>,
    exceeded: Arc<AtomicBool>,
}

impl LimitedBody {
    pub(crate) fn new(
        inner: Incoming,
        max: u64,
        counter: Arc<AtomicU64>,
        exceeded: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            max,
            total: 0,
            counter,
            exceeded,
        }
    }
}

impl Body for LimitedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.as_mut().get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.total += data.len() as u64;
                    this.counter.store(this.total, Ordering::Relaxed);
                    if this.total > this.max {
                        this.exceeded.store(true, Ordering::SeqCst);
                        return Poll::Ready(Some(Err(Box::new(BodyTooLarge))));
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(Box::new(err) as BoxError))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
}

/// Access-log-only context. Built only when `RAILGATE_ACCESS_LOG=json`, so the
/// default request path performs no logging-related allocation.
pub(crate) struct AccessLogContext {
    pub client_ip: Option<String>,
    pub replica: String,
}

/// Everything needed to finish an exchange once the response body ends.
pub(crate) struct BodyFinish {
    pub tunnel: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub started: Instant,
    pub bytes_in: Arc<AtomicU64>,
    pub control: mpsc::Sender<RelayControl>,
    pub metrics: Arc<crate::metrics::Metrics>,
    pub access_log: Option<AccessLogContext>,
    pub _pending: PendingGuard,
    pub checkin: Option<PoolCheckin>,
    pub _inflight: crate::state::InflightGuard,
}

impl BodyFinish {
    pub(crate) fn complete(self, bytes_out: u64) {
        if let Some(checkin) = self.checkin {
            checkin.checkin();
        }
        let duration = self.started.elapsed().as_secs_f64();
        let bytes_in = self.bytes_in.load(Ordering::Relaxed);
        self.metrics
            .record_http(self.status, duration, bytes_in, bytes_out);
        if let Some(context) = &self.access_log {
            println!(
                "{}",
                crate::metrics::access_log_json(
                    &self.tunnel,
                    &self.method,
                    &self.path,
                    self.status,
                    duration * 1000.0,
                    bytes_in,
                    bytes_out,
                    context.client_ip.as_deref(),
                    &context.replica,
                )
            );
        }
        let log = RequestLog {
            tunnel: self.tunnel,
            method: self.method,
            path: self.path,
            status: self.status,
            duration_ms: duration * 1000.0,
            bytes_in,
            bytes_out,
        };
        // Logs are advisory: drop them rather than stalling a body stream when
        // the control channel is full.
        let _ = self.control.try_send(RelayControl::RequestLog(log));
        // `pending` drops here.
    }

    pub(crate) fn aborted(self, bytes_out: u64) {
        let duration = self.started.elapsed().as_secs_f64();
        let bytes_in = self.bytes_in.load(Ordering::Relaxed);
        self.metrics
            .record_http_error(duration, bytes_in, bytes_out);
        // Dropping `checkin` closes the tunnel connection; an aborted body is
        // never reused.
    }
}

/// Streams the tunnel's HTTP/1.1 response back to the visitor.
pub(crate) struct ProxyBody {
    inner: Incoming,
    finish: Option<BodyFinish>,
    html: Option<HtmlRewrite>,
    bytes_out: u64,
    /// Declared body length. Hyper may stop polling a content-length body once
    /// the declared bytes are delivered, so completion is also verified in
    /// `Drop`; without that the connection could never return to the pool.
    expected_len: Option<u64>,
}

impl ProxyBody {
    pub(crate) fn new(
        inner: Incoming,
        finish: BodyFinish,
        html_prefix: Option<String>,
        expected_len: Option<u64>,
    ) -> Self {
        Self {
            inner,
            finish: Some(finish),
            html: html_prefix.map(HtmlRewrite::new),
            bytes_out: 0,
            expected_len,
        }
    }

    fn finalize(&mut self) {
        if let Some(finish) = self.finish.take() {
            finish.complete(self.bytes_out);
        }
    }

    fn is_complete(&self) -> bool {
        match self.expected_len {
            Some(expected) => self.bytes_out >= expected,
            None => false,
        }
    }
}

impl Drop for ProxyBody {
    fn drop(&mut self) {
        // Hyper can consider a content-length response finished without ever
        // polling the body to `None`. If every declared byte made it through,
        // the tunnel connection is clean and can be reused. Otherwise count
        // the exchange as an error (status_class="error").
        if let Some(finish) = self.finish.take() {
            if self.is_complete() {
                finish.complete(self.bytes_out);
            } else {
                finish.aborted(self.bytes_out);
            }
        }
    }
}

impl Body for ProxyBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        loop {
            let this = self.as_mut().get_mut();
            match Pin::new(&mut this.inner).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        this.bytes_out += data.len() as u64;
                    }
                    if let Some(html) = this.html.as_mut() {
                        if let Some(data) = frame.data_ref() {
                            let out = html.push(Bytes::copy_from_slice(data));
                            if out.is_empty() {
                                continue;
                            }
                            return Poll::Ready(Some(Ok(Frame::data(out))));
                        }
                    }
                    return Poll::Ready(Some(Ok(frame)));
                }
                Poll::Ready(Some(Err(err))) => {
                    let bytes_out = this.bytes_out;
                    if let Some(finish) = this.finish.take() {
                        finish.aborted(bytes_out);
                    }
                    return Poll::Ready(Some(Err(Box::new(err) as BoxError)));
                }
                Poll::Ready(None) => {
                    if let Some(html) = this.html.as_mut() {
                        if let Some(out) = html.finish() {
                            if !out.is_empty() {
                                this.html = None;
                                return Poll::Ready(Some(Ok(Frame::data(out))));
                            }
                        }
                        this.html = None;
                    }
                    this.finalize();
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn size_hint(&self) -> SizeHint {
        if self.html.is_some() {
            // Rewriting changes the length; let hyper use chunked encoding.
            SizeHint::default()
        } else {
            self.inner.size_hint()
        }
    }

    fn is_end_stream(&self) -> bool {
        self.html.is_none() && self.inner.is_end_stream()
    }
}
