//! Forwarding a visitor's HTTP request into a tunnel and the response back.
//!
//! One request uses an idle pooled HTTP/1.1 connection for the tunnel when
//! available, otherwise opens a fresh yamux stream (`StreamOpen::Http`) and
//! runs `hyper::client::conn::http1` over it. Bodies are streamed in both
//! directions; nothing is buffered except the fixed-size chunks hyper hands
//! us.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use http::header::{
    HeaderValue, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION, SERVER, SET_COOKIE,
    UPGRADE,
};
use http::{HeaderMap, Method, Request, Response, StatusCode, Version};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use railgate_proto::{write_frame, RelayControl, RequestLog, StreamOpen};
use tokio::time::timeout;

use crate::body::{self, BodyFinish, LimitedBody, ProxyBody, ReqBody, RespBody};
use crate::path_mode;
use crate::pool::PoolCheckin;
use crate::state::{PendingGuard, RouteKind, SharedState, Tunnel};

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// An inbound request after routing chose a tunnel.
pub(crate) struct ForwardRequest {
    pub(crate) method: Method,
    /// Origin-form path + query forwarded to the application.
    pub(crate) path: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Incoming,
    pub(crate) on_upgrade: Option<hyper::upgrade::OnUpgrade>,
    pub(crate) peer: Option<SocketAddr>,
    /// `Some("/_t/<name>")` when served in path mode.
    pub(crate) path_prefix: Option<String>,
    /// Visitor request version (HTTP/1.0 is excluded from the fast path).
    pub(crate) version: Version,
}

pub(crate) fn text_response(status: StatusCode, message: &str) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain")
        .header(SERVER, crate::SERVER_HEADER)
        .body(body::full(Bytes::from(message.to_string())))
        .expect("static response")
}

