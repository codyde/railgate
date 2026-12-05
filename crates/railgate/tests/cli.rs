//! End-to-end smoke tests for the `railgate` binary. No relay or network is
//! required; these cover argument surface, plugin discovery and config
//! migration (via a temporary XDG_CONFIG_HOME).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use predicates::prelude::*;

fn railgate() -> Command {
    Command::cargo_bin("railgate").expect("binary builds")
}

/// Create `$XDG_CONFIG_HOME/railgate/config.json` and return the temp dir
/// (kept alive by the caller).
fn write_config(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let railgate_dir = dir.path().join("railgate");
    fs::create_dir_all(&railgate_dir).unwrap();
    fs::write(railgate_dir.join("config.json"), config).unwrap();
    dir
}

fn v06_config() -> String {
    r#"{
  "relayUrl": "wss://railgate-relay-production.up.railway.app",
  "token": "rg_abcdef",
  "baseDomain": "railgate-relay-production.up.railway.app",
  "protocol": "https",
  "protocolVersion": 2,
  "railway": {
    "projectId": "proj-1",
    "environmentId": "env-1",
    "serviceId": "svc-1",
    "serviceDomain": "railgate-relay-production.up.railway.app"
  },
  "customDomain": {
    "id": "cd-1",
    "domain": "*.tunnels.example.com",
    "baseDomain": "tunnels.example.com",
    "finalized": true
  },
  "someFutureField": { "keep": true }
}"#
    .to_owned()
}

#[test]
fn help_lists_the_documented_commands() {
    let output = railgate().arg("--help").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for command in [
        "serve", "http", "tcp", "connect", "up", "setup", "status", "domain", "plugin", "reset",
    ] {
        assert!(
            stdout.contains(command),
            "help is missing {command}:\n{stdout}"
        );
    }
}

#[test]
fn version_comes_from_the_crate() {
    railgate()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "railgate {}",
            env!("CARGO_PKG_VERSION")
        )));
}

#[test]
fn plugin_path_prints_search_directories() {
    let home = tempfile::tempdir().unwrap();
    railgate()
        .env("XDG_CONFIG_HOME", home.path())
        .arg("plugin")
        .arg("path")
        .assert()
        .success()
        .stdout(predicate::str::contains("Plugin search path"))
        .stdout(predicate::str::contains("plugins"));
}

#[test]
fn up_rejects_unknown_yaml_fields() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("railgate.yml");
    fs::write(
        &file,
        "tunnels:\n  web:\n    expse: \"http://localhost:3000\"\n",
    )
    .unwrap();

    railgate()
        .arg("up")
        .arg("-c")
        .arg(&file)
        .assert()
        .failure()
        .stderr(predicate::str::contains("expse").or(predicate::str::contains("unknown field")));
}

#[test]
fn up_reports_missing_expose_or_connect() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("railgate.yml");
    fs::write(&file, "tunnels:\n  web: {}\n").unwrap();

    railgate()
        .arg("up")
        .arg("-c")
        .arg(&file)
        .assert()
        .failure()
        .stderr(predicate::str::contains("web"))
        .stderr(predicate::str::contains("expose"))
        .stderr(predicate::str::contains("connect"));
}

#[test]
fn config_show_migrates_v06_without_losing_fields() {
    let config = write_config(&v06_config());
    let output = railgate()
        .env("XDG_CONFIG_HOME", config.path())
        .arg("config")
        .arg("show")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("config JSON");
    assert_eq!(value["version"], 2);
    assert_eq!(value["default_relay"], "default");
    assert_eq!(
        value["relays"]["default"]["url"],
        "wss://railgate-relay-production.up.railway.app"
    );
    assert_eq!(value["relays"]["default"]["token"], "rg_abcdef");
    assert_eq!(value["relays"]["default"]["provider"], "railway");
    assert_eq!(
        value["relays"]["default"]["provider_ref"]["projectId"],
        "proj-1"
    );
    assert_eq!(
        value["legacy"]["customDomain"]["domain"],
        "*.tunnels.example.com"
    );
    assert_eq!(value["legacy"]["someFutureField"]["keep"], true);
}

#[test]
fn config_path_honours_xdg_config_home() {
    let dir = tempfile::tempdir().unwrap();
    let output = railgate()
        .env("XDG_CONFIG_HOME", dir.path())
        .arg("config")
        .arg("path")
        .output()
        .unwrap();
    assert!(output.status.success());
    let printed = String::from_utf8_lossy(&output.stdout);
    let expected = dir.path().join("railgate").join("config.json");
    assert_eq!(Path::new(printed.trim()), expected);
}

#[test]
fn http_without_relay_config_fails_with_setup_hint() {
    let dir = tempfile::tempdir().unwrap();
    railgate()
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("RAILGATE_RELAY_URL")
        .env_remove("RAILGATE_TOKEN")
        .arg("http")
        .arg("3000")
        .assert()
        .failure()
        .stderr(predicate::str::contains("railgate setup"));
}

