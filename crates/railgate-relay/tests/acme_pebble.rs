//! Real ACME DNS-01 flow against Let's Encrypt Pebble + a fake DNS plugin.
//!
//! Skipped unless `RAILGATE_PEBBLE_DIR` points at a Pebble checkout/run dir
//! (with `test/certs/pebble.minica.pem`) and Pebble's directory is reachable at
//! `RAILGATE_PEBBLE_DIRECTORY` (default `https://localhost:14000/dir`).

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use support::TestRelay;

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
            record({"op": "upsert", "zone": params.get("zone"), "records": records})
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

#[tokio::test]
async fn pebble_dns01_issues_certificate_and_cleans_up() {
    let Some(pebble_dir) = std::env::var_os("RAILGATE_PEBBLE_DIR").map(PathBuf::from) else {
        eprintln!("skipping Pebble ACME test: RAILGATE_PEBBLE_DIR is not set");
        return;
    };
    let ca_file = pebble_dir.join("test/certs/pebble.minica.pem");
    if !ca_file.exists() {
        eprintln!("skipping Pebble ACME test: {} missing", ca_file.display());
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
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&plugin_dir);
    let _ = std::fs::remove_file(&log_path);
}
