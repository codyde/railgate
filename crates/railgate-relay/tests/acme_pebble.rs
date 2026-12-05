//! Real ACME DNS-01 flow against Let's Encrypt Pebble + a fake DNS plugin.
//!
//! Skipped unless `RAILGATE_PEBBLE_DIR` points at a Pebble checkout/run dir
//! (with `test/certs/pebble.minica.pem`) and Pebble's directory is reachable at
//! `RAILGATE_PEBBLE_DIRECTORY` (default `https://localhost:14000/dir`).

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http::header::HOST;
use http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use support::TestRelay;
use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig as RustlsClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("CARGO_TARGET_DIR").map(|dir| PathBuf::from(dir).join("tmp")))
        .unwrap_or_else(|_| std::env::temp_dir());
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn write_fake_plugin(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("railgate-fakedns");
    let script = r#"#!/usr/bin/env python3
import json, os, sys
log = os.environ.get("FAKE_DNS_LOG")
zone = os.environ.get("FAKE_DNS_ZONE", "example.test")
def record(entry):
    if log:
        with open(log, "a") as f:
            f.write(json.dumps(entry) + "\n")
upserts = 0
for line in sys.stdin:
    try:
        req = json.loads(line)
    except Exception:
        continue
    if "id" not in req:
        continue
    method = req.get("method", "")
    params = req.get("params") or {}
    try:
        if method == "initialize":
            result = {"name": "fakedns", "version": "0.1", "display_name": "Fake DNS",
                      "capabilities": ["dns"], "uri_schemes": []}
        elif method == "dns/zones":
            result = {"zones": [{"id": "zone-1", "name": zone}]}
        elif method == "dns/records/upsert":
            records = params.get("records", [])
            upserts += 1
            record({"op": "upsert", "zone": params.get("zone"), "records": records})
            fail_after = int(os.environ.get("FAKE_DNS_FAIL_UPSERT_AFTER", "0"))
            if fail_after and upserts > fail_after:
                raise RuntimeError("injected upsert failure")
            result = {"records": records}
        elif method == "dns/records/delete":
            records = params.get("records", [])
            record({"op": "delete", "zone": params.get("zone"), "records": records})
            result = {"deleted": len(records)}
        elif method == "shutdown":
            print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {}}), flush=True)
            break
        else:
            raise RuntimeError("method not found")
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": result}), flush=True)
    except Exception as e:
        print(json.dumps({"jsonrpc": "2.0", "id": req["id"],
                          "error": {"code": -32603, "message": str(e)}}), flush=True)
"#;
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn certificate_names(cert_path: &Path) -> Vec<String> {
    use x509_parser::prelude::*;
    let bytes = std::fs::read(cert_path).unwrap();
    let mut reader = std::io::BufReader::new(bytes.as_slice());
    let der = rustls_pemfile::certs(&mut reader).next().unwrap().unwrap();
    let (_, cert) = parse_x509_certificate(der.as_ref()).unwrap();
    let mut names = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for name in &san.value.general_names {
            if let GeneralName::DNSName(name) = name {
                names.push(name.to_string());
            }
        }
    }
    names
}

