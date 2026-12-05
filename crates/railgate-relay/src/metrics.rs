//! Relay observability: lock-free atomics + a hand-rolled Prometheus encoder.
//!
//! Hot-path methods only touch relaxed atomics. Text formatting and `/proc`
//! reads happen exclusively at scrape time.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const METRICS_PATH: &str = "/_railgate/metrics";

const BUCKETS: [f64; 13] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];
const BUCKET_LABELS: [&str; 13] = [
    "0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1", "2.5", "5", "10", "30",
];
const STATUS_CLASSES: [&str; 5] = ["2xx", "3xx", "4xx", "5xx", "error"];

#[derive(Debug, Clone, Copy)]
pub(crate) enum Protocol {
    V2,
    V3,
}

pub(crate) struct SessionGuard {
    metrics: Arc<Metrics>,
    protocol: Protocol,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let counter = match self.protocol {
            Protocol::V2 => &self.metrics.sessions_v2,
            Protocol::V3 => &self.metrics.sessions_v3,
        };
        counter.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) struct Metrics {
    sessions_v2: AtomicU64,
    sessions_v3: AtomicU64,
    requests: [AtomicU64; 5],
    buckets: [AtomicU64; BUCKETS.len()],
    duration_count: AtomicU64,
    duration_sum_micros: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    tcp_connections: AtomicU64,
    connect_ok: AtomicU64,
    connect_denied: AtomicU64,
    connect_error: AtomicU64,
    peer_ok: AtomicU64,
    peer_error: AtomicU64,
    auth_token: AtomicU64,
    auth_basic: AtomicU64,
    auth_ip: AtomicU64,
}

impl Metrics {
    pub(crate) fn new() -> Self {
        Self {
            sessions_v2: AtomicU64::new(0),
            sessions_v3: AtomicU64::new(0),
            requests: std::array::from_fn(|_| AtomicU64::new(0)),
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            duration_count: AtomicU64::new(0),
            duration_sum_micros: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            tcp_connections: AtomicU64::new(0),
            connect_ok: AtomicU64::new(0),
            connect_denied: AtomicU64::new(0),
            connect_error: AtomicU64::new(0),
            peer_ok: AtomicU64::new(0),
            peer_error: AtomicU64::new(0),
            auth_token: AtomicU64::new(0),
            auth_basic: AtomicU64::new(0),
            auth_ip: AtomicU64::new(0),
        }
    }

