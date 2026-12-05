//! Hot-swap test: SIGHUP reloads a static certificate without disturbing an
//! existing TLS connection.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::HOST;
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use support::TestRelay;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("CARGO_TARGET_DIR").map(|dir| PathBuf::from(dir).join("tmp")))
        .unwrap_or_else(|_| std::env::temp_dir());
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn make_cert(id: &str) -> (PathBuf, PathBuf, String) {
    let certified = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "*.localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .unwrap();
    let cert = scratch(&format!("reload-{id}-cert.pem"));
    let key = scratch(&format!("reload-{id}-key.pem"));
    std::fs::write(&cert, certified.cert.pem()).unwrap();
    std::fs::write(&key, certified.key_pair.serialize_pem()).unwrap();
    (cert, key, certified.cert.pem())
}

#[allow(deprecated)]
fn trust(cert_pem: &str) -> Arc<ClientConfig> {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    for cert in rustls_pemfile::certs(&mut std::io::BufReader::new(cert_pem.as_bytes())) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

async fn connect(
    port: u16,
    host: &str,
    trust_pem: &str,
) -> (
    hyper::client::conn::http1::SendRequest<http_body_util::Full<Bytes>>,
    tokio::task::JoinHandle<()>,
) {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let connector = TlsConnector::from(trust(trust_pem));
    let tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    let _ = host;
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    (sender, task)
}

async fn get(
    sender: &mut hyper::client::conn::http1::SendRequest<http_body_util::Full<Bytes>>,
    host: &str,
) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method(Method::GET)
        .uri("/")
        .header(HOST, host)
        .body(http_body_util::Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, body)
}

#[cfg(unix)]
#[tokio::test]
async fn sighup_reloads_certificate_and_keeps_existing_connection() {
    let (cert1, key1, pem1) = make_cert("one");
    let (cert2, key2, pem2) = make_cert("two");
    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tls_cert = Some(cert1.clone());
        cfg.tls_key = Some(key1.clone());
        cfg.protocol = "https".to_string();
    })
    .await;
    // Let the serve task register the SIGHUP handler before we send it.
    sleep(Duration::from_millis(500)).await;

    let host = relay.base_domain.clone();
    let (mut existing, existing_task) = connect(relay.port, &host, &pem1).await;
    let (status, _) = get(&mut existing, &host).await;
    assert_eq!(status, StatusCode::OK);

    // Replace the PEM files and trigger the reload.
    std::fs::write(&cert1, pem2.as_bytes()).unwrap();
    std::fs::write(&key1, std::fs::read_to_string(&key2).unwrap()).unwrap();
    let status = std::process::Command::new("kill")
        .args(["-HUP", &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());

    // A new connection must see cert2. Retry across the reload task.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let attempt = timeout(Duration::from_secs(2), connect(relay.port, &host, &pem2)).await;
        if let Ok((mut fresh, task)) = attempt {
            let (status, _) = get(&mut fresh, &host).await;
            assert_eq!(status, StatusCode::OK);
            task.abort();
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "new TLS connection never presented the reloaded certificate"
        );
        sleep(Duration::from_millis(100)).await;
    }

    // The connection negotiated before the reload still works.
    let (status, _) = get(&mut existing, &host).await;
    assert_eq!(status, StatusCode::OK);
    existing_task.abort();
    relay.stop().await;
    let _ = std::fs::remove_file(cert1);
    let _ = std::fs::remove_file(key1);
    let _ = std::fs::remove_file(cert2);
    let _ = std::fs::remove_file(key2);
}
