//! Shared relay state: the tunnel registry, live sessions, and history.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, Weak};

use railgate_proto::{Mux, RelayControl};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use crate::access::{AccessPolicy, Principal, TokenSet};
use crate::config::RelayConfig;
use crate::metrics::Metrics;
use crate::peers::PeerRegistry;
use crate::pool::Pool;
use crate::store::{now_ms, StoreHandle};

pub(crate) type SharedState = Arc<RelayState>;

/// Runtime kind of a registered tunnel. `Tcp` is accepted by the registry but
/// not yet served (later assignment).
#[allow(dead_code)] // `Tcp`/`kind_str` land with the TCP-tunnel assignment.
#[derive(Debug, Clone)]
pub(crate) enum RouteKind {
    Http { host_header: Option<String> },
    Tcp { remote_port: Option<u16> },
}

impl RouteKind {
    pub(crate) fn kind_str(&self) -> &'static str {
        match self {
            RouteKind::Http { .. } => "http",
            RouteKind::Tcp { .. } => "tcp",
        }
    }
}

pub(crate) struct Tunnel {
    /// Client-chosen id within the session (`TunnelSpec::id`).
    pub(crate) id: String,
    /// Public subdomain.
    pub(crate) name: String,
    pub(crate) kind: RouteKind,
    pub(crate) mux: Mux,
    pub(crate) control_tx: mpsc::Sender<RelayControl>,
    /// Set for legacy protocol-v2 tunnels (one shared WebSocket, no yamux).
    pub(crate) v2: Option<Arc<crate::v2::V2Conn>>,
    pub(crate) session: Weak<Session>,
    pub(crate) client_ip: Option<String>,
    /// Public `host:port` for TCP tunnels.
    pub(crate) tcp_addr: Option<String>,
    /// Visitor protection requested by the client.
    pub(crate) access: Arc<AccessPolicy>,
    /// Name of the relay token that registered this tunnel (never the token).
    pub(crate) token_name: String,
    pub(crate) pool: Arc<Pool>,
    /// Idle connections for the experimental fast path (separate from the
    /// hyper pool because the two cannot share a connection).
    pub(crate) fast_pool: Arc<crate::fastpath::FastPool>,
    pub(crate) record_id: i64,
    pub(crate) created_at: i64,
    pub(crate) request_count: AtomicU64,
    pub(crate) pending_requests: AtomicU64,
    pub(crate) ws_connections: AtomicU64,
    pub(crate) warned_path_leak: AtomicBool,
    pub(crate) closed: AtomicBool,
    pub(crate) cancel: CancellationToken,
}

impl Tunnel {
    pub(crate) fn is_live(&self) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(conn) = &self.v2 {
            return conn.is_alive();
        }
        match self.session.upgrade() {
            Some(session) => session.alive.load(Ordering::SeqCst) && !session.cancel.is_cancelled(),
            None => false,
        }
    }

    pub(crate) fn pool(&self) -> Arc<Pool> {
        self.pool.clone()
    }
}

pub(crate) struct Session {
    pub(crate) id: u64,
    pub(crate) mux: Mux,
    pub(crate) control_tx: mpsc::Sender<RelayControl>,
    pub(crate) tunnels: std::sync::Mutex<Vec<Arc<Tunnel>>>,
    pub(crate) peer: Option<String>,
    pub(crate) principal: Arc<Principal>,
    pub(crate) alive: AtomicBool,
    pub(crate) cancel: CancellationToken,
}

impl Session {
    pub(crate) fn notify(&self, message: RelayControl) {
        if self.alive.load(Ordering::SeqCst) {
            let _ = self.control_tx.try_send(message);
        }
    }
}

pub(crate) struct RelayState {
    pub(crate) cfg: RelayConfig,
    pub(crate) tunnels: RwLock<HashMap<String, Arc<Tunnel>>>,
    pub(crate) sessions: std::sync::Mutex<HashMap<u64, Weak<Session>>>,
    pub(crate) store: StoreHandle,
    pub(crate) tokens: TokenSet,
    pub(crate) peers: Option<Arc<PeerRegistry>>,
    pub(crate) metrics: Arc<Metrics>,
    /// Serializes name allocation/insertion across sessions.
    pub(crate) register_lock: Mutex<()>,
    /// Dynamic requests currently in flight, for graceful drain.
    pub(crate) inflight: AtomicUsize,
    /// Set before shutdown starts; new forwarded requests get 503.
    pub(crate) shutting_down: AtomicBool,
    pub(crate) shutdown: CancellationToken,
    next_session_id: AtomicU64,
}

