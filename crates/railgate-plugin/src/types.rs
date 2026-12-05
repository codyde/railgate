//! Wire types for the railgate plugin protocol (v1).
//!
//! The protocol is JSON-RPC 2.0, one JSON object per line, over the plugin's
//! stdin/stdout. These types are shared by the host (the `railgate` CLI) and by
//! plugins written against the [`crate::sdk`].
//!
//! See `docs/v2/DESIGN.md`, "Plugin protocol (v1)".

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Version of the plugin protocol spoken by this crate.
pub const PROTOCOL_VERSION: u32 = 1;

/// JSON-RPC error code: the peer does not implement the requested method.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC error code: the plugin is not authenticated with its provider.
pub const NOT_AUTHENTICATED: i64 = -32001;
/// JSON-RPC error code: the plugin does not support the requested capability.
pub const UNSUPPORTED: i64 = -32002;
/// JSON-RPC error code: the provider (cloud API, DNS API, ...) failed.
/// The error `message` is user-facing.
pub const PROVIDER_ERROR: i64 = -32000;
/// JSON-RPC parse error.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC invalid request.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC invalid params.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC internal error.
pub const INTERNAL_ERROR: i64 = -32603;

/// Method names, so host and plugins cannot drift.
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const AUTH_LOGIN: &str = "auth/login";
    pub const AUTH_LOGOUT: &str = "auth/logout";
    pub const AUTH_WHOAMI: &str = "auth/whoami";
    pub const DEPLOY_APPLY: &str = "deploy/apply";
    pub const DEPLOY_STATUS: &str = "deploy/status";
    pub const DEPLOY_UPGRADE: &str = "deploy/upgrade";
    pub const DEPLOY_DESTROY: &str = "deploy/destroy";
    pub const DOMAINS_ADD: &str = "domains/add";
    pub const DOMAINS_STATUS: &str = "domains/status";
    pub const DOMAINS_REMOVE: &str = "domains/remove";
    pub const TCP_ALLOCATE: &str = "tcp/allocate";
    pub const TCP_RELEASE: &str = "tcp/release";
    pub const TARGETS_LIST: &str = "targets/list";
    pub const TARGETS_RESOLVE: &str = "targets/resolve";
    pub const DNS_ZONES: &str = "dns/zones";
    pub const DNS_RECORDS_LIST: &str = "dns/records/list";
    pub const DNS_RECORDS_UPSERT: &str = "dns/records/upsert";
    pub const DNS_RECORDS_DELETE: &str = "dns/records/delete";
    pub const SHUTDOWN: &str = "shutdown";

    pub const UI_PROMPT: &str = "ui/prompt";
    pub const UI_CONFIRM: &str = "ui/confirm";
    pub const UI_SELECT: &str = "ui/select";
    pub const UI_OPEN_URL: &str = "ui/open_url";
    pub const UI_LOG: &str = "ui/log";
    pub const UI_PROGRESS: &str = "ui/progress";
    pub const UI_PROGRESS_DONE: &str = "ui/progress_done";
}

/// A capability a plugin declares during `initialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Auth,
    Deploy,
    Domains,
    TcpEndpoints,
    Targets,
    Dns,
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 envelope
// ---------------------------------------------------------------------------

/// A JSON-RPC request id. JSON-RPC allows numbers and strings; the protocol
/// only relies on the peer echoing it back verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Number(i64),
    String(String),
    /// Only used in responses to requests whose id could not be determined.
    Null,
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Id::Number(n) => write!(f, "{n}"),
            Id::String(s) => write!(f, "{s:?}"),
            Id::Null => f.write_str("null"),
        }
    }
}

impl From<i64> for Id {
    fn from(value: i64) -> Self {
        Id::Number(value)
    }
}

impl From<u64> for Id {
    fn from(value: u64) -> Self {
        Id::Number(value as i64)
    }
}

