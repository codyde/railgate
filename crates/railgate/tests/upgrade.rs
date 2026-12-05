//! Upgrade flow tests against a local fake GitHub releases server.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;

use assert_cmd::Command;
use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

fn platform_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        _ => panic!("unsupported test platform"),
    }
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn script(body: &str) -> Vec<u8> {
    format!("#!/bin/sh\n{body}\n").into_bytes()
}

fn plugin_stub(name: &str, version: &str) -> Vec<u8> {
    script(&format!(
        "read -r line\nprintf '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"name\":\"{name}\",\"version\":\"{version}\",\"display_name\":\"{name}\",\"capabilities\":[\"dns\"],\"uri_schemes\":[]}}}}\n'"
    ))
}

fn archive(version: &str, plugins: bool) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let files: Vec<(&str, Vec<u8>)> = if plugins {
        vec![
            ("railgate", script(&format!("echo \"stub {version}\""))),
            ("railgate-cloudflare", plugin_stub("cloudflare", version)),
        ]
    } else {
        vec![
            ("railgate", script(&format!("echo \"stub {version}\""))),
            ("railgate-cloudflare", plugin_stub("cloudflare", version)),
            ("railgate-namecheap", plugin_stub("namecheap", version)),
        ]
    };
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, name, bytes.as_slice())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

