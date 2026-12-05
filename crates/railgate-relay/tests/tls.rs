//! Static TLS end-to-end: relay serves HTTPS, the real client trusts a test CA
//! via `ca_file`, and a TLS visitor reaches the tunnel.

mod support;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use railgate_client::{ClientConfig, ClientEvent, LocalTunnel, ReconnectPolicy};
use support::TestRelay;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig as RustlsClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("CARGO_TARGET_DIR").map(|dir| PathBuf::from(dir).join("tmp")))
        .unwrap_or_else(|_| std::env::temp_dir());
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn write_test_cert() -> (PathBuf, PathBuf) {
    let certified = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "*.localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .unwrap();
    let id = std::process::id();
    let cert_path = scratch(&format!("tls-{id}-cert.pem"));
    let key_path = scratch(&format!("tls-{id}-key.pem"));
    std::fs::write(&cert_path, certified.cert.pem()).unwrap();
    std::fs::write(&key_path, certified.key_pair.serialize_pem()).unwrap();
    (cert_path, key_path)
}

#[allow(deprecated)]
fn trust(cert_path: &PathBuf) -> Arc<RustlsClientConfig> {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let file = std::fs::File::open(cert_path).unwrap();
    for cert in rustls_pemfile::certs(&mut std::io::BufReader::new(file)) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut config = RustlsClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

async fn tls_get(port: u16, host: &str, path: &str, cert_path: &PathBuf) -> (StatusCode, Bytes) {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let connector = TlsConnector::from(trust(cert_path));
    let tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(HOST, host)
        .body(http_body_util::Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body)
}

struct RunningClient {
    events: mpsc::Receiver<ClientEvent>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl RunningClient {
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = timeout(Duration::from_secs(10), self.task).await;
    }
}

fn spawn_client(cfg: ClientConfig) -> RunningClient {
    let (tx, events) = mpsc::channel(128);
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let task =
        tokio::spawn(async move { railgate_client::run(cfg, tx, token.cancelled_owned()).await });
    RunningClient {
        events,
        shutdown,
        task,
    }
}

async fn wait_registered(
    events: &mut mpsc::Receiver<ClientEvent>,
) -> (
    railgate_proto::RelayInfo,
    Vec<railgate_proto::RegisteredTunnel>,
) {
    timeout(Duration::from_secs(20), async {
        loop {
            match events.recv().await.expect("client events") {
                ClientEvent::Registered { relay, tunnels } => return (relay, tunnels),
                ClientEvent::Fatal { message } => panic!("client fatal: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for TLS registration")
}

fn fast_reconnect() -> ReconnectPolicy {
    ReconnectPolicy {
        base_delay: Duration::from_millis(50),
        max_delay: Duration::from_millis(200),
        max_attempts: 20,
        jitter: 0.0,
    }
}

#[tokio::test]
async fn static_tls_serves_wss_with_custom_ca_and_redirect() {
    let (cert_path, key_path) = write_test_cert();
    let redirect_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let redirect_port = redirect_listener.local_addr().unwrap().port();
    drop(redirect_listener);

    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tls_cert = Some(cert_path.clone());
        cfg.tls_key = Some(key_path.clone());
        cfg.protocol = "https".to_string();
        cfg.http_redirect_port = Some(redirect_port);
    })
    .await;
    let upstream = spawn_upstream().await;

    let mut client = spawn_client(ClientConfig {
        relay_url: format!("https://localhost:{}", relay.port),
        token: None,
        tunnels: vec![LocalTunnel::http("web", upstream.to_string()).with_name("tls")],
        reconnect: fast_reconnect(),
        ca_file: Some(cert_path.clone()),
    });
    let (info, tunnels) = wait_registered(&mut client.events).await;
    assert_eq!(tunnels[0].name, "tls");
    assert!(info.wildcard_tls, "TLS relay should advertise wildcard TLS");
    assert_eq!(info.protocol, "https");

    let host = relay.host("tls");
    let (status, body) = tls_get(relay.port, &host, "/hello", &cert_path).await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello over tls");

    // Plain-HTTP redirect listener.
    let mut stream = TcpStream::connect(("127.0.0.1", redirect_port))
        .await
        .unwrap();
    stream
        .write_all(
            format!("GET /path?q=1 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(
        text.starts_with("HTTP/1.1 301"),
        "redirect response: {text}"
    );
    assert!(
        text.contains(&format!(
            "Location: https://tls.localhost:{}/path?q=1",
            relay.port
        )),
        "redirect response: {text}"
    );

    client.stop().await;
    relay.stop().await;
    let _ = std::fs::remove_file(cert_path);
    let _ = std::fs::remove_file(key_path);
}

async fn spawn_upstream() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let service = service_fn(|_req: Request<Incoming>| async {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "text/plain")
                            .body(http_body_util::Full::new(Bytes::from_static(
                                b"hello over tls",
                            )))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    addr
}
