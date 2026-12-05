//! SQLite tunnel history, ported 1:1 from `relay/src/store.ts`.
//!
//! `rusqlite` is synchronous, so the connection lives on a dedicated thread and
//! every call is a message. Nothing blocks the tokio reactor.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use tokio::sync::{mpsc, oneshot};

const SCHEMA: &str = "
  CREATE TABLE IF NOT EXISTS tunnels (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    subdomain     TEXT    NOT NULL,
    client_ip     TEXT,
    opened_at     INTEGER NOT NULL,
    closed_at     INTEGER,
    request_count INTEGER NOT NULL DEFAULT 0,
    close_reason  TEXT
  );
  CREATE INDEX IF NOT EXISTS idx_tunnels_closed_at ON tunnels (closed_at);
";

/// A single tunnel's lifecycle record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelRecord {
    pub id: i64,
    pub subdomain: String,
    pub client_ip: Option<String>,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub request_count: u64,
    pub close_reason: Option<String>,
}

enum StoreOp {
    Open {
        subdomain: String,
        client_ip: Option<String>,
        opened_at: i64,
        reply: oneshot::Sender<i64>,
    },
    MarkClosed {
        id: i64,
        closed_at: i64,
        request_count: u64,
        reason: Option<String>,
    },
    RecentClosed {
        limit: usize,
        reply: oneshot::Sender<Vec<TunnelRecord>>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

struct StoreInner {
    tx: mpsc::UnboundedSender<StoreOp>,
    durable: bool,
    closed: AtomicBool,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for StoreInner {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let (reply, _rx) = oneshot::channel();
        let _ = self.tx.send(StoreOp::Close { reply });
        if let Some(handle) = self.thread.lock().ok().and_then(|mut h| h.take()) {
            // The thread exits as soon as it sees Close; joining here is only
            // reached when the last handle goes away anyway.
            let _ = handle.join();
        }
    }
}

/// Cheap-to-clone handle to the history thread.
#[derive(Clone)]
pub struct StoreHandle {
    inner: Arc<StoreInner>,
}

impl StoreHandle {
    /// Open the history database. `path` wins over the environment; when it is
    /// `None` the environment is consulted (`RAILGATE_DB_PATH`, then
    /// `RAILGATE_DATA_DIR`); without either, history is in-memory.
    ///
    /// If a configured file cannot be opened the relay still starts with
    /// in-memory history, exactly like the Node store.
    pub fn open(path: Option<&Path>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<bool>();

        let target = match path {
            // Explicit in-memory request must not fall back to env-configured
            // files (used by tests).
            Some(p) if p.as_os_str() == ":memory:" => None,
            Some(p) => Some(p.to_path_buf()),
            None => resolve_env_path(),
        };

        let thread = std::thread::Builder::new()
            .name("railgate-store".to_string())
            .spawn(move || store_thread(target, rx, init_tx))
            .ok();

        let durable = init_rx.recv().unwrap_or(false);
        Self {
            inner: Arc::new(StoreInner {
                tx,
                durable,
                closed: AtomicBool::new(false),
                thread: std::sync::Mutex::new(thread),
            }),
        }
    }

    /// Record a freshly-registered tunnel; returns its row id (`-1` when the
    /// store is unavailable).
    pub async fn open_tunnel(
        &self,
        subdomain: &str,
        client_ip: Option<String>,
        opened_at: i64,
    ) -> i64 {
        if self.inner.closed.load(Ordering::SeqCst) {
            return -1;
        }
        let (reply, rx) = oneshot::channel();
        let op = StoreOp::Open {
            subdomain: subdomain.to_string(),
            client_ip,
            opened_at,
            reply,
        };
        if self.inner.tx.send(op).is_err() {
            return -1;
        }
        rx.await.unwrap_or(-1)
    }

    /// Persist a closed tunnel. Fire-and-forget: history is best-effort and
    /// must never stall a request path.
    pub fn mark_closed(&self, id: i64, closed_at: i64, request_count: u64, reason: Option<&str>) {
        if id < 0 || self.inner.closed.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.inner.tx.send(StoreOp::MarkClosed {
            id,
            closed_at,
            request_count,
            reason: reason.map(str::to_string),
        });
    }

    /// Most recently closed tunnels, newest first.
    pub async fn recent_closed(&self, limit: usize) -> Vec<TunnelRecord> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let (reply, rx) = oneshot::channel();
        if self
            .inner
            .tx
            .send(StoreOp::RecentClosed { limit, reply })
            .is_err()
        {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    /// True when history is file-backed.
    pub fn durable(&self) -> bool {
        self.inner.durable
    }

    /// Flush pending writes by closing the connection thread.
    pub async fn dispose(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let (reply, rx) = oneshot::channel();
        if self.inner.tx.send(StoreOp::Close { reply }).is_ok() {
            let _ = rx.await;
        }
    }
}

fn resolve_env_path() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var("RAILGATE_DB_PATH")
        .ok()
        .filter(|v| !v.is_empty())
    {
        return Some(std::path::PathBuf::from(path));
    }
    std::env::var("RAILGATE_DATA_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|dir| std::path::PathBuf::from(dir).join("railgate.sqlite"))
}

fn store_thread(
    target: Option<std::path::PathBuf>,
    mut rx: mpsc::UnboundedReceiver<StoreOp>,
    init_tx: std::sync::mpsc::Sender<bool>,
) {
    let (conn, durable) = match open_connection(target.as_deref()) {
        Some(v) => v,
        None => {
            let _ = init_tx.send(false);
            return;
        }
    };

    // Rows still marked open belong to a previous process whose sockets are
    // long gone; close them so they don't look active.
    let _ = conn.execute(
        "UPDATE tunnels SET closed_at = ?, close_reason = 'relay restart' WHERE closed_at IS NULL",
        params![now_ms()],
    );
    let _ = init_tx.send(durable);

    while let Some(op) = rx.blocking_recv() {
        match op {
            StoreOp::Open {
                subdomain,
                client_ip,
                opened_at,
                reply,
            } => {
                let id = conn
                    .execute(
                        "INSERT INTO tunnels (subdomain, client_ip, opened_at) VALUES (?, ?, ?)",
                        params![subdomain, client_ip, opened_at],
                    )
                    .map(|_| conn.last_insert_rowid())
                    .unwrap_or(-1);
                let _ = reply.send(id);
            }
            StoreOp::MarkClosed {
                id,
                closed_at,
                request_count,
                reason,
            } => {
                let _ = conn.execute(
                    "UPDATE tunnels SET closed_at = ?, request_count = ?, close_reason = ? WHERE id = ?",
                    params![closed_at, request_count as i64, reason, id],
                );
            }
            StoreOp::RecentClosed { limit, reply } => {
                let records = query_recent(&conn, limit).unwrap_or_default();
                let _ = reply.send(records);
            }
            StoreOp::Close { reply } => {
                let _ = conn.close();
                let _ = reply.send(());
                return;
            }
        }
    }
    let _ = conn.close();
}

fn open_connection(target: Option<&Path>) -> Option<(Connection, bool)> {
    match target {
        Some(path) => match Connection::open(path) {
            Ok(conn) => Some((setup(conn), true)),
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "could not open history db — using in-memory history"
                );
                Connection::open_in_memory().ok().map(|c| (setup(c), false))
            }
        },
        None => Connection::open_in_memory().ok().map(|c| (setup(c), false)),
    }
}

fn setup(conn: Connection) -> Connection {
    let _ = conn.execute_batch("PRAGMA journal_mode = WAL;");
    let _ = conn.execute_batch(SCHEMA);
    conn
}

fn query_recent(conn: &Connection, limit: usize) -> rusqlite::Result<Vec<TunnelRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, subdomain, client_ip, opened_at, closed_at, request_count, close_reason
           FROM tunnels
          WHERE closed_at IS NOT NULL
          ORDER BY closed_at DESC
          LIMIT ?",
    )?;
    let rows = stmt.query_map(params![limit as i64], |row| {
        Ok(TunnelRecord {
            id: row.get(0)?,
            subdomain: row.get(1)?,
            client_ip: row.get(2)?,
            opened_at: row.get(3)?,
            closed_at: row.get(4)?,
            request_count: row.get::<_, i64>(5)? as u64,
            close_reason: row.get(6)?,
        })
    })?;
    rows.collect()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