struct FakeReleaseServer {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

struct State {
    releases: Vec<u8>,
    manifest: Vec<u8>,
    archive: Vec<u8>,
    railway: Vec<u8>,
    whoami: Vec<u8>,
}

impl FakeReleaseServer {
    async fn start(manifest_sha_override: Option<String>, relay_version: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let archive = archive("9.9.9", true);
        let railway = plugin_stub("railway", "9.9.9");
        let archive_sha = manifest_sha_override.unwrap_or_else(|| sha256(&archive));
        let manifest = serde_json::json!({
            "version": "9.9.9",
            "protocol": 3,
            "min_relay_protocol": 3,
            "image": "ghcr.io/codyde/railgate-relay:9.9.9",
            "assets": {
                platform_target(): {"url": format!("{base}/archive.tar.gz"), "sha256": archive_sha},
                "railway-plugin": {"url": format!("{base}/railway.js"), "sha256": sha256(&railway)}
            }
        });
        let releases = serde_json::json!([{
            "tag_name": "v9.9.9",
            "draft": false,
            "prerelease": false,
            "assets": [{"name": "manifest.json", "browser_download_url": format!("{base}/manifest.json")}]
        }]);
        let state = Arc::new(State {
            releases: serde_json::to_vec(&releases).unwrap(),
            manifest: serde_json::to_vec(&manifest).unwrap(),
            archive,
            railway,
            whoami: serde_json::to_vec(&serde_json::json!({
                "ok": true,
                "baseDomain": "127.0.0.1",
                "protocol": "http",
                "protocolVersions": [3],
                "version": relay_version,
                "openMode": false
            }))
            .unwrap(),
        });
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| serve(state.clone(), request));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { addr, task }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

async fn serve(
    state: Arc<State>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let body = match request.uri().path() {
        "/releases" => state.releases.clone(),
        "/manifest.json" => state.manifest.clone(),
        "/archive.tar.gz" => state.archive.clone(),
        "/railway.js" => state.railway.clone(),
        "/_railgate/whoami" => state.whoami.clone(),
        _ => b"{\"error\":\"not found\"}".to_vec(),
    };
    let status = if request.uri().path() == "/missing" {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    Ok(Response::builder()
        .status(status)
        .header("content-type", "application/octet-stream")
        .body(Full::new(Bytes::from(body)))
        .unwrap())
}

impl Drop for FakeReleaseServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn railgate() -> Command {
    Command::cargo_bin("railgate").unwrap()
}

fn temp_env() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let xdg = dir.path().join("xdg");
    fs::create_dir_all(xdg.join("railgate")).unwrap();
    (dir, xdg)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_exits_ten_and_self_replace_runs_the_new_binary() {
    let server = FakeReleaseServer::start(None, "0.1.0").await;
    let (dir, xdg) = temp_env();
    let base = server.base();
    railgate()
        .env("RAILGATE_RELEASES_URL", format!("{base}/releases"))
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["upgrade", "--check", "--version", "9.9.9"])
        .assert()
        .code(10)
        .stdout(predicates::str::contains("9.9.9"));

    let exe = dir.path().join("railgate-copy");
    fs::copy(env!("CARGO_BIN_EXE_railgate"), &exe).unwrap();
    railgate()
        .env("RAILGATE_RELEASES_URL", format!("{base}/releases"))
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "upgrade",
            "--cli",
            "--version",
            "9.9.9",
            "--yes",
            "--exe-path",
            exe.to_str().unwrap(),
        ])
        .assert()
        .success();
    let output = StdCommand::new(&exe).arg("--version").output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "stub 9.9.9");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sha_mismatch_refuses_to_replace() {
    let server = FakeReleaseServer::start(Some("0".repeat(64)), "0.1.0").await;
    let (dir, xdg) = temp_env();
    let exe = dir.path().join("railgate-copy");
    let original = b"not really railgate";
    fs::write(&exe, original).unwrap();
    railgate()
        .env(
            "RAILGATE_RELEASES_URL",
            format!("{}/releases", server.base()),
        )
        .env("XDG_CONFIG_HOME", &xdg)
        .args([
            "upgrade",
            "--cli",
            "--version",
            "9.9.9",
            "--yes",
            "--exe-path",
            exe.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("sha256 mismatch"));
    assert_eq!(fs::read(&exe).unwrap(), original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_manifest_drives_release_plugin_upgrade() {
    let server = FakeReleaseServer::start(None, "0.1.0").await;
    let (_dir, xdg) = temp_env();
    let plugin_dir = xdg.join("railgate/plugins");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("railgate-cloudflare"), b"old").unwrap();
    fs::write(
        plugin_dir.join("installed.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1,
            "plugins": [
                {"name":"cloudflare","version":"0.1.0","source":"release","sha256":"old"},
                {"name":"railway","version":"0.1.0","source":"release","sha256":"old"},
                {"name":"custom","version":"0.1.0","source":"path:/tmp/custom","sha256":"old"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    railgate()
        .env(
            "RAILGATE_RELEASES_URL",
            format!("{}/releases", server.base()),
        )
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["upgrade", "--plugins", "--version", "9.9.9"])
        .assert()
        .success()
        .stdout(predicates::str::contains("left plugin custom alone"));
    let installed: serde_json::Value =
        serde_json::from_slice(&fs::read(plugin_dir.join("installed.json")).unwrap()).unwrap();
    assert_eq!(installed["plugins"][0]["version"], "9.9.9");
    assert_eq!(installed["plugins"][0]["source"], "release");
    assert!(
        fs::metadata(plugin_dir.join("railgate-cloudflare"))
            .unwrap()
            .len()
            > 0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_install_by_name_uses_the_release_and_records_release_source() {
    let server = FakeReleaseServer::start(None, "0.1.0").await;
    let (dir, xdg) = temp_env();
    let plugin_dir = xdg.join("railgate/plugins");
    for name in ["cloudflare", "railway"] {
        railgate()
            .env(
                "RAILGATE_RELEASES_URL",
                format!("{}/releases", server.base()),
            )
            .env("XDG_CONFIG_HOME", &xdg)
            .env_remove("RAILGATE_PLUGIN_DIR")
            .args(["plugin", "install", name, "--version", "9.9.9"])
            .assert()
            .success()
            .stdout(predicates::str::contains(format!("installed {name}")));
        assert!(plugin_dir.join(format!("railgate-{name}")).is_file());
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(plugin_dir.join("installed.json")).unwrap()).unwrap();
    for plugin in manifest["plugins"].as_array().unwrap() {
        assert_eq!(plugin["source"], "release");
        assert_eq!(plugin["version"], "9.9.9");
    }
    drop(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_upgrade_calls_the_provider_plugin_with_version_and_image() {
    let server = FakeReleaseServer::start(None, "0.1.0").await;
    let (dir, xdg) = temp_env();
    let plugin_dir = dir.path().join("plugins");
    fs::create_dir_all(&plugin_dir).unwrap();
    let log = dir.path().join("plugin.log");
    let script = format!(
        r#"#!/bin/sh
log="{}"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *initialize*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"name":"fake","version":"1.0.0","display_name":"Fake","capabilities":["deploy"],"uri_schemes":[]}}}}\n' "$id" ;;
    *deploy/upgrade*) printf '%s\n' "$line" >> "$log"; printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id" ;;
    *shutdown*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"; exit 0 ;;
  esac
done
"#,
        log.display()
    );
    let plugin = plugin_dir.join("railgate-fake");
    fs::write(&plugin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&plugin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        xdg.join("railgate/config.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": 2,
            "default_relay": "default",
            "relays": {"default": {
                "url": server.base(),
                "token": "t",
                "provider": "fake",
                "provider_ref": {"projectId":"p"}
            }}
        }))
        .unwrap(),
    )
    .unwrap();
    railgate()
        .env(
            "RAILGATE_RELEASES_URL",
            format!("{}/releases", server.base()),
        )
        .env("XDG_CONFIG_HOME", &xdg)
        .env("RAILGATE_PLUGIN_DIR", &plugin_dir)
        .args(["upgrade", "--relays", "--version", "9.9.9", "--yes"])
        .assert()
        .success()
        .stdout(predicates::str::contains("upgrade requested"));
    let logged = fs::read_to_string(&log).unwrap();
    assert!(logged.contains("deploy/upgrade"), "{logged}");
    assert!(logged.contains("9.9.9"), "{logged}");
    assert!(
        logged.contains("ghcr.io/codyde/railgate-relay:9.9.9"),
        "{logged}"
    );
}