    pub(crate) fn session(self: &Arc<Self>, protocol: Protocol) -> SessionGuard {
        let counter = match protocol {
            Protocol::V2 => &self.sessions_v2,
            Protocol::V3 => &self.sessions_v3,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        SessionGuard {
            metrics: self.clone(),
            protocol,
        }
    }

    /// One completed HTTP exchange. Called from the same place as RequestLog.
    pub(crate) fn record_http(
        &self,
        status: u16,
        duration_seconds: f64,
        bytes_in: u64,
        bytes_out: u64,
    ) {
        let class = match status {
            200..=299 => 0,
            300..=399 => 1,
            400..=499 => 2,
            500..=599 => 3,
            _ => 4,
        };
        self.requests[class].fetch_add(1, Ordering::Relaxed);
        self.bytes_in.fetch_add(bytes_in, Ordering::Relaxed);
        self.bytes_out.fetch_add(bytes_out, Ordering::Relaxed);

        let bucket = BUCKETS
            .iter()
            .position(|bound| duration_seconds <= *bound)
            .unwrap_or(BUCKETS.len());
        if bucket < self.buckets.len() {
            self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        }
        self.duration_count.fetch_add(1, Ordering::Relaxed);
        self.duration_sum_micros
            .fetch_add((duration_seconds * 1_000_000.0) as u64, Ordering::Relaxed);
    }

    /// An exchange that ended without delivering a complete response.
    pub(crate) fn record_http_error(&self, duration_seconds: f64, bytes_in: u64, bytes_out: u64) {
        self.requests[4].fetch_add(1, Ordering::Relaxed);
        self.bytes_in.fetch_add(bytes_in, Ordering::Relaxed);
        self.bytes_out.fetch_add(bytes_out, Ordering::Relaxed);
        let bucket = BUCKETS
            .iter()
            .position(|bound| duration_seconds <= *bound)
            .unwrap_or(BUCKETS.len());
        if bucket < self.buckets.len() {
            self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        }
        self.duration_count.fetch_add(1, Ordering::Relaxed);
        self.duration_sum_micros
            .fetch_add((duration_seconds * 1_000_000.0) as u64, Ordering::Relaxed);
    }

    pub(crate) fn tcp_connection(&self) {
        self.tcp_connections.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn connect_result(&self, result: ConnectResult) {
        let counter = match result {
            ConnectResult::Ok => &self.connect_ok,
            ConnectResult::Denied => &self.connect_denied,
            ConnectResult::Error => &self.connect_error,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn peer_forward(&self, ok: bool) {
        if ok {
            self.peer_ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.peer_error.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn auth_failure(&self, kind: AuthFailure) {
        let counter = match kind {
            AuthFailure::Token => &self.auth_token,
            AuthFailure::Basic => &self.auth_basic,
            AuthFailure::Ip => &self.auth_ip,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn status_counts(&self) -> [u64; 5] {
        std::array::from_fn(|i| self.requests[i].load(Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ConnectResult {
    Ok,
    Denied,
    Error,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AuthFailure {
    Token,
    Basic,
    Ip,
}

/// JSON access-log line. Kept separate so it can be unit-tested without stdout.
#[allow(clippy::too_many_arguments)]
pub(crate) fn access_log_json(
    tunnel: &str,
    method: &str,
    path: &str,
    status: u16,
    duration_ms: f64,
    bytes_in: u64,
    bytes_out: u64,
    client_ip: Option<&str>,
    replica: &str,
) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    serde_json::json!({
        "ts": ts,
        "tunnel": tunnel,
        "method": method,
        "path": path,
        "status": status,
        "duration_ms": duration_ms,
        "bytes_in": bytes_in,
        "bytes_out": bytes_out,
        "client_ip": client_ip,
        "replica": replica,
    })
    .to_string()
}

/// Render the Prometheus text exposition. Reads the tunnel registry and
/// /proc/self/status; this is scrape-only work.
pub(crate) fn render(state: &crate::state::RelayState) -> String {
    let (active_http, active_tcp) = {
        let map = state.tunnels.read().unwrap();
        let mut http = 0u64;
        let mut tcp = 0u64;
        for tunnel in map.values() {
            match tunnel.kind.kind_str() {
                "tcp" => tcp += 1,
                _ => http += 1,
            }
        }
        (http, tcp)
    };
    let metrics = &state.metrics;
    let mut out = String::with_capacity(8192);

    out.push_str("# HELP railgate_tunnels_active Currently registered tunnels.\n");
    out.push_str("# TYPE railgate_tunnels_active gauge\n");
    let _ = writeln!(
        out,
        "railgate_tunnels_active{{kind=\"http\"}} {active_http}"
    );
    let _ = writeln!(out, "railgate_tunnels_active{{kind=\"tcp\"}} {active_tcp}");

    out.push_str("# HELP railgate_sessions_active Live tunnel sessions.\n");
    out.push_str("# TYPE railgate_sessions_active gauge\n");
    let _ = writeln!(
        out,
        "railgate_sessions_active{{protocol=\"v2\"}} {}",
        metrics.sessions_v2.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "railgate_sessions_active{{protocol=\"v3\"}} {}",
        metrics.sessions_v3.load(Ordering::Relaxed)
    );

    out.push_str("# HELP railgate_requests_total Completed HTTP exchanges.\n");
    out.push_str("# TYPE railgate_requests_total counter\n");
    let statuses = metrics.status_counts();
    for (index, class) in STATUS_CLASSES.iter().enumerate() {
        let _ = writeln!(
            out,
            "railgate_requests_total{{tunnel_kind=\"http\",status_class=\"{class}\"}} {}",
            statuses[index]
        );
    }

    out.push_str(
        "# HELP railgate_request_duration_seconds HTTP exchange duration.\n# TYPE railgate_request_duration_seconds histogram\n",
    );
    let mut cumulative = 0u64;
    for (index, label) in BUCKET_LABELS.iter().enumerate() {
        cumulative += metrics.buckets[index].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "railgate_request_duration_seconds_bucket{{le=\"{label}\"}} {cumulative}"
        );
    }
    let total = metrics.duration_count.load(Ordering::Relaxed);
    let _ = writeln!(
        out,
        "railgate_request_duration_seconds_bucket{{le=\"+Inf\"}} {total}"
    );
    let sum = metrics.duration_sum_micros.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    let _ = writeln!(out, "railgate_request_duration_seconds_sum {sum}");
    let _ = writeln!(out, "railgate_request_duration_seconds_count {total}");

    out.push_str("# HELP railgate_bytes_total Tunneled body bytes.\n");
    out.push_str("# TYPE railgate_bytes_total counter\n");
    let _ = writeln!(
        out,
        "railgate_bytes_total{{direction=\"in\"}} {}",
        metrics.bytes_in.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "railgate_bytes_total{{direction=\"out\"}} {}",
        metrics.bytes_out.load(Ordering::Relaxed)
    );

    out.push_str("# HELP railgate_tcp_connections_total Accepted public TCP connections.\n# TYPE railgate_tcp_connections_total counter\n");
    let _ = writeln!(
        out,
        "railgate_tcp_connections_total {}",
        metrics.tcp_connections.load(Ordering::Relaxed)
    );

    out.push_str("# HELP railgate_connect_total Reverse-connect attempts.\n# TYPE railgate_connect_total counter\n");
    for (result, value) in [
        ("ok", &metrics.connect_ok),
        ("denied", &metrics.connect_denied),
        ("error", &metrics.connect_error),
    ] {
        let _ = writeln!(
            out,
            "railgate_connect_total{{result=\"{result}\"}} {}",
            value.load(Ordering::Relaxed)
        );
    }

    out.push_str("# HELP railgate_peer_forwards_total Requests forwarded to another replica.\n# TYPE railgate_peer_forwards_total counter\n");
    let _ = writeln!(
        out,
        "railgate_peer_forwards_total{{result=\"ok\"}} {}",
        metrics.peer_ok.load(Ordering::Relaxed)
    );
    let _ = writeln!(
        out,
        "railgate_peer_forwards_total{{result=\"error\"}} {}",
        metrics.peer_error.load(Ordering::Relaxed)
    );

    out.push_str("# HELP railgate_auth_failures_total Rejected authentication attempts.\n# TYPE railgate_auth_failures_total counter\n");
    for (kind, value) in [
        ("token", &metrics.auth_token),
        ("basic", &metrics.auth_basic),
        ("ip", &metrics.auth_ip),
    ] {
        let _ = writeln!(
            out,
            "railgate_auth_failures_total{{kind=\"{kind}\"}} {}",
            value.load(Ordering::Relaxed)
        );
    }

    out.push_str(
        "# HELP railgate_build_info Relay build version.\n# TYPE railgate_build_info gauge\n",
    );
    let _ = writeln!(
        out,
        "railgate_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    );

    out.push_str("# HELP process_resident_memory_bytes Resident memory size in bytes.\n# TYPE process_resident_memory_bytes gauge\n");
    let _ = writeln!(
        out,
        "process_resident_memory_bytes {}",
        resident_memory_bytes().unwrap_or(0)
    );

    out
}

#[cfg(target_os = "linux")]
fn resident_memory_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()?;
            return Some(kib * 1024);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn resident_memory_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_log_shape() {
        let line = access_log_json(
            "web",
            "GET",
            "/hello",
            200,
            12.5,
            3,
            5,
            Some("203.0.113.1"),
            "local",
        );
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["tunnel"], "web");
        assert_eq!(value["method"], "GET");
        assert_eq!(value["status"], 200);
        assert_eq!(value["bytes_in"], 3);
        assert_eq!(value["bytes_out"], 5);
        assert_eq!(value["client_ip"], "203.0.113.1");
        assert_eq!(value["replica"], "local");
        assert!(value["ts"].is_u64());
    }

    #[test]
    fn histogram_buckets_are_cumulative_and_classified() {
        let metrics = Metrics::new();
        metrics.record_http(200, 0.0005, 1, 2);
        metrics.record_http(404, 0.2, 0, 0);
        metrics.record_http(502, 31.0, 0, 0);
        assert_eq!(metrics.status_counts(), [1, 0, 1, 1, 0]);
        assert_eq!(metrics.duration_count.load(Ordering::Relaxed), 3);
        assert_eq!(metrics.buckets[0].load(Ordering::Relaxed), 1);
        assert_eq!(metrics.buckets[6].load(Ordering::Relaxed), 1); // 0.25s
        assert_eq!(metrics.buckets[12].load(Ordering::Relaxed), 0); // >30s
    }
}
