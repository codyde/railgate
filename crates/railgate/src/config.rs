//! Persistent CLI configuration.
//!
//! v2 shape (see `docs/v2/DESIGN.md`):
//!
//! ```json
//! { "version": 2, "default_relay": "default",
//!   "relays": { "default": { "url": "wss://…", "token": "…" } } }
//! ```
//!
//! v0.6 files are migrated on read: `relayUrl`/`token`/`baseDomain`/…
//! become `relays.default`, the old `railway` object becomes
//! `provider: "railway"` + `provider_ref`, and every field we do not map
//! (including `customDomain` and fields from future/older versions) is kept
//! verbatim in `legacy` so saving never loses user data.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::relay_url::normalize_relay_url;

/// Current on-disk config version.
pub const CONFIG_VERSION: u32 = 2;

/// The whole config file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: u32,
    /// Name of the relay used when `--relay-name` is not given.
    #[serde(default, alias = "defaultRelay")]
    pub default_relay: String,
    #[serde(default)]
    pub relays: BTreeMap<String, RelayConfig>,
    /// Fields we did not understand, preserved across save/load under a
    /// literal `legacy` key.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub legacy: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            default_relay: "default".to_owned(),
            relays: BTreeMap::new(),
            legacy: Map::new(),
        }
    }
}

impl Config {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Fill in defaults for hand-written/older v2 files.
    fn normalize(&mut self) {
        if self.version == 0 {
            self.version = CONFIG_VERSION;
        }
        if self.default_relay.trim().is_empty() {
            self.default_relay = if self.relays.contains_key("default") {
                "default".to_owned()
            } else {
                self.relays
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "default".to_owned())
            };
        }
    }
}

/// One relay entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelayConfig {
    /// Relay origin, `ws(s)://host` (a v3 connect path is tolerated).
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, alias = "baseDomain", skip_serializing_if = "Option::is_none")]
    pub base_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(
        default,
        alias = "protocolVersion",
        skip_serializing_if = "Option::is_none"
    )]
    pub protocol_version: Option<u32>,
    /// Hosting provider plugin name (`railway`, …); absent for manual relays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Opaque plugin-owned handle, persisted verbatim.
    #[serde(
        default,
        alias = "providerRef",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_ref: Option<Value>,
    /// Unknown relay fields, preserved.
    #[serde(default, flatten, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

/// `~/.config/railgate`, honouring `XDG_CONFIG_HOME`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("railgate"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join(".config").join("railgate"));
    }
    bail!("cannot determine the config directory: set HOME or XDG_CONFIG_HOME")
}

/// `~/.config/railgate/config.json`.
pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.json"))
}