impl From<String> for Id {
    fn from(value: String) -> Self {
        Id::String(value)
    }
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("method not found: {method}"))
    }

    pub fn not_authenticated(message: impl Into<String>) -> Self {
        Self::new(NOT_AUTHENTICATED, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(UNSUPPORTED, message)
    }

    pub fn provider(message: impl Into<String>) -> Self {
        Self::new(PROVIDER_ERROR, message)
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RpcError {}

/// A request from one peer to the other.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub id: Id,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Request {
    pub fn new(id: impl Into<Id>, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// A request without an id; no response is expected.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Notification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            method: method.into(),
            params,
        }
    }
}

/// A response to a [`Request`]. Exactly one of `result`/`error` is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(default = "jsonrpc_version")]
    pub jsonrpc: String,
    pub id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn success(id: Id, result: Value) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Id, error: RpcError) -> Self {
        Self {
            jsonrpc: jsonrpc_version(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

fn jsonrpc_version() -> String {
    "2.0".to_owned()
}

// ---------------------------------------------------------------------------
// initialize
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol: u32,
    pub host_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub name: String,
    pub version: String,
    pub display_name: String,
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub uri_schemes: Vec<String>,
}

impl InitializeResult {
    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

// ---------------------------------------------------------------------------
// auth/*
// ---------------------------------------------------------------------------

/// Params for `auth/login`, `auth/logout`, `auth/whoami` and `shutdown`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

// ---------------------------------------------------------------------------
// deploy/*
// ---------------------------------------------------------------------------

/// Opaque plugin-owned handle persisted by the core config. Never interpreted
/// by the host beyond persisting it.
pub type ProviderRef = Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployApplyParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayInfo {
    pub url: String,
    pub base_domain: String,
    pub protocol: String,
    #[serde(default)]
    pub wildcard_tls: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployApplyResult {
    pub relay: RelayInfo,
    pub provider_ref: ProviderRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployStatusParams {
    pub provider_ref: ProviderRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeployState {
    Running,
    Deploying,
    Failed,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployStatusResult {
    pub state: DeployState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Params for `deploy/upgrade`. `version` and `image` are additive fields from
/// the upgrade flow; older plugins ignore them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeployUpgradeParams {
    pub provider_ref: ProviderRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// Params for `deploy/status`, `deploy/destroy`,
/// `domains/status`, `domains/remove` and `targets/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRefParams {
    pub provider_ref: ProviderRef,
}

// ---------------------------------------------------------------------------
// domains/*
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainAddParams {
    pub provider_ref: ProviderRef,
    pub domain: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainAddResult {
    pub domain: String,
    pub records: Vec<DnsRecord>,
    /// Provider-specific domain state, e.g. `"pending"`/`"active"`/`"failed"`.
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainStatusResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Provider-specific domain state, e.g. `"pending"`/`"active"`/`"failed"`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<DnsRecord>>,
}

// ---------------------------------------------------------------------------
// tcp/*
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TcpAllocateParams {
    pub provider_ref: ProviderRef,
    pub internal_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpAllocateResult {
    pub public_addr: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TcpReleaseParams {
    pub provider_ref: ProviderRef,
    pub public_addr: String,
}

// ---------------------------------------------------------------------------
// targets/*
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub uri: String,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetsListResult {
    pub targets: Vec<Target>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetsResolveParams {
    pub provider_ref: ProviderRef,
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetsResolveResult {
    /// `host:port` dialable from the relay.
    pub address: String,
}

// ---------------------------------------------------------------------------
// dns/*
// ---------------------------------------------------------------------------

/// A DNS record. `name` is fully qualified (e.g. `*.tunnels.example.com`).
///
/// `ttl` is optional and provider-default when absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecord {
    #[serde(rename = "type")]
    pub r#type: String,
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<u32>,
}

impl DnsRecord {
    pub fn new(
        record_type: impl Into<String>,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self {
            r#type: record_type.into(),
            name: name.into(),
            value: value.into(),
            ttl: None,
        }
    }

    pub fn with_ttl(mut self, ttl: u32) -> Self {
        self.ttl = Some(ttl);
        self
    }
}

/// Identifies a record by type + name, for deletes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordRef {
    #[serde(rename = "type")]
    pub r#type: String,
    pub name: String,
}

impl DnsRecordRef {
    pub fn new(record_type: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            r#type: record_type.into(),
            name: name.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsZone {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsZonesResult {
    pub zones: Vec<DnsZone>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordsListParams {
    pub zone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordsListResult {
    pub records: Vec<DnsRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordsUpsertParams {
    pub zone: String,
    pub records: Vec<DnsRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordsUpsertResult {
    pub records: Vec<DnsRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordsDeleteParams {
    pub zone: String,
    pub records: Vec<DnsRecordRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsRecordsDeleteResult {
    pub deleted: u64,
}

// ---------------------------------------------------------------------------
// ui/* (plugin -> host)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPromptParams {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default)]
    pub secret: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPromptResult {
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfirmParams {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfirmResult {
    pub value: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSelectOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSelectParams {
    pub message: String,
    pub options: Vec<UiSelectOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSelectResult {
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiOpenUrlParams {
    pub url: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    #[default]
    Info,
    Warn,
    Error,
    Success,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiLogParams {
    #[serde(default)]
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiProgressParams {
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiProgressDoneParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub ok: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capabilities_serialize_as_protocol_strings() {
        let caps = vec![
            Capability::Auth,
            Capability::Deploy,
            Capability::Domains,
            Capability::TcpEndpoints,
            Capability::Targets,
            Capability::Dns,
        ];
        assert_eq!(
            serde_json::to_value(caps).unwrap(),
            json!([
                "auth",
                "deploy",
                "domains",
                "tcp_endpoints",
                "targets",
                "dns"
            ])
        );
        assert_eq!(
            serde_json::from_value::<Capability>(json!("tcp_endpoints")).unwrap(),
            Capability::TcpEndpoints
        );
    }

    #[test]
    fn dns_record_uses_type_key_and_optional_ttl() {
        let rec = DnsRecord::new("CNAME", "*.tunnels.example.com", "relay.example.com");
        let value = serde_json::to_value(&rec).unwrap();
        assert_eq!(
            value,
            json!({"type": "CNAME", "name": "*.tunnels.example.com", "value": "relay.example.com"})
        );
        let parsed: DnsRecord = serde_json::from_value(
            json!({"type": "A", "name": "a.example.com", "value": "1.2.3.4", "ttl": 120}),
        )
        .unwrap();
        assert_eq!(parsed.ttl, Some(120));
        assert_eq!(parsed.r#type, "A");
    }

    #[test]
    fn envelopes_serialize_per_jsonrpc() {
        let req = Request::new(7i64, methods::AUTH_WHOAMI, json!({}));
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            json!({"jsonrpc": "2.0", "id": 7, "method": "auth/whoami", "params": {}})
        );

        let ok = Response::success(Id::Number(7), json!({}));
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"jsonrpc": "2.0", "id": 7, "result": {}})
        );

        let err = Response::error(Id::String("abc".into()), RpcError::provider("nope"));
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            json!({"jsonrpc": "2.0", "id": "abc", "error": {"code": -32000, "message": "nope"}})
        );

        let notification = Notification::new(methods::UI_LOG, json!({"message": "hi"}));
        assert_eq!(notification.jsonrpc, "2.0");
        assert_eq!(
            serde_json::to_value(&notification).unwrap()["params"]["message"],
            "hi"
        );
    }

    #[test]
    fn deploy_state_is_lowercase() {
        assert_eq!(
            serde_json::to_value(DeployState::Deploying).unwrap(),
            json!("deploying")
        );
        assert_eq!(
            serde_json::to_value(LogLevel::Success).unwrap(),
            json!("success")
        );
    }

    #[test]
    fn initialize_result_reads_without_uri_schemes() {
        let result: InitializeResult = serde_json::from_value(json!({
            "name": "cloudflare",
            "version": "0.1.0",
            "display_name": "Cloudflare",
            "capabilities": ["dns"]
        }))
        .unwrap();
        assert!(result.uri_schemes.is_empty());
        assert!(result.supports(Capability::Dns));
        assert!(!result.supports(Capability::Deploy));
    }
}
