//! Per-tunnel idle pool of hyper HTTP/1.1 client connections.
//!
//! Each pooled [`SendRequest`] keeps its mux stream (and therefore its yamux
//! HTTP/1.1 connection) alive. Reusing one avoids a new yamux stream, a new
//! HTTP/1.1 handshake, and a fresh `StreamOpen` frame per request.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper::client::conn::http1::SendRequest;

use crate::body::ReqBody;

/// Keep enough idle connections to cover realistic visitor concurrency: a
/// checkout miss costs a new yamux stream, a `StreamOpen` frame, a TCP connect
/// to the local app and an HTTP/1.1 handshake. Each idle connection is cheap
/// (a yamux stream plus a socket), so 64 costs a few hundred KiB per tunnel
/// while avoiding that churn at c=50.
const MAX_IDLE_PER_TUNNEL: usize = 64;
const IDLE_TTL: Duration = Duration::from_secs(30);

struct Idle {
    sender: SendRequest<ReqBody>,
    since: Instant,
}

pub(crate) struct Pool {
    idle: Mutex<Vec<Idle>>,
}

impl Pool {
    pub(crate) fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
        }
    }

    /// Take an idle connection, discarding stale or closed ones.
    pub(crate) fn checkout(&self) -> Option<SendRequest<ReqBody>> {
        let mut idle = self.idle.lock().unwrap();
        while let Some(entry) = idle.pop() {
            if entry.since.elapsed() <= IDLE_TTL && !entry.sender.is_closed() {
                return Some(entry.sender);
            }
        }
        None
    }

    /// Return a connection after its response body has been fully read.
    pub(crate) fn checkin(&self, sender: SendRequest<ReqBody>) {
        if sender.is_closed() {
            return;
        }
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < MAX_IDLE_PER_TUNNEL {
            idle.push(Idle {
                sender,
                since: Instant::now(),
            });
        }
    }

    /// Drop every idle connection (tunnel revoked/shut down).
    pub(crate) fn clear(&self) {
        self.idle.lock().unwrap().clear();
    }
}

/// Returned to a [`crate::body::ProxyBody`] when a response starts, checked in
/// once the body ends.
pub(crate) struct PoolCheckin {
    pool: Arc<Pool>,
    sender: Option<SendRequest<ReqBody>>,
}

impl PoolCheckin {
    pub(crate) fn new(pool: Arc<Pool>, sender: SendRequest<ReqBody>) -> Self {
        Self {
            pool,
            sender: Some(sender),
        }
    }

    pub(crate) fn checkin(mut self) {
        if let Some(sender) = self.sender.take() {
            self.pool.checkin(sender);
        }
    }
}
