//! Relay configuration, resolved from the environment exactly like the Node
//! relay (`relay/src/index.ts`) plus the v2 additions from `docs/v2/DESIGN.md`.

use std::path::PathBuf;
use std::time::Duration;

/// How the relay is configured. Tests construct this directly; deployments
/// normally use [`RelayConfig::from_env`].
#[derive(Clone, Debug)]
pub struct RelayConfig {
    /// `PORT` (used by binaries that bind from config; `serve` takes a
    /// pre-bound listener).
    pub port: u16,
    /// Shared auth token. `None` runs in open mode unless scoped tokens exist.
    pub token: Option<String>,
    /// Optional JSON file of scoped tokens (`RAILGATE_TOKENS_FILE`).
    pub tokens_file: Option<PathBuf>,
    /// Static peer relay base URLs (`RAILGATE_PEERS`).
    pub peers: Vec<String>,
    /// Peer DNS name:port resolved every 10s (`RAILGATE_PEERS_DNS`).
    pub peers_dns: Option<String>,
    /// Shared secret for peer-to-peer calls (`RAILGATE_PEER_SECRET`).
    pub peer_secret: Option<String>,
    /// This replica's public base URL (`RAILGATE_SELF_ADDR`), used to exclude
    /// self from a peer list.
    pub self_addr: Option<String>,
    /// Serve `/_railgate/metrics` without a bearer token
    /// (`RAILGATE_METRICS_PUBLIC=1`).
    pub metrics_public: bool,
    /// Print one JSON access log line per completed HTTP exchange
    /// (`RAILGATE_ACCESS_LOG=json`).
    pub access_log_json: bool,
    /// Experimental: forward bodyless HTTP/1.1 requests without the hyper
    /// tunnel-side client (`RAILGATE_FASTPATH=1`). Default off.
    pub fastpath: bool,
    /// Static TLS certificate PEM (`RAILGATE_TLS_CERT`).
    pub tls_cert: Option<PathBuf>,
    /// Static TLS private key PEM (`RAILGATE_TLS_KEY`).
    pub tls_key: Option<PathBuf>,
    /// Optional plain-HTTP listener that redirects to HTTPS.
    pub http_redirect_port: Option<u16>,
    /// ACME DNS-01 provider, e.g. `dns:cloudflare` (`RAILGATE_ACME`).
    pub acme: Option<String>,
    pub acme_email: Option<String>,
    pub acme_directory: Option<String>,
    /// Extra CA PEM for the ACME directory (Pebble/private CA testing).
    pub acme_ca_file: Option<PathBuf>,
    pub acme_propagation_timeout: Duration,
    /// Renewal check cadence (default 12 h; tests may shorten it).
    pub acme_renewal_interval: Duration,
    /// Test hook: pretend "now" is this instant when checking renewal.
    pub acme_renewal_now: Option<std::time::SystemTime>,
    /// Base data directory (ACME cache, SQLite default).
    pub data_dir: Option<PathBuf>,
    /// Public host tunnels are served under, e.g. `tunnels.example.com` or
    /// `localhost:3000`.
    pub base_domain: String,
    /// Scheme of public tunnel URLs: `"http"` or `"https"`.
    pub protocol: String,
    /// Reject inbound request bodies larger than this. Default 100 MiB.
    pub max_body_bytes: u64,
    /// Time-to-first-byte budget for the local service. Default 30s.
    pub request_timeout: Duration,
    /// Resolved SQLite path. `None` means in-memory history.
    pub db_path: Option<PathBuf>,
    /// Trust `X-Forwarded-For` for the visitor address.
    pub trusted_proxy: bool,
    /// True when `<name>.<base_domain>` is covered by the TLS certificate.
    pub wildcard_tls: bool,
    /// `RAILGATE_TCP_PORTS`: port range for TCP tunnels (`20000-20100`); unset disables them.
    pub tcp_ports: Option<String>,
    /// `RAILGATE_TCP_HOST`: public host advertised in TCP tunnel addresses.
    pub tcp_host: Option<String>,
    /// `RAILGATE_CONNECT_ALLOW`: `host:port` globs `connect` may dial; empty disables it.
    pub connect_allow: Vec<String>,
    /// Reported in `RelayInfo.version`.
    pub version: String,
}