impl RelayState {
    pub(crate) fn new(
        cfg: RelayConfig,
        store: StoreHandle,
        tokens: TokenSet,
        peers: Option<Arc<PeerRegistry>>,
    ) -> Self {
        Self {
            cfg,
            tunnels: RwLock::new(HashMap::new()),
            sessions: std::sync::Mutex::new(HashMap::new()),
            store,
            tokens,
            peers,
            metrics: Arc::new(Metrics::new()),
            register_lock: Mutex::new(()),
            inflight: AtomicUsize::new(0),
            shutting_down: AtomicBool::new(false),
            shutdown: CancellationToken::new(),
            next_session_id: AtomicU64::new(1),
        }
    }

    pub(crate) fn next_session_id(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn is_open(&self) -> bool {
        self.tokens.is_open()
    }

    pub(crate) fn replica_label(&self) -> String {
        self.peers
            .as_ref()
            .map(|peers| peers.local_label())
            .unwrap_or_else(|| "local".to_string())
    }

    pub(crate) fn tunnel(&self, name: &str) -> Option<Arc<Tunnel>> {
        self.tunnels.read().unwrap().get(name).cloned()
    }

    pub(crate) fn begin_request(self: &Arc<Self>) -> InflightGuard {
        self.inflight.fetch_add(1, Ordering::SeqCst);
        InflightGuard {
            state: self.clone(),
        }
    }

    /// Remove a tunnel from all maps and persist its close. Idempotent.
    pub(crate) fn retire_tunnel(&self, tunnel: &Arc<Tunnel>, reason: &str) {
        if let Some(peers) = &self.peers {
            peers.invalidate(&tunnel.name);
        }
        let first = !tunnel.closed.swap(true, Ordering::SeqCst);
        tunnel.cancel.cancel();
        tunnel.pool.clear();
        tunnel.fast_pool.clear();

        if let Some(session) = tunnel.session.upgrade() {
            let mut list = session.tunnels.lock().unwrap();
            list.retain(|t| !Arc::ptr_eq(t, tunnel));
        }

        {
            let mut map = self.tunnels.write().unwrap();
            if map
                .get(&tunnel.name)
                .map(|current| Arc::ptr_eq(current, tunnel))
                .unwrap_or(false)
            {
                map.remove(&tunnel.name);
            }
        }

        if first {
            self.store.mark_closed(
                tunnel.record_id,
                now_ms(),
                tunnel.request_count.load(Ordering::Relaxed),
                Some(reason),
            );
        }
    }

    /// Close every live tunnel/session. Used by shutdown and by tests.
    pub(crate) fn close_all_sessions(&self, reason: &str) {
        let sessions: Vec<Arc<Session>> = {
            let map = self.sessions.lock().unwrap();
            map.values().filter_map(Weak::upgrade).collect()
        };
        for session in sessions {
            session.alive.store(false, Ordering::SeqCst);
            let tunnels = session.tunnels.lock().unwrap().clone();
            for tunnel in tunnels {
                self.retire_tunnel(&tunnel, reason);
            }
            session.cancel.cancel();
        }
        self.sessions.lock().unwrap().clear();
    }
}

/// Keeps a tunnel's in-flight count accurate for the dashboard.
pub(crate) struct PendingGuard {
    tunnel: Arc<Tunnel>,
}

impl PendingGuard {
    pub(crate) fn new(tunnel: Arc<Tunnel>) -> Self {
        tunnel.pending_requests.fetch_add(1, Ordering::Relaxed);
        Self { tunnel }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.tunnel.pending_requests.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Counts a request for the graceful-drain window. Owns the state handle so
/// it can live inside a response body and release the count when streaming
/// actually finishes.
pub(crate) struct InflightGuard {
    state: Arc<RelayState>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.state.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}
