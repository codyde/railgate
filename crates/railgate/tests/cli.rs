//! End-to-end smoke tests for the `railgate` binary. No relay or network is
//! required; these cover argument surface, plugin discovery and config
//! migration (via a temporary XDG_CONFIG_HOME).

use std::fs;
use std::path::Path;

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
        .stdout(predicate::str::contains("railgate 0.7.0-alpha.1"));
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
