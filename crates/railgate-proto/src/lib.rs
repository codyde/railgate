//! railgate v3 wire protocol.
//!
//! A tunnel session is a single WebSocket (binary messages only) whose bytes
//! form one ordered byte stream. yamux runs over that stream, giving every
//! proxied connection its own multiplexed stream with per-stream flow control,
//! so a slow consumer only stalls its own stream and memory stays bounded.
//!
//! Every yamux stream begins with one length-prefixed JSON [`StreamOpen`]
//! frame describing what the stream carries; after that it is raw bytes
//! (HTTP/1.1 for `Http`, opaque bytes for `Tcp`/`Connect`). The `Control`
//! stream carries length-prefixed [`ClientControl`] / [`RelayControl`] frames
//! for the life of the session.
//!
//! Stream direction:
//! - client → relay: `Control` (exactly one, opened first), `Connect`
//! - relay → client: `Http`, `Tcp`

pub mod frame;
pub mod mux;
pub mod ws;

use serde::{Deserialize, Serialize};

pub use frame::{read_frame, read_frame_bytes, write_frame, FrameError, MAX_FRAME_LEN};
pub use mux::{Mux, MuxConfig, MuxIncoming, MuxStream, Side};
pub use ws::WsByteStream;

/// Version spoken over [`V3_CONNECT_PATH`]. The legacy JSON protocol (v2) is
/// still served at [`V2_CONNECT_PATH`] for older npm clients.
pub const PROTOCOL_VERSION: u32 = 3;

/// WebSocket path for v3 sessions.
pub const V3_CONNECT_PATH: &str = "/_railgate/v3/connect";
/// WebSocket path for the legacy v2 JSON + binary-frame protocol.
pub const V2_CONNECT_PATH: &str = "/_tunnel/connect";
/// Unauthenticated-looking but token-checked relay identity endpoint.
pub const WHOAMI_PATH: &str = "/_railgate/whoami";
/// JSON API backing the relay dashboard.
pub const TUNNELS_API_PATH: &str = "/_railgate/api/tunnels";
/// Reserved subdomain that always serves the dashboard.
pub const DASHBOARD_SUBDOMAIN: &str = "dashboard";

/// WebSocket read buffer for tunnel sessions.
///
/// tungstenite zero-fills its read buffer up to `read_buffer_size` on every
/// read (`FrameCodec::read_in`), so the 128 KiB default costs a 128 KiB
/// memset per WebSocket message — far more than a small yamux frame needs.
/// 16 KiB still covers typical frames in one read and splits bulk frames
/// (64 KiB) into a handful of reads whose total zero-fill equals the payload.
pub const WS_READ_BUFFER: usize = 8 * 1024;

/// WebSocket settings shared by the relay and the tunnel client.
pub fn tunnel_ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    config.read_buffer_size = WS_READ_BUFFER;
    config
}

/// First frame on every yamux stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum StreamOpen {
    /// client → relay. The session's control channel; opened once, first.
    Control,
    /// relay → client. Followed by HTTP/1.1 bytes the client pipes verbatim
    /// to the tunnel's local target. The relay may send several keep-alive
    /// requests over one stream.
    Http {
        /// Client-side tunnel id (see [`TunnelSpec::id`]).
        tunnel: String,
        /// Original visitor address, if known.
        peer: Option<String>,
    },
    /// relay → client. Raw TCP bytes for a TCP tunnel.
    Tcp {
        tunnel: String,
        peer: Option<String>,
    },
    /// client → relay. Ask the relay to dial `target` ("host:port") from its
    /// network (e.g. a Railway private-network service). The relay answers
    /// with one [`ConnectReply`] frame, then the stream carries raw bytes.
    Connect { target: String },
}

/// Relay's answer to [`StreamOpen::Connect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a client asks the relay to expose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelSpec {
    /// Client-chosen key for this tunnel within the session (e.g. "web").
    /// Echoed back in [`StreamOpen`] so the client knows which local target
    /// a stream belongs to.
    pub id: String,
    pub kind: TunnelKind,
    /// Requested public name (subdomain for HTTP). Random when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Evict a live tunnel currently holding `name`.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TunnelKind {
    Http {
        /// Host header the relay sets on forwarded requests (e.g.
        /// "localhost:3000") so dev servers with host checks accept them.
        /// The original host is preserved in X-Forwarded-Host.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_header: Option<String>,
        /// `user:password` visitor protection. The relay stores only a hash.
        /// Additive v3 field: older relays ignore it, older clients omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        basic_auth: Option<String>,
        /// Visitor IP allowlist (CIDRs). Empty means everyone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allow_ips: Vec<String>,
    },
    Tcp {
        /// Preferred public port on the relay. Any free port when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_port: Option<u16>,
        /// Visitor IP allowlist (CIDRs). Empty means everyone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allow_ips: Vec<String>,
    },
}

