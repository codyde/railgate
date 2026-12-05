//! End-to-end tests: spawn the real `railgate-namecheap` binary, point it at a
//! local mock Namecheap XML endpoint, and drive it through `PluginProcess`.
//!
//! `PluginProcess::spawn` gives the child the test process's environment, so
//! tests serialize on `ENV_LOCK` and set/restore variables around each spawn.
//! No test ever talks to the real Namecheap API.

// The environment is process-global and `PluginProcess::spawn` inherits it, so
// these tests serialize on a std mutex. They are `current_thread`, and the
// guard is intentionally held for the whole test.
#![allow(clippy::await_holding_lock)]

use std::collections::VecDeque;
use std::convert::Infallible;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::HeaderValue;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use railgate_plugin::host::{PluginError, PluginProcess, PluginUi, ScriptedUi, UiCall};
use railgate_plugin::types::*;
use tokio::net::TcpListener;

static ENV_LOCK: Mutex<()> = Mutex::new(());
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn lock_env() -> MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

// ---------------------------------------------------------------------------
// Mock HTTP server
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Recorded {
    form: Vec<(String, String)>,
}

impl Recorded {
    fn field(&self, key: &str) -> Option<&str> {
        self.form
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.as_str())
    }

    fn count_prefix(&self, prefix: &str) -> usize {
        self.form
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .count()
    }

    fn command(&self) -> Option<&str> {
        self.field("Command")
    }
}

struct Reply {
    command: &'static str,
    body: String,
}

#[derive(Default)]
struct State {
    replies: VecDeque<Reply>,
    requests: Vec<Recorded>,
    ip_calls: usize,
    ip_text: Option<String>,
}

struct Mock {
    addr: std::net::SocketAddr,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));

        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&shared);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service =
                        service_fn(move |request| handle_request(request, Arc::clone(&state)));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .await;
                });
            }
        });

        Self { addr, state, task }
    }

    fn base(&self) -> String {
        format!("http://{}/xml.response", self.addr)
    }

    fn ip_echo(&self) -> String {
        format!("http://{}/ip", self.addr)
    }

    fn set_public_ip(&self, ip: &str) {
        self.state.lock().unwrap().ip_text = Some(ip.to_string());
    }

    fn expect(&self, command: &'static str, body: String) {
        self.state
            .lock()
            .unwrap()
            .replies
            .push_back(Reply { command, body });
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    fn ip_calls(&self) -> usize {
        self.state.lock().unwrap().ip_calls
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_request(
    request: Request<Incoming>,
    state: Arc<Mutex<State>>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = request.uri().path().to_string();
    let body = request
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&body).into_owned();

    if path.starts_with("/ip") {
        let ip = {
            let mut state = state.lock().unwrap();
            state.ip_calls += 1;
            state
                .ip_text
                .clone()
                .unwrap_or_else(|| "203.0.113.77".into())
        };
        return Ok(text_response(StatusCode::OK, "text/plain", ip));
    }

    let form = parse_form(&body);
    let command = form
        .iter()
        .find(|(key, _)| key == "Command")
        .map(|(_, value)| value.clone());

    let reply = {
        let mut state = state.lock().unwrap();
        state.requests.push(Recorded { form: form.clone() });
        state.replies.pop_front()
    };

    match reply {
        Some(reply) => {
            let matches = command
                .as_deref()
                .map(|command| command == reply.command)
                .unwrap_or(false);
            if !matches {
                return Ok(text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "text/plain",
                    format!("mock expected {} but got {:?}", reply.command, command),
                ));
            }
            Ok(text_response(StatusCode::OK, "text/xml", reply.body))
        }
        None => Ok(text_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            format!("mock has no reply queued for command {command:?}"),
        )),
    }
}

fn parse_form(body: &str) -> Vec<(String, String)> {
    body.split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((
                urlencoding::decode(key).ok()?.into_owned(),
                urlencoding::decode(value).ok()?.into_owned(),
            ))
        })
        .collect()
}

fn text_response(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<String>,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body.into())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    response
}

// ---------------------------------------------------------------------------
// XML fixtures
// ---------------------------------------------------------------------------

