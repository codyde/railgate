//! Native TLS: static PEM certificates, mtime hot reload, and the optional
//! HTTP→HTTPS redirect listener. ACME lives in `acme.rs` and writes the same
//! PEM paths before asking this state to reload.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use rustls::ServerConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use crate::config::RelayConfig;

#[allow(deprecated)] // ring is the musl-friendly provider already used elsewhere.
pub(crate) fn install_crypto_provider() {
    // Ring is already used by tokio-tungstenite and builds cleanly for musl.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub(crate) struct TlsState {
    config: RwLock<Arc<ServerConfig>>,
    cert_path: PathBuf,
    key_path: PathBuf,
    dns_names: Mutex<Vec<String>>,
    loaded: Mutex<(Option<SystemTime>, Option<SystemTime>)>,
}

impl TlsState {
    /// Load static TLS config. Returns `None` when TLS is not configured.
    pub(crate) fn from_config(cfg: &RelayConfig) -> anyhow::Result<Option<Arc<Self>>> {
        match (&cfg.tls_cert, &cfg.tls_key) {
            (None, None) => Ok(None),
            (Some(cert), Some(key)) => Ok(Some(Self::from_paths(cert.clone(), key.clone())?)),
            _ => anyhow::bail!("RAILGATE_TLS_CERT and RAILGATE_TLS_KEY must be set together"),
        }
    }

    pub(crate) fn from_paths(cert_path: PathBuf, key_path: PathBuf) -> anyhow::Result<Arc<Self>> {
        install_crypto_provider();
        let config = load_config(&cert_path, &key_path)?;
        let loaded = (modified(&cert_path).ok(), modified(&key_path).ok());
        let dns_names = certificate_dns_names(&cert_path).unwrap_or_default();
        Ok(Arc::new(Self {
            config: RwLock::new(config),
            cert_path,
            key_path,
            dns_names: Mutex::new(dns_names),
            loaded: Mutex::new(loaded),
        }))
    }

    pub(crate) fn acceptor(&self) -> TlsAcceptor {
        TlsAcceptor::from(self.config.read().unwrap().clone())
    }

    /// Reload cert/key from disk (ACME hot-swap or mtime watcher).
    pub(crate) fn reload(&self) -> anyhow::Result<()> {
        let config = load_config(&self.cert_path, &self.key_path)?;
        *self.config.write().unwrap() = config;
        if let Ok(names) = certificate_dns_names(&self.cert_path) {
            *self.dns_names.lock().unwrap() = names;
        }
        if let Ok(mut loaded) = self.loaded.lock() {
            *loaded = (
                modified(&self.cert_path).ok(),
                modified(&self.key_path).ok(),
            );
        }
        Ok(())
    }

    /// Whether the loaded certificate covers `*.<base>`.
    pub(crate) fn covers_wildcard(&self, base: &str) -> bool {
        let target = format!("*.{base}");
        self.dns_names
            .lock()
            .map(|names| names.iter().any(|name| name.eq_ignore_ascii_case(&target)))
            .unwrap_or(false)
    }

    fn files_changed(&self) -> bool {
        let loaded = self.loaded.lock().unwrap();
        let cert = modified(&self.cert_path).ok();
        let key = modified(&self.key_path).ok();
        cert != loaded.0 || key != loaded.1
    }

    pub(crate) fn spawn_reload(self: &Arc<Self>, shutdown: CancellationToken) {
        let state = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = ticker.tick() => {
                        if state.files_changed() {
                            match state.reload() {
                                Ok(()) => tracing::info!("TLS certificate reloaded"),
                                Err(err) => tracing::warn!(error = %err, "TLS reload failed"),
                            }
                        }
                    }
                }
            }
        });
    }
}

fn load_config(cert_path: &Path, key_path: &Path) -> anyhow::Result<Arc<ServerConfig>> {
    install_crypto_provider();
    let cert_file = File::open(cert_path)
        .map_err(|err| anyhow::anyhow!("could not open {}: {err}", cert_path.display()))?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| anyhow::anyhow!("could not parse {}: {err}", cert_path.display()))?;
    if certs.is_empty() {
        anyhow::bail!("{} contains no certificates", cert_path.display());
    }

    let key_file = File::open(key_path)
        .map_err(|err| anyhow::anyhow!("could not open {}: {err}", key_path.display()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .map_err(|err| anyhow::anyhow!("could not parse {}: {err}", key_path.display()))?
        .ok_or_else(|| anyhow::anyhow!("{} contains no private key", key_path.display()))?;

    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|err| anyhow::anyhow!("invalid TLS certificate/key: {err}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn certificate_dns_names(cert_path: &Path) -> anyhow::Result<Vec<String>> {
    use x509_parser::prelude::*;
    let bytes = std::fs::read(cert_path)?;
    let mut reader = std::io::BufReader::new(bytes.as_slice());
    let Some(der) = rustls_pemfile::certs(&mut reader).next() else {
        return Ok(Vec::new());
    };
    let der = der?;
    let (_, cert) = parse_x509_certificate(der.as_ref())
        .map_err(|err| anyhow::anyhow!("could not parse certificate names: {err}"))?;
    let mut names = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            if let GeneralName::DNSName(name) = name {
                names.push(name.to_string());
            }
        }
    }
    Ok(names)
}

fn modified(path: &Path) -> std::io::Result<SystemTime> {
    std::fs::metadata(path)?.modified()
}

/// Optional plain-HTTP listener that answers every request with a 301 to the
/// HTTPS port.
pub(crate) async fn serve_redirect(
    listener: TcpListener,
    https_port: u16,
    shutdown: CancellationToken,
) {
    let Ok(local) = listener.local_addr() else {
        return;
    };
    tracing::info!(
        port = local.port(),
        https_port,
        "HTTP redirect listener ready"
    );
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                tokio::spawn(redirect_connection(stream, https_port));
            }
        }
    }
}

async fn redirect_connection(mut stream: TcpStream, https_port: u16) {
    let mut buffer = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    while buffer.len() < 8192 {
        match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => {
                buffer.extend_from_slice(&chunk[..n]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Ok(Err(_)) => return,
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut lines = text.lines();
    let path = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let host = lines
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host")
                .then(|| value.trim().to_string())
        })
        .unwrap_or_default();
    let host = host.split(':').next().unwrap_or(&host);
    let authority = if https_port == 443 {
        host.to_string()
    } else if host.is_empty() {
        format!("localhost:{https_port}")
    } else {
        format!("{host}:{https_port}")
    };
    let location = format!("https://{authority}{path}");
    let body = format!("Moved Permanently: {location}\n");
    let response = format!(
        "HTTP/1.1 301 Moved Permanently\r\nLocation: {location}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_half_of_tls_config_is_an_error() {
        let cfg = RelayConfig {
            tls_cert: Some(PathBuf::from("/tmp/cert.pem")),
            ..Default::default()
        };
        assert!(TlsState::from_config(&cfg).is_err());
    }
}