pub(crate) async fn forward(
    state: SharedState,
    tunnel: Arc<Tunnel>,
    mut req: ForwardRequest,
) -> Response<RespBody> {
    // Single visitor-protection gate for every HTTP/WebSocket request.
    if let Some(response) = tunnel.access.check_http(
        &req.headers,
        req.peer,
        state.cfg.trusted_proxy,
        &state.metrics,
    ) {
        return response;
    }

    let started = Instant::now();
    let method_str = req.method.to_string();
    let metrics = state.metrics.clone();
    let access_log = state.cfg.access_log_json.then(|| body::AccessLogContext {
        client_ip: req.peer.map(|peer| peer.ip().to_string()),
        replica: state.replica_label(),
    });
    let is_upgrade = req.headers.contains_key(UPGRADE);
    // Decide before the header map is moved out of `req` below.
    let use_fast = crate::fastpath::eligible(&state.cfg, &req);
    let inflight = state.begin_request();
    let pending = PendingGuard::new(tunnel.clone());
    tunnel.request_count.fetch_add(1, Ordering::Relaxed);

    // ── Outbound headers ──
    let original_host = req
        .headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    // The inbound request is consumed here; move the map instead of cloning it.
    let mut headers = std::mem::take(&mut req.headers);
    apply_forwarded_headers(
        &mut headers,
        original_host.as_deref(),
        req.peer.as_ref(),
        state.cfg.trusted_proxy,
        &state.cfg.protocol,
    );
    if let RouteKind::Http {
        host_header: Some(host),
    } = &tunnel.kind
    {
        if let Ok(value) = HeaderValue::from_str(host) {
            headers.insert(HOST, value);
        }
    }
    strip_hop_by_hop(&mut headers, is_upgrade);

    // ── Body limit: reject an oversized declared body before opening a stream. ──
    if let Some(len) = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
    {
        if len > state.cfg.max_body_bytes {
            return text_response(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large\n");
        }
    }

    // Experimental fast path: bodyless HTTP/1.1 requests skip the hyper
    // tunnel-side client entirely. See `fastpath` for the eligibility rules.
    if use_fast {
        let fast = crate::fastpath::FastRequest {
            method: req.method,
            method_str,
            path: req.path,
            headers,
            peer: req.peer,
            started,
            metrics,
            access_log,
            pending,
            inflight,
        };
        return crate::fastpath::forward(state, tunnel, fast).await;
    }

    let bytes_in = Arc::new(AtomicU64::new(0));
    let exceeded = Arc::new(AtomicBool::new(false));
    let limited = LimitedBody::new(
        req.body,
        state.cfg.max_body_bytes,
        bytes_in.clone(),
        exceeded.clone(),
    );
    let request_body: ReqBody = limited.boxed();

    let uri = match req.path.parse::<http::Uri>() {
        Ok(uri) => uri,
        Err(_) => {
            return text_response(StatusCode::BAD_REQUEST, "Bad request path\n");
        }
    };
    // `req.path` is no longer needed; move it into the request log.
    let path_str = req.path;

    // ── Pick a pooled connection or open a new mux stream. ──
    let mut sender = match acquire_connection(&tunnel, req.peer.as_ref()).await {
        Ok(sender) => sender,
        Err(err) => {
            tracing::debug!(error = %err, tunnel = %tunnel.name, "could not open tunnel stream");
            return text_response(StatusCode::BAD_GATEWAY, "Tunnel client disconnected\n");
        }
    };

    let mut outbound = Request::new(request_body);
    *outbound.method_mut() = req.method.clone();
    *outbound.version_mut() = Version::HTTP_11;
    *outbound.uri_mut() = uri;
    *outbound.headers_mut() = headers;

    // ── Send, with a time-to-first-byte budget. ──
    let response = match timeout(state.cfg.request_timeout, sender.send_request(outbound)).await {
        Err(_) => {
            if exceeded.load(Ordering::SeqCst) {
                return text_response(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large\n");
            }
            return text_response(StatusCode::GATEWAY_TIMEOUT, "Tunnel request timed out\n");
        }
        Ok(Err(err)) => {
            if exceeded.load(Ordering::SeqCst) {
                return text_response(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large\n");
            }
            tracing::debug!(error = %err, tunnel = %tunnel.name, "tunnel request failed");
            return text_response(StatusCode::BAD_GATEWAY, "Tunnel request failed\n");
        }
        Ok(Ok(response)) => response,
    };

    // A chunked body can trip the limit while it is being uploaded, before the
    // tunnel's response head arrives.
    if exceeded.load(Ordering::SeqCst) {
        return text_response(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large\n");
    }

    // ── Upgrade (WebSocket) proxying ──
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return proxy_upgrade(
            tunnel,
            response,
            req.on_upgrade,
            sender,
            pending,
            inflight,
            started,
            method_str,
            path_str,
        );
    }

    let response = response;
    let status = response.status();
    let (mut parts, response_body) = response.into_parts();

    // Hop-by-hop headers are regenerated by our own HTTP/1.1 server.
    strip_hop_by_hop(&mut parts.headers, false);

    let mut html_prefix = None;
    if let Some(prefix) = &req.path_prefix {
        rewrite_response_headers(&mut parts.headers, prefix);
        let content_type = parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let content_encoding = parts
            .headers
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if status.is_success()
            && path_mode::is_html_content_type(content_type.as_deref())
            && !path_mode::is_compressed(content_encoding.as_deref())
        {
            // Rewriting changes the length; let hyper use chunked encoding.
            parts.headers.remove(CONTENT_LENGTH);
            parts.headers.remove("transfer-encoding");
            html_prefix = Some(prefix.clone());
        }
    }

    let expected_len = if method_str == "HEAD"
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        Some(0)
    } else if html_prefix.is_some() {
        None
    } else {
        parts
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
    };

    let finish = BodyFinish {
        tunnel: tunnel.id.clone(),
        method: method_str,
        path: path_str,
        status: status.as_u16(),
        started,
        bytes_in,
        control: tunnel.control_tx.clone(),
        metrics,
        access_log,
        _pending: pending,
        checkin: Some(PoolCheckin::new(tunnel.pool(), sender)),
        _inflight: inflight,
    };
    let body = ProxyBody::new(response_body, finish, html_prefix, expected_len).boxed();
    Response::from_parts(parts, body)
}

#[allow(clippy::too_many_arguments)]
fn proxy_upgrade(
    tunnel: Arc<Tunnel>,
    mut response: Response<Incoming>,
    inbound: Option<hyper::upgrade::OnUpgrade>,
    sender: SendRequest<ReqBody>,
    pending: PendingGuard,
    inflight: crate::state::InflightGuard,
    started: Instant,
    method: String,
    path: String,
) -> Response<RespBody> {
    let Some(inbound) = inbound else {
        return text_response(StatusCode::BAD_GATEWAY, "Tunnel request failed\n");
    };
    let outbound = hyper::upgrade::on(&mut response);
    let parts = response.into_parts().0;

    let tunnel_for_task = tunnel.clone();
    let control = tunnel.control_tx.clone();
    let tunnel_id = tunnel.id.clone();
    tokio::spawn(async move {
        // Keep the SendRequest alive until the raw copy finishes; dropping it
        // early can tear down the upgraded client connection.
        let _sender = sender;
        tunnel_for_task
            .ws_connections
            .fetch_add(1, Ordering::Relaxed);
        let (to_visitor, _from_visitor) = match tokio::join!(inbound, outbound) {
            (Ok(inbound), Ok(outbound)) => {
                let mut inbound = TokioIo::new(inbound);
                let mut outbound = TokioIo::new(outbound);
                tokio::io::copy_bidirectional(&mut inbound, &mut outbound)
                    .await
                    .unwrap_or((0, 0))
            }
            _ => (0, 0),
        };
        tunnel_for_task
            .ws_connections
            .fetch_sub(1, Ordering::Relaxed);
        let _ = control.try_send(RelayControl::RequestLog(RequestLog {
            tunnel: tunnel_id,
            method,
            path,
            status: 101,
            duration_ms: started.elapsed().as_secs_f64() * 1000.0,
            bytes_in: 0,
            bytes_out: to_visitor,
        }));
        drop(pending);
        drop(inflight);
    });

    Response::from_parts(parts, body::empty())
}

async fn acquire_connection(
    tunnel: &Arc<Tunnel>,
    peer: Option<&SocketAddr>,
) -> Result<SendRequest<ReqBody>, crate::body::BoxError> {
    if let Some(mut sender) = tunnel.pool().checkout() {
        if sender.ready().await.is_ok() {
            return Ok(sender);
        }
    }

    let mut stream = tunnel.mux.open().await?;
    write_frame(
        &mut stream,
        &StreamOpen::Http {
            tunnel: tunnel.id.clone(),
            peer: peer.map(|p| p.to_string()),
        },
    )
    .await?;
    let mut builder = hyper::client::conn::http1::Builder::new();
    builder.max_buf_size(crate::HTTP_MAX_BUF_SIZE);
    let (sender, connection) = builder.handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        if let Err(err) = connection.with_upgrades().await {
            tracing::debug!(error = %err, "tunnel http connection ended");
        }
    });
    Ok(sender)
}

