//! The plugin implementation: protocol dispatch, `auth/*` and `dns/*`.

use async_trait::async_trait;
use railgate_plugin::sdk::{HostHandle, Plugin};
use railgate_plugin::types::*;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::api::{Client, Host, DEFAULT_TTL, MAX_TTL, MIN_TTL};
use crate::auth;
use crate::convert;

pub struct NamecheapPlugin {
    client: Client,
}

impl NamecheapPlugin {
    pub fn new() -> Self {
        Self {
            client: Client::new(),
        }
    }

    async fn login(&self, host: &HostHandle) -> Result<Value, RpcError> {
        let existing = auth::load_credentials().ok();

        host.log(
            LogLevel::Info,
            "Before using the Namecheap API: enable API access and whitelist this machine's \
             public IPv4 in Namecheap Profile → Tools → Namecheap API Access.",
        );

        let api_user = prompt(
            host,
            "Namecheap API user (usually your account name)",
            None,
            existing
                .as_ref()
                .map(|credentials| credentials.api_user.clone()),
            false,
        )
        .await?;
        let api_key = prompt(host, "Namecheap API key", None, None, true).await?;

        let client_ip = prompt(
            host,
            "Whitelisted public IPv4 address (ClientIp)",
            Some("203.0.113.10"),
            existing
                .as_ref()
                .map(|credentials| credentials.client_ip.clone()),
            false,
        )
        .await?;

        let client_ip = if client_ip.trim().is_empty() {
            let detect = host
                .confirm(UiConfirmParams {
                    message: "Detect this machine's public IPv4 automatically via an echo service?"
                        .into(),
                    default: Some(true),
                })
                .await?
                .value;
            if detect {
                host.progress("Detecting public IPv4…");
                let detected = auth::detect_public_ip().await?;
                host.progress_done(true, Some(format!("Using {detected}")));
                detected
            } else {
                let entered = prompt(
                    host,
                    "Public IPv4 address to whitelist with Namecheap",
                    Some("203.0.113.10"),
                    None,
                    false,
                )
                .await?;
                auth::validate_client_ip(&entered)?
            }
        } else {
            auth::validate_client_ip(&client_ip)?
        };

        let sandbox = match auth::env_flag("NAMECHEAP_SANDBOX") {
            Some(value) => value,
            None => {
                host.confirm(UiConfirmParams {
                    message: "Use the Namecheap sandbox (api.sandbox.namecheap.com) instead of \
                              production?"
                        .into(),
                    default: Some(false),
                })
                .await?
                .value
            }
        };

        let username = auth::non_empty("NAMECHEAP_USERNAME")
            .or_else(|| existing.map(|credentials| credentials.username))
            .unwrap_or_else(|| api_user.clone());

        let credentials = auth::Credentials {
            api_user,
            api_key,
            username: username.clone(),
            client_ip,
            sandbox,
        };

        // Validate before writing: a typo should not replace working creds.
        self.client.validate(&credentials).await?;
        let path = auth::save_credentials(&credentials)?;
        host.log(
            LogLevel::Success,
            format!("Saved Namecheap credentials to {}", path.display()),
        );

        to_value(AuthResult {
            account: Some(username),
        })
    }

    async fn zones(&self) -> Result<Value, RpcError> {
        let credentials = auth::load_credentials()?;
        let domains = self.client.list_domains(&credentials).await?;
        let zones: Vec<DnsZone> = domains
            .names
            .into_iter()
            .map(|domain| DnsZone {
                id: domain.clone(),
                name: domain,
            })
            .collect();
        to_value(DnsZonesResult { zones })
    }

    async fn records_list(&self, params: Value) -> Result<Value, RpcError> {
        let params: DnsRecordsListParams = from_params(params)?;
        let credentials = auth::load_credentials()?;
        let zone = self.client.get_hosts(&credentials, &params.zone).await?;

        let filter = match params.name.as_deref() {
            Some(name) => Some(
                convert::fqdn_to_hostname(name, &zone.domain).map_err(RpcError::invalid_params)?,
            ),
            None => None,
        };

        let records: Vec<DnsRecord> = zone
            .hosts
            .into_iter()
            .filter(|host| {
                filter
                    .as_deref()
                    .map(|filter| host.hostname.eq_ignore_ascii_case(filter))
                    .unwrap_or(true)
            })
            .map(|host| DnsRecord {
                r#type: host.record_type,
                name: convert::hostname_to_fqdn(&host.hostname, &zone.domain),
                value: host.address,
                ttl: Some(host.ttl),
            })
            .collect();

        to_value(DnsRecordsListResult { records })
    }

    async fn records_upsert(&self, params: Value) -> Result<Value, RpcError> {
        let params: DnsRecordsUpsertParams = from_params(params)?;
        if params.records.is_empty() {
            return to_value(DnsRecordsUpsertResult { records: vec![] });
        }

        // Validate every input before touching the API.
        let mut changes = Vec::with_capacity(params.records.len());
        for record in &params.records {
            changes.push(validated_host(&params.zone, record)?);
        }

        let credentials = auth::load_credentials()?;
        let mut zone = self.client.get_hosts(&credentials, &params.zone).await?;
        let mut updated: Vec<DnsRecord> = Vec::with_capacity(changes.len());

        for change in changes {
            let existing = zone.hosts.iter().position(|host| {
                host.record_type.eq_ignore_ascii_case(&change.record_type)
                    && host.hostname.eq_ignore_ascii_case(&change.hostname)
            });

            let final_host = match existing {
                Some(index) => {
                    zone.hosts[index].address = change.address;
                    zone.hosts[index].ttl = change.ttl;
                    zone.hosts[index].clone()
                }
                None => {
                    zone.hosts.push(change.clone());
                    change
                }
            };

            updated.push(DnsRecord {
                r#type: final_host.record_type,
                name: convert::hostname_to_fqdn(&final_host.hostname, &zone.domain),
                value: final_host.address,
                ttl: Some(final_host.ttl),
            });
        }

        self.client
            .set_hosts(
                &credentials,
                &zone.domain,
                zone.email_type.as_deref(),
                &zone.hosts,
            )
            .await?;

        to_value(DnsRecordsUpsertResult { records: updated })
    }

