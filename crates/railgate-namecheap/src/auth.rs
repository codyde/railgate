//! Credential loading, storage and `auth/*` helpers.
//!
//! Credentials come from `NAMECHEAP_*` environment variables when both the API
//! user and API key are present, otherwise from
//! `$XDG_CONFIG_HOME/railgate/namecheap-auth.json` (mode 0600).

use std::net::Ipv4Addr;
use std::path::PathBuf;

use railgate_plugin::types::RpcError;
use serde::{Deserialize, Serialize};

pub const DEFAULT_API_BASE: &str = "https://api.namecheap.com/xml.response";
pub const SANDBOX_API_BASE: &str = "https://api.sandbox.namecheap.com/xml.response";
pub const DEFAULT_IP_ECHO: &str = "https://api.ipify.org";

/// Credentials for one Namecheap account.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub api_user: String,
    pub api_key: String,
    pub username: String,
    pub client_ip: String,
    pub sandbox: bool,
}

impl Credentials {
    /// The XML API endpoint. `RAILGATE_NAMECHEAP_API_BASE` wins so tests (and
    /// proxies) can point at a local server.
    pub fn api_base(&self) -> String {
        if let Some(base) = non_empty("RAILGATE_NAMECHEAP_API_BASE") {
            return base;
        }
        if self.sandbox {
            SANDBOX_API_BASE.to_string()
        } else {
            DEFAULT_API_BASE.to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAuth {
    api_user: String,
    api_key: String,
    #[serde(default)]
    username: Option<String>,
    client_ip: String,
    #[serde(default)]
    sandbox: bool,
}

pub(crate) fn non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// `Some(true/false)` when the variable is set, `None` when it is absent.
pub(crate) fn env_flag(key: &str) -> Option<bool> {
    non_empty(key).map(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn env_bool(key: &str) -> bool {
    env_flag(key).unwrap_or(false)
}

/// `$XDG_CONFIG_HOME/railgate/namecheap-auth.json`, falling back to
/// `$HOME/.config/railgate/namecheap-auth.json`.
pub fn auth_path() -> Result<PathBuf, RpcError> {
    let base = non_empty("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| {
            RpcError::provider(
                "cannot locate the Namecheap credentials file: set XDG_CONFIG_HOME or HOME",
            )
        })?;
    Ok(base.join("railgate").join("namecheap-auth.json"))
}

fn not_logged_in() -> RpcError {
    RpcError::not_authenticated(
        "Namecheap is not authenticated. Run `railgate auth login namecheap` (or set \
         NAMECHEAP_API_USER, NAMECHEAP_API_KEY and NAMECHEAP_CLIENT_IP). Enable API access and \
         whitelist this machine's public IPv4 in Namecheap Profile → Tools → Namecheap API Access.",
    )
}

/// Load credentials from the environment first, then from the config file.
pub fn load_credentials() -> Result<Credentials, RpcError> {
    let env_user = non_empty("NAMECHEAP_API_USER");
    let env_key = non_empty("NAMECHEAP_API_KEY");

    match (env_user, env_key) {
        (Some(api_user), Some(api_key)) => {
            let client_ip = non_empty("NAMECHEAP_CLIENT_IP").ok_or_else(|| {
                RpcError::not_authenticated(
                    "NAMECHEAP_CLIENT_IP is required: it must be the public IPv4 address \
                     whitelisted in Namecheap Profile → Tools → Namecheap API Access.",
                )
            })?;
            Ok(Credentials {
                username: non_empty("NAMECHEAP_USERNAME").unwrap_or_else(|| api_user.clone()),
                api_user,
                api_key,
                client_ip,
                sandbox: env_bool("NAMECHEAP_SANDBOX"),
            })
        }
        (Some(_), None) | (None, Some(_)) => Err(RpcError::not_authenticated(
            "incomplete Namecheap environment credentials: set NAMECHEAP_API_USER, \
             NAMECHEAP_API_KEY and NAMECHEAP_CLIENT_IP together.",
        )),
        (None, None) => load_file(),
    }
}

fn load_file() -> Result<Credentials, RpcError> {
    let path = auth_path()?;
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(not_logged_in()),
        Err(err) => {
            return Err(RpcError::not_authenticated(format!(
                "could not read {}: {err}",
                path.display()
            )))
        }
    };
    let stored: StoredAuth = serde_json::from_str(&raw).map_err(|err| {
        RpcError::not_authenticated(format!(
            "{} is not valid Namecheap auth JSON: {err}. Run `railgate auth login namecheap`.",
            path.display()
        ))
    })?;
    if stored.api_user.trim().is_empty()
        || stored.api_key.trim().is_empty()
        || stored.client_ip.trim().is_empty()
    {
        return Err(RpcError::not_authenticated(format!(
            "{} is missing required fields. Run `railgate auth login namecheap`.",
            path.display()
        )));
    }
    Ok(Credentials {
        username: stored
            .username
            .filter(|username| !username.trim().is_empty())
            .unwrap_or_else(|| stored.api_user.clone()),
        api_user: stored.api_user,
        api_key: stored.api_key,
        client_ip: stored.client_ip,
        sandbox: stored.sandbox,
    })
}

/// Write the credentials file with mode 0600.
pub fn save_credentials(credentials: &Credentials) -> Result<PathBuf, RpcError> {
    let path = auth_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|err| {
            RpcError::provider(format!(
                "could not create the Namecheap config directory {}: {err}",
                dir.display()
            ))
        })?;
    }

    let stored = StoredAuth {
        api_user: credentials.api_user.clone(),
        api_key: credentials.api_key.clone(),
        username: Some(credentials.username.clone()),
        client_ip: credentials.client_ip.clone(),
        sandbox: credentials.sandbox,
    };
    let json = serde_json::to_string_pretty(&stored).map_err(|err| {
        RpcError::provider(format!("could not encode the Namecheap credentials: {err}"))
    })?;

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|err| {
                RpcError::provider(format!("could not write {}: {err}", path.display()))
            })?;
        // `mode` only applies on create; tighten a pre-existing file too.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                RpcError::provider(format!(
                    "could not set mode 0600 on {}: {err}",
                    path.display()
                ))
            })?;
        file.write_all(json.as_bytes()).map_err(|err| {
            RpcError::provider(format!("could not write {}: {err}", path.display()))
        })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, json).map_err(|err| {
            RpcError::provider(format!("could not write {}: {err}", path.display()))
        })?;
    }

    Ok(path)
}