/// `RAILGATE_FASTPATH=1` enables the experimental fast path. Reading it in
/// `Default` lets the integration suite exercise both modes by setting the
/// environment for the whole test process.
fn fastpath_env() -> bool {
    std::env::var("RAILGATE_FASTPATH")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            token: None,
            tokens_file: None,
            peers: Vec::new(),
            peers_dns: None,
            peer_secret: None,
            self_addr: None,
            metrics_public: false,
            access_log_json: false,
            fastpath: fastpath_env(),
            tls_cert: None,
            tls_key: None,
            http_redirect_port: None,
            acme: None,
            acme_email: None,
            acme_directory: None,
            acme_ca_file: None,
            acme_propagation_timeout: Duration::from_secs(120),
            acme_renewal_interval: Duration::from_secs(12 * 60 * 60),
            acme_renewal_now: None,
            data_dir: None,
            base_domain: "localhost:3000".to_string(),
            protocol: "http".to_string(),
            max_body_bytes: 100 * 1024 * 1024,
            request_timeout: Duration::from_secs(30),
            db_path: None,
            trusted_proxy: false,
            wildcard_tls: true,
            tcp_ports: None,
            tcp_host: None,
            connect_allow: Vec::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

impl RelayConfig {
    /// Resolve configuration from the process environment. Mirrors
    /// `relay/src/index.ts` for the v0.6 variables and adds the v2 ones.
    pub fn from_env() -> Self {
        let port = env_string("PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(3000);

        let railway_domain = env_string("RAILWAY_PUBLIC_DOMAIN");
        let base_env = env_string("BASE_DOMAIN");
        let base_domain = base_env
            .clone()
            .or_else(|| railway_domain.clone())
            .unwrap_or_else(|| format!("localhost:{port}"));

        // Explicit PROTOCOL wins; otherwise a public base domain implies TLS.
        let protocol = match env_string("PROTOCOL").as_deref() {
            Some("http") => "http",
            Some("https") => "https",
            _ if railway_domain.is_some() || base_env.is_some() => "https",
            _ => "http",
        }
        .to_string();

        let max_body_bytes = env_string("RAILGATE_MAX_BODY_BYTES")
            .and_then(|v| v.parse().ok())
            .unwrap_or(100 * 1024 * 1024);
        let request_timeout = Duration::from_millis(
            env_string("RAILGATE_REQUEST_TIMEOUT_MS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(30_000),
        );

        let db_path = if let Some(path) = env_string("RAILGATE_DB_PATH") {
            Some(PathBuf::from(path))
        } else {
            env_string("RAILGATE_DATA_DIR").map(|dir| PathBuf::from(dir).join("railgate.sqlite"))
        };

        let railway_env = std::env::vars().any(|(k, _)| k.starts_with("RAILWAY_"));
        let trusted_proxy = env_bool("RAILGATE_TRUSTED_PROXY").unwrap_or(railway_env);

        let host = base_domain.split(':').next().unwrap_or(&base_domain);
        let wildcard_tls =
            env_bool("RAILGATE_WILDCARD_TLS").unwrap_or_else(|| !host.ends_with(".up.railway.app"));

        let connect_allow = env_string("RAILGATE_CONNECT_ALLOW")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        Self {
            port,
            token: env_string("RAILGATE_TOKEN").filter(|t| !t.is_empty()),
            tokens_file: env_string("RAILGATE_TOKENS_FILE").map(PathBuf::from),
            peers: env_string("RAILGATE_PEERS")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|peer| !peer.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            peers_dns: env_string("RAILGATE_PEERS_DNS"),
            peer_secret: env_string("RAILGATE_PEER_SECRET"),
            self_addr: env_string("RAILGATE_SELF_ADDR"),
            metrics_public: env_bool("RAILGATE_METRICS_PUBLIC").unwrap_or(false),
            access_log_json: env_string("RAILGATE_ACCESS_LOG")
                .map(|value| value.eq_ignore_ascii_case("json"))
                .unwrap_or(false),
            fastpath: fastpath_env(),
            tls_cert: env_string("RAILGATE_TLS_CERT").map(PathBuf::from),
            tls_key: env_string("RAILGATE_TLS_KEY").map(PathBuf::from),
            http_redirect_port: env_string("RAILGATE_HTTP_REDIRECT_PORT")
                .and_then(|value| value.parse().ok()),
            acme: env_string("RAILGATE_ACME"),
            acme_email: env_string("RAILGATE_ACME_EMAIL"),
            acme_directory: env_string("RAILGATE_ACME_DIRECTORY"),
            acme_ca_file: env_string("RAILGATE_ACME_CA_FILE").map(PathBuf::from),
            acme_propagation_timeout: Duration::from_secs(
                env_string("RAILGATE_ACME_PROPAGATION_TIMEOUT_SECS")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(120),
            ),
            acme_renewal_interval: Duration::from_secs(12 * 60 * 60),
            acme_renewal_now: None,
            data_dir: env_string("RAILGATE_DATA_DIR").map(PathBuf::from),
            base_domain,
            protocol,
            max_body_bytes,
            request_timeout,
            db_path,
            trusted_proxy,
            wildcard_tls,
            tcp_ports: env_string("RAILGATE_TCP_PORTS"),
            tcp_host: env_string("RAILGATE_TCP_HOST"),
            connect_allow,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn open_mode(&self) -> bool {
        self.token.is_none()
    }
}

fn env_string(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn env_bool(key: &str) -> Option<bool> {
    let raw = env_string(key)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_tls_defaults_from_domain() {
        let cfg = RelayConfig {
            base_domain: "tunnels.example.com".into(),
            ..Default::default()
        };
        // Direct construction bypasses from_env; Default is true.
        assert!(cfg.wildcard_tls);
        assert!(cfg.open_mode());
    }
}
