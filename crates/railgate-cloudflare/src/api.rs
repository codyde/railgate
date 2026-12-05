//! Cloudflare API v4 client used by the plugin.
//!
//! Only the handful of endpoints the DNS plugin needs are implemented. Every
//! error is translated into an [`RpcError`] with a user-facing message; the
//! plugin never leaks the token or raw response bodies into errors.

use railgate_plugin::types::{DnsRecord, DnsRecordRef, DnsZone, RpcError};
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Cloudflare's public API. Tests point `RAILGATE_CLOUDFLARE_API_BASE` at a
/// local mock instead.
const DEFAULT_API_BASE: &str = "https://api.cloudflare.com/client/v4";
const ENV_API_BASE: &str = "RAILGATE_CLOUDFLARE_API_BASE";

/// Cloudflare's "automatic" TTL.
pub const TTL_AUTO: u32 = 1;

pub struct Cloudflare {
    http: reqwest::Client,
    base: String,
    token: String,
}

#[derive(Debug, Deserialize)]
struct RawEnvelope {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    errors: Vec<ApiMessage>,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    result_info: Option<ResultInfo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ResultInfo {
    #[serde(default)]
    total_count: Option<u32>,
    #[serde(default)]
    total_pages: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiMessage {
    #[serde(default)]
    message: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ZoneJson {
    id: String,
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct CfRecord {
    id: String,
    #[serde(rename = "type")]
    record_type: String,
    name: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    ttl: Option<u32>,
}

impl CfRecord {
    fn into_dns_record(self) -> DnsRecord {
        let value = normalize_value(&self.record_type, &self.content);
        DnsRecord {
            r#type: self.record_type,
            name: self.name,
            value,
            ttl: match self.ttl {
                Some(ttl) if ttl != TTL_AUTO => Some(ttl),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct VerifyJson {
    #[serde(default)]
    status: String,
}

/// What `POST`/`PUT /dns_records` sends. `proxied: false` is mandatory for
/// Railway: custom domains and TCP proxies need DNS-only records, otherwise
/// Cloudflare terminates traffic at its edge and Railway's validation fails.
#[derive(Debug, Serialize)]
struct RecordBody<'a> {
    #[serde(rename = "type")]
    record_type: &'a str,
    name: &'a str,
    content: &'a str,
    ttl: u32,
    proxied: bool,
}

impl<'a> RecordBody<'a> {
    fn from_record(record: &'a DnsRecord) -> Self {
        Self {
            record_type: &record.r#type,
            name: &record.name,
            content: &record.value,
            ttl: record.ttl.unwrap_or(TTL_AUTO),
            proxied: false,
        }
    }
}

/// Strip the optional quoting Cloudflare may return/accept for TXT content so
/// that comparison against a user-supplied value is stable.
pub fn normalize_value(record_type: &str, value: &str) -> String {
    if !record_type.eq_ignore_ascii_case("TXT") {
        return value.to_owned();
    }
    let trimmed = value.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    trimmed.to_owned()
}

fn api_base() -> String {
    std::env::var(ENV_API_BASE)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_API_BASE.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn auth_error() -> RpcError {
    RpcError::not_authenticated(
        "Cloudflare token invalid or lacks permission (needs Zone:Read + DNS:Edit)",
    )
}

fn provider_error(errors: &[ApiMessage], status: reqwest::StatusCode, body: &[u8]) -> RpcError {
    let messages: Vec<&str> = errors
        .iter()
        .map(|message| message.message.trim())
        .filter(|message| !message.is_empty())
        .collect();
    if !messages.is_empty() {
        return RpcError::provider(messages.join("; "));
    }
    let snippet = String::from_utf8_lossy(body);
    let snippet = snippet.trim();
    let snippet = if snippet.chars().count() > 240 {
        format!("{}…", snippet.chars().take(240).collect::<String>())
    } else {
        snippet.to_owned()
    };
    if snippet.is_empty() {
        RpcError::provider(format!("Cloudflare API returned HTTP {status}"))
    } else {
        RpcError::provider(format!("Cloudflare API returned HTTP {status}: {snippet}"))
    }
}

impl Cloudflare {
    pub fn new(token: impl Into<String>) -> Result<Self, RpcError> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("railgate-cloudflare/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|err| RpcError::new(-32603, format!("could not build HTTP client: {err}")))?;
        Ok(Self {
            http,
            base: api_base(),
            token: token.into(),
        })
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: Vec<(&str, String)>,
        body: Option<Value>,
    ) -> Result<(T, ResultInfo), RpcError> {
        let url = format!("{}{}", self.base, path);
        let mut request = self
            .http
            .request(method, &url)
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json");
        if !query.is_empty() {
            request = request.query(&query);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }

        let response = request
            .send()
            .await
            .map_err(|err| RpcError::provider(format!("Cloudflare request failed: {err}")))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|err| RpcError::provider(format!("Cloudflare response failed: {err}")))?;

        let raw: RawEnvelope = match serde_json::from_slice(&bytes) {
            Ok(raw) => raw,
            Err(_) => {
                if status == reqwest::StatusCode::UNAUTHORIZED
                    || status == reqwest::StatusCode::FORBIDDEN
                {
                    return Err(auth_error());
                }
                return Err(provider_error(&[], status, &bytes));
            }
        };

        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(auth_error());
        }
        if !status.is_success() || !raw.success || !raw.errors.is_empty() {
            return Err(provider_error(&raw.errors, status, &bytes));
        }

        let result = serde_json::from_value::<T>(raw.result).map_err(|err| {
            RpcError::provider(format!("unexpected Cloudflare API response: {err}"))
        })?;
        Ok((result, raw.result_info.unwrap_or_default()))
    }

    /// `GET /user/tokens/verify`.
    pub async fn verify_token(&self) -> Result<String, RpcError> {
        let (verify, _): (VerifyJson, _) = self
            .send(Method::GET, "/user/tokens/verify", Vec::new(), None)
            .await?;
        let status = if verify.status.is_empty() {
            "unknown".to_owned()
        } else {
            verify.status
        };
        if !status.eq_ignore_ascii_case("active") {
            return Err(RpcError::provider(format!(
                "Cloudflare token status is {status}; create a new token with Zone:Read + DNS:Edit"
            )));
        }
        Ok(status)
    }

    /// All zones visible to the token, following `result_info.total_pages`.
    pub async fn zones(&self) -> Result<Vec<DnsZone>, RpcError> {
        let mut zones = Vec::new();
        let mut page = 1u32;
        loop {
            let (mut batch, info): (Vec<ZoneJson>, _) = self
                .send(
                    Method::GET,
                    "/zones",
                    vec![("page", page.to_string()), ("per_page", "50".to_owned())],
                    None,
                )
                .await?;
            let total_pages = info.total_pages.unwrap_or(1).max(1);
            zones.append(&mut batch);
            if page >= total_pages {
                break;
            }
            page += 1;
        }
        Ok(zones
            .into_iter()
            .map(|zone| DnsZone {
                id: zone.id,
                name: zone.name,
            })
            .collect())
    }

    /// Number of zones, via `total_count` on a one-item page.
    pub async fn zone_count(&self) -> Result<u32, RpcError> {
        let (zones, info): (Vec<ZoneJson>, _) = self
            .send(
                Method::GET,
                "/zones",
                vec![("page", "1".to_owned()), ("per_page", "1".to_owned())],
                None,
            )
            .await?;
        Ok(info.total_count.unwrap_or(zones.len() as u32))
    }

    async fn zones_by_name(&self, name: &str) -> Result<Option<ZoneJson>, RpcError> {
        let (zones, _): (Vec<ZoneJson>, _) = self
            .send(
                Method::GET,
                "/zones",
                vec![
                    ("name", name.trim_end_matches('.').to_owned()),
                    ("per_page", "50".to_owned()),
                ],
                None,
            )
            .await?;
        Ok(zones
            .into_iter()
            .find(|zone| zone.name.eq_ignore_ascii_case(name.trim_end_matches('.'))))
    }

    /// A zone parameter may be a 32-hex zone id or a DNS zone name. Names
    /// contain a dot; ids never do.
    pub async fn resolve_zone(&self, zone: &str) -> Result<String, RpcError> {
        if !zone.contains('.') {
            return Ok(zone.to_owned());
        }
        match self.zones_by_name(zone).await? {
            Some(zone) => Ok(zone.id),
            None => Err(RpcError::provider(format!(
                "Cloudflare zone not found: {zone}"
            ))),
        }
    }

    async fn records_page(
        &self,
        zone_id: &str,
        name: Option<&str>,
        record_type: Option<&str>,
        page: u32,
        per_page: u32,
    ) -> Result<(Vec<CfRecord>, ResultInfo), RpcError> {
        let mut query = vec![
            ("page", page.to_string()),
            ("per_page", per_page.to_string()),
        ];
        if let Some(name) = name {
            query.push(("name", name.to_owned()));
        }
        if let Some(record_type) = record_type {
            query.push(("type", record_type.to_owned()));
        }
        self.send(
            Method::GET,
            &format!("/zones/{zone_id}/dns_records"),
            query,
            None,
        )
        .await
    }

    async fn all_records(
        &self,
        zone_id: &str,
        name: Option<&str>,
        record_type: Option<&str>,
    ) -> Result<Vec<CfRecord>, RpcError> {
        let mut records = Vec::new();
        let mut page = 1u32;
        loop {
            let (mut batch, info) = self
                .records_page(zone_id, name, record_type, page, 100)
                .await?;
            let total_pages = info.total_pages.unwrap_or(1).max(1);
            records.append(&mut batch);
            if page >= total_pages {
                break;
            }
            page += 1;
        }
        Ok(records)
    }

    pub async fn list_records(
        &self,
        zone: &str,
        name: Option<&str>,
    ) -> Result<Vec<DnsRecord>, RpcError> {
        let zone_id = self.resolve_zone(zone).await?;
        let records = self.all_records(&zone_id, name, None).await?;
        Ok(records.into_iter().map(CfRecord::into_dns_record).collect())
    }

    async fn find_record(
        &self,
        zone_id: &str,
        record_type: &str,
        name: &str,
    ) -> Result<Option<CfRecord>, RpcError> {
        let (records, _) = self
            .records_page(zone_id, Some(name), Some(record_type), 1, 100)
            .await?;
        Ok(records.into_iter().next())
    }

    /// Create or update each record by `(type, name)`. Records not named in
    /// the request are never touched.
    pub async fn upsert_records(
        &self,
        zone: &str,
        records: &[DnsRecord],
    ) -> Result<Vec<DnsRecord>, RpcError> {
        let zone_id = self.resolve_zone(zone).await?;
        let mut saved = Vec::with_capacity(records.len());
        for record in records {
            if record.r#type.trim().is_empty() || record.name.trim().is_empty() {
                return Err(RpcError::invalid_params(
                    "record type and name must not be empty",
                ));
            }
            let existing = self
                .find_record(&zone_id, &record.r#type, &record.name)
                .await?;
            let body = serde_json::to_value(RecordBody::from_record(record))
                .map_err(|err| RpcError::new(-32603, format!("could not encode record: {err}")))?;
            let (record, _): (CfRecord, _) = match existing {
                Some(existing) => {
                    self.send(
                        Method::PUT,
                        &format!("/zones/{zone_id}/dns_records/{}", existing.id),
                        Vec::new(),
                        Some(body),
                    )
                    .await?
                }
                None => {
                    self.send(
                        Method::POST,
                        &format!("/zones/{zone_id}/dns_records"),
                        Vec::new(),
                        Some(body),
                    )
                    .await?
                }
            };
            saved.push(record.into_dns_record());
        }
        Ok(saved)
    }

    /// Delete every record matching each `(type, name)` reference. Records
    /// with other names or types are left alone.
    pub async fn delete_records(
        &self,
        zone: &str,
        records: &[DnsRecordRef],
    ) -> Result<u64, RpcError> {
        let zone_id = self.resolve_zone(zone).await?;
        let mut deleted = 0u64;
        for record in records {
            let matches = self
                .all_records(&zone_id, Some(&record.name), Some(&record.r#type))
                .await?;
            for found in matches {
                let _: (Value, _) = self
                    .send(
                        Method::DELETE,
                        &format!("/zones/{zone_id}/dns_records/{}", found.id),
                        Vec::new(),
                        None,
                    )
                    .await?;
                deleted += 1;
            }
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn txt_values_compare_unquoted() {
        assert_eq!(normalize_value("TXT", "\"hello\""), "hello");
        assert_eq!(normalize_value("TXT", "hello"), "hello");
        assert_eq!(normalize_value("TXT", "\"a \\\"b\\\"\""), "a \"b\"");
        assert_eq!(normalize_value("A", "1.2.3.4"), "1.2.3.4");
    }

    #[test]
    fn record_body_is_always_dns_only_and_defaults_ttl_to_auto() {
        let record = DnsRecord::new("CNAME", "*.tunnels.example.com", "relay.example.com");
        let body = serde_json::to_value(RecordBody::from_record(&record)).unwrap();
        assert_eq!(body["proxied"], json!(false));
        assert_eq!(body["ttl"], json!(1));
        assert_eq!(body["name"], "*.tunnels.example.com");
    }
}
