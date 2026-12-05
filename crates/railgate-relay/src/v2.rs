//! Legacy protocol-v2 tunnel sessions.
//!
//! Protocol v2 multiplexes every request and proxied WebSocket over one
//! WebSocket: JSON text frames carry control messages and binary frames
//! `[opcode:1][idLen:1][id][payload]` carry bodies and WS payloads. There is no
//! yamux, so the relay has to do its own multiplexing and flow control.
//!
//! Design notes:
//! * One writer task owns the socket. Control messages go through an unbounded
//!   channel so flow-pause/resume can never be dropped; body/WS frames go
//!   through a bounded channel and await capacity (per-request backpressure
//!   without ever stopping the shared reader for one slow exchange).
//! * The reader never blocks on a slow visitor. Each in-flight response has a
//!   bounded byte queue; crossing the high-water mark emits `flow-pause`, and
//!   filling the hard cap aborts that one exchange (old clients ignore
//!   `flow-pause`, so we cannot rely on them stopping).
//! * Request uploads are read from the visitor by a per-request task. A
//!   `flow-pause` from the client pauses that task only; the shared socket
//!   reader keeps running.
//! * Tunnels live in the same registry as v3 tunnels, so names, `--force`,
//!   the dashboard API and history all work the same way.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{
    CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY,
    TRANSFER_ENCODING, UPGRADE,
};
use http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use railgate_proto::{Mux, MuxConfig, RelayControl, Side, DASHBOARD_SUBDOMAIN};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tokio_util::sync::CancellationToken;

use crate::access::{AccessPolicy, Principal, Scope};
use crate::body::{self, BoxError, RespBody};
use crate::forward::{self, ForwardRequest};
use crate::path_mode;
use crate::pool::Pool;
use crate::server::effective_client_ip;
use crate::state::{InflightGuard, PendingGuard, RouteKind, SharedState, Tunnel};
use crate::store::now_ms;

const PROTOCOL_VERSION: u32 = 2;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const WRITER_QUEUE: usize = 64;
const BODY_CHUNK: usize = 64 * 1024;
/// Ask the client to pause once this many response bytes are queued.
const RESPONSE_PAUSE_BYTES: usize = 1024 * 1024;
const RESPONSE_RESUME_BYTES: usize = 512 * 1024;
/// Hard cap for clients that ignore `flow-pause`; that exchange is aborted.
const RESPONSE_ABORT_BYTES: usize = 32 * 1024 * 1024;

const FRAME_CONTROL_TEXT: u8 = 0x00;
const FRAME_REQUEST_BODY: u8 = 0x01;
const FRAME_RESPONSE_BODY: u8 = 0x02;
const FRAME_WS_TEXT: u8 = 0x03;
const FRAME_WS_BINARY: u8 = 0x04;

/// Outbound control traffic. Kept separate from [`V2Frame`] so flow-control
/// messages and close frames are never dropped when the frame channel is full.
enum Ctl {
    Text(String),
    Close(u16, String),
}

struct V2Frame {
    opcode: u8,
    id: String,
    payload: Bytes,
}

/// State shared by the session loop, per-request tasks, and the dashboard.
pub(crate) struct V2Conn {
    ctrl: mpsc::UnboundedSender<Ctl>,
    frames: mpsc::Sender<V2Frame>,
    pending: Mutex<HashMap<String, Arc<V2Pending>>>,
    ws_conns: Mutex<HashMap<String, mpsc::Sender<VisitorMsg>>>,
    alive: AtomicBool,
}

impl V2Conn {
    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn send_text(&self, value: Value) {
        let _ = self.ctrl.send(Ctl::Text(value.to_string()));
    }

    /// Control text that must stay ordered with body/WS frames on the same
    /// exchange (request-head/end, ws-open/close). Shares the frame lane.
    async fn send_ordered_text(&self, value: Value) -> bool {
        self.frames
            .send(V2Frame {
                opcode: FRAME_CONTROL_TEXT,
                id: String::new(),
                payload: Bytes::from(value.to_string()),
            })
            .await
            .is_ok()
    }

    fn send_error(&self, message: &str) {
        self.send_text(json!({ "type": "error", "message": message }));
    }

    fn send_notice(&self, message: &str, code: Option<&str>) {
        let mut value = json!({ "type": "notice", "message": message });
        if let Some(code) = code {
            value["code"] = Value::String(code.to_string());
        }
        self.send_text(value);
    }

    fn send_flow(&self, kind: &str, id: &str) {
        self.send_text(json!({ "type": kind, "id": id }));
    }

    fn abort_request(&self, id: &str, message: &str) {
        self.send_text(json!({ "type": "request-abort", "id": id, "message": message }));
    }

    fn close(&self, code: u16, reason: &str) {
        let _ = self.ctrl.send(Ctl::Close(code, reason.to_string()));
    }
}

impl Drop for V2Conn {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

struct Queue {
    chunks: VecDeque<Bytes>,
    bytes: usize,
    finished: bool,
    failed: bool,
    flow_paused: bool,
    waker: Option<Waker>,
}

impl Queue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            bytes: 0,
            finished: false,
            failed: false,
            flow_paused: false,
            waker: None,
        }
    }
}

enum HeadOutcome {
    Head(u16, HeaderMap),
    Error(u16, String),
    Aborted,
}

struct V2Pending {
    id: String,
    conn: Arc<V2Conn>,
    head_tx: Mutex<Option<oneshot::Sender<HeadOutcome>>>,
    head_received: AtomicBool,
    queue: Mutex<Queue>,
    req_paused: AtomicBool,
    resume: Notify,
    cancel: CancellationToken,
    abort_sent: AtomicBool,
}