/// Minimal JSON-RPC plugin used by the auth/install tests.
const FAKE_PLUGIN: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *initialize*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"name":"__NAME__","version":"1.2.3","display_name":"Fake Plugin","capabilities":["auth"],"uri_schemes":[]}}\n' "$id"
      ;;
    *auth/login*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"account":"tester"}}\n' "$id"
      ;;
    *auth/logout*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *auth/whoami*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"account":"tester"}}\n' "$id"
      ;;
    *shutdown*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      exit 0
      ;;
  esac
done
"#;

#[cfg(unix)]
fn write_plugin(path: &Path, name: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, FAKE_PLUGIN.replace("__NAME__", name)).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn auth_commands_drive_the_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let plugins = dir.path().join("plugins");
    write_plugin(&plugins.join("railgate-fakeauth"), "fakeauth");

    railgate()
        .env("RAILGATE_PLUGIN_DIR", &plugins)
        .args(["auth", "whoami", "fakeauth"])
        .assert()
        .success()
        .stdout(predicate::str::contains("authenticated as tester"));

    railgate()
        .env("RAILGATE_PLUGIN_DIR", &plugins)
        .args(["auth", "logout", "fakeauth"])
        .assert()
        .success()
        .stdout(predicate::str::contains("logged out"));
}

#[cfg(unix)]
#[test]
fn plugin_install_copies_verifies_and_can_be_used() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src").join("railgate-installtest");
    write_plugin(&source, "installtest");

    railgate()
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("RAILGATE_PLUGIN_DIR")
        .arg("plugin")
        .arg("install")
        .arg(&source)
        .assert()
        .success()
        .stdout(predicate::str::contains("installed installtest"))
        .stdout(predicate::str::contains("auth"));

    let installed = dir.path().join("railgate/plugins/railgate-installtest");
    assert!(installed.is_file(), "plugin was not installed");
    let mode = fs::metadata(&installed).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);

    railgate()
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("RAILGATE_PLUGIN_DIR")
        .args(["auth", "whoami", "installtest"])
        .assert()
        .success()
        .stdout(predicate::str::contains("authenticated as tester"));
}

#[cfg(unix)]
#[test]
fn plugin_install_accepts_versioned_release_asset_names() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("railgate-railway-0.7.0-alpha.2.js");
    write_plugin(&source, "railway");

    railgate()
        .env("XDG_CONFIG_HOME", dir.path())
        .env_remove("RAILGATE_PLUGIN_DIR")
        .arg("plugin")
        .arg("install")
        .arg(&source)
        .assert()
        .success()
        .stdout(predicate::str::contains("installed railway"));

    let installed = dir.path().join("railgate/plugins/railgate-railway");
    assert!(
        installed.is_file(),
        "versioned release asset was not installed"
    );
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(dir.path().join("railgate/plugins/installed.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["plugins"][0]["name"], "railway");
    assert_eq!(
        manifest["plugins"][0]["source"],
        format!("path:{}", source.display())
    );
}

#[test]
fn plugin_install_refuses_bad_names() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("not-a-plugin");
    fs::write(&source, b"#!/bin/sh\n").unwrap();

    railgate()
        .env("XDG_CONFIG_HOME", dir.path())
        .arg("plugin")
        .arg("install")
        .arg(&source)
        .assert()
        .failure()
        .stderr(predicate::str::contains("railgate-<name>"));
}

/// One-request-per-connection fake relay returning a fixed whoami/tunnels.
fn start_fake_relay() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut served = 0;
        while served < 2 && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    assert!(
                        request.contains("authorization: bearer tok"),
                        "missing -t token: {request}"
                    );
                    let body = if request.contains("/_railgate/whoami") {
                        r#"{"ok":true,"baseDomain":"127.0.0.1","protocol":"http","protocolVersions":[3],"version":"9.9.9","openMode":false}"#
                    } else {
                        r#"{"active":[{"subdomain":"web","url":"http://web.example","requestCount":3}]}"#
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                    served += 1;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("fake relay accept failed: {err}"),
            }
        }
        assert_eq!(served, 2, "fake relay did not receive both requests");
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn status_relay_flag_checks_that_relay_with_the_token() {
    let config = write_config(
        r#"{"version":2,"default_relay":"default","relays":{"default":{"url":"ws://127.0.0.1:1","token":"bad"}}}"#,
    );
    let (url, server) = start_fake_relay();

    railgate()
        .env("XDG_CONFIG_HOME", config.path())
        .args(["status", "-r", &url, "-t", "tok"])
        .assert()
        .success()
        .stdout(predicate::str::contains("version 9.9.9"))
        .stdout(predicate::str::contains("web"))
        .stdout(predicate::str::contains("unreachable").not());

    server.join().unwrap();
}
