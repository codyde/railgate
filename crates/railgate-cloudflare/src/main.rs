//! `railgate-cloudflare`: a DNS plugin for Cloudflare.
//!
//! Implements the v1 plugin protocol: `auth/*` plus `dns/zones`,
//! `dns/records/list`, `dns/records/upsert` and `dns/records/delete`.
//! Records are always written DNS-only (`proxied: false`).

mod api;
mod auth;

use api::Cloudflare;
use railgate_plugin::sdk::{self, async_trait, HostHandle, Plugin};
use railgate_plugin::types::*;
use serde::de::DeserializeOwned;
use serde_json::Value;

struct CloudflarePlugin;

fn decode<T: DeserializeOwned>(method: &str, params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|err| RpcError::invalid_params(format!("invalid params for {method}: {err}")))
}

#[async_trait]
impl Plugin for CloudflarePlugin {
    fn info(&self) -> InitializeResult {
        InitializeResult {
            name: "cloudflare".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            display_name: "Cloudflare".into(),
            capabilities: vec![Capability::Auth, Capability::Dns],
            uri_schemes: Vec::new(),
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
            methods::AUTH_LOGIN => {
                let answer = host
                    .prompt(UiPromptParams {
                        message: "Cloudflare API token — needs Zone:Read and DNS:Edit permissions:"
                            .into(),
                        placeholder: Some("paste the API token".into()),
                        default: None,
                        secret: true,
                    })
                    .await?;
                let token = answer.value.trim().to_owned();
                if token.is_empty() {
                    return Err(RpcError::invalid_params(
                        "Cloudflare API token must not be empty",
                    ));
                }

                let client = Cloudflare::new(token.clone())?;
                let status = client.verify_token().await?;
                let path = auth::save_token(&token)?;
                host.log(
                    LogLevel::Success,
                    format!(
                        "Cloudflare token verified ({status}); saved to {}",
                        path.display()
                    ),
                );
                serde_json::to_value(AuthResult {
                    account: Some(format!("Cloudflare API token ({status})")),
                })
                .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            methods::AUTH_WHOAMI => {
                let client = Cloudflare::new(auth::resolve_token()?)?;
                let status = client.verify_token().await?;
                let zones = client.zone_count().await?;
                serde_json::to_value(AuthResult {
                    account: Some(format!(
                        "Cloudflare API token ({status}); {zones} zone(s) accessible"
                    )),
                })
                .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            methods::AUTH_LOGOUT => {
                let removed = auth::delete_token()?;
                if std::env::var_os(auth::TOKEN_ENV).is_some() {
                    host.log(
                        LogLevel::Warn,
                        format!(
                            "removed stored credentials, but {} is still set in the \
                             environment and takes precedence",
                            auth::TOKEN_ENV
                        ),
                    );
                } else if removed {
                    host.log(LogLevel::Success, "removed stored Cloudflare credentials");
                } else {
                    host.log(LogLevel::Info, "no stored Cloudflare credentials to remove");
                }
                serde_json::to_value(AuthResult { account: None })
                    .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            methods::DNS_ZONES => {
                let client = Cloudflare::new(auth::resolve_token()?)?;
                let zones = client.zones().await?;
                serde_json::to_value(DnsZonesResult { zones })
                    .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            methods::DNS_RECORDS_LIST => {
                let params: DnsRecordsListParams = decode(method, params)?;
                let client = Cloudflare::new(auth::resolve_token()?)?;
                let records = client
                    .list_records(&params.zone, params.name.as_deref())
                    .await?;
                serde_json::to_value(DnsRecordsListResult { records })
                    .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            methods::DNS_RECORDS_UPSERT => {
                let params: DnsRecordsUpsertParams = decode(method, params)?;
                let client = Cloudflare::new(auth::resolve_token()?)?;
                let records = client.upsert_records(&params.zone, &params.records).await?;
                serde_json::to_value(DnsRecordsUpsertResult { records })
                    .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            methods::DNS_RECORDS_DELETE => {
                let params: DnsRecordsDeleteParams = decode(method, params)?;
                let client = Cloudflare::new(auth::resolve_token()?)?;
                let deleted = client.delete_records(&params.zone, &params.records).await?;
                serde_json::to_value(DnsRecordsDeleteResult { deleted })
                    .map_err(|err| RpcError::new(INTERNAL_ERROR, err.to_string()))
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    sdk::serve(CloudflarePlugin).await
}
