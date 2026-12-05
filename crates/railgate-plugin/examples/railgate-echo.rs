//! Example plugin used by the host integration tests.
//!
//! It implements a fake `auth/whoami` (which round-trips through the host's
//! `ui/prompt`), static `dns/zones`, an error-returning method, and a method
//! that makes the process exit to exercise `PluginError::ProcessExited`.
//!
//! Build with `cargo build --example railgate-echo`.

use async_trait::async_trait;
use railgate_plugin::sdk::{self, HostHandle, Plugin};
use railgate_plugin::types::*;
use serde_json::{json, Value};

struct Echo;

#[async_trait]
impl Plugin for Echo {
    fn info(&self) -> InitializeResult {
        InitializeResult {
            name: "echo".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            display_name: "Echo Plugin".into(),
            capabilities: vec![Capability::Auth, Capability::Dns],
            uri_schemes: vec!["echo".into()],
        }
    }

    fn handles(&self, method: &str) -> bool {
        matches!(
            method,
            methods::INITIALIZE
                | methods::AUTH_LOGIN
                | methods::AUTH_LOGOUT
                | methods::AUTH_WHOAMI
                | methods::DNS_ZONES
                | methods::DNS_RECORDS_LIST
                | "test/error"
                | "test/crash"
                | "test/ui"
        )
    }

    async fn handle(
        &self,
        method: &str,
        _params: Value,
        host: &HostHandle,
    ) -> Result<Value, RpcError> {
        match method {
            methods::AUTH_LOGIN | methods::AUTH_LOGOUT => {
                Ok(serde_json::to_value(AuthResult { account: None }).unwrap())
            }
            methods::AUTH_WHOAMI => {
                host.log(LogLevel::Info, "echo: asking the host for an account");
                host.progress("echo: prompting");
                let answer = host
                    .prompt(UiPromptParams {
                        message: "Echo account name?".into(),
                        placeholder: Some("you@example.com".into()),
                        default: None,
                        secret: false,
                    })
                    .await?;
                host.progress_done(true, Some("echo: got account".into()));
                Ok(serde_json::to_value(AuthResult {
                    account: Some(answer.value),
                })
                .unwrap())
            }
            methods::DNS_ZONES => Ok(serde_json::to_value(DnsZonesResult {
                zones: vec![
                    DnsZone {
                        id: "zone-1".into(),
                        name: "example.com".into(),
                    },
                    DnsZone {
                        id: "zone-2".into(),
                        name: "example.net".into(),
                    },
                ],
            })
            .unwrap()),
            methods::DNS_RECORDS_LIST => Ok(serde_json::to_value(DnsRecordsListResult {
                records: vec![DnsRecord::new("A", "relay.example.com", "203.0.113.10")],
            })
            .unwrap()),
            "test/error" => Err(RpcError::provider(
                "echo plugin: the provider refused our very polite request",
            )),
            "test/ui" => {
                let confirmed = host
                    .confirm(UiConfirmParams {
                        message: "Continue with the echo?".into(),
                        default: Some(false),
                    })
                    .await?;
                let selected = host
                    .select(UiSelectParams {
                        message: "Pick an echo".into(),
                        options: vec![
                            UiSelectOption {
                                value: "a".into(),
                                label: "Echo A".into(),
                                hint: None,
                            },
                            UiSelectOption {
                                value: "b".into(),
                                label: "Echo B".into(),
                                hint: Some("the good one".into()),
                            },
                        ],
                    })
                    .await?;
                host.open_url(UiOpenUrlParams {
                    url: "https://example.com/device".into(),
                })
                .await?;
                Ok(json!({
                    "confirmed": confirmed.value,
                    "selected": selected.value,
                }))
            }
            "test/crash" => {
                // Simulate a plugin bug: die without answering the in-flight
                // request. The host must map this to ProcessExited. The short
                // sleep gives stderr forwarding a chance to reach the host.
                eprintln!("echo: intentional crash");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                std::process::exit(7);
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    sdk::serve(Echo).await
}
