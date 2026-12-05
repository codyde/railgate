//! Minimal relay HTTP API client (`/_railgate/whoami` and
//! `/_railgate/api/tunnels`). The tunnel data plane lives in
//! `railgate-client`; this module is only for setup/status/domain checks.

use std::time::Duration;

use anyhow::{bail, Result};
use serde::Deserialize;

/// What `/_railgate/whoami` says about the relay.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Whoami {
    #[serde(default)]
    pub ok: Option<bool>,
    #[serde(default, alias = "baseDomain")]
    pub base_domain: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default, alias = "protocolVersion")]
    pub protocol_version: Option<u32>,
    #[serde(default, alias = "protocolVersions")]
    pub protocol_versions: Vec<u32>,
    #[serde(default, alias = "openMode")]
    pub open_mode: bool,
    /// Relay release version, when the relay reports one.
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Whoami {
    /// Best protocol version for display/config.
    pub fn best_protocol_version(&self) -> Option<u32> {
        if self.protocol_versions.contains(&3) || self.protocol_version == Some(3) {
            Some(3)
        } else {
            self.protocol_version
                .or_else(|| self.protocol_versions.iter().copied().max())
        }
    }

    pub fn supports_v3(&self) -> bool {
        self.protocol_versions.contains(&3) || self.protocol_version == Some(3)
    }

    pub fn is_v2_only(&self) -> bool {
        !self.supports_v3() && self.best_protocol_version() == Some(2)
    }
}

/// A successful verification.
#[derive(Debug, Clone)]
pub struct VerifiedRelay {
    pub whoami: Whoami,
    /// True when the relay only speaks protocol v2; callers warn.
    pub legacy: bool,
}

/// Validate the protocol fields of a whoami response.
pub fn validate_protocol(whoami: &Whoami) -> Result<bool> {
    if whoami.supports_v3() {
        return Ok(false);
    }
    if whoami.is_v2_only() {
        return Ok(true);
    }
    match whoami.best_protocol_version() {
        Some(version) => bail!(
            "relay speaks protocol v{version}, but this CLI needs protocol 3 (or v2 for legacy relays)"
        ),
        None => bail!(
            "relay did not report a protocol version; it may be too old or not a railgate relay"
        ),
    }
}

/// One row of the relay's active tunnel list.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct TunnelEntry {
    #[serde(default, alias = "name")]
    pub subdomain: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, alias = "requestCount")]
    pub request_count: u64,
    #[serde(default, alias = "clientIp")]
    pub client_ip: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TunnelList {
    #[serde(default, alias = "tunnels")]
    pub active: Vec<TunnelEntry>,
}

/// Small HTTP client bound to one relay origin.
#[derive(Debug, Clone)]
pub struct RelayHttp {
    client: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl RelayHttp {
    pub fn new(base: &str, token: Option<&str>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("railgate/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|err| anyhow::anyhow!("could not build HTTP client: {err}"))?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_owned(),
            token: token.filter(|t| !t.is_empty()).map(str::to_owned),
        })
    }

    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        let request = self.client.get(url);
        match self.token.as_deref() {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    pub async fn whoami(&self, timeout: Duration) -> Result<Whoami, String> {
        let url = format!("{}/_railgate/whoami", self.base);
        let response = self
            .request(&url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| format!("could not reach the relay: {err}"))?;
        let status = response.status();
        if status.as_u16() == 401 {
            return Err("token rejected by relay (HTTP 401)".to_owned());
        }
        if !status.is_success() {
            return Err(format!("relay returned HTTP {status}"));
        }
        let body: Whoami = response
            .json()
            .await
            .map_err(|err| format!("invalid whoami response: {err}"))?;
        if body.ok == Some(false) || body.error.is_some() {
            return Err(body
                .error
                .clone()
                .unwrap_or_else(|| "relay reported whoami failed".to_owned()));
        }
        Ok(body)
    }

    pub async fn tunnels(&self, timeout: Duration) -> Result<TunnelList, String> {
        let url = format!("{}/_railgate/api/tunnels", self.base);
        let response = self
            .request(&url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|err| format!("could not reach the relay: {err}"))?;
        let status = response.status();
        if status.as_u16() == 401 {
            return Err("token rejected by relay (HTTP 401)".to_owned());
        }
        if !status.is_success() {
            return Err(format!("relay returned HTTP {status}"));
        }
        response
            .json()
            .await
            .map_err(|err| format!("invalid tunnels response: {err}"))
    }
}

/// Verify a relay with retries (deploys can take a while to come up).
///
/// A 401 short-circuits: retrying cannot fix a bad token.
pub async fn verify_relay(
    base: &str,
    token: Option<&str>,
    max_wait: Duration,
) -> Result<VerifiedRelay> {
    let client = RelayHttp::new(base, token)?;
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let error = match client.whoami(Duration::from_secs(5)).await {
            Ok(whoami) => {
                let legacy = validate_protocol(&whoami)?;
                return Ok(VerifiedRelay { whoami, legacy });
            }
            Err(error) if error.contains("401") => bail!("{error}"),
            Err(error) => error,
        };
        if tokio::time::Instant::now() >= deadline {
            bail!("could not verify the relay: {error}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whoami(protocol_version: Option<u32>, versions: &[u32]) -> Whoami {
        Whoami {
            protocol_version,
            protocol_versions: versions.to_vec(),
            ..Whoami::default()
        }
    }

    #[test]
    fn v3_is_accepted_through_either_field() {
        assert!(!validate_protocol(&whoami(Some(3), &[])).unwrap());
        assert!(!validate_protocol(&whoami(None, &[2, 3])).unwrap());
    }

    #[test]
    fn v2_is_accepted_with_a_legacy_warning() {
        assert!(validate_protocol(&whoami(Some(2), &[])).unwrap());
        assert!(validate_protocol(&whoami(Some(2), &[2])).unwrap());
    }

    #[test]
    fn unknown_protocol_is_rejected() {
        assert!(validate_protocol(&whoami(None, &[])).is_err());
        assert!(validate_protocol(&whoami(Some(1), &[])).is_err());
    }
}