/// client → relay, on the control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ClientControl {
    /// Must be the first control frame.
    Register {
        protocol_version: u32,
        /// Client software version, for diagnostics.
        client_version: String,
        tunnels: Vec<TunnelSpec>,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
}

/// relay → client, on the control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum RelayControl {
    Registered {
        relay: RelayInfo,
        tunnels: Vec<RegisteredTunnel>,
    },
    /// Fatal for the tunnel named by `tunnel_id` (or the session if absent).
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tunnel_id: Option<String>,
    },
    /// Non-fatal advisory; shown once per `code`.
    Notice {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    /// One completed HTTP exchange, emitted by the relay (which sees the
    /// parsed request) so the client can print a request log without parsing.
    /// Emitted when a log is flushed on its own; under load the relay batches
    /// them into [`RelayControl::RequestLogs`] instead.
    RequestLog(RequestLog),
    /// A batch of completed HTTP exchanges. Additive protocol v3 extension:
    /// the legacy v2 protocol is unaffected, and the v3 client accepts both
    /// this and the single [`RelayControl::RequestLog`] form.
    ///
    /// A struct variant because serde's internally-tagged representation
    /// cannot serialize a newtype variant wrapping a sequence.
    RequestLogs {
        logs: Vec<RequestLog>,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayInfo {
    pub version: String,
    pub base_domain: String,
    pub protocol: String,
    /// True when `<name>.<base_domain>` is covered by the relay's TLS
    /// certificate. When false, clients should prefer the path URL.
    pub wildcard_tls: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredTunnel {
    pub id: String,
    pub name: String,
    /// "http" or "tcp".
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_url: Option<String>,
    /// "host:port" for TCP tunnels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_addr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestLog {
    pub tunnel: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: f64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_open_wire_shape() {
        let s = serde_json::to_string(&StreamOpen::Http {
            tunnel: "web".into(),
            peer: Some("1.2.3.4".into()),
        })
        .unwrap();
        assert_eq!(s, r#"{"type":"http","tunnel":"web","peer":"1.2.3.4"}"#);
        let c: StreamOpen = serde_json::from_str(r#"{"type":"control"}"#).unwrap();
        assert_eq!(c, StreamOpen::Control);
    }

    #[test]
    fn relay_control_log_batch_roundtrips() {
        let log = RequestLog {
            tunnel: "web".into(),
            method: "GET".into(),
            path: "/".into(),
            status: 200,
            duration_ms: 1.5,
            bytes_in: 0,
            bytes_out: 12,
        };
        let msg = RelayControl::RequestLogs {
            logs: vec![log.clone(), log],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.starts_with(r#"{"type":"request-logs","logs":["#),
            "{json}"
        );
        let back: RelayControl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn tunnel_spec_defaults() {
        let t: TunnelSpec = serde_json::from_str(r#"{"id":"db","kind":{"type":"tcp"}}"#).unwrap();
        assert_eq!(
            t.kind,
            TunnelKind::Tcp {
                remote_port: None,
                allow_ips: Vec::new()
            }
        );
        assert!(!t.force);
        assert!(t.name.is_none());
    }

    #[test]
    fn old_http_specs_still_parse_and_new_fields_are_optional() {
        // Exact shape emitted by clients before per-tunnel access existed.
        let t: TunnelSpec =
            serde_json::from_str(r#"{"id":"web","kind":{"type":"http"},"name":"app"}"#).unwrap();
        assert_eq!(
            t.kind,
            TunnelKind::Http {
                host_header: None,
                basic_auth: None,
                allow_ips: Vec::new()
            }
        );

        let with_access: TunnelSpec = serde_json::from_str(
            r#"{"id":"web","kind":{"type":"http","basic_auth":"u:p","allow_ips":["10.0.0.0/8"]}}"#,
        )
        .unwrap();
        match with_access.kind {
            TunnelKind::Http {
                basic_auth,
                allow_ips,
                ..
            } => {
                assert_eq!(basic_auth.as_deref(), Some("u:p"));
                assert_eq!(allow_ips, vec!["10.0.0.0/8".to_string()]);
            }
            other => panic!("unexpected kind: {other:?}"),
        }

        // Unknown fields from a newer peer are ignored (no deny_unknown_fields).
        let newer: TunnelSpec = serde_json::from_str(
            r#"{"id":"web","kind":{"type":"http","future_field":1},"future":true}"#,
        )
        .unwrap();
        assert_eq!(newer.id, "web");

        let encoded = serde_json::to_string(&TunnelSpec {
            id: "web".into(),
            kind: TunnelKind::Http {
                host_header: None,
                basic_auth: None,
                allow_ips: Vec::new(),
            },
            name: None,
            force: false,
        })
        .unwrap();
        assert_eq!(
            encoded,
            r#"{"id":"web","kind":{"type":"http"},"force":false}"#
        );
    }
}
