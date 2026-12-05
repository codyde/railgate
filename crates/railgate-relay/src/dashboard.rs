//! Dashboard page and the JSON document behind `GET /_railgate/api/tunnels`.
//! Field names match `relay/src/dashboard.ts` (`DashboardData`) exactly.

use serde::{Deserialize, Serialize};

/// Copied verbatim from `relay/src/dashboard.ts`.
pub(crate) const DASHBOARD_HTML: &str = include_str!("../assets/dashboard.html");

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DashboardData {
    pub base_domain: String,
    pub protocol: String,
    pub open_mode: bool,
    pub durable_history: bool,
    pub active: Vec<ActiveTunnelView>,
    pub history: Vec<HistoricTunnelView>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveTunnelView {
    pub subdomain: String,
    pub kind: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_addr: Option<String>,
    /// Token name that registered the tunnel (never the token value).
    pub token: String,
    /// Present only in `?cluster=1` responses: which replica owns the tunnel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<String>,
    pub client_ip: Option<String>,
    pub opened_at: i64,
    pub request_count: u64,
    pub ws_connections: u64,
    pub pending_requests: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HistoricTunnelView {
    pub subdomain: String,
    pub client_ip: Option<String>,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
    pub request_count: u64,
    pub close_reason: Option<String>,
}