    async fn records_delete(&self, params: Value) -> Result<Value, RpcError> {
        let params: DnsRecordsDeleteParams = from_params(params)?;
        if params.records.is_empty() {
            return to_value(DnsRecordsDeleteResult { deleted: 0 });
        }

        let mut targets: Vec<(String, String)> = Vec::with_capacity(params.records.len());
        for record in &params.records {
            let record_type = validate_writable_type(&record.r#type, "delete")?;
            let hostname = convert::fqdn_to_hostname(&record.name, &params.zone)
                .map_err(RpcError::invalid_params)?;
            targets.push((record_type, hostname));
        }

        let credentials = auth::load_credentials()?;
        let mut zone = self.client.get_hosts(&credentials, &params.zone).await?;
        let before = zone.hosts.len();
        zone.hosts.retain(|host| {
            !targets.iter().any(|(record_type, hostname)| {
                host.record_type.eq_ignore_ascii_case(record_type)
                    && host.hostname.eq_ignore_ascii_case(hostname)
            })
        });
        let deleted = (before - zone.hosts.len()) as u64;

        if deleted > 0 {
            self.client
                .set_hosts(
                    &credentials,
                    &zone.domain,
                    zone.email_type.as_deref(),
                    &zone.hosts,
                )
                .await?;
        }

        to_value(DnsRecordsDeleteResult { deleted })
    }
}

#[async_trait]
impl Plugin for NamecheapPlugin {
    fn info(&self) -> InitializeResult {
        InitializeResult {
            name: "namecheap".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            display_name: "Namecheap".into(),
            capabilities: vec![Capability::Auth, Capability::Dns],
            uri_schemes: vec![],
        }
    }

    fn handles(&self, method: &str) -> bool {
        matches!(
            method,
            methods::AUTH_LOGIN
                | methods::AUTH_LOGOUT
                | methods::AUTH_WHOAMI
                | methods::DNS_ZONES
                | methods::DNS_RECORDS_LIST
                | methods::DNS_RECORDS_UPSERT
                | methods::DNS_RECORDS_DELETE
        )
    }

    async fn handle(
        &self,
        method: &str,
        params: Value,
        host: &HostHandle,
    ) -> Result<Value, RpcError> {
        match method {
            methods::AUTH_LOGIN => self.login(host).await,
            methods::AUTH_LOGOUT => {
                auth::logout()?;
                to_value(AuthResult { account: None })
            }
            methods::AUTH_WHOAMI => {
                let credentials = auth::load_credentials()?;
                to_value(AuthResult {
                    account: Some(credentials.username),
                })
            }
            methods::DNS_ZONES => self.zones().await,
            methods::DNS_RECORDS_LIST => self.records_list(params).await,
            methods::DNS_RECORDS_UPSERT => self.records_upsert(params).await,
            methods::DNS_RECORDS_DELETE => self.records_delete(params).await,
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

impl Default for NamecheapPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|err| RpcError::new(INTERNAL_ERROR, format!("could not encode result: {err}")))
}

fn from_params<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid params: {err}")))
}

async fn prompt(
    host: &HostHandle,
    message: &str,
    placeholder: Option<&str>,
    default: Option<String>,
    secret: bool,
) -> Result<String, RpcError> {
    Ok(host
        .prompt(UiPromptParams {
            message: message.to_string(),
            placeholder: placeholder.map(str::to_string),
            default,
            secret,
        })
        .await?
        .value)
}

/// The protocol's record types are limited to A/AAAA/CNAME/TXT. Other
/// Namecheap types (MX/MXE need a priority the protocol does not carry, NS
/// would change delegation) are refused instead of guessed.
fn validate_writable_type(record_type: &str, operation: &str) -> Result<String, RpcError> {
    let normalized = convert::normalize_type(record_type);
    if matches!(normalized.as_str(), "A" | "AAAA" | "CNAME" | "TXT") {
        Ok(normalized)
    } else {
        Err(RpcError::invalid_params(format!(
            "cannot {operation} Namecheap record type {record_type:?}: this plugin supports A, \
             AAAA, CNAME and TXT (MX/MXE need a priority railgate's record type does not carry)."
        )))
    }
}

fn validated_host(zone: &str, record: &DnsRecord) -> Result<Host, RpcError> {
    let record_type = validate_writable_type(&record.r#type, "upsert")?;
    if record.value.trim().is_empty() {
        return Err(RpcError::invalid_params(format!(
            "{} record {} has an empty value",
            record.r#type, record.name
        )));
    }

    let ttl = record.ttl.unwrap_or(DEFAULT_TTL);
    if !(MIN_TTL..=MAX_TTL).contains(&ttl) {
        return Err(RpcError::invalid_params(format!(
            "TTL {ttl} is outside Namecheap's supported range {MIN_TTL}-{MAX_TTL} seconds"
        )));
    }

    let hostname =
        convert::fqdn_to_hostname(&record.name, zone).map_err(RpcError::invalid_params)?;

    Ok(Host {
        hostname,
        record_type,
        // TXT values are sent unquoted; Namecheap adds quoting where needed.
        address: record.value.clone(),
        mx_pref: None,
        ttl,
    })
}
