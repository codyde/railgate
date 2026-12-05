//! End-to-end host tests against the `railgate-echo` example plugin.

use railgate_plugin::host::{NoopUi, PluginError, PluginProcess, PluginUi, ScriptedUi, UiCall};
use railgate_plugin::types::{self, *};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Locate (building if necessary) the example plugin binary.
///
/// `CARGO_BIN_EXE_*` is only defined for `[[bin]]` targets, not examples, and
/// pulling in `escargot` isn't worth it: build once with the same target dir
/// cargo is already using, then cache the path. `RAILGATE_ECHO_BIN` overrides.
fn echo_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(path) = std::env::var_os("RAILGATE_ECHO_BIN") {
            return PathBuf::from(path);
        }

        let target_dir = target_dir();
        let exe = if cfg!(windows) {
            "railgate-echo.exe"
        } else {
            "railgate-echo"
        };
        let candidate = target_dir.join("debug").join("examples").join(exe);

        // Examples are not always rebuilt by `cargo test`, and a stale binary
        // would silently test the wrong SDK version. Build (incrementally,
        // usually a no-op) on every test-binary start.
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["build", "--example", "railgate-echo", "--offline"])
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("failed to run cargo build --example railgate-echo");
        assert!(status.success(), "building the example plugin failed");
        assert!(
            candidate.is_file(),
            "example plugin not found at {}",
            candidate.display()
        );
        candidate
    })
    .clone()
}

fn target_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_absolute() {
            return dir;
        }
        return Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(dir);
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target")
}

async fn spawn_echo(ui: Arc<dyn PluginUi>) -> PluginProcess {
    let path = tokio::task::spawn_blocking(echo_bin)
        .await
        .expect("join build helper");
    PluginProcess::spawn(&path, ui)
        .await
        .expect("spawn railgate-echo")
}