#[allow(deprecated)]
fn trust_pem(pem: &[u8]) -> Arc<RustlsClientConfig> {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    for cert in rustls_pemfile::certs(&mut std::io::BufReader::new(pem)) {
        roots.add(cert.unwrap()).unwrap();
    }
    let mut config = RustlsClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

async fn tls_connect(
    port: u16,
    server_name: &str,
    pem: &[u8],
) -> (
    hyper::client::conn::http1::SendRequest<http_body_util::Full<Bytes>>,
    tokio::task::JoinHandle<()>,
) {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let tls = TlsConnector::from(trust_pem(pem))
        .connect(ServerName::try_from(server_name.to_string()).unwrap(), tcp)
        .await
        .unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    (sender, task)
}

async fn tls_get(
    sender: &mut hyper::client::conn::http1::SendRequest<http_body_util::Full<Bytes>>,
    host: &str,
) -> StatusCode {
    let request = Request::builder()
        .method(Method::GET)
        .uri("/")
        .header(HOST, host)
        .body(http_body_util::Full::new(Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    let _ = response.into_body().collect().await;
    status
}

#[tokio::test]
async fn pebble_dns01_issues_certificate_and_cleans_up() {
    let required = std::env::var("RAILGATE_REQUIRE_PEBBLE").as_deref() == Ok("1");
    let Some(pebble_dir) = std::env::var_os("RAILGATE_PEBBLE_DIR").map(PathBuf::from) else {
        if required {
            panic!("RAILGATE_REQUIRE_PEBBLE=1 but RAILGATE_PEBBLE_DIR is not set");
        }
        println!("SKIPPED: Pebble ACME test (RAILGATE_PEBBLE_DIR is not set)");
        return;
    };
    let ca_file = pebble_dir.join("test/certs/pebble.minica.pem");
    if !ca_file.exists() {
        if required {
            panic!(
                "RAILGATE_REQUIRE_PEBBLE=1 but {} is missing",
                ca_file.display()
            );
        }
        println!("SKIPPED: Pebble ACME test ({} missing)", ca_file.display());
        return;
    }

    let id = std::process::id();
    let plugin_dir = scratch(&format!("acme-plugin-{id}"));
    write_fake_plugin(&plugin_dir);
    let log_path = scratch(&format!("acme-dns-{id}.jsonl"));
    let _ = std::fs::remove_file(&log_path);
    let data_dir = scratch(&format!("acme-data-{id}"));
    let _ = std::fs::remove_dir_all(&data_dir);

    // Plugin discovery is process-global; run this test serially (the relay
    // tests do not otherwise use plugins).
    std::env::set_var("RAILGATE_PLUGIN_DIR", &plugin_dir);
    std::env::set_var("FAKE_DNS_LOG", &log_path);
    std::env::set_var("FAKE_DNS_ZONE", "example.test");

    let directory = std::env::var("RAILGATE_PEBBLE_DIRECTORY")
        .unwrap_or_else(|_| "https://localhost:14000/dir".to_string());
    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.base_domain = cfg.base_domain.replace("localhost", "example.test");
        cfg.acme = Some("dns:fakedns".to_string());
        cfg.acme_directory = Some(directory);
        cfg.acme_ca_file = Some(ca_file);
        // Pebble runs with PEBBLE_VA_ALWAYS_VALID=1; skip the public-DNS poll.
        cfg.acme_propagation_timeout = Duration::ZERO;
        cfg.data_dir = Some(data_dir.clone());
    })
    .await;

    let cert_path = data_dir.join("acme/cert.pem");
    let key_path = data_dir.join("acme/key.pem");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !(cert_path.exists() && key_path.exists()) {
        assert!(Instant::now() < deadline, "ACME certificate never appeared");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let names = certificate_names(&cert_path);
    assert!(names.iter().any(|name| name == "example.test"), "{names:?}");
    assert!(
        names.iter().any(|name| name == "*.example.test"),
        "{names:?}"
    );

    let log = std::fs::read_to_string(&log_path).unwrap();
    let events: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let upserts: Vec<_> = events
        .iter()
        .filter(|event| event["op"] == "upsert")
        .collect();
    let deletes: Vec<_> = events
        .iter()
        .filter(|event| event["op"] == "delete")
        .collect();
    assert!(
        upserts.len() >= 2,
        "expected one upsert per challenge: {log}"
    );
    assert!(!deletes.is_empty(), "TXT cleanup was not called: {log}");
    assert!(upserts
        .iter()
        .all(|event| event["records"][0]["name"] == "_acme-challenge.example.test"));

    relay.stop().await;

    // Failure path: the fake plugin accepts the first challenge TXT then makes
    // the second upsert fail. The cleanup guard must still delete the record.
    let fail_dir = scratch(&format!("acme-plugin-fail-{id}"));
    write_fake_plugin(&fail_dir);
    let fail_log = scratch(&format!("acme-dns-fail-{id}.jsonl"));
    let _ = std::fs::remove_file(&fail_log);
    let fail_data = scratch(&format!("acme-data-fail-{id}"));
    let _ = std::fs::remove_dir_all(&fail_data);
    std::env::set_var("RAILGATE_PLUGIN_DIR", &fail_dir);
    std::env::set_var("FAKE_DNS_LOG", &fail_log);
    std::env::set_var("FAKE_DNS_FAIL_UPSERT_AFTER", "1");
    let failing = TestRelay::start_cfg(0, None, |cfg| {
        cfg.base_domain = cfg.base_domain.replace("localhost", "example.test");
        cfg.acme = Some("dns:fakedns".to_string());
        cfg.acme_directory = Some(
            std::env::var("RAILGATE_PEBBLE_DIRECTORY")
                .unwrap_or_else(|_| "https://localhost:14000/dir".to_string()),
        );
        cfg.acme_ca_file = Some(pebble_dir.join("test/certs/pebble.minica.pem"));
        cfg.acme_propagation_timeout = Duration::ZERO;
        cfg.data_dir = Some(fail_data.clone());
    })
    .await;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let text = std::fs::read_to_string(&fail_log).unwrap_or_default();
        if text
            .lines()
            .any(|line| line.contains("\"op\": \"delete\"") || line.contains("\"op\":\"delete\""))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cleanup delete never recorded: {text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!fail_data.join("acme/cert.pem").exists());
    failing.stop().await;

    std::env::remove_var("FAKE_DNS_FAIL_UPSERT_AFTER");

    // Renewal hot-swap: force the renewal clock 80 days forward (Pebble certs
    // are 90 days), shorten the check interval, and keep an existing TLS
    // connection open across the second issuance.
    let renew_dir = scratch(&format!("acme-plugin-renew-{id}"));
    write_fake_plugin(&renew_dir);
    let renew_log = scratch(&format!("acme-dns-renew-{id}.jsonl"));
    let _ = std::fs::remove_file(&renew_log);
    let renew_data = scratch(&format!("acme-data-renew-{id}"));
    let _ = std::fs::remove_dir_all(&renew_data);
    std::env::set_var("RAILGATE_PLUGIN_DIR", &renew_dir);
    std::env::set_var("FAKE_DNS_LOG", &renew_log);
    let renewable = TestRelay::start_cfg(0, None, |cfg| {
        cfg.base_domain = cfg.base_domain.replace("localhost", "example.test");
        cfg.acme = Some("dns:fakedns".to_string());
        cfg.acme_directory = Some(
            std::env::var("RAILGATE_PEBBLE_DIRECTORY")
                .unwrap_or_else(|_| "https://localhost:14000/dir".to_string()),
        );
        cfg.acme_ca_file = Some(pebble_dir.join("test/certs/pebble.minica.pem"));
        cfg.acme_propagation_timeout = Duration::ZERO;
        cfg.data_dir = Some(renew_data.clone());
        cfg.acme_renewal_interval = Duration::from_secs(5);
        cfg.acme_renewal_now = Some(SystemTime::now() + Duration::from_secs(80 * 24 * 60 * 60));
    })
    .await;
    let renew_cert = renew_data.join("acme/cert.pem");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !renew_cert.exists() {
        assert!(Instant::now() < deadline, "renewal cert never issued");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let first_pem = std::fs::read(&renew_cert).unwrap();
    let (mut existing, existing_task) =
        tls_connect(renewable.port, "example.test", &first_pem).await;
    assert_eq!(
        tls_get(&mut existing, &renewable.base_domain).await,
        StatusCode::OK
    );

    // Wait for the 5s renew tick to write a different certificate.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let current = std::fs::read(&renew_cert).unwrap_or_default();
        if !current.is_empty() && current != first_pem {
            break;
        }
        assert!(Instant::now() < deadline, "certificate was not renewed");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let second_pem = std::fs::read(&renew_cert).unwrap();
    let (mut fresh, fresh_task) = tls_connect(renewable.port, "example.test", &second_pem).await;
    assert_eq!(
        tls_get(&mut fresh, &renewable.base_domain).await,
        StatusCode::OK
    );
    // The connection negotiated with the old certificate still works.
    assert_eq!(
        tls_get(&mut existing, &renewable.base_domain).await,
        StatusCode::OK
    );
    fresh_task.abort();
    existing_task.abort();
    renewable.stop().await;
    let _ = std::fs::remove_dir_all(&renew_dir);
    let _ = std::fs::remove_dir_all(&renew_data);
    let _ = std::fs::remove_file(&renew_log);

    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&plugin_dir);
    let _ = std::fs::remove_file(&log_path);
    let _ = std::fs::remove_dir_all(&fail_dir);
    let _ = std::fs::remove_dir_all(&fail_data);
    let _ = std::fs::remove_file(&fail_log);
}
