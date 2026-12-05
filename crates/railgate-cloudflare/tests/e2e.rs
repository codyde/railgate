//! End-to-end tests: spawn the real `railgate-cloudflare` binary through
//! `PluginProcess` and point it at an in-process mock Cloudflare API.
//!
//! `PluginProcess::spawn` inherits the test process environment, so each test
//! gets a tiny wrapper script that exports that test's token, mock base URL
//! and isolated `XDG_CONFIG_HOME`. This keeps tests parallel-safe without
//! modifying `railgate-plugin`.

mod mock;

use mock::{MockRecord, MockServer, MockState};
use railgate_plugin::host::{PluginError, PluginProcess, PluginUi, ScriptedUi, UiCall};
use railgate_plugin::types::*;
use serde_json::json;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const TEST_TOKEN: &str = "test-token";

fn temp_base() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = std::env::var_os("TMPDIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let base = root.join(format!(
        "railgate-cloudflare-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&base).expect("create test temp dir");
    base
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        Self { path: temp_base() }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Harness {
    _dir: TempDir,
    xdg: PathBuf,
    wrapper: PathBuf,
}

impl Harness {
    fn new(mock: &MockServer, token: Option<&str>) -> Self {
        let dir = TempDir::new();
        let xdg = dir.path.join("config");
        fs::create_dir_all(&xdg).expect("create XDG_CONFIG_HOME");

        let wrapper = dir.path.join("railgate-cloudflare-wrapper");
        let token_line = match token {
            Some(token) => format!("export CLOUDFLARE_API_TOKEN={}", shell_quote(token)),
            None => "unset CLOUDFLARE_API_TOKEN".to_owned(),
        };
        let script = format!(
            "#!/bin/sh\n\
             export XDG_CONFIG_HOME={}\n\
             export RAILGATE_CLOUDFLARE_API_BASE={}\n\
             {}\n\
             exec {} \"$@\"\n",
            shell_quote(&xdg.to_string_lossy()),
            shell_quote(&mock.api_base()),
            token_line,
            shell_quote(env!("CARGO_BIN_EXE_railgate-cloudflare")),
        );
        // Write then rename so the wrapper path never exists while its inode is
        // open for writing (avoids Linux ETXTBSY when exec races another test).
        let staged = dir.path.join("wrapper-staged");
        fs::write(&staged, script).expect("write wrapper");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
        }
        fs::rename(&staged, &wrapper).expect("install wrapper");

        Self {
            _dir: dir,
            xdg,
            wrapper,
        }
    }

    fn auth_path(&self) -> PathBuf {
        self.xdg.join("railgate/cloudflare-auth.json")
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn connect(harness: &Harness, ui: Arc<dyn PluginUi>) -> (PluginProcess, InitializeResult) {
    // Parallel tests can transiently hit ETXTBSY immediately after the wrapper
    // is installed on some filesystems; retry briefly.
    let mut attempts = 0;
    let process = loop {
        match PluginProcess::spawn(&harness.wrapper, Arc::clone(&ui)).await {
            Ok(process) => break process,
            Err(PluginError::Io(err)) if err.raw_os_error() == Some(26) && attempts < 50 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => panic!("spawn plugin: {err:?}"),
        }
    };
    let info = process.initialize().await.expect("initialize");
    (process, info)
}

fn expect_rpc<T>(result: Result<T, PluginError>) -> (i64, String) {
    match result {
        Err(PluginError::Rpc { code, message }) => (code, message),
        Err(other) => panic!("expected an RPC error, got {other:?}"),
        Ok(_) => panic!("expected an RPC error, got success"),
    }
}

async fn with_timeout<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(90), future)
        .await
        .expect("test timed out")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_declares_auth_and_dns_capabilities() {
    with_timeout(async {
        let mock = MockServer::start(MockState::default()).await;
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, info) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        assert_eq!(info.name, "cloudflare");
        assert_eq!(info.display_name, "Cloudflare");
        assert_eq!(info.capabilities, vec![Capability::Auth, Capability::Dns]);
        assert!(info.uri_schemes.is_empty());
        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zones_follow_pagination() {
    with_timeout(async {
        let mock = MockServer::start(MockState {
            zones: vec![
                ("zone-1".into(), "one.example".into()),
                ("zone-2".into(), "two.example".into()),
                ("zone-3".into(), "three.example".into()),
            ],
            zone_page_size: 2,
            ..MockState::default()
        })
        .await;
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let zones = process.dns_zones().await.expect("dns/zones");
        let names: Vec<&str> = zones.zones.iter().map(|zone| zone.name.as_str()).collect();
        assert_eq!(names, ["one.example", "two.example", "three.example"]);

        let pages: Vec<Option<String>> = mock
            .calls_to("GET", "/zones")
            .into_iter()
            .map(|call| call.query.get("page").cloned())
            .collect();
        assert_eq!(pages, [Some("1".to_owned()), Some("2".to_owned())]);

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upsert_updates_then_creates_dns_only_records_and_leaves_others_alone() {
    with_timeout(async {
        let keep = MockRecord::new(
            "rec-keep",
            "zone-1",
            "TXT",
            "keep.example.com",
            "\"keep-me\"",
        );
        let other = MockRecord::new(
            "rec-other",
            "zone-1",
            "CNAME",
            "*.other.example.com",
            "other.example.net",
        );
        let relay = MockRecord::new("rec-relay", "zone-1", "A", "relay.example.com", "192.0.2.1");
        let mock = MockServer::start(MockState {
            zones: vec![("zone-1".into(), "example.com".into())],
            records: vec![keep, other, relay],
            record_page_size: 2,
            ..MockState::default()
        })
        .await;
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let result = process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: "zone-1".into(),
                records: vec![
                    DnsRecord::new("A", "relay.example.com", "203.0.113.9").with_ttl(120),
                    DnsRecord::new("CNAME", "*.tunnels.example.com", "relay.example.com"),
                ],
            })
            .await
            .expect("upsert");
        assert_eq!(result.records.len(), 2);
        assert_eq!(result.records[1].value, "relay.example.com");

        let writes: Vec<_> = mock
            .calls()
            .into_iter()
            .filter(|call| matches!(call.method.as_str(), "POST" | "PUT" | "DELETE"))
            .collect();
        assert_eq!(
            writes.len(),
            2,
            "only the two requested records are written"
        );

        let put = writes
            .iter()
            .find(|call| call.method == "PUT")
            .expect("update existing record");
        assert!(put.path.ends_with("/zones/zone-1/dns_records/rec-relay"));
        let put_body = put.body.as_ref().expect("PUT body");
        assert_eq!(put_body["proxied"], json!(false));
        assert_eq!(put_body["ttl"], json!(120));
        assert_eq!(put_body["content"], json!("203.0.113.9"));

        let post = writes
            .iter()
            .find(|call| call.method == "POST")
            .expect("create new record");
        assert!(post.path.ends_with("/zones/zone-1/dns_records"));
        let post_body = post.body.as_ref().expect("POST body");
        assert_eq!(post_body["proxied"], json!(false));
        assert_eq!(post_body["ttl"], json!(1));
        assert_eq!(post_body["name"], json!("*.tunnels.example.com"));

        let records = mock.records();
        assert_eq!(records.len(), 4);
        let relay = records
            .iter()
            .find(|record| record.id == "rec-relay")
            .expect("relay record");
        assert_eq!(relay.content, "203.0.113.9");
        assert_eq!(relay.ttl, 120);
        assert!(!relay.proxied);
        assert!(records
            .iter()
            .any(|record| record.name == "*.tunnels.example.com" && !record.proxied));
        let keep = records
            .iter()
            .find(|record| record.id == "rec-keep")
            .expect("unrelated TXT preserved");
        assert_eq!(keep.content, "\"keep-me\"");
        assert!(records.iter().any(|record| record.id == "rec-other"));

        // Listing pages through records and unquotes TXT content for comparison.
        let listed = process
            .dns_records_list(DnsRecordsListParams {
                zone: "zone-1".into(),
                name: None,
            })
            .await
            .expect("list");
        assert_eq!(listed.records.len(), 4);
        let txt = listed
            .records
            .iter()
            .find(|record| record.r#type == "TXT")
            .expect("TXT record");
        assert_eq!(txt.value, "keep-me");

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_only_removes_matching_type_and_name() {
    with_timeout(async {
        let mock = MockServer::start(MockState {
            zones: vec![("zone-1".into(), "example.com".into())],
            records: vec![
                MockRecord::new("rec-a", "zone-1", "A", "gone.example.com", "192.0.2.10"),
                MockRecord::new("rec-txt", "zone-1", "TXT", "gone.example.com", "keep"),
                MockRecord::new("rec-other", "zone-1", "A", "stay.example.com", "192.0.2.11"),
            ],
            ..MockState::default()
        })
        .await;
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let result = process
            .dns_records_delete(DnsRecordsDeleteParams {
                zone: "zone-1".into(),
                records: vec![DnsRecordRef::new("A", "gone.example.com")],
            })
            .await
            .expect("delete");
        assert_eq!(result.deleted, 1);

        let remaining = mock.records();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().any(|record| record.id == "rec-txt"));
        assert!(remaining.iter().any(|record| record.id == "rec-other"));
        assert!(!remaining.iter().any(|record| record.id == "rec-a"));

        let deletes: Vec<_> = mock
            .calls()
            .into_iter()
            .filter(|call| call.method == "DELETE")
            .collect();
        assert_eq!(deletes.len(), 1);
        assert!(deletes[0].path.ends_with("/dns_records/rec-a"));

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zone_names_are_resolved_to_ids() {
    with_timeout(async {
        let mock = MockServer::start(MockState {
            zones: vec![("zone-abc123".into(), "example.com".into())],
            ..MockState::default()
        })
        .await;
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: "example.com".into(),
                records: vec![DnsRecord::new("A", "host.example.com", "192.0.2.20")],
            })
            .await
            .expect("upsert by zone name");

        let zone_lookups: Vec<_> = mock
            .calls_to("GET", "/zones")
            .into_iter()
            .filter(|call| call.query.contains_key("name"))
            .collect();
        assert_eq!(zone_lookups.len(), 1);
        assert_eq!(zone_lookups[0].query["name"], "example.com");

        let writes: Vec<_> = mock
            .calls()
            .into_iter()
            .filter(|call| matches!(call.method.as_str(), "POST" | "PUT"))
            .collect();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].path.ends_with("/zones/zone-abc123/dns_records"));
        assert!(!writes[0].path.contains("example.com"));

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forbidden_becomes_not_authenticated() {
    with_timeout(async {
        let mock = MockServer::start(MockState::default()).await;
        mock.set_forced_error(403, "Forbidden");
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let (code, message) = expect_rpc(process.dns_zones().await);
        assert_eq!(code, NOT_AUTHENTICATED);
        assert!(
            message.contains("token invalid or lacks permission"),
            "unexpected message: {message}"
        );
        assert!(message.contains("Zone:Read + DNS:Edit"));

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cloudflare_api_errors_become_provider_errors() {
    with_timeout(async {
        let mock = MockServer::start(MockState::default()).await;
        mock.set_forced_error(400, "record is invalid for this zone");
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let (code, message) = expect_rpc(process.dns_zones().await);
        assert_eq!(code, PROVIDER_ERROR);
        assert_eq!(message, "record is invalid for this zone");

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_credentials_are_reported_as_not_authenticated() {
    with_timeout(async {
        let mock = MockServer::start(MockState::default()).await;
        let harness = Harness::new(&mock, None);
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let (code, message) = expect_rpc(process.dns_zones().await);
        assert_eq!(code, NOT_AUTHENTICATED);
        assert!(
            message.contains("railgate auth login cloudflare"),
            "unexpected message: {message}"
        );
        assert!(message.contains("CLOUDFLARE_API_TOKEN"));

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_prompts_verifies_and_saves_a_0600_credentials_file() {
    with_timeout(async {
        let mock = MockServer::start(MockState {
            zones: vec![("zone-1".into(), "example.com".into())],
            ..MockState::default()
        })
        .await;
        let harness = Harness::new(&mock, None);
        let ui = Arc::new(ScriptedUi::new().with_prompt(TEST_TOKEN));
        let ui_dyn: Arc<dyn PluginUi> = ui.clone();
        let (process, _) = connect(&harness, ui_dyn).await;

        let login = process.auth_login().await.expect("auth/login");
        let account = login.account.expect("account summary");
        assert!(account.contains("active"), "unexpected account: {account}");

        let prompt = ui
            .calls()
            .into_iter()
            .find_map(|call| match call {
                UiCall::Prompt(prompt) => Some(prompt),
                _ => None,
            })
            .expect("prompted for token");
        assert!(prompt.secret, "token prompt must be secret");
        assert!(prompt.message.contains("Zone:Read"));
        assert!(prompt.message.contains("DNS:Edit"));

        let path = harness.auth_path();
        let metadata = fs::metadata(&path).expect("credentials file saved");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("read credentials")).expect("json");
        assert_eq!(saved["api_token"], json!(TEST_TOKEN));

        // The saved token is used when the environment is empty.
        let whoami = process.auth_whoami().await.expect("auth/whoami");
        let account = whoami.account.expect("account summary");
        assert!(account.contains("active"));
        assert!(
            account.contains("1 zone(s) accessible"),
            "unexpected: {account}"
        );
        assert!(
            !mock.calls_to("GET", "/user/tokens/verify").is_empty(),
            "whoami verifies the token"
        );

        process.auth_logout().await.expect("auth/logout");
        assert!(!path.exists(), "logout deletes the credentials file");

        process.shutdown().await.expect("shutdown");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_token_is_reported_as_not_authenticated() {
    with_timeout(async {
        let mock = MockServer::start(MockState::default()).await;
        mock.set_valid_token(false);
        let harness = Harness::new(&mock, Some(TEST_TOKEN));
        let (process, _) = connect(&harness, Arc::new(ScriptedUi::new())).await;

        let (code, message) = expect_rpc(process.auth_whoami().await);
        assert_eq!(code, NOT_AUTHENTICATED);
        assert!(message.contains("Zone:Read + DNS:Edit"));

        process.shutdown().await.expect("shutdown");
    })
    .await;
}