impl V2Pending {
    fn new(id: String, conn: Arc<V2Conn>, head_tx: oneshot::Sender<HeadOutcome>) -> Self {
        Self {
            id,
            conn,
            head_tx: Mutex::new(Some(head_tx)),
            head_received: AtomicBool::new(false),
            queue: Mutex::new(Queue::new()),
            req_paused: AtomicBool::new(false),
            resume: Notify::new(),
            cancel: CancellationToken::new(),
            abort_sent: AtomicBool::new(false),
        }
    }

    fn deliver(&self, outcome: HeadOutcome) {
        if let Some(tx) = self.head_tx.lock().unwrap().take() {
            let _ = tx.send(outcome);
        }
    }

    /// Queue one response-body chunk. `false` means the hard cap was hit.
    fn push_chunk(&self, payload: Bytes) -> bool {
        let wake;
        let mut pause = false;
        {
            let mut queue = self.queue.lock().unwrap();
            if queue.finished {
                return true;
            }
            if queue.bytes + payload.len() > RESPONSE_ABORT_BYTES {
                return false;
            }
            queue.bytes += payload.len();
            queue.chunks.push_back(payload);
            wake = queue.waker.take();
            if !queue.flow_paused && queue.bytes >= RESPONSE_PAUSE_BYTES {
                queue.flow_paused = true;
                pause = true;
            }
        }
        if let Some(waker) = wake {
            waker.wake();
        }
        if pause {
            self.conn.send_flow("flow-pause", &self.id);
        }
        true
    }