/// Standard reverse-proxy headers, matching `addForwardedHeaders` in
/// `relay/src/server.ts`. Appends to an existing `X-Forwarded-For` chain.
pub(crate) fn apply_forwarded_headers(
    headers: &mut HeaderMap,
    original_host: Option<&str>,
    peer: Option<&SocketAddr>,
    trusted_proxy: bool,
    protocol: &str,
) {
    let socket_ip = peer.map(|p| p.ip().to_string());
    let mut client_ip = socket_ip.clone();
    if trusted_proxy {
        if let Some(first) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|xff| xff.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            client_ip = Some(first.to_string());
        }
    }
    let Some(ip) = client_ip else {
        return;
    };

    // Common case: no inbound X-Forwarded-For. Avoid collecting/joining a
    // vector for every request.
    let chain = match headers.get_all("x-forwarded-for").iter().count() {
        0 => ip.clone(),
        1 => headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(|prior| format!("{prior}, {ip}"))
            .unwrap_or_else(|| ip.clone()),
        _ => {
            let prior = headers
                .get_all("x-forwarded-for")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect::<Vec<_>>()
                .join(", ");
            if prior.is_empty() {
                ip.clone()
            } else {
                format!("{prior}, {ip}")
            }
        }
    };
    if let Ok(value) = HeaderValue::from_str(&chain) {
        headers.insert("x-forwarded-for", value);
    }
    if let Ok(value) = HeaderValue::from_str(protocol) {
        headers.insert("x-forwarded-proto", value);
    }
    if let Some(host) = original_host.filter(|h| !h.is_empty()) {
        if let Ok(value) = HeaderValue::from_str(host) {
            headers.insert("x-forwarded-host", value);
        }
    }

    let forwarded_for = if ip.contains(':') {
        format!("\"[{ip}]\"")
    } else {
        ip.clone()
    };
    let host_part = original_host
        .filter(|h| !h.is_empty())
        .map(|h| format!(";host={h}"))
        .unwrap_or_default();
    let forwarded = format!("for={forwarded_for}{host_part};proto={protocol}");
    if let Ok(value) = HeaderValue::from_str(&forwarded) {
        headers.insert("forwarded", value);
    }
}

pub(crate) fn strip_hop_by_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    if let Some(connection) = headers
        .get(CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    {
        for token in connection.split(',') {
            let name = token.trim();
            if name.is_empty() {
                continue;
            }
            if keep_upgrade
                && (name.eq_ignore_ascii_case("upgrade") || name.eq_ignore_ascii_case("keep-alive"))
            {
                continue;
            }
            headers.remove(name);
        }
    }
    for name in HOP_BY_HOP {
        if keep_upgrade && (name == "connection" || name == "upgrade") {
            continue;
        }
        headers.remove(name);
    }
}

pub(crate) fn rewrite_response_headers(headers: &mut HeaderMap, prefix: &str) {
    if let Some(location) = headers.get(LOCATION).and_then(|v| v.to_str().ok()) {
        let rewritten = path_mode::rewrite_location(location, prefix);
        if let Ok(value) = HeaderValue::from_str(&rewritten) {
            headers.insert(LOCATION, value);
        }
    }
    if headers.contains_key(SET_COOKIE) {
        let values: Vec<String> = headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .map(|v| path_mode::rewrite_set_cookie(v, prefix))
            .collect();
        headers.remove(SET_COOKIE);
        for value in values {
            if let Ok(value) = HeaderValue::from_str(&value) {
                headers.append(SET_COOKIE, value);
            }
        }
    }
}
