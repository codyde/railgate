//! v3 tunnel sessions: WebSocket → yamux → control stream + tunnel registry.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use railgate_proto::{
    read_frame, write_frame, ClientControl, Mux, MuxConfig, RegisteredTunnel, RelayControl,
    RelayInfo, Side, StreamOpen, TunnelKind, TunnelSpec, WsByteStream, DASHBOARD_SUBDOMAIN,
    PROTOCOL_VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use tokio::time::{interval_at, timeout, Instant as TokioInstant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::access::{self, AccessPolicy, Principal};
use crate::pool::Pool;
use crate::state::{RouteKind, Session, SharedState, Tunnel};
use crate::store::now_ms;
use crate::{connect, tcp};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(30);

/// Wraps the WebSocket byte stream so cancelling `close` makes yamux observe
/// EOF and tear the session (and the socket) down. `WsByteStream` has no close
/// method, and the relay must be able to drop dead sessions.
struct ManagedIo<S> {
    inner: WsByteStream<S>,
    close: CancellationToken,
}

impl<S> Unpin for ManagedIo<S> {}

impl<S> AsyncRead for ManagedIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.close.is_cancelled() {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for ManagedIo<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.close.is_cancelled() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "session closed",
            )));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.close.is_cancelled() {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub(crate) async fn run_session<S>(
    state: SharedState,
    principal: Arc<Principal>,
    ws: WsByteStream<S>,
    client_ip: Option<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let _session_guard = state.metrics.session(crate::metrics::Protocol::V3);
    let session_peer = client_ip.clone();
    let close = CancellationToken::new();
    let io = ManagedIo {
        inner: ws,
        close: close.clone(),
    };
    let (mux, mut incoming) = Mux::spawn(io, Side::Relay, MuxConfig::default());

    // The client's first yamux stream is the control channel.
    let mut control_stream = match timeout(REGISTER_TIMEOUT, incoming.accept()).await {
        Ok(Some(stream)) => stream,
        _ => {
            close.cancel();
            return;
        }
    };
    match read_frame::<_, StreamOpen>(&mut control_stream).await {
        Ok(Some(StreamOpen::Control)) => {}
        _ => {
            close.cancel();
            return;
        }
    }

    let (read_half, write_half) = tokio::io::split(control_stream);
    let (control_tx, control_rx) = mpsc::channel::<RelayControl>(256);
    let _writer = tokio::spawn(control_writer(write_half, control_rx));
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ClientControl>();
    let reader = tokio::spawn(control_reader(read_half, event_tx));
    // Client-opened streams (`Connect` later) must still be accepted so yamux
    // can make progress.
    let connect_state = state.clone();
    let connect_principal = principal.clone();
    let connect_task = tokio::spawn(connect::drain_incoming(
        connect_state,
        connect_principal,
        incoming,
    ));

    let session = Arc::new(Session {
        id: state.next_session_id(),
        mux: mux.clone(),
        control_tx: control_tx.clone(),
        tunnels: std::sync::Mutex::new(Vec::new()),
        peer: session_peer.clone(),
        principal,
        alive: AtomicBool::new(true),
        cancel: CancellationToken::new(),
    });
    state
        .sessions
        .lock()
        .unwrap()
        .insert(session.id, Arc::downgrade(&session));

    let mut reason = "disconnected";

    // The first control frame must be Register.
    let first = timeout(REGISTER_TIMEOUT, event_rx.recv()).await;
    let registered = match first {
        Ok(Some(ClientControl::Register {
            protocol_version,
            client_version,
            tunnels,
        })) => {
            if !handle_register(
                &state,
                &session,
                &control_tx,
                protocol_version,
                &client_version,
                tunnels,
            )
            .await
            {
                cleanup(&state, &session, &close, &reader, &connect_task, reason).await;
                return;
            }
            true
        }
        Ok(Some(_)) => {
            let _ = control_tx
                .send(RelayControl::Error {
                    message: "Expected register as the first control frame".to_string(),
                    code: Some("protocol".to_string()),
                    tunnel_id: None,
                })
                .await;
            cleanup(&state, &session, &close, &reader, &connect_task, reason).await;
            return;
        }
        _ => {
            cleanup(&state, &session, &close, &reader, &connect_task, reason).await;
            return;
        }
    };
    let _ = registered;

    let mut last_pong = Instant::now();
    let mut heartbeat = interval_at(TokioInstant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = session.cancel.cancelled() => {
                if state.shutting_down.load(Ordering::SeqCst) {
                    reason = "relay shutting down";
                }
                break;
            }
            _ = state.shutdown.cancelled() => {
                reason = "relay shutting down";
                break;
            }
            _ = mux.closed() => break,
            event = event_rx.recv() => {
                match event {
                    Some(ClientControl::Register { protocol_version, client_version, tunnels }) => {
                        if !handle_register(
                            &state,
                            &session,
                            &control_tx,
                            protocol_version,
                            &client_version,
                            tunnels,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Some(ClientControl::Ping { nonce }) => {
                        let _ = control_tx.try_send(RelayControl::Pong { nonce });
                    }
                    Some(ClientControl::Pong { .. }) => {
                        last_pong = Instant::now();
                    }
                    None => break,
                }
            }
            _ = heartbeat.tick() => {
                if last_pong.elapsed() > HEARTBEAT_TIMEOUT {
                    reason = "heartbeat timeout";
                    break;
                }
                let _ = control_tx.try_send(RelayControl::Ping { nonce: rand::random() });
            }
        }
    }

    cleanup(&state, &session, &close, &reader, &connect_task, reason).await;
}

/// Returns `false` when the session should be closed (protocol mismatch).
async fn handle_register(
    state: &SharedState,
    session: &Arc<Session>,
    control_tx: &mpsc::Sender<RelayControl>,
    protocol_version: u32,
    client_version: &str,
    specs: Vec<TunnelSpec>,
) -> bool {
    if protocol_version != PROTOCOL_VERSION {
        let _ = control_tx
            .send(RelayControl::Error {
                message: format!(
                    "Protocol version mismatch (relay: {PROTOCOL_VERSION}, client: {protocol_version}). Run: npm install -g railgate@latest"
                ),
                code: Some("protocol-version".to_string()),
                tunnel_id: None,
            })
            .await;
        return false;
    }

    tracing::info!(
        session = session.id,
        client_version = %client_version,
        peer = ?session.peer,
        tunnels = specs.len(),
        "v3 session registered"
    );

    let outcome = register_tunnels(state, session, specs).await;

    // Connect sessions register zero tunnels but still need the relay's
    // identity. Only skip the reply when *every* requested tunnel failed.
    if !outcome.registered.is_empty() || outcome.errors.is_empty() {
        let relay = RelayInfo {
            version: state.cfg.version.clone(),
            base_domain: state.cfg.base_domain.clone(),
            protocol: state.cfg.protocol.clone(),
            wildcard_tls: state.cfg.wildcard_tls,
        };
        if control_tx
            .send(RelayControl::Registered {
                relay,
                tunnels: outcome.registered,
            })
            .await
            .is_err()
        {
            return false;
        }
    }
    for error in outcome.errors {
        let _ = control_tx
            .send(RelayControl::Error {
                message: error.message,
                code: Some(error.code),
                tunnel_id: error.tunnel_id,
            })
            .await;
    }
    true
}

struct RegisterOutcome {
    registered: Vec<RegisteredTunnel>,
    errors: Vec<RegisterError>,
}

struct RegisterError {
    tunnel_id: Option<String>,
    message: String,
    code: String,
}

async fn register_tunnels(
    state: &SharedState,
    session: &Arc<Session>,
    specs: Vec<TunnelSpec>,
) -> RegisterOutcome {
    let mut outcome = RegisterOutcome {
        registered: Vec::new(),
        errors: Vec::new(),
    };

    // Serializes name allocation and insertion across sessions.
    let _guard = state.register_lock.lock().await;

    for spec in specs {
        let tunnel_id = spec.id.clone();
        let mut requested = spec
            .name
            .as_deref()
            .map(sanitize_name)
            .filter(|name| !name.is_empty());

        if requested.as_deref() == Some(DASHBOARD_SUBDOMAIN) {
            outcome.errors.push(RegisterError {
                tunnel_id: Some(tunnel_id.clone()),
                message: format!(
                    "Subdomain \"{DASHBOARD_SUBDOMAIN}\" is reserved for the relay dashboard"
                ),
                code: "reserved".to_string(),
            });
            continue;
        }

        if let Some(message) = access::scope_error(&session.principal, &spec.kind) {
            outcome.errors.push(RegisterError {
                tunnel_id: Some(tunnel_id.clone()),
                message,
                code: "forbidden".to_string(),
            });
            continue;
        }
        let access_policy = match AccessPolicy::from_spec(&spec) {
            Ok(policy) => Arc::new(policy),
            Err(message) => {
                outcome.errors.push(RegisterError {
                    tunnel_id: Some(tunnel_id.clone()),
                    message,
                    code: "invalid-access-policy".to_string(),
                });
                continue;
            }
        };
        if let Some(name) = &requested {
            if !session.principal.allows_name(name) {
                outcome.errors.push(RegisterError {
                    tunnel_id: Some(tunnel_id.clone()),
                    message: format!(
                        "token \"{}\" may not claim the name \"{name}\"",
                        session.principal.name
                    ),
                    code: "name-forbidden".to_string(),
                });
                continue;
            }
        }

        let route = match spec.kind {
            TunnelKind::Http { host_header, .. } => RouteKind::Http { host_header },
            TunnelKind::Tcp { remote_port, .. } => RouteKind::Tcp { remote_port },
        };
        let kind_str = route.kind_str().to_string();
        let mut conflict = false;
        if let Some(name) = &requested {
            if let Some(existing) = state.tunnel(name) {
                if !existing.is_live() {
                    state.retire_tunnel(&existing, "disconnected");
                } else if spec.force {
                    if let Some(session) = existing.session.upgrade() {
                        session.notify(RelayControl::Notice {
                            message: format!(
                                "Subdomain \"{}\" was reclaimed by a new tunnel",
                                existing.name
                            ),
                            code: Some("reclaimed".to_string()),
                        });
                    }
                    state.retire_tunnel(&existing, "subdomain reclaimed");
                } else {
                    outcome.errors.push(RegisterError {
                        tunnel_id: Some(tunnel_id.clone()),
                        message: format!("Subdomain \"{}\" is already in use", existing.name),
                        code: "conflict".to_string(),
                    });
                    conflict = true;
                }
            }
        }
        if conflict {
            continue;
        }

        let peer_checked = matches!(route, RouteKind::Http { .. });
        if peer_checked {
            if let Some(name) = &requested {
                match crate::peers::check_name(state, name, spec.force).await {
                    crate::peers::PeerNameCheck::Clear => {}
                    crate::peers::PeerNameCheck::Evicted => {}
                    crate::peers::PeerNameCheck::Conflict(message)
                    | crate::peers::PeerNameCheck::EvictionFailed(message) => {
                        outcome.errors.push(RegisterError {
                            tunnel_id: Some(tunnel_id.clone()),
                            message,
                            code: "conflict".to_string(),
                        });
                        continue;
                    }
                }
            }
        }

        let name = match requested.take() {
            Some(name) => name,
            None => {
                let mut chosen = None;
                for _ in 0..200 {
                    let Some(candidate) = session.principal.auto_name() else {
                        break;
                    };
                    if candidate == DASHBOARD_SUBDOMAIN || state.tunnel(&candidate).is_some() {
                        continue;
                    }
                    if peer_checked {
                        match crate::peers::check_name(state, &candidate, false).await {
                            crate::peers::PeerNameCheck::Clear
                            | crate::peers::PeerNameCheck::Evicted => {}
                            crate::peers::PeerNameCheck::Conflict(_)
                            | crate::peers::PeerNameCheck::EvictionFailed(_) => continue,
                        }
                    }
                    chosen = Some(candidate);
                    break;
                }
                match chosen {
                    Some(name) => name,
                    None => {
                        outcome.errors.push(RegisterError {
                            tunnel_id: Some(tunnel_id.clone()),
                            message: format!(
                                "token \"{}\" cannot be auto-assigned a name matching its patterns; request an explicit name",
                                session.principal.name
                            ),
                            code: "name-forbidden".to_string(),
                        });
                        continue;
                    }
                }
            }
        };

        let tcp_binding = match &route {
            RouteKind::Tcp { remote_port } => match tcp::bind(&state.cfg, *remote_port).await {
                Ok(binding) => Some(binding),
                Err(err) => {
                    outcome.errors.push(RegisterError {
                        tunnel_id: Some(tunnel_id.clone()),
                        message: err.message(),
                        code: err.code().to_string(),
                    });
                    continue;
                }
            },
            RouteKind::Http { .. } => None,
        };
        let tcp_port = tcp_binding.as_ref().map(|(_, port)| *port);
        let tcp_addr = tcp_port.map(|port| format!("{}:{}", tcp::public_host(&state.cfg), port));

        let created_at = now_ms();
        let record_id = state
            .store
            .open_tunnel(&name, session.peer.clone(), created_at)
            .await;

        let tunnel = Arc::new(Tunnel {
            id: tunnel_id.clone(),
            name: name.clone(),
            kind: route,
            mux: session.mux.clone(),
            control_tx: session.control_tx.clone(),
            v2: None,
            session: Arc::downgrade(session),
            client_ip: session.peer.clone(),
            tcp_addr: tcp_addr.clone(),
            access: access_policy,
            token_name: session.principal.name.clone(),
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
        session.tunnels.lock().unwrap().push(tunnel.clone());
        if let Some(peers) = &state.peers {
            peers.invalidate(&name);
        }
        if let Some((listener, _)) = tcp_binding {
            tcp::spawn(tunnel, listener, state.metrics.clone());
        }

        let (url, path_url) = match tcp_port {
            Some(_) => (None, None),
            None => (
                Some(format!(
                    "{}://{}.{}",
                    state.cfg.protocol, name, state.cfg.base_domain
                )),
                Some(format!(
                    "{}://{}/_t/{}",
                    state.cfg.protocol, state.cfg.base_domain, name
                )),
            ),
        };
        outcome.registered.push(RegisteredTunnel {
            id: tunnel_id,
            name,
            kind: kind_str,
            url,
            path_url,
            tcp_addr,
        });
    }

    outcome
}

async fn cleanup(
    state: &SharedState,
    session: &Arc<Session>,
    close: &CancellationToken,
    reader: &tokio::task::JoinHandle<()>,
    connect_task: &tokio::task::JoinHandle<()>,
    reason: &str,
) {
    session.alive.store(false, Ordering::SeqCst);
    let tunnels = session.tunnels.lock().unwrap().clone();
    for tunnel in tunnels {
        state.retire_tunnel(&tunnel, reason);
    }
    state.sessions.lock().unwrap().remove(&session.id);
    session.cancel.cancel();
    // Makes yamux observe EOF, ending the driver and closing the WebSocket.
    close.cancel();
    reader.abort();
    connect_task.abort();
    // The control writer is deliberately *not* aborted: closing the channel
    // lets it flush any queued Error/Notice (e.g. a protocol mismatch) before
    // exiting. Dropping all senders happens as retired tunnels release them.
}

/// Maximum request logs per batched control frame. Under load the queue is
/// never empty, so one frame carries as many as this and the remaining logs
/// ride the next tick; this bounds serialization latency and memory.
const MAX_LOG_BATCH: usize = 64;

async fn control_writer<W>(mut sink: W, mut rx: mpsc::Receiver<RelayControl>)
where
    W: AsyncWrite + Unpin,
{
    let mut pending: Option<RelayControl> = None;
    loop {
        let message = match pending.take() {
            Some(message) => message,
            None => match rx.recv().await {
                Some(message) => message,
                None => break,
            },
        };
        // Request logs are advisory and extremely frequent (one per proxied
        // request). Coalesce whatever is already queued into one frame so the
        // control stream costs one yamux/WebSocket write per batch, not per
        // request. Nothing is delayed: an idle session still writes a single
        // log immediately.
        let message = match message {
            RelayControl::RequestLog(log) => {
                let mut logs = Vec::with_capacity(8);
                logs.push(log);
                while logs.len() < MAX_LOG_BATCH {
                    match rx.try_recv() {
                        Ok(RelayControl::RequestLog(log)) => logs.push(log),
                        Ok(other) => {
                            pending = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                if logs.len() == 1 {
                    RelayControl::RequestLog(logs.pop().expect("one log"))
                } else {
                    RelayControl::RequestLogs { logs }
                }
            }
            other => other,
        };
        if write_frame(&mut sink, &message).await.is_err() {
            break;
        }
    }
    let _ = sink.shutdown().await;
}

async fn control_reader<R>(mut source: R, tx: mpsc::UnboundedSender<ClientControl>)
where
    R: AsyncRead + Unpin,
{
    loop {
        match read_frame::<_, ClientControl>(&mut source).await {
            Ok(Some(message)) => {
                if tx.send(message).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
}

fn sanitize_name(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect()
}