    fn finish(&self) {
        let waker = {
            let mut queue = self.queue.lock().unwrap();
            queue.finished = true;
            queue.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn fail(&self) {
        let waker = {
            let mut queue = self.queue.lock().unwrap();
            queue.finished = true;
            queue.failed = true;
            queue.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Abort for a relay-side reason (timeout, size limit). Sends
    /// `request-abort` and optionally replaces a not-yet-delivered head.
    fn abort_with(&self, outcome: HeadOutcome, message: &str) {
        if self.abort_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.cancel();
        self.deliver(outcome);
        self.finish();
        self.conn.abort_request(&self.id, message);
        self.conn.pending.lock().unwrap().remove(&self.id);
    }

    /// The visitor went away before the response completed.
    fn client_gone(&self) {
        if self.abort_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.cancel();
        self.deliver(HeadOutcome::Aborted);
        self.finish();
        self.conn.abort_request(&self.id, "client closed");
        self.conn.pending.lock().unwrap().remove(&self.id);
    }

    /// The tunnel client disconnected: end started responses, 502 pending ones.
    fn disconnect(&self) {
        if self.abort_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.cancel();
        self.deliver(HeadOutcome::Aborted);
        self.finish();
    }

    fn overflow(&self) {
        if self.abort_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.cancel();
        self.fail();
        self.conn.abort_request(&self.id, "flow control overflow");
        self.conn.pending.lock().unwrap().remove(&self.id);
    }

    fn pause_upload(&self) {
        self.req_paused.store(true, Ordering::SeqCst);
    }

    fn resume_upload(&self) {
        self.req_paused.store(false, Ordering::SeqCst);
        self.resume.notify_one();
    }

    async fn wait_unpaused(&self) {
        while self.req_paused.load(Ordering::SeqCst) {
            self.resume.notified().await;
        }
    }
}

// ── Connection setup ──

pub(crate) async fn accept(
    state: SharedState,
    principal: std::sync::Arc<Principal>,
    headers: HeaderMap,
    on_upgrade: Option<OnUpgrade>,
    peer: SocketAddr,
) -> Response<RespBody> {
    let Some(key) = headers
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
    else {
        return text_response(StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key\n");
    };
    let Some(upgrade) = on_upgrade else {
        return text_response(
            StatusCode::UPGRADE_REQUIRED,
            "Expected a WebSocket upgrade\n",
        );
    };
    let accept = derive_accept_key(key.as_bytes());
    let client_ip = effective_client_ip(&state, &headers, peer);

    tokio::spawn(async move {
        match upgrade.await {
            Ok(upgraded) => {
                let ws =
                    WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None)
                        .await;
                run_session(state, principal, ws, Some(client_ip)).await;
            }
            Err(err) => {
                tracing::debug!(error = %err, "v2 websocket upgrade failed");
            }
        }
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(CONNECTION, "upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .header(http::header::SERVER, crate::SERVER_HEADER)
        .body(body::empty())
        .expect("101 response")
}

async fn run_session<S>(
    state: SharedState,
    principal: std::sync::Arc<Principal>,
    ws: WebSocketStream<S>,
    client_ip: Option<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _session_guard = state.metrics.session(crate::metrics::Protocol::V2);
    let (sink, mut stream) = ws.split();
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel::<Ctl>();
    let (frame_tx, frame_rx) = mpsc::channel::<V2Frame>(WRITER_QUEUE);
    let writer = tokio::spawn(writer_loop(sink, ctrl_rx, frame_rx));

    let conn = Arc::new(V2Conn {
        ctrl: ctrl_tx,
        frames: frame_tx,
        pending: Mutex::new(HashMap::new()),
        ws_conns: Mutex::new(HashMap::new()),
        alive: AtomicBool::new(true),
    });

    let mut tunnel: Option<Arc<Tunnel>> = None;
    let mut tunnel_cancel = CancellationToken::new();
    let mut last_activity = Instant::now();
    let mut heartbeat = interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reason = "disconnected";

    'session: loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => {
                reason = "relay shutting down";
                break;
            }
            _ = tunnel_cancel.cancelled() => {
                if state.shutting_down.load(Ordering::SeqCst) {
                    reason = "relay shutting down";
                } else {
                    if let Some(current) = &tunnel {
                        conn.send_notice(
                            &format!(
                                "Subdomain \"{}\" was reclaimed by a new tunnel",
                                current.name
                            ),
                            None,
                        );
                    }
                    reason = "subdomain reclaimed";
                }
                break;
            }
            _ = heartbeat.tick() => {
                if last_activity.elapsed() > IDLE_TIMEOUT {
                    reason = "heartbeat timeout";
                    break;
                }
                conn.send_text(json!({ "type": "ping" }));
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        last_activity = Instant::now();
                        let parsed = match serde_json::from_str::<ClientMsg>(&text) {
                            Ok(parsed) => parsed,
                            Err(_) => {
                                conn.send_error("Invalid message");
                                continue;
                            }
                        };
                        match parsed {
                            ClientMsg::Register { subdomain, protocol_version, force } => {
                                if tunnel.is_some() {
                                    conn.send_error("Already registered");
                                    continue;
                                }
                                match register(
                                    &state,
                                    &principal,
                                    &conn,
                                    subdomain,
                                    protocol_version,
                                    force,
                                    client_ip.clone(),
                                ).await {
                                    Ok(registered) => {
                                        tunnel_cancel = registered.cancel.clone();
                                        tunnel = Some(registered);
                                    }
                                    Err(RegisterError::Fatal(message)) => {
                                        conn.send_error(&message);
                                        conn.close(1002, "Protocol version mismatch");
                                        reason = "protocol mismatch";
                                        break 'session;
                                    }
                                    Err(RegisterError::Soft(message)) => {
                                        conn.send_error(&message);
                                    }
                                }
                            }
                            ClientMsg::ResponseHead { id, status, headers } => {
                                on_response_head(&conn, &id, status, headers);
                            }
                            ClientMsg::ResponseEnd { id } => {
                                on_response_end(&conn, &id);
                            }
                            ClientMsg::ResponseError { id, status, message } => {
                                on_response_error(&conn, &id, status, message);
                            }
                            ClientMsg::FlowPause { id } => {
                                if let Some(pending) = pending_of(&conn, &id) {
                                    pending.pause_upload();
                                }
                            }
                            ClientMsg::FlowResume { id } => {
                                if let Some(pending) = pending_of(&conn, &id) {
                                    pending.resume_upload();
                                }
                            }
                            ClientMsg::WsFailed { id, message } => {
                                close_visitor(&conn, &id, 1011, &message);
                            }
                            ClientMsg::WsClose { id, code, reason } => {
                                let code = sanitize_close_code(code);
                                let reason = reason.unwrap_or_default();
                                close_visitor(&conn, &id, code, &reason);
                            }
                            ClientMsg::Pong | ClientMsg::WsOpened { .. } => {}
                            ClientMsg::Unknown => {}
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        last_activity = Instant::now();
                        on_binary_frame(&conn, data);
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Ping(_))) => {
                        last_activity = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }

    conn.alive.store(false, Ordering::SeqCst);
    match reason {
        "subdomain reclaimed" => conn.close(1001, "Subdomain reclaimed"),
        "relay shutting down" => conn.close(1001, "Relay shutting down"),
        "heartbeat timeout" => conn.close(1001, "Heartbeat timeout"),
        _ => {}
    }
    cleanup(&state, &conn, tunnel.take(), reason).await;

    drop(conn);
    let _ = timeout(Duration::from_secs(2), writer).await;
}

async fn writer_loop<S>(
    mut sink: futures::stream::SplitSink<WebSocketStream<S>, Message>,
    mut ctrl: mpsc::UnboundedReceiver<Ctl>,
    mut frames: mpsc::Receiver<V2Frame>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut ctrl_open = true;
    let mut frames_open = true;
    while ctrl_open || frames_open {
        tokio::select! {
            biased;
            message = ctrl.recv(), if ctrl_open => {
                match message {
                    Some(Ctl::Text(text)) => {
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(Ctl::Close(code, reason)) => {
                        let frame = CloseFrame {
                            code: CloseCode::from(code),
                            reason: reason.into(),
                        };
                        let _ = sink.send(Message::Close(Some(frame))).await;
                        let _ = sink.close().await;
                        break;
                    }
                    None => ctrl_open = false,
                }
            }
            frame = frames.recv(), if frames_open => {
                match frame {
                    Some(frame) => {
                        let sent = if frame.opcode == FRAME_CONTROL_TEXT {
                            let text = String::from_utf8_lossy(&frame.payload).into_owned();
                            sink.send(Message::Text(text.into())).await
                        } else {
                            let bytes = encode_frame(frame.opcode, &frame.id, &frame.payload);
                            sink.send(Message::Binary(bytes.into())).await
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                    None => frames_open = false,
                }
            }
        }
    }
}

async fn cleanup(
    state: &SharedState,
    conn: &Arc<V2Conn>,
    tunnel: Option<Arc<Tunnel>>,
    reason: &str,
) {
    conn.alive.store(false, Ordering::SeqCst);

    let pendings: Vec<Arc<V2Pending>> = {
        let mut map = conn.pending.lock().unwrap();
        map.drain().map(|(_, pending)| pending).collect()
    };
    for pending in pendings {
        pending.disconnect();
    }

    let visitors: Vec<mpsc::Sender<VisitorMsg>> = {
        let mut map = conn.ws_conns.lock().unwrap();
        map.drain().map(|(_, sender)| sender).collect()
    };
    for sender in visitors {
        let _ = sender.try_send(VisitorMsg::Close(1001, "Tunnel disconnected".to_string()));
    }

    if let Some(tunnel) = tunnel {
        state.retire_tunnel(&tunnel, reason);
    }
}

// ── Registration ──

enum RegisterError {
    /// Protocol mismatch: send the error then close with 1002.
    Fatal(String),
    /// Conflict/reserved name: report and keep the socket open.
    Soft(String),
}

async fn register(
    state: &SharedState,
    principal: &Principal,
    conn: &Arc<V2Conn>,
    subdomain: Option<String>,
    protocol_version: Option<u32>,
    force: bool,
    client_ip: Option<String>,
) -> Result<Arc<Tunnel>, RegisterError> {
    if protocol_version != Some(PROTOCOL_VERSION) {
        return Err(RegisterError::Fatal(format!(
            "Protocol version mismatch (relay: {PROTOCOL_VERSION}, client: {}). Run: npm install -g railgate@latest",
            protocol_version
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        )));
    }

    let requested = subdomain
        .map(|value| sanitize_name(&value))
        .filter(|value| !value.is_empty());
    if requested.as_deref() == Some(DASHBOARD_SUBDOMAIN) {
        return Err(RegisterError::Soft(format!(
            "Subdomain \"{DASHBOARD_SUBDOMAIN}\" is reserved for the relay dashboard"
        )));
    }
    if !principal.allows(Scope::Http) {
        return Err(RegisterError::Soft(format!(
            "token \"{}\" is not allowed to register an http tunnel",
            principal.name
        )));
    }
    if let Some(name) = &requested {
        if !principal.allows_name(name) {
            return Err(RegisterError::Soft(format!(
                "token \"{}\" may not claim the name \"{name}\"",
                principal.name
            )));
        }
    }

    // Serialize name allocation with v3 registrations.
    let _guard = state.register_lock.lock().await;

    let mut requested = requested;
    if let Some(name) = &requested {
        if let Some(existing) = state.tunnel(name) {
            if !existing.is_live() {
                state.retire_tunnel(&existing, "disconnected");
            } else if force {
                if existing.v2.is_none() {
                    // v2 sessions watch their tunnel's cancellation token and
                    // send their own notice + close.
                    let _ = existing.control_tx.try_send(RelayControl::Notice {
                        message: format!(
                            "Subdomain \"{}\" was reclaimed by a new tunnel",
                            existing.name
                        ),
                        code: Some("reclaimed".to_string()),
                    });
                }
                state.retire_tunnel(&existing, "subdomain reclaimed");
            } else {
                return Err(RegisterError::Soft(format!(
                    "Subdomain \"{}\" is already in use",
                    existing.name
                )));
            }
        }
    }

    if let Some(name) = &requested {
        match crate::peers::check_name(state, name, force).await {
            crate::peers::PeerNameCheck::Clear => {}
            crate::peers::PeerNameCheck::Evicted => {}
            crate::peers::PeerNameCheck::Conflict(message)
            | crate::peers::PeerNameCheck::EvictionFailed(message) => {
                return Err(RegisterError::Soft(message));
            }
        }
    }

    let name = match requested.take() {
        Some(name) => name,
        None => {
            let mut chosen = None;
            for _ in 0..200 {
                let Some(candidate) = principal.auto_name() else {
                    break;
                };
                if candidate == DASHBOARD_SUBDOMAIN || state.tunnel(&candidate).is_some() {
                    continue;
                }
                match crate::peers::check_name(state, &candidate, false).await {
                    crate::peers::PeerNameCheck::Clear | crate::peers::PeerNameCheck::Evicted => {
                        chosen = Some(candidate);
                        break;
                    }
                    crate::peers::PeerNameCheck::Conflict(_)
                    | crate::peers::PeerNameCheck::EvictionFailed(_) => continue,
                }
            }
            chosen.ok_or_else(|| {
                RegisterError::Soft(format!(
                    "token \"{}\" cannot be auto-assigned a name matching its patterns; request an explicit subdomain",
                    principal.name
                ))
            })?
        }
    };

    let created_at = now_ms();
    let record_id = state
        .store
        .open_tunnel(&name, client_ip.clone(), created_at)
        .await;

    // `Tunnel` carries a yamux handle that v2 never uses. Give it a closed
    // driver instead of reshaping the shared struct (keeps the TCP work
    // independent).
    let (mux, incoming) = Mux::spawn(
        {
            let (io, peer) = tokio::io::duplex(64);
            drop(peer);
            io
        },
        Side::Relay,
        MuxConfig::default(),
    );
    drop(incoming);

    // Bridge the shared `RelayControl` channel (used by prefix-escape notices
    // and, potentially, other relay code) into v2 JSON.
    let (relay_tx, mut relay_rx) = mpsc::channel::<RelayControl>(64);
    let ctrl = conn.ctrl.clone();
    tokio::spawn(async move {
        while let Some(message) = relay_rx.recv().await {
            if let RelayControl::Notice { message, code } = message {
                let mut value = json!({ "type": "notice", "message": message });
                if let Some(code) = code {
                    value["code"] = Value::String(code);
                }
                let _ = ctrl.send(Ctl::Text(value.to_string()));
            }
        }
    });

    let tunnel = Arc::new(Tunnel {
        id: name.clone(),
        name: name.clone(),
        kind: RouteKind::Http { host_header: None },
        mux,
        control_tx: relay_tx,
        v2: Some(conn.clone()),
        session: Weak::new(),
        client_ip,
        tcp_addr: None,
        access: Arc::new(AccessPolicy::default()),
        token_name: principal.name.clone(),
        pool: Arc::new(Pool::new()),
        fast_pool: Arc::new(crate::fastpath::FastPool::new()),
        record_id,
        created_at,
        request_count: Default::default(),
        pending_requests: Default::default(),
        ws_connections: Default::default(),
        warned_path_leak: Default::default(),
        closed: AtomicBool::new(false),
        cancel: CancellationToken::new(),
    });

    state
        .tunnels
        .write()
        .unwrap()
        .insert(name.clone(), tunnel.clone());
    if let Some(peers) = &state.peers {
        peers.invalidate(&name);
    }

    let url = format!(
        "{}://{}.{}",
        state.cfg.protocol, name, state.cfg.base_domain
    );
    let path_url = format!(
        "{}://{}/_t/{}",
        state.cfg.protocol, state.cfg.base_domain, name
    );
    conn.send_text(json!({
        "type": "registered",
        "url": url,
        "pathUrl": path_url,
        "subdomain": name,
    }));

    tracing::info!(
        tunnel = %name,
        peer = ?tunnel.client_ip,
        "v2 tunnel registered"
    );
    Ok(tunnel)
}

// ── Client → relay control messages ──

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum ClientMsg {
    Register {
        #[serde(default)]
        subdomain: Option<String>,
        #[serde(default, rename = "protocolVersion")]
        protocol_version: Option<u32>,
        #[serde(default)]
        force: bool,
    },
    ResponseHead {
        id: String,
        status: u16,
        #[serde(default)]
        headers: Value,
    },
    ResponseEnd {
        id: String,
    },
    ResponseError {
        id: String,
        #[serde(default)]
        status: Option<u16>,
        #[serde(default)]
        message: String,
    },
    FlowPause {
        id: String,
    },
    FlowResume {
        id: String,
    },
    WsFailed {
        id: String,
        #[serde(default)]
        message: String,
    },
    WsClose {
        id: String,
        #[serde(default)]
        code: Option<u16>,
        #[serde(default)]
        reason: Option<String>,
    },
    WsOpened {
        #[allow(dead_code)]
        id: String,
    },
    Pong,
    #[serde(other)]
    Unknown,
}

fn pending_of(conn: &Arc<V2Conn>, id: &str) -> Option<Arc<V2Pending>> {
    conn.pending.lock().unwrap().get(id).cloned()
}

fn on_response_head(conn: &Arc<V2Conn>, id: &str, status: u16, headers: Value) {
    let Some(pending) = pending_of(conn, id) else {
        return;
    };
    let mut map = HeaderMap::new();
    if let Value::Object(object) = headers {
        map = headers_from_object(&object);
    }
    pending.head_received.store(true, Ordering::SeqCst);
    pending.deliver(HeadOutcome::Head(status, map));
}

fn on_response_end(conn: &Arc<V2Conn>, id: &str) {
    let pending = conn.pending.lock().unwrap().remove(id);
    let Some(pending) = pending else {
        return;
    };
    let had_head = pending.head_received.swap(true, Ordering::SeqCst);
    if !had_head {
        pending.deliver(HeadOutcome::Head(200, HeaderMap::new()));
    }
    pending.finish();
}

fn on_response_error(conn: &Arc<V2Conn>, id: &str, status: Option<u16>, message: String) {
    let pending = conn.pending.lock().unwrap().remove(id);
    let Some(pending) = pending else {
        return;
    };
    let had_head = pending.head_received.load(Ordering::SeqCst);
    if !had_head {
        pending.cancel.cancel();
        pending.deliver(HeadOutcome::Error(status.unwrap_or(502), message));
        pending.finish();
    } else {
        pending.finish();
    }
}

fn on_binary_frame(conn: &Arc<V2Conn>, data: Bytes) {
    if data.len() < 2 {
        return;
    }
    let opcode = data[0];
    let id_len = data[1] as usize;
    if data.len() < 2 + id_len {
        return;
    }
    let id = String::from_utf8_lossy(&data[2..2 + id_len]).to_string();
    let payload = data.slice(2 + id_len..);

    match opcode {
        FRAME_RESPONSE_BODY => {
            if let Some(pending) = pending_of(conn, &id) {
                if pending.head_received.load(Ordering::SeqCst) && !pending.push_chunk(payload) {
                    pending.overflow();
                }
            }
        }
        FRAME_WS_TEXT | FRAME_WS_BINARY => {
            let sender = conn.ws_conns.lock().unwrap().get(&id).cloned();
            if let Some(sender) = sender {
                let binary = opcode == FRAME_WS_BINARY;
                if sender.try_send(VisitorMsg::Data(payload, binary)).is_err() {
                    // Consumer gone or too slow; drop this visitor connection
                    // rather than buffering without bound.
                    conn.ws_conns.lock().unwrap().remove(&id);
                }
            }
        }
        _ => {}
    }
}

fn close_visitor(conn: &Arc<V2Conn>, id: &str, code: u16, reason: &str) {
    let sender = conn.ws_conns.lock().unwrap().remove(id);
    if let Some(sender) = sender {
        let _ = sender.try_send(VisitorMsg::Close(code, reason.to_string()));
    }
}

fn sanitize_close_code(code: Option<u16>) -> u16 {
    match code {
        Some(code)
            if (1000..=1014).contains(&code) && code != 1004 && code != 1005 && code != 1006
                || (3000..=4999).contains(&code) =>
        {
            code
        }
        _ => 1000,
    }
}

fn sanitize_name(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect()
}

// ── HTTP forwarding ──

pub(crate) async fn forward(
    state: SharedState,
    tunnel: Arc<Tunnel>,
    req: ForwardRequest,
) -> Response<RespBody> {
    let Some(conn) = tunnel.v2.clone() else {
        return forward::forward(state, tunnel, req).await;
    };

    let ForwardRequest {
        method,
        path,
        mut headers,
        body,
        on_upgrade,
        peer,
        path_prefix,
        ..
    } = req;

    let started = std::time::Instant::now();
    let metrics = state.metrics.clone();
    let access_log = if state.cfg.access_log_json {
        Some(V2AccessLog {
            tunnel: tunnel.name.clone(),
            method: method.as_str().to_string(),
            path: path.clone(),
            client_ip: peer.map(|addr| addr.ip().to_string()),
            replica: state.replica_label(),
        })
    } else {
        None
    };
    let bytes_in = headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);

    if let Some(upgrade) = on_upgrade {
        return upgrade_visitor(state, tunnel, conn, path, headers, upgrade).await;
    }

    let inflight = state.begin_request();
    let pending_guard = PendingGuard::new(tunnel.clone());
    tunnel.request_count.fetch_add(1, Ordering::Relaxed);

    let original_host = headers
        .get(http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    forward::apply_forwarded_headers(
        &mut headers,
        original_host.as_deref(),
        peer.as_ref(),
        state.cfg.trusted_proxy,
        &state.cfg.protocol,
    );

    let id = new_id();
    let (head_tx, head_rx) = oneshot::channel();
    let pending = Arc::new(V2Pending::new(id.clone(), conn.clone(), head_tx));
    conn.pending
        .lock()
        .unwrap()
        .insert(id.clone(), pending.clone());

    let head_sent = conn
        .send_ordered_text(json!({
            "type": "request-head",
            "id": id,
            "method": method.as_str(),
            "path": path,
            "headers": headers_to_json(&headers),
        }))
        .await;
    if !head_sent {
        pending.abort_with(HeadOutcome::Aborted, "client closed");
        return text_response(StatusCode::BAD_GATEWAY, "Tunnel client disconnected\n");
    }

    let pump = {
        let pending = pending.clone();
        let conn = conn.clone();
        let max = state.cfg.max_body_bytes;
        tokio::spawn(async move {
            pump_request_body(body, pending, conn, max).await;
        })
    };

    let head = match timeout(state.cfg.request_timeout, head_rx).await {
        Err(_) => {
            pending.abort_with(HeadOutcome::Aborted, "timeout");
            pump.abort();
            return text_response(StatusCode::GATEWAY_TIMEOUT, "Tunnel request timed out\n");
        }
        Ok(Err(_)) => {
            pending.abort_with(HeadOutcome::Aborted, "client closed");
            return text_response(StatusCode::BAD_GATEWAY, "Tunnel client disconnected\n");
        }
        Ok(Ok(HeadOutcome::Head(status, headers))) => (status, headers),
        Ok(Ok(HeadOutcome::Error(status, message))) => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            return text_response(status, &message);
        }
        Ok(Ok(HeadOutcome::Aborted)) => {
            return text_response(StatusCode::BAD_GATEWAY, "Tunnel client disconnected\n");
        }
    };

    let (status, mut headers) = head;
    headers.remove(TRANSFER_ENCODING);

    let mut html_prefix = None;
    if let Some(prefix) = &path_prefix {
        forward::rewrite_response_headers(&mut headers, prefix);
        let content_type = headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let content_encoding = headers
            .get("content-encoding")
            .and_then(|value| value.to_str().ok());
        if path_mode::is_html_content_type(content_type)
            && !path_mode::is_compressed(content_encoding)
        {
            // Rewriting changes the length; emit chunked instead.
            headers.remove(CONTENT_LENGTH);
            html_prefix = Some(prefix.clone());
        }
    }

    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    if method == http::Method::HEAD
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        pending.finish();
    }
    let body = V2Body {
        pending: pending.clone(),
        conn,
        html: html_prefix.map(path_mode::HtmlRewrite::new),
        started,
        status: status.as_u16(),
        bytes_in,
        bytes_out: 0,
        done: false,
        metrics,
        access_log,
        _pending: pending_guard,
        _inflight: inflight,
        _pump: pump,
    }
    .boxed();

    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

async fn pump_request_body(
    mut body: Incoming,
    pending: Arc<V2Pending>,
    conn: Arc<V2Conn>,
    max_bytes: u64,
) {
    let mut total: u64 = 0;
    loop {
        pending.wait_unpaused().await;
        let frame = tokio::select! {
            _ = pending.cancel.cancelled() => return,
            frame = body.frame() => frame,
        };
        match frame {
            Some(Ok(frame)) => {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                total = total.saturating_add(data.len() as u64);
                if total > max_bytes {
                    pending.abort_with(
                        HeadOutcome::Error(413, "Request body too large\n".to_string()),
                        "body too large",
                    );
                    return;
                }
                for piece in data.chunks(BODY_CHUNK) {
                    pending.wait_unpaused().await;
                    if pending.cancel.is_cancelled() {
                        return;
                    }
                    let frame = V2Frame {
                        opcode: FRAME_REQUEST_BODY,
                        id: pending.id.clone(),
                        payload: Bytes::copy_from_slice(piece),
                    };
                    if conn.frames.send(frame).await.is_err() {
                        return;
                    }
                }
            }
            Some(Err(_)) => {
                conn.abort_request(&pending.id, "request body read failed");
                return;
            }
            None => {
                let _ = conn
                    .send_ordered_text(json!({ "type": "request-end", "id": pending.id }))
                    .await;
                return;
            }
        }
    }
}

struct V2Body {
    pending: Arc<V2Pending>,
    conn: Arc<V2Conn>,
    /// Streaming path-mode HTML rewriter, when this response is HTML.
    html: Option<path_mode::HtmlRewrite>,
    started: std::time::Instant,
    status: u16,
    bytes_in: u64,
    bytes_out: u64,
    done: bool,
    metrics: Arc<crate::metrics::Metrics>,
    access_log: Option<V2AccessLog>,
    _pending: PendingGuard,
    _inflight: InflightGuard,
    _pump: tokio::task::JoinHandle<()>,
}

struct V2AccessLog {
    tunnel: String,
    method: String,
    path: String,
    client_ip: Option<String>,
    replica: String,
}

impl V2Body {
    fn complete(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let duration = self.started.elapsed().as_secs_f64();
        self.metrics
            .record_http(self.status, duration, self.bytes_in, self.bytes_out);
        if let Some(context) = &self.access_log {
            println!(
                "{}",
                crate::metrics::access_log_json(
                    &context.tunnel,
                    &context.method,
                    &context.path,
                    self.status,
                    duration * 1000.0,
                    self.bytes_in,
                    self.bytes_out,
                    context.client_ip.as_deref(),
                    &context.replica,
                )
            );
        }
    }
}

impl Drop for V2Body {
    fn drop(&mut self) {
        let finished = self
            .pending
            .queue
            .lock()
            .map(|queue| queue.finished)
            .unwrap_or(true);
        if !finished {
            self.pending.client_gone();
        }
        if !self.done {
            self.metrics.record_http_error(
                self.started.elapsed().as_secs_f64(),
                self.bytes_in,
                self.bytes_out,
            );
        }
    }
}

impl Body for V2Body {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.as_mut().get_mut();
        loop {
            let mut chunk: Option<Bytes> = None;
            let mut finished = false;
            let mut failed = false;
            let mut resume = false;
            {
                let mut queue = this.pending.queue.lock().unwrap();
                if queue.failed {
                    queue.failed = false;
                    failed = true;
                } else if let Some(next) = queue.chunks.pop_front() {
                    queue.bytes = queue.bytes.saturating_sub(next.len());
                    chunk = Some(next);
                    if queue.flow_paused && queue.bytes < RESPONSE_RESUME_BYTES {
                        queue.flow_paused = false;
                        resume = true;
                    }
                } else if queue.finished {
                    finished = true;
                } else {
                    queue.waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            }

            if failed {
                return Poll::Ready(Some(Err(Box::new(V2BodyError(
                    "tunnel flow-control overflow",
                )))));
            }
            if resume {
                this.conn.send_flow("flow-resume", &this.pending.id);
            }

            if let Some(next) = chunk {
                if let Some(html) = this.html.as_mut() {
                    let rewritten = html.push(next);
                    if rewritten.is_empty() {
                        // The rewriter is holding an incomplete tag; wait for
                        // the next upstream chunk.
                        continue;
                    }
                    this.bytes_out += rewritten.len() as u64;
                    return Poll::Ready(Some(Ok(Frame::data(rewritten))));
                }
                this.bytes_out += next.len() as u64;
                return Poll::Ready(Some(Ok(Frame::data(next))));
            }

            if finished {
                if let Some(html) = this.html.as_mut() {
                    if let Some(tail) = html.finish() {
                        this.bytes_out += tail.len() as u64;
                        return Poll::Ready(Some(Ok(Frame::data(tail))));
                    }
                }
                this.complete();
                return Poll::Ready(None);
            }
        }
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }

    fn is_end_stream(&self) -> bool {
        false
    }
}

#[derive(Debug)]
struct V2BodyError(&'static str);

impl std::fmt::Display for V2BodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for V2BodyError {}

// ── Visitor WebSocket proxying ──

enum VisitorMsg {
    Data(Bytes, bool),
    Close(u16, String),
}

struct WsGuard {
    conn: Arc<V2Conn>,
    tunnel: Arc<Tunnel>,
    id: String,
}

impl Drop for WsGuard {
    fn drop(&mut self) {
        self.conn.ws_conns.lock().unwrap().remove(&self.id);
        self.tunnel.ws_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn upgrade_visitor(
    state: SharedState,
    tunnel: Arc<Tunnel>,
    conn: Arc<V2Conn>,
    path: String,
    headers: HeaderMap,
    upgrade: OnUpgrade,
) -> Response<RespBody> {
    let Some(key) = headers
        .get(SEC_WEBSOCKET_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
    else {
        return text_response(StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key\n");
    };
    let accept = derive_accept_key(key.as_bytes());
    let id = new_id();
    let (sender, receiver) = mpsc::channel::<VisitorMsg>(WRITER_QUEUE);
    conn.ws_conns.lock().unwrap().insert(id.clone(), sender);
    tunnel.ws_connections.fetch_add(1, Ordering::Relaxed);
    let inflight = state.begin_request();

    if !conn
        .send_ordered_text(json!({
            "type": "ws-open",
            "id": id,
            "path": path,
            "headers": headers_to_json(&headers),
        }))
        .await
    {
        conn.ws_conns.lock().unwrap().remove(&id);
        tunnel.ws_connections.fetch_sub(1, Ordering::Relaxed);
        return text_response(StatusCode::BAD_GATEWAY, "Tunnel client disconnected\n");
    }

    let conn_task = conn.clone();
    let tunnel_task = tunnel.clone();
    tokio::spawn(async move {
        let _guard = WsGuard {
            conn: conn_task.clone(),
            tunnel: tunnel_task,
            id: id.clone(),
        };
        let _inflight = inflight;
        match upgrade.await {
            Ok(upgraded) => {
                let ws =
                    WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, None)
                        .await;
                run_visitor_ws(conn_task, id, ws, receiver).await;
            }
            Err(err) => {
                tracing::debug!(error = %err, "v2 visitor websocket upgrade failed");
            }
        }
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(CONNECTION, "upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .body(body::empty())
        .expect("101 response")
}

async fn run_visitor_ws<S>(
    conn: Arc<V2Conn>,
    id: String,
    ws: WebSocketStream<S>,
    mut receiver: mpsc::Receiver<VisitorMsg>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let closed = CancellationToken::new();
    let writer_closed = closed.clone();
    let writer = tokio::spawn(async move {
        while let Some(message) = receiver.recv().await {
            match message {
                VisitorMsg::Data(payload, binary) => {
                    let message = if binary {
                        Message::Binary(payload)
                    } else {
                        Message::Text(String::from_utf8_lossy(&payload).into_owned().into())
                    };
                    if sink.send(message).await.is_err() {
                        break;
                    }
                }
                VisitorMsg::Close(code, reason) => {
                    let frame = CloseFrame {
                        code: CloseCode::from(code),
                        reason: reason.into(),
                    };
                    let _ = sink.send(Message::Close(Some(frame))).await;
                    let _ = sink.close().await;
                    break;
                }
            }
        }
        writer_closed.cancel();
    });

    loop {
        let message = tokio::select! {
            _ = closed.cancelled() => break,
            message = stream.next() => message,
        };
        match message {
            Some(Ok(Message::Text(text))) => {
                let frame = V2Frame {
                    opcode: FRAME_WS_TEXT,
                    id: id.clone(),
                    payload: Bytes::copy_from_slice(text.as_str().as_bytes()),
                };
                if conn.frames.send(frame).await.is_err() {
                    break;
                }
            }
            Some(Ok(Message::Binary(data))) => {
                let frame = V2Frame {
                    opcode: FRAME_WS_BINARY,
                    id: id.clone(),
                    payload: data,
                };
                if conn.frames.send(frame).await.is_err() {
                    break;
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let (code, reason) = frame
                    .map(|frame| (u16::from(frame.code), frame.reason.to_string()))
                    .unwrap_or((1005, String::new()));
                let _ = conn
                    .send_ordered_text(json!({
                        "type": "ws-close",
                        "id": id,
                        "code": code,
                        "reason": reason,
                    }))
                    .await;
                break;
            }
            Some(Ok(_)) => {}
            Some(Err(_)) | None => {
                let _ = conn
                    .send_ordered_text(json!({ "type": "ws-close", "id": id, "code": 1005 }))
                    .await;
                break;
            }
        }
    }

    closed.cancel();
    let _ = writer.await;
    conn.ws_conns.lock().unwrap().remove(&id);
}

// ── Helpers ──

fn encode_frame(opcode: u8, id: &str, payload: &[u8]) -> Vec<u8> {
    let id_bytes = id.as_bytes();
    let mut out = Vec::with_capacity(2 + id_bytes.len() + payload.len());
    out.push(opcode);
    out.push(id_bytes.len() as u8);
    out.extend_from_slice(id_bytes);
    out.extend_from_slice(payload);
    out
}

fn new_id() -> String {
    format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    )
}

fn headers_to_json(headers: &HeaderMap) -> Value {
    let mut map = Map::new();
    for name in headers.keys() {
        let values: Vec<Value> = headers
            .get_all(name)
            .iter()
            .map(|value| Value::String(String::from_utf8_lossy(value.as_bytes()).into_owned()))
            .collect();
        let value = if values.len() == 1 {
            values.into_iter().next().unwrap()
        } else {
            Value::Array(values)
        };
        map.insert(name.to_string(), value);
    }
    Value::Object(map)
}

fn headers_from_object(object: &Map<String, Value>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in object {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        match value {
            Value::String(text) => {
                if let Ok(value) = HeaderValue::from_str(text) {
                    headers.append(name, value);
                }
            }
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        if let Ok(value) = HeaderValue::from_str(text) {
                            headers.append(name.clone(), value);
                        }
                    }
                }
            }
            Value::Number(number) => {
                if let Ok(value) = HeaderValue::from_str(&number.to_string()) {
                    headers.append(name, value);
                }
            }
            _ => {}
        }
    }
    headers
}

fn text_response(status: StatusCode, message: &str) -> Response<RespBody> {
    forward::text_response(status, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_codes_are_sanitized() {
        assert_eq!(sanitize_close_code(Some(1000)), 1000);
        assert_eq!(sanitize_close_code(Some(1001)), 1001);
        assert_eq!(sanitize_close_code(Some(1005)), 1000);
        assert_eq!(sanitize_close_code(Some(1006)), 1000);
        assert_eq!(sanitize_close_code(Some(1015)), 1000);
        assert_eq!(sanitize_close_code(Some(4000)), 4000);
        assert_eq!(sanitize_close_code(None), 1000);
    }

    #[test]
    fn frame_layout_matches_the_node_encoder() {
        let frame = encode_frame(FRAME_REQUEST_BODY, "abc", b"payload");
        assert_eq!(frame, b"\x01\x03abcpayload");
    }

    #[test]
    fn subdomains_are_sanitized_like_the_node_relay() {
        assert_eq!(sanitize_name("My_Tunnel!"), "mytunnel");
        assert_eq!(sanitize_name("a-b9"), "a-b9");
    }
}