/// Read the config, migrating a v0.6 file in memory. A missing file is an
/// empty config, not an error.
pub fn load() -> Result<Config> {
    let path = config_path()?;
    match fs::read_to_string(&path) {
        Ok(raw) => parse_config(&raw).with_context(|| format!("reading {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Config::empty()),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

/// Parse and migrate a config document.
pub fn parse_config(raw: &str) -> Result<Config> {
    let value: Value = serde_json::from_str(raw).context("config is not valid JSON")?;
    if value.get("relays").map(Value::is_object).unwrap_or(false) {
        let mut config: Config =
            serde_json::from_value(value.clone()).context("invalid railgate v2 config")?;
        // serde ignores unknown fields; keep them so a save does not drop data
        // written by a newer CLI.
        if let Value::Object(object) = value {
            for (key, value) in object {
                if !is_known_top_level(&key) {
                    config.legacy.entry(key).or_insert(value);
                }
            }
        }
        config.normalize();
        return Ok(config);
    }
    Ok(migrate_v06(value))
}

fn migrate_v06(value: Value) -> Config {
    let Value::Object(object) = value else {
        // `parse_config` already rejected non-JSON; a non-object is empty.
        return Config::empty();
    };

    let url = string_field(&object, &["relayUrl", "relay_url"]);
    let Some(url) = url.filter(|url| !url.trim().is_empty()) else {
        // No relay URL: keep everything (including a bare token) rather than
        // dropping fields we cannot place.
        let mut config = Config::empty();
        config.legacy = object;
        config.normalize();
        return config;
    };

    let mut config = Config::empty();
    let mut relay = RelayConfig {
        url,
        token: string_field(&object, &["token"]),
        base_domain: string_field(&object, &["baseDomain", "base_domain"]),
        protocol: string_field(&object, &["protocol"]),
        protocol_version: u32_field(&object, &["protocolVersion", "protocol_version"]),
        provider: None,
        provider_ref: None,
        extra: Map::new(),
    };

    if let Some(railway) = object.get("railway") {
        if !railway.is_null() {
            relay.provider = Some("railway".to_owned());
            relay.provider_ref = Some(railway.clone());
        }
    }

    // `customDomain` has no v2 equivalent yet; keep it for `domain status`
    // compatibility and to avoid losing data on migration.
    for key in ["customDomain", "custom_domain"] {
        if let Some(value) = object.get(key) {
            config
                .legacy
                .insert("customDomain".to_owned(), value.clone());
        }
    }

    // Preserve anything we did not map.
    let known = [
        "relayUrl",
        "relay_url",
        "token",
        "baseDomain",
        "base_domain",
        "protocol",
        "protocolVersion",
        "protocol_version",
        "railway",
        "customDomain",
        "custom_domain",
        "version",
        "relays",
        "default_relay",
        "defaultRelay",
    ];
    for (key, value) in object {
        if known.contains(&key.as_str()) {
            continue;
        }
        config.legacy.insert(key, value);
    }

    config.relays.insert("default".to_owned(), relay);
    config.default_relay = "default".to_owned();
    config.normalize();
    config
}

fn is_known_top_level(key: &str) -> bool {
    matches!(
        key,
        "version" | "default_relay" | "defaultRelay" | "relays" | "legacy"
    )
}

fn string_field(object: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str).map(str::to_owned))
}

fn u32_field(object: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
    })
}

/// Write the config with mode 0600 (directory 0700).
pub fn save(config: &Config) -> Result<()> {
    let path = config_path()?;
    save_to(&path, config)
}