fn ok_xml(inner: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<ApiResponse Status="OK" xmlns="http://api.namecheap.com/xml.response">
  <Errors />
  <Warnings />
  <CommandResponse>{inner}</CommandResponse>
</ApiResponse>"#
    )
}

fn error_xml(number: &str, message: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<ApiResponse Status="ERROR" xmlns="http://api.namecheap.com/xml.response">
  <Errors><Error Number="{number}">{message}</Error></Errors>
  <CommandResponse />
</ApiResponse>"#
    )
}

fn get_list_xml(domains: &[&str], total: u64) -> String {
    let items: String = domains
        .iter()
        .map(|domain| {
            format!(
                r#"<Domain ID="{domain}" Name="{domain}" User="acme" IsExpired="false" IsOurDNS="true" />"#
            )
        })
        .collect();
    ok_xml(&format!(
        r#"<DomainGetListResult>{items}</DomainGetListResult>
<Paging><TotalItems>{total}</TotalItems><CurrentPage>1</CurrentPage><PageSize>100</PageSize></Paging>"#
    ))
}

fn host_xml(name: &str, record_type: &str, address: &str, ttl: u32) -> String {
    format!(
        r#"<host HostId="{name}" Name="{name}" Type="{record_type}" Address="{address}" MXPref="10" TTL="{ttl}" IsActive="true" />"#
    )
}

