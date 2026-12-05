//! Public TCP tunnels: allocate/bind a relay-side port and pipe each accepted
//! connection over a `StreamOpen::Tcp` mux stream.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use railgate_proto::{write_frame, StreamOpen};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use crate::config::RelayConfig;
use crate::metrics::Metrics;
use crate::state::Tunnel;

#[derive(Debug)]
pub(crate) enum BindError {
    Disabled,
    Invalid(String),
    Unavailable(u16),
    NoFree,
}

impl BindError {
    pub(crate) fn message(&self) -> String {
        match self {
            BindError::Disabled => {
                "TCP tunnels are disabled on this relay (set RAILGATE_TCP_PORTS)".to_string()
            }
            BindError::Invalid(raw) => {
                format!("RAILGATE_TCP_PORTS is invalid ({raw}); expected START-END or PORT")
            }
            BindError::Unavailable(port) => format!("Port {port} is unavailable"),
            BindError::NoFree => "No free TCP ports in RAILGATE_TCP_PORTS".to_string(),
        }
    }

    pub(crate) fn code(&self) -> &'static str {
        match self {
            BindError::Disabled | BindError::Invalid(_) => "tcp-disabled",
            BindError::Unavailable(_) | BindError::NoFree => "port-unavailable",
        }
    }
}

/// Parse `"20000-20100"` or a single `"20000"`.
pub(crate) fn parse_ports(raw: &str) -> Result<(u16, u16), String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty range".to_string());
    }
    let (start, end) = match raw.split_once('-') {
        Some((start, end)) => (start.trim(), end.trim()),
        None => (raw, raw),
    };
    let start: u16 = start
        .parse()
        .map_err(|_| format!("bad start port {start:?}"))?;
    let end: u16 = end.parse().map_err(|_| format!("bad end port {end:?}"))?;
    if start == 0 || end == 0 || start > end {
        return Err(format!("bad range {start}-{end}"));
    }
    Ok((start, end))
}

/// The host used in the `tcp_addr` shown to clients.
pub(crate) fn public_host(cfg: &RelayConfig) -> String {
    cfg.tcp_host
        .clone()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| {
            cfg.base_domain
                .split(':')
                .next()
                .unwrap_or(&cfg.base_domain)
                .to_string()
        })
}

async fn try_bind(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await
}

/// Reserve a listener, honoring `requested` when it is in range and free.
pub(crate) async fn bind(
    cfg: &RelayConfig,
    requested: Option<u16>,
) -> Result<(TcpListener, u16), BindError> {
    let Some(raw) = cfg.tcp_ports.as_deref().filter(|r| !r.trim().is_empty()) else {
        return Err(BindError::Disabled);
    };
    let (start, end) = parse_ports(raw).map_err(|_| BindError::Invalid(raw.to_string()))?;

    if let Some(port) = requested {
        if port < start || port > end {
            return Err(BindError::Unavailable(port));
        }
        return match try_bind(port).await {
            Ok(listener) => Ok((listener, port)),
            Err(_) => Err(BindError::Unavailable(port)),
        };
    }

    for port in start..=end {
        if let Ok(listener) = try_bind(port).await {
            return Ok((listener, port));
        }
    }
    Err(BindError::NoFree)
}

/// Accept connections for `tunnel` until it is retired/evicted. Killing the
/// cancellation token drops the listener and frees the public port.
pub(crate) fn spawn(tunnel: Arc<Tunnel>, listener: TcpListener, metrics: std::sync::Arc<Metrics>) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tunnel.cancel.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((mut socket, peer)) => {
                        if !tunnel.access.allows_ip(peer.ip()) {
                            drop(socket);
                            continue;
                        }
                        let _ = socket.set_nodelay(true);
                        metrics.tcp_connection();
                        tunnel.request_count.fetch_add(1, Ordering::Relaxed);
                        let tunnel = tunnel.clone();
                        tokio::spawn(async move {
                            let mut stream = match tunnel.mux.open().await {
                                Ok(stream) => stream,
                                Err(err) => {
                                    tracing::debug!(error = %err, tunnel = %tunnel.name, "could not open tcp stream");
                                    return;
                                }
                            };
                            if let Err(err) = write_frame(
                                &mut stream,
                                &StreamOpen::Tcp {
                                    tunnel: tunnel.id.clone(),
                                    peer: Some(peer.to_string()),
                                },
                            )
                            .await
                            {
                                tracing::debug!(error = %err, "could not write tcp stream open");
                                return;
                            }
                            tokio::select! {
                                _ = tunnel.cancel.cancelled() => {}
                                _ = tokio::io::copy_bidirectional(&mut stream, &mut socket) => {}
                            }
                            let _ = stream.shutdown().await;
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "tcp accept failed");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
        tracing::debug!(tunnel = %tunnel.name, "tcp listener released");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges_and_single_ports() {
        assert_eq!(parse_ports("20000-20100").unwrap(), (20000, 20100));
        assert_eq!(parse_ports(" 20000 ").unwrap(), (20000, 20000));
        assert!(parse_ports("").is_err());
        assert!(parse_ports("10-1").is_err());
        assert!(parse_ports("0-10").is_err());
        assert!(parse_ports("nope").is_err());
    }

    #[test]
    fn public_host_defaults_to_base_domain_without_port() {
        let cfg = RelayConfig {
            base_domain: "tunnels.example.com:443".into(),
            ..Default::default()
        };
        assert_eq!(public_host(&cfg), "tunnels.example.com");
        let cfg = RelayConfig {
            tcp_host: Some("tcp.example.com".into()),
            ..cfg
        };
        assert_eq!(public_host(&cfg), "tcp.example.com");
    }
}