#[tokio::test]
async fn initialize_and_ui_prompt_round_trip() {
    let ui = Arc::new(ScriptedUi::new().with_prompt("alice@example.com"));
    let process = spawn_echo(ui.clone()).await;

    let info = tokio::time::timeout(Duration::from_secs(15), process.initialize())
        .await
        .expect("initialize timed out")
        .expect("initialize failed");
    assert_eq!(info.name, "echo");
    assert_eq!(info.display_name, "Echo Plugin");
    assert_eq!(info.uri_schemes, ["echo"]);
    assert!(info.supports(Capability::Auth));
    assert!(info.supports(Capability::Dns));
    assert!(!info.supports(Capability::Deploy));

    let whoami = tokio::time::timeout(Duration::from_secs(15), process.auth_whoami())
        .await
        .expect("auth/whoami timed out")
        .expect("auth/whoami failed");
    assert_eq!(whoami.account.as_deref(), Some("alice@example.com"));

    let calls = ui.calls();
    assert!(
        calls.iter().any(
            |call| matches!(call, UiCall::Prompt(params) if params.message.contains("Echo account"))
        ),
        "host never serviced ui/prompt: {calls:?}"
    );
    assert!(calls.iter().any(|call| matches!(call, UiCall::Log(_))));
    assert!(calls.iter().any(|call| matches!(call, UiCall::Progress(_))));
    assert!(calls
        .iter()
        .any(|call| matches!(call, UiCall::ProgressDone(params) if params.ok)));

    process.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn dns_dns_error_and_method_not_found() {
    let ui = Arc::new(ScriptedUi::new());
    let process = spawn_echo(ui).await;
    process.initialize().await.expect("initialize");

    let zones = process.dns_zones().await.expect("dns/zones");
    assert_eq!(
        zones
            .zones
            .iter()
            .map(|zone| zone.name.as_str())
            .collect::<Vec<_>>(),
        ["example.com", "example.net"]
    );

    let records = process
        .dns_records_list(DnsRecordsListParams {
            zone: "zone-1".into(),
            name: None,
        })
        .await
        .expect("dns/records/list");
    assert_eq!(records.records.len(), 1);
    assert_eq!(records.records[0].r#type, "A");

    let err = process
        .call::<_, Value>("test/error", Empty {})
        .await
        .expect_err("test/error should fail");
    match err {
        PluginError::Rpc { code, message } => {
            assert_eq!(code, types::PROVIDER_ERROR);
            assert!(message.contains("polite"), "unexpected message: {message}");
        }
        other => panic!("expected provider Rpc error, got {other:?}"),
    }

    let err = process
        .call::<_, Value>("test/not-a-real-method", Empty {})
        .await
        .expect_err("unknown method should fail");
    match err {
        PluginError::Rpc { code, .. } => assert_eq!(code, types::METHOD_NOT_FOUND),
        other => panic!("expected method-not-found Rpc error, got {other:?}"),
    }

    process.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_calls_are_multiplexed() {
    let ui = Arc::new(
        ScriptedUi::new()
            .with_prompt("account-a")
            .with_prompt("account-b")
            .with_prompt("account-c"),
    );
    let process = Arc::new(spawn_echo(ui).await);
    process.initialize().await.expect("initialize");

    let mut tasks = Vec::new();
    for _ in 0..3 {
        let process = Arc::clone(&process);
        tasks.push(tokio::spawn(async move { process.auth_whoami().await }));
    }
    for _ in 0..5 {
        let process = Arc::clone(&process);
        tasks.push(tokio::spawn(async move {
            process.dns_zones().await.map(|zones| AuthResult {
                account: Some(zones.zones.len().to_string()),
            })
        }));
    }

    let mut accounts = Vec::new();
    let mut zone_counts = Vec::new();
    for task in tasks {
        let result = tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("concurrent call timed out")
            .expect("task panicked")
            .expect("call failed");
        match result.account {
            Some(account) if account.starts_with("account-") => accounts.push(account),
            Some(count) => zone_counts.push(count),
            None => panic!("unexpected empty account"),
        }
    }

    accounts.sort();
    assert_eq!(accounts, ["account-a", "account-b", "account-c"]);
    assert_eq!(zone_counts.len(), 5);
    assert!(zone_counts.iter().all(|count| count == "2"));

    process.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn ui_confirm_select_and_open_url_round_trip() {
    let ui = Arc::new(ScriptedUi::new().with_confirm(true).with_select("b"));
    let process = spawn_echo(ui.clone()).await;
    process.initialize().await.expect("initialize");

    let value = process
        .call::<_, Value>("test/ui", Empty {})
        .await
        .expect("test/ui");
    assert_eq!(value["confirmed"], true);
    assert_eq!(value["selected"], "b");

    let calls = ui.calls();
    assert!(calls.iter().any(|call| matches!(call, UiCall::Confirm(_))));
    assert!(calls.iter().any(|call| matches!(call, UiCall::Select(_))));
    assert!(calls
        .iter()
        .any(|call| matches!(call, UiCall::OpenUrl(params) if params.url.contains("device"))));

    process.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn crashing_plugin_yields_process_exited() {
    let ui = Arc::new(ScriptedUi::new());
    let process = spawn_echo(ui).await;
    process.initialize().await.expect("initialize");

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        process.call::<_, Value>("test/crash", Empty {}),
    )
    .await
    .expect("host hung waiting for a crashed plugin")
    .expect_err("test/crash should fail");

    match result {
        PluginError::ProcessExited { stderr } => {
            let hint = stderr.unwrap_or_default();
            assert!(
                hint.contains("intentional crash"),
                "missing stderr hint, got {hint:?}"
            );
        }
        other => panic!("expected ProcessExited, got {other:?}"),
    }

    // Subsequent calls fail fast rather than hanging.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        process.call::<_, Value>("dns/zones", Empty {}),
    )
    .await
    .expect("call after crash hung");
    assert!(matches!(result, Err(PluginError::ProcessExited { .. })));

    tokio::time::timeout(Duration::from_secs(10), process.shutdown())
        .await
        .expect("shutdown after crash hung")
        .expect("shutdown");
}

#[tokio::test]
async fn spawn_missing_binary_is_io_error() {
    let result = PluginProcess::spawn(
        Path::new("/nonexistent/railgate-does-not-exist"),
        Arc::new(NoopUi),
    )
    .await;
    match result {
        Err(PluginError::Io(_)) => {}
        Err(other) => panic!("expected io error, got {other:?}"),
        Ok(_) => panic!("expected spawn to fail"),
    }
}