fn get_hosts_xml(
    zone: &str,
    email_type: Option<&str>,
    using_our_dns: bool,
    hosts: &[String],
) -> String {
    let email = email_type
        .map(|email_type| format!(r#" EmailType="{email_type}""#))
        .unwrap_or_default();
    ok_xml(&format!(
        r#"<DomainDNSGetHostsResult Domain="{zone}" IsUsingOurDNS="{}"{email}>{}</DomainDNSGetHostsResult>"#,
        if using_our_dns { "true" } else { "false" },
        hosts.join("\n")
    ))
}

fn set_hosts_ok(zone: &str) -> String {
    ok_xml(&format!(
        r#"<DomainDNSSetHostsResult Domain="{zone}" IsSuccess="true"><Warnings /></DomainDNSSetHostsResult>"#
    ))
}

// ---------------------------------------------------------------------------
// Environment / temp helpers
// ---------------------------------------------------------------------------

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn apply(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let mut saved = Vec::new();
        for (key, value) in pairs {
            saved.push((*key, std::env::var_os(key)));
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        // Honour TMPDIR (pointed at the worktree's .tmp by the test command);
        // fall back to the cargo target dir so we never write to /tmp.
        let base = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| {
                let target = std::env::var_os("CARGO_TARGET_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
                    });
                target.join("plugin-test-tmp")
            });
        let path = base.join(format!(
            "railgate-namecheap-{label}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn auth_env(base: &str) -> EnvGuard {
    EnvGuard::apply(&[
        ("NAMECHEAP_API_USER", Some("acme")),
        ("NAMECHEAP_API_KEY", Some("key-123")),
        ("NAMECHEAP_USERNAME", None),
        ("NAMECHEAP_CLIENT_IP", Some("203.0.113.10")),
        ("NAMECHEAP_SANDBOX", None),
        ("RAILGATE_NAMECHEAP_API_BASE", Some(base)),
        ("RAILGATE_NAMECHEAP_IP_ECHO", None),
    ])
}

async fn spawn_plugin(ui: Arc<dyn PluginUi>) -> PluginProcess {
    PluginProcess::spawn(Path::new(env!("CARGO_BIN_EXE_railgate-namecheap")), ui)
        .await
        .expect("spawn railgate-namecheap")
}

fn expect_rpc<T: std::fmt::Debug>(result: Result<T, PluginError>, code: i64) -> String {
    match result {
        Err(PluginError::Rpc {
            code: actual,
            message,
        }) => {
            assert_eq!(actual, code, "unexpected error code (message: {message})");
            message
        }
        other => panic!("expected JSON-RPC error {code}, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn initializes_as_namecheap_with_auth_and_dns() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = EnvGuard::apply(&[("RAILGATE_NAMECHEAP_API_BASE", Some(base.as_str()))]);

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let info = process.initialize().await.unwrap();
    assert_eq!(info.name, "namecheap");
    assert_eq!(info.display_name, "Namecheap");
    assert_eq!(info.capabilities, vec![Capability::Auth, Capability::Dns]);
    assert_eq!(info.uri_schemes, Vec::<String>::new());
    process.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// dns/zones
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn zones_follows_get_list_pagination() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.getList",
        get_list_xml(&["example.com"], 2),
    );
    mock.expect(
        "namecheap.domains.getList",
        get_list_xml(&["example.co.uk"], 2),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let zones = process.dns_zones().await.unwrap().zones;
    assert_eq!(
        zones,
        vec![
            DnsZone {
                id: "example.com".into(),
                name: "example.com".into()
            },
            DnsZone {
                id: "example.co.uk".into(),
                name: "example.co.uk".into()
            },
        ]
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].field("Page"), Some("1"));
    assert_eq!(requests[0].field("PageSize"), Some("100"));
    assert_eq!(requests[1].field("Page"), Some("2"));
    process.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// upsert / delete safety
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn upsert_updates_in_place_and_preserves_five_unrelated_records() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml(
            "example.com",
            Some("MX"),
            true,
            &[
                host_xml("@", "A", "198.51.100.1", 1800),
                host_xml("www", "CNAME", "example.com.", 1800),
                host_xml("@", "MX", "mail.example.com.", 1800),
                host_xml("@", "TXT", "v=spf1 -all", 1800),
                host_xml("ftp", "A", "198.51.100.2", 3600),
                host_xml("api", "A", "198.51.100.9", 1800),
            ],
        ),
    );
    mock.expect(
        "namecheap.domains.dns.setHosts",
        set_hosts_ok("example.com"),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let result = process
        .dns_records_upsert(DnsRecordsUpsertParams {
            zone: "example.com".into(),
            records: vec![DnsRecord::new("A", "api.example.com", "203.0.113.50").with_ttl(300)],
        })
        .await
        .unwrap();

    assert_eq!(
        result.records,
        vec![DnsRecord::new("A", "api.example.com", "203.0.113.50").with_ttl(300)]
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let set = &requests[1];
    assert_eq!(set.command(), Some("namecheap.domains.dns.setHosts"));
    assert_eq!(set.field("SLD"), Some("example"));
    assert_eq!(set.field("TLD"), Some("com"));
    assert_eq!(set.field("EmailType"), Some("MX"));
    assert_eq!(
        set.count_prefix("HostName"),
        6,
        "all six records must be written"
    );

    // The five unrelated records, byte for byte.
    assert_eq!(set.field("HostName1"), Some("@"));
    assert_eq!(set.field("RecordType1"), Some("A"));
    assert_eq!(set.field("Address1"), Some("198.51.100.1"));
    assert_eq!(set.field("TTL1"), Some("1800"));
    assert_eq!(set.field("HostName2"), Some("www"));
    assert_eq!(set.field("RecordType2"), Some("CNAME"));
    assert_eq!(set.field("Address2"), Some("example.com."));
    assert_eq!(set.field("HostName3"), Some("@"));
    assert_eq!(set.field("RecordType3"), Some("MX"));
    assert_eq!(set.field("Address3"), Some("mail.example.com."));
    assert_eq!(set.field("MXPref3"), Some("10"));
    assert_eq!(set.field("HostName4"), Some("@"));
    assert_eq!(set.field("RecordType4"), Some("TXT"));
    assert_eq!(set.field("Address4"), Some("v=spf1 -all"));
    assert_eq!(set.field("HostName5"), Some("ftp"));
    assert_eq!(set.field("Address5"), Some("198.51.100.2"));
    assert_eq!(set.field("TTL5"), Some("3600"));

    // The updated record keeps its position, with new value and TTL.
    assert_eq!(set.field("HostName6"), Some("api"));
    assert_eq!(set.field("RecordType6"), Some("A"));
    assert_eq!(set.field("Address6"), Some("203.0.113.50"));
    assert_eq!(set.field("TTL6"), Some("300"));
    assert!(set.field("HostName7").is_none());

    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn upsert_appends_wildcard_and_defaults_ttl_to_300() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml(
            "example.com",
            Some("MX"),
            true,
            &[
                host_xml("@", "A", "198.51.100.1", 1800),
                host_xml("www", "CNAME", "example.com.", 1800),
            ],
        ),
    );
    mock.expect(
        "namecheap.domains.dns.setHosts",
        set_hosts_ok("example.com"),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let result = process
        .dns_records_upsert(DnsRecordsUpsertParams {
            zone: "example.com".into(),
            records: vec![DnsRecord::new(
                "CNAME",
                "*.tunnels.example.com",
                "relay.example.com",
            )],
        })
        .await
        .unwrap();

    assert_eq!(
        result.records,
        vec![DnsRecord::new("CNAME", "*.tunnels.example.com", "relay.example.com").with_ttl(300)]
    );

    let requests = mock.requests();
    let set = &requests[1];
    assert_eq!(set.count_prefix("HostName"), 3);
    assert_eq!(set.field("HostName3"), Some("*.tunnels"));
    assert_eq!(set.field("RecordType3"), Some("CNAME"));
    assert_eq!(set.field("Address3"), Some("relay.example.com"));
    assert_eq!(set.field("TTL3"), Some("300"));
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn upsert_converts_names_for_multi_part_tld_zones() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml("example.co.uk", Some("MX"), true, &[]),
    );
    mock.expect(
        "namecheap.domains.dns.setHosts",
        set_hosts_ok("example.co.uk"),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    process
        .dns_records_upsert(DnsRecordsUpsertParams {
            zone: "example.co.uk".into(),
            records: vec![DnsRecord::new("A", "relay.example.co.uk", "203.0.113.10")],
        })
        .await
        .unwrap();

    let requests = mock.requests();
    let set = &requests[1];
    assert_eq!(set.field("SLD"), Some("example"));
    assert_eq!(set.field("TLD"), Some("co.uk"));
    assert_eq!(set.field("HostName1"), Some("relay"));
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn delete_preserves_other_records_and_matches_type_and_name() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml(
            "example.com",
            Some("MX"),
            true,
            &[
                host_xml("@", "A", "198.51.100.1", 1800),
                host_xml("www", "CNAME", "example.com.", 1800),
                host_xml("api", "A", "198.51.100.9", 1800),
                host_xml("api", "CNAME", "example.com.", 1800),
            ],
        ),
    );
    mock.expect(
        "namecheap.domains.dns.setHosts",
        set_hosts_ok("example.com"),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let deleted = process
        .dns_records_delete(DnsRecordsDeleteParams {
            zone: "example.com".into(),
            records: vec![DnsRecordRef::new("A", "api.example.com")],
        })
        .await
        .unwrap();
    assert_eq!(deleted.deleted, 1);

    let requests = mock.requests();
    let set = &requests[1];
    assert_eq!(set.count_prefix("HostName"), 3);
    assert_eq!(set.field("HostName1"), Some("@"));
    assert_eq!(set.field("HostName2"), Some("www"));
    assert_eq!(set.field("HostName3"), Some("api"));
    assert_eq!(set.field("RecordType3"), Some("CNAME"));
    assert_eq!(set.field("Address3"), Some("example.com."));
    assert_eq!(set.field("EmailType"), Some("MX"));
    process.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// refusal paths
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn refuses_to_write_when_get_hosts_fails() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        error_xml("2019166", "Domain not found"),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(
        process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: "example.com".into(),
                records: vec![DnsRecord::new("A", "relay.example.com", "203.0.113.10")],
            })
            .await,
        -32000,
    );
    assert!(message.contains("2019166"), "{message}");
    assert_eq!(
        mock.requests().len(),
        1,
        "no setHosts may follow a failed read"
    );
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn refuses_when_domain_does_not_use_namecheap_dns() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml("example.com", Some("MX"), false, &[]),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(
        process
            .dns_records_delete(DnsRecordsDeleteParams {
                zone: "example.com".into(),
                records: vec![DnsRecordRef::new("A", "api.example.com")],
            })
            .await,
        -32000,
    );
    assert!(
        message.contains("does not use Namecheap's DNS"),
        "{message}"
    );
    assert_eq!(mock.requests().len(), 1);
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn refuses_when_get_hosts_cannot_be_parsed_completely() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    // A host with no TTL: we cannot represent it faithfully, so writing is
    // forbidden even though the XML itself is valid.
    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml(
            "example.com",
            Some("MX"),
            true,
            &[
                r#"<host HostId="1" Name="api" Type="A" Address="198.51.100.9" IsActive="true" />"#
                    .to_string(),
            ],
        ),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(
        process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: "example.com".into(),
                records: vec![DnsRecord::new("A", "www.example.com", "203.0.113.10")],
            })
            .await,
        -32000,
    );
    assert!(message.contains("TTL"), "{message}");
    assert_eq!(mock.requests().len(), 1);
    process.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// error mapping / auth
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "current_thread")]
async fn maps_namecheap_auth_error_to_not_authenticated() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.getList",
        error_xml(
            "1011150",
            "Invalid request IP: 203.0.113.10 is not whitelisted",
        ),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(process.dns_zones().await, -32001);
    assert!(message.contains("1011150"), "{message}");
    assert!(message.contains("whitelist"), "{message}");
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn missing_credentials_is_not_authenticated() {
    let _lock = lock_env();
    let config = TempDir::new("missing-auth");
    let base = "http://127.0.0.1:9/xml.response";
    let _env = EnvGuard::apply(&[
        ("NAMECHEAP_API_USER", None),
        ("NAMECHEAP_API_KEY", None),
        ("NAMECHEAP_USERNAME", None),
        ("NAMECHEAP_CLIENT_IP", None),
        ("NAMECHEAP_SANDBOX", None),
        ("XDG_CONFIG_HOME", Some(config.path().to_str().unwrap())),
        ("RAILGATE_NAMECHEAP_API_BASE", Some(base)),
    ]);

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(process.dns_zones().await, -32001);
    assert!(
        message.contains("railgate auth login namecheap"),
        "{message}"
    );
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn login_saves_0600_file_after_validating_and_logout_removes_it() {
    let _lock = lock_env();
    let config = TempDir::new("login");
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = EnvGuard::apply(&[
        ("NAMECHEAP_API_USER", None),
        ("NAMECHEAP_API_KEY", None),
        ("NAMECHEAP_USERNAME", None),
        ("NAMECHEAP_CLIENT_IP", None),
        ("NAMECHEAP_SANDBOX", None),
        ("RAILGATE_NAMECHEAP_IP_ECHO", None),
        ("RAILGATE_NAMECHEAP_API_BASE", Some(base.as_str())),
        ("XDG_CONFIG_HOME", Some(config.path().to_str().unwrap())),
    ]);

    mock.expect(
        "namecheap.domains.getList",
        get_list_xml(&["example.com"], 1),
    );

    let ui = Arc::new(
        ScriptedUi::new()
            .with_prompt("acme")
            .with_prompt("super-secret-key")
            .with_prompt("203.0.113.10")
            .with_confirm(false),
    );
    let process = spawn_plugin(ui.clone()).await;

    let login = process.auth_login().await.unwrap();
    assert_eq!(login.account.as_deref(), Some("acme"));

    let auth_file = config.path().join("railgate").join("namecheap-auth.json");
    let raw = std::fs::read_to_string(&auth_file).expect("auth file written");
    let stored: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(stored["api_user"], "acme");
    assert_eq!(stored["api_key"], "super-secret-key");
    assert_eq!(stored["username"], "acme");
    assert_eq!(stored["client_ip"], "203.0.113.10");
    assert_eq!(stored["sandbox"], false);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credentials file must be mode 0600");
    }

    let prompt_secret = ui.calls().iter().any(|call| {
        matches!(
            call,
            UiCall::Prompt(params) if params.secret && params.message.contains("API key")
        )
    });
    assert!(prompt_secret, "the API key prompt must be secret");

    let whoami = process.auth_whoami().await.unwrap();
    assert_eq!(whoami.account.as_deref(), Some("acme"));

    process.auth_logout().await.unwrap();
    assert!(!auth_file.exists(), "logout must remove the auth file");

    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn login_can_detect_the_public_ip_via_the_mockable_echo_service() {
    let _lock = lock_env();
    let config = TempDir::new("login-detect");
    let mock = Mock::start().await;
    let base = mock.base();
    let echo = mock.ip_echo();
    mock.set_public_ip("203.0.113.77");
    let _env = EnvGuard::apply(&[
        ("NAMECHEAP_API_USER", None),
        ("NAMECHEAP_API_KEY", None),
        ("NAMECHEAP_USERNAME", None),
        ("NAMECHEAP_CLIENT_IP", None),
        ("NAMECHEAP_SANDBOX", None),
        ("RAILGATE_NAMECHEAP_IP_ECHO", Some(echo.as_str())),
        ("RAILGATE_NAMECHEAP_API_BASE", Some(base.as_str())),
        ("XDG_CONFIG_HOME", Some(config.path().to_str().unwrap())),
    ]);

    mock.expect(
        "namecheap.domains.getList",
        get_list_xml(&["example.com"], 1),
    );

    let ui = Arc::new(
        ScriptedUi::new()
            .with_prompt("acme")
            .with_prompt("super-secret-key")
            .with_prompt("")
            .with_confirm(true) // detect the IP
            .with_confirm(false), // production, not sandbox
    );
    let process = spawn_plugin(ui).await;

    process.auth_login().await.unwrap();
    assert_eq!(mock.ip_calls(), 1);

    let auth_file = config.path().join("railgate").join("namecheap-auth.json");
    let raw = std::fs::read_to_string(&auth_file).unwrap();
    let stored: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(stored["client_ip"], "203.0.113.77");
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn login_does_not_save_when_validation_fails() {
    let _lock = lock_env();
    let config = TempDir::new("login-bad");
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = EnvGuard::apply(&[
        ("NAMECHEAP_API_USER", None),
        ("NAMECHEAP_API_KEY", None),
        ("NAMECHEAP_USERNAME", None),
        ("NAMECHEAP_CLIENT_IP", None),
        ("NAMECHEAP_SANDBOX", None),
        ("RAILGATE_NAMECHEAP_IP_ECHO", None),
        ("RAILGATE_NAMECHEAP_API_BASE", Some(base.as_str())),
        ("XDG_CONFIG_HOME", Some(config.path().to_str().unwrap())),
    ]);

    mock.expect(
        "namecheap.domains.getList",
        error_xml(
            "1011102",
            "API Key is invalid or API access has not been enabled",
        ),
    );

    let ui = Arc::new(
        ScriptedUi::new()
            .with_prompt("acme")
            .with_prompt("bad-key")
            .with_prompt("203.0.113.10")
            .with_confirm(false),
    );
    let process = spawn_plugin(ui).await;

    let message = expect_rpc(process.auth_login().await, -32001);
    assert!(message.contains("1011102"), "{message}");
    let auth_file = config.path().join("railgate").join("namecheap-auth.json");
    assert!(
        !auth_file.exists(),
        "failed login must not save credentials"
    );
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn records_list_filters_by_fqdn_and_returns_ttl() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    mock.expect(
        "namecheap.domains.dns.getHosts",
        get_hosts_xml(
            "example.com",
            Some("MX"),
            true,
            &[
                host_xml("@", "A", "198.51.100.1", 1800),
                host_xml("api", "A", "198.51.100.9", 300),
            ],
        ),
    );

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let records = process
        .dns_records_list(DnsRecordsListParams {
            zone: "example.com".into(),
            name: Some("api.example.com".into()),
        })
        .await
        .unwrap()
        .records;
    assert_eq!(
        records,
        vec![DnsRecord::new("A", "api.example.com", "198.51.100.9").with_ttl(300)]
    );
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_records_outside_the_zone_before_calling_the_api() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(
        process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: "example.com".into(),
                records: vec![DnsRecord::new("A", "elsewhere.net", "203.0.113.10")],
            })
            .await,
        -32602,
    );
    assert!(message.contains("not inside zone"), "{message}");
    assert!(mock.requests().is_empty());
    process.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_mx_upserts_that_would_lose_the_priority() {
    let _lock = lock_env();
    let mock = Mock::start().await;
    let base = mock.base();
    let _env = auth_env(&base);

    let process = spawn_plugin(Arc::new(ScriptedUi::new())).await;
    let message = expect_rpc(
        process
            .dns_records_upsert(DnsRecordsUpsertParams {
                zone: "example.com".into(),
                records: vec![DnsRecord::new("MX", "example.com", "mail.example.com")],
            })
            .await,
        -32602,
    );
    assert!(message.contains("MX"), "{message}");
    assert!(mock.requests().is_empty());
    process.shutdown().await.unwrap();
}