/// Remove the stored credentials. A missing file is not an error.
pub fn logout() -> Result<(), RpcError> {
    let path = auth_path()?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(RpcError::provider(format!(
            "could not remove {}: {err}",
            path.display()
        ))),
    }
}

/// Fetch the machine's public IPv4 address from an echo service.
pub async fn detect_public_ip() -> Result<String, RpcError> {
    let url = non_empty("RAILGATE_NAMECHEAP_IP_ECHO").unwrap_or_else(|| DEFAULT_IP_ECHO.into());
    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|err| RpcError::provider(format!("could not build an HTTP client: {err}")))?
        .get(&url)
        .send()
        .await
        .map_err(|err| {
            RpcError::provider(format!(
                "could not detect the public IPv4 address via {url}: {err}"
            ))
        })?;

    let status = response.status();
    let body = response.text().await.map_err(|err| {
        RpcError::provider(format!("could not read the address echo response: {err}"))
    })?;
    if !status.is_success() {
        return Err(RpcError::provider(format!(
            "the address echo service {url} returned HTTP {status}"
        )));
    }
    validate_client_ip(body.trim())
}

/// Namecheap only accepts IPv4 `ClientIp` values.
pub fn validate_client_ip(value: &str) -> Result<String, RpcError> {
    let trimmed = value.trim();
    trimmed
        .parse::<Ipv4Addr>()
        .map(|ip| ip.to_string())
        .map_err(|_| {
            RpcError::invalid_params(format!(
            "ClientIp must be a public IPv4 address, got {trimmed:?}. Namecheap does not accept \
             IPv6 for API access."
        ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_loads_file_credentials_round_trip() {
        let _ = auth_path;
        // Pure serialization check; env-dependent loading is covered by the
        // end-to-end tests which control XDG_CONFIG_HOME.
        let stored = StoredAuth {
            api_user: "acme".into(),
            api_key: "secret".into(),
            username: Some("acme".into()),
            client_ip: "203.0.113.10".into(),
            sandbox: true,
        };
        let json = serde_json::to_string(&stored).unwrap();
        let parsed: StoredAuth = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.api_user, "acme");
        assert!(parsed.sandbox);
    }

    #[test]
    fn rejects_non_ipv4_client_ips() {
        assert!(validate_client_ip("203.0.113.10").is_ok());
        assert!(validate_client_ip("2001:db8::1").is_err());
        assert!(validate_client_ip("not-an-ip").is_err());
    }
}