pub(crate) fn save_to(path: &Path, config: &Config) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .with_context(|| format!("creating config directory {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }

    let mut json = serde_json::to_string_pretty(config).context("serializing config")?;
    json.push('\n');

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(json.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    file.flush()?;
    // `mode` only applies when the file is created; tighten an existing file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Delete the config file (missing is fine).
pub fn clear() -> Result<()> {
    let path = config_path()?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing {}", path.display())),
    }
}

/// Flags that override config, in precedence order.
#[derive(Debug, Clone, Default)]
pub struct ResolveFlags {
    pub relay: Option<String>,
    pub token: Option<String>,
    pub relay_name: Option<String>,
}

/// A relay after flags > env > config resolution.
#[derive(Debug, Clone)]
#[allow(dead_code)] // base_domain/protocol are kept for callers that inspect them
pub struct ResolvedRelay {
    pub name: String,
    pub url: String,
    pub token: Option<String>,
    pub base_domain: Option<String>,
    pub protocol: Option<String>,
    pub protocol_version: Option<u32>,
    pub provider: Option<String>,
    pub provider_ref: Option<Value>,
}

/// Resolve the relay using process environment variables.
pub fn resolve(flags: &ResolveFlags) -> Result<ResolvedRelay> {
    let config = load()?;
    resolve_in(&config, flags, |key| std::env::var(key).ok())
}

/// Pure resolution core (env access injected for tests).
pub fn resolve_in<F>(config: &Config, flags: &ResolveFlags, env: F) -> Result<ResolvedRelay>
where
    F: Fn(&str) -> Option<String>,
{
    let env_url = env("RAILGATE_RELAY_URL").filter(|v| !v.trim().is_empty());
    let env_token = env("RAILGATE_TOKEN").filter(|v| !v.is_empty());
    let flag_url = flags.relay.clone().filter(|v| !v.trim().is_empty());
    let has_url_override = flag_url.is_some() || env_url.is_some();

    let requested = flags.relay_name.clone().or_else(|| {
        (!config.default_relay.trim().is_empty()).then(|| config.default_relay.clone())
    });

    let (name, base) = match requested {
        Some(name) => match config.relays.get(&name) {
            Some(relay) => (name, relay.clone()),
            None if has_url_override => (name, RelayConfig::default()),
            None => {
                let available = config
                    .relays
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if available.is_empty() {
                    bail!(
                        "no relay named {name:?} is configured (no relays at all). \
                         Run `railgate setup` or pass --relay <url>."
                    );
                }
                bail!("no relay named {name:?}; configured relays: {available}");
            }
        },
        None if config.relays.len() == 1 => {
            let (name, relay) = config.relays.iter().next().expect("len checked");
            (name.clone(), relay.clone())
        }
        None => match config.relays.get("default") {
            Some(relay) => ("default".to_owned(), relay.clone()),
            None if config.relays.is_empty() => ("default".to_owned(), RelayConfig::default()),
            None => bail!(
                "multiple relays are configured; choose one with --relay-name (or set default_relay)"
            ),
        },
    };

    let raw_url = flag_url
        .or(env_url)
        .or_else(|| (!base.url.trim().is_empty()).then(|| base.url.clone()))
        .ok_or_else(|| {
            let path = config_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| "<unknown>".to_owned());
            anyhow::anyhow!(
                "no relay configured.\n  Run `railgate setup`, pass --relay <url>, or set \
                 RAILGATE_RELAY_URL.\n  Looked for config at: {path}"
            )
        })?;

    let url = normalize_relay_url(&raw_url)?.ws_url;
    let token = flags
        .token
        .clone()
        .filter(|t| !t.is_empty())
        .or(env_token)
        .or_else(|| base.token.clone().filter(|t| !t.is_empty()));

    Ok(ResolvedRelay {
        name,
        url,
        token,
        base_domain: base.base_domain,
        protocol: base.protocol,
        protocol_version: base.protocol_version,
        provider: base.provider,
        provider_ref: base.provider_ref,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Real v0.6 shape, built from `cli/src/config.ts`'s `RailgateConfig`.
    fn v06_sample() -> Value {
        json!({
            "relayUrl": "wss://railgate-relay-production.up.railway.app",
            "token": "rg_abcdef",
            "baseDomain": "railgate-relay-production.up.railway.app",
            "protocol": "https",
            "protocolVersion": 2,
            "railway": {
                "projectId": "proj-1",
                "environmentId": "env-1",
                "serviceId": "svc-1",
                "serviceDomain": "railgate-relay-production.up.railway.app"
            },
            "customDomain": {
                "id": "cd-1",
                "domain": "*.tunnels.example.com",
                "baseDomain": "tunnels.example.com",
                "finalized": true
            },
            "someFutureField": { "keep": true }
        })
    }

    #[test]
    fn migrates_v06_shape_without_losing_fields() {
        let config = parse_config(&v06_sample().to_string()).unwrap();
        assert_eq!(config.version, 2);
        assert_eq!(config.default_relay, "default");
        let relay = config.relays.get("default").unwrap();
        assert_eq!(relay.url, "wss://railgate-relay-production.up.railway.app");
        assert_eq!(relay.token.as_deref(), Some("rg_abcdef"));
        assert_eq!(
            relay.base_domain.as_deref(),
            Some("railgate-relay-production.up.railway.app")
        );
        assert_eq!(relay.protocol.as_deref(), Some("https"));
        assert_eq!(relay.protocol_version, Some(2));
        assert_eq!(relay.provider.as_deref(), Some("railway"));
        assert_eq!(
            relay.provider_ref.as_ref().unwrap()["projectId"],
            json!("proj-1")
        );
        // customDomain and unknown top-level fields survive in `legacy`.
        assert_eq!(
            config.legacy["customDomain"]["domain"],
            "*.tunnels.example.com"
        );
        assert_eq!(config.legacy["someFutureField"]["keep"], json!(true));
    }

    #[test]
    fn migrated_config_round_trips_through_json() {
        let config = parse_config(&v06_sample().to_string()).unwrap();
        let text = serde_json::to_string_pretty(&config).unwrap();
        let again = parse_config(&text).unwrap();
        assert_eq!(again.default_relay, "default");
        assert_eq!(again.relays["default"].token.as_deref(), Some("rg_abcdef"));
        assert_eq!(
            again.legacy["customDomain"]["baseDomain"],
            "tunnels.example.com"
        );
        assert_eq!(again.legacy["someFutureField"]["keep"], json!(true));
    }

    #[test]
    fn manual_v06_config_has_no_provider() {
        let sample = json!({
            "relayUrl": "ws://localhost:3000",
            "token": "t",
            "baseDomain": "localhost:3000"
        });
        let config = parse_config(&sample.to_string()).unwrap();
        let relay = config.relays.get("default").unwrap();
        assert!(relay.provider.is_none());
        assert!(relay.provider_ref.is_none());
    }

    #[test]
    fn v2_config_preserves_unknown_relay_fields() {
        let sample = json!({
            "version": 2,
            "default_relay": "prod",
            "relays": {
                "prod": { "url": "wss://relay.example.com", "token": "x", "fancy": 1 }
            }
        });
        let config = parse_config(&sample.to_string()).unwrap();
        assert_eq!(config.default_relay, "prod");
        assert_eq!(config.relays["prod"].extra["fancy"], json!(1));
    }

    fn fixture_config() -> Config {
        let mut config = Config::empty();
        config.default_relay = "default".to_owned();
        config.relays.insert(
            "default".to_owned(),
            RelayConfig {
                url: "wss://config.example.com".to_owned(),
                token: Some("config-token".to_owned()),
                base_domain: Some("config.example.com".to_owned()),
                ..RelayConfig::default()
            },
        );
        config.relays.insert(
            "work".to_owned(),
            RelayConfig {
                url: "wss://work.example.com".to_owned(),
                token: Some("work-token".to_owned()),
                ..RelayConfig::default()
            },
        );
        config
    }

    #[test]
    fn flags_beat_env_beat_config() {
        let config = fixture_config();
        let flags = ResolveFlags {
            relay: Some("https://flag.example.com/".to_owned()),
            token: Some("flag-token".to_owned()),
            relay_name: None,
        };
        let resolved = resolve_in(&config, &flags, |key| match key {
            "RAILGATE_RELAY_URL" => Some("wss://env.example.com".to_owned()),
            "RAILGATE_TOKEN" => Some("env-token".to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(resolved.name, "default");
        assert_eq!(resolved.url, "wss://flag.example.com");
        assert_eq!(resolved.token.as_deref(), Some("flag-token"));
        assert_eq!(resolved.base_domain.as_deref(), Some("config.example.com"));
    }

    #[test]
    fn env_beats_config_and_token_can_come_from_config() {
        let config = fixture_config();
        let flags = ResolveFlags::default();
        let resolved = resolve_in(&config, &flags, |key| match key {
            "RAILGATE_RELAY_URL" => Some("http://localhost:3000".to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(resolved.url, "ws://localhost:3000");
        assert_eq!(resolved.token.as_deref(), Some("config-token"));

        let resolved = resolve_in(&config, &flags, |_| None).unwrap();
        assert_eq!(resolved.url, "wss://config.example.com");
    }

    #[test]
    fn relay_name_selects_named_relay() {
        let config = fixture_config();
        let flags = ResolveFlags {
            relay_name: Some("work".to_owned()),
            ..ResolveFlags::default()
        };
        let resolved = resolve_in(&config, &flags, |_| None).unwrap();
        assert_eq!(resolved.name, "work");
        assert_eq!(resolved.url, "wss://work.example.com");
        assert_eq!(resolved.token.as_deref(), Some("work-token"));
    }

    #[test]
    fn unknown_relay_name_is_an_error_that_lists_names() {
        let config = fixture_config();
        let flags = ResolveFlags {
            relay_name: Some("missing".to_owned()),
            ..ResolveFlags::default()
        };
        let err = resolve_in(&config, &flags, |_| None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing"), "{err}");
        assert!(err.contains("default"), "{err}");
        assert!(err.contains("work"), "{err}");
    }

    #[test]
    fn no_relay_mentions_setup_and_config_path() {
        let config = Config::empty();
        let err = resolve_in(&config, &ResolveFlags::default(), |_| None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("railgate setup"), "{err}");
        assert!(err.contains("--relay"), "{err}");
    }

    #[test]
    fn save_writes_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("railgate/config.json");
        let config = fixture_config();
        save_to(&path, &config).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let reloaded = parse_config(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(reloaded.relays.len(), 2);
    }
}
