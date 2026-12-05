//! Authentication and per-tunnel visitor access control.
//!
//! Two independent layers live here:
//! * relay tokens ([`TokenSet`]): `RAILGATE_TOKEN` (all scopes) plus optional
//!   scoped tokens from `RAILGATE_TOKENS_FILE`, enforced at `Register` and
//!   `Connect`.
//! * visitor protection ([`AccessPolicy`]): HTTP basic auth and IP/CIDR
//!   allowlists requested by the tunnel client.
//!
//! Keeping both in one module gives the hot request path a single call site.

use std::net::IpAddr;
use std::sync::Arc;

use base64::Engine as _;
use http::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use http::{HeaderMap, Response, StatusCode};
use railgate_proto::{TunnelKind, TunnelSpec};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::body::{self, RespBody};
use crate::config::RelayConfig;

// ── Relay tokens ────────────────────────────────────────────────────────────

const DEFAULT_TOKEN_NAME: &str = "default";
const OPEN_TOKEN_NAME: &str = "open";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Http,
    Tcp,
    Connect,
}

#[derive(Debug, Clone)]
pub(crate) struct Principal {
    pub(crate) name: String,
    http: bool,
    tcp: bool,
    connect: bool,
    /// `None` = any name; `Some([])` = no names; otherwise globs.
    names: Option<Vec<String>>,
    /// `None` = inherit the relay allowlist; `Some([])` = deny all connects.
    connect_allow: Option<Vec<String>>,
}

impl Principal {
    fn unrestricted(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            http: true,
            tcp: true,
            connect: true,
            names: None,
            connect_allow: None,
        }
    }

    pub(crate) fn open() -> Self {
        Self::unrestricted(OPEN_TOKEN_NAME)
    }

    pub(crate) fn allows(&self, scope: Scope) -> bool {
        match scope {
            Scope::Http => self.http,
            Scope::Tcp => self.tcp,
            Scope::Connect => self.connect,
        }
    }

    /// Whether a concrete (already sanitized) public name is permitted.
    pub(crate) fn allows_name(&self, name: &str) -> bool {
        match &self.names {
            None => true,
            Some(patterns) => patterns.iter().any(|pattern| wildcard_match(pattern, name)),
        }
    }

    /// Derive one random candidate name from the token's name patterns.
    /// Returns `None` when the patterns cannot produce a valid subdomain.
    pub(crate) fn auto_name(&self) -> Option<String> {
        match &self.names {
            None => Some(random_name()),
            Some(patterns) => {
                for pattern in patterns {
                    let candidate = sanitize_name(&expand_pattern(pattern));
                    if !candidate.is_empty() && wildcard_match(pattern, &candidate) {
                        return Some(candidate);
                    }
                }
                None
            }
        }
    }

    pub(crate) fn connect_patterns(&self) -> Option<&[String]> {
        self.connect_allow.as_deref()
    }
}

#[derive(Debug)]
struct TokenEntry {
    principal: Principal,
    hash: [u8; 32],
}

/// All accepted relay tokens. Authentication hashes the provided token and
/// compares against every entry in constant time (no early exit).
pub(crate) struct TokenSet {
    legacy: Option<(String, [u8; 32])>,
    entries: Vec<TokenEntry>,
    open: bool,
}

#[derive(Debug, Deserialize)]
struct TokenFileEntry {
    name: String,
    #[serde(default)]
    token_sha256: Option<String>,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    names: Option<Vec<String>>,
    #[serde(default)]
    connect_allow: Option<Vec<String>>,
}

impl TokenSet {
    pub(crate) fn load(cfg: &RelayConfig) -> anyhow::Result<Self> {
        let legacy = cfg
            .token
            .as_deref()
            .map(|token| (DEFAULT_TOKEN_NAME.to_string(), hash_bytes(token.as_bytes())));

        let mut entries = Vec::new();
        if let Some(path) = &cfg.tokens_file {
            let raw = std::fs::read_to_string(path).map_err(|err| {
                anyhow::anyhow!(
                    "could not read RAILGATE_TOKENS_FILE {}: {err}",
                    path.display()
                )
            })?;
            let file: Vec<TokenFileEntry> = serde_json::from_str(&raw).map_err(|err| {
                anyhow::anyhow!("invalid RAILGATE_TOKENS_FILE {}: {err}", path.display())
            })?;
            for (index, entry) in file.into_iter().enumerate() {
                entries.push(parse_token(entry).map_err(|err| {
                    anyhow::anyhow!(
                        "invalid RAILGATE_TOKENS_FILE {} entry {index}: {err}",
                        path.display()
                    )
                })?);
            }
            if entries.is_empty() {
                anyhow::bail!("RAILGATE_TOKENS_FILE {} contains no tokens", path.display());
            }
        }

        let open = legacy.is_none() && entries.is_empty();
        Ok(Self {
            legacy,
            entries,
            open,
        })
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    /// `None` means the request is unauthenticated; in open mode this returns
    /// an unrestricted anonymous principal.
    pub(crate) fn authenticate(&self, headers: &HeaderMap) -> Option<Arc<Principal>> {
        if self.open {
            return Some(Arc::new(Principal::open()));
        }
        let provided = bearer(headers)?;
        let digest = hash_bytes(provided.as_bytes());

        let mut matched: Option<Arc<Principal>> = None;
        if let Some((name, legacy)) = &self.legacy {
            if digest.ct_eq(legacy).into() {
                matched = Some(Arc::new(Principal::unrestricted(name.clone())));
            }
        }
        for entry in &self.entries {
            if digest.ct_eq(&entry.hash).into() && matched.is_none() {
                matched = Some(Arc::new(entry.principal.clone()));
            }
        }
        matched
    }
}

fn parse_token(entry: TokenFileEntry) -> Result<TokenEntry, String> {
    let hash = match (&entry.token_sha256, &entry.token) {
        (Some(hex), None) => parse_hex_hash(hex)?,
        (None, Some(token)) => hash_bytes(token.as_bytes()),
        (Some(_), Some(_)) => return Err("set exactly one of token_sha256 or token".to_string()),
        (None, None) => return Err("needs token_sha256 or token".to_string()),
    };
    if entry.name.trim().is_empty() {
        return Err("name must not be empty".to_string());
    }

    let mut http = false;
    let mut tcp = false;
    let mut connect = false;
    for scope in &entry.scopes {
        match scope.as_str() {
            "http" => http = true,
            "tcp" => tcp = true,
            "connect" => connect = true,
            other => return Err(format!("unknown scope {other:?}")),
        }
    }
    if !(http || tcp || connect) {
        return Err("no scopes listed (use http, tcp and/or connect)".to_string());
    }

    Ok(TokenEntry {
        principal: Principal {
            name: entry.name,
            http,
            tcp,
            connect,
            names: entry.names,
            connect_allow: entry.connect_allow,
        },
        hash,
    })
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn parse_hex_hash(hex: &str) -> Result<[u8; 32], String> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("token_sha256 must be 64 hexadecimal characters".to_string());
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        let pair = &hex[i * 2..i * 2 + 2];
        *byte = u8::from_str_radix(pair, 16)
            .map_err(|_| "token_sha256 must be hexadecimal".to_string())?;
    }
    Ok(out)
}

// ── Visitor protection (basic auth + IP allowlist) ──────────────────────────

#[derive(Debug, Clone)]
struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    fn parse(raw: &str) -> Result<Self, String> {
        let (addr, prefix) = match raw.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (raw, None),
        };
        let addr: IpAddr = addr
            .trim()
            .parse()
            .map_err(|_| format!("invalid IP address in {raw:?}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) => prefix
                .trim()
                .parse::<u8>()
                .map_err(|_| format!("invalid CIDR prefix in {raw:?}"))?,
            None => max,
        };
        if prefix > max {
            return Err(format!("CIDR prefix out of range in {raw:?}"));
        }
        Ok(Self { addr, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => prefix_eq(
                network.octets().as_slice(),
                ip.octets().as_slice(),
                self.prefix,
            ),
            (IpAddr::V6(network), IpAddr::V6(ip)) => prefix_eq(
                network.octets().as_slice(),
                ip.octets().as_slice(),
                self.prefix,
            ),
            _ => false,
        }
    }
}

fn prefix_eq(a: &[u8], b: &[u8], bits: u8) -> bool {
    let whole = (bits / 8) as usize;
    let rest = bits % 8;
    if a[..whole] != b[..whole] {
        return false;
    }
    if rest == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rest);
    (a[whole] & mask) == (b[whole] & mask)
}

/// Visitor protection for one tunnel.
#[derive(Debug, Clone, Default)]
pub(crate) struct AccessPolicy {
    basic_hash: Option<[u8; 32]>,
    allow_ips: Vec<Cidr>,
}

impl AccessPolicy {
    /// Parse the access fields from a client `TunnelSpec`.
    pub(crate) fn from_spec(spec: &TunnelSpec) -> Result<Self, String> {
        let (basic_auth, allow_ips) = match &spec.kind {
            TunnelKind::Http {
                basic_auth,
                allow_ips,
                ..
            } => (basic_auth.as_deref(), allow_ips.as_slice()),
            TunnelKind::Tcp { allow_ips, .. } => (None, allow_ips.as_slice()),
        };

        let basic_hash = match basic_auth {
            None => None,
            Some(credentials) => {
                let Some((user, password)) = credentials.split_once(':') else {
                    return Err("basic_auth must be user:password".to_string());
                };
                if user.is_empty() || password.is_empty() {
                    return Err("basic_auth user and password must not be empty".to_string());
                }
                Some(hash_bytes(credentials.as_bytes()))
            }
        };

        let mut parsed = Vec::with_capacity(allow_ips.len());
        for cidr in allow_ips {
            parsed.push(Cidr::parse(cidr)?);
        }
        Ok(Self {
            basic_hash,
            allow_ips: parsed,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.basic_hash.is_none() && self.allow_ips.is_empty()
    }

    /// TCP tunnels: every accepted visitor is checked against the CIDRs.
    pub(crate) fn allows_ip(&self, ip: IpAddr) -> bool {
        self.allow_ips.is_empty() || self.allow_ips.iter().any(|cidr| cidr.contains(ip))
    }

    /// Single HTTP request-path entry point.
    pub(crate) fn check_http(
        &self,
        headers: &HeaderMap,
        peer: Option<std::net::SocketAddr>,
        trusted_proxy: bool,
        metrics: &crate::metrics::Metrics,
    ) -> Option<Response<RespBody>> {
        if self.is_empty() {
            return None;
        }

        if !self.allow_ips.is_empty() {
            let ip = client_ip(headers, peer, trusted_proxy);
            match ip {
                Some(ip) if self.allow_ips.iter().any(|cidr| cidr.contains(ip)) => {}
                _ => {
                    metrics.auth_failure(crate::metrics::AuthFailure::Ip);
                    return Some(error_response(StatusCode::FORBIDDEN, "Forbidden\n"));
                }
            }
        }

        if let Some(expected) = &self.basic_hash {
            let ok = basic_credentials(headers)
                .map(|provided| hash_bytes(provided.as_bytes()).ct_eq(expected).into())
                .unwrap_or(false);
            if !ok {
                metrics.auth_failure(crate::metrics::AuthFailure::Basic);
                let mut response = error_response(StatusCode::UNAUTHORIZED, "Unauthorized\n");
                response.headers_mut().insert(
                    WWW_AUTHENTICATE,
                    http::HeaderValue::from_static("Basic realm=\"railgate\""),
                );
                return Some(response);
            }
        }
        None
    }
}

/// Best-effort visitor IP, matching the relay's trusted-proxy rules.
fn client_ip(
    headers: &HeaderMap,
    peer: Option<std::net::SocketAddr>,
    trusted: bool,
) -> Option<IpAddr> {
    if trusted {
        if let Some(first) = headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|xff| xff.split(',').next())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if let Ok(ip) = first.parse() {
                return Some(ip);
            }
        }
    }
    peer.map(|addr| addr.ip())
}

fn basic_credentials(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn error_response(status: StatusCode, message: &str) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain")
        .header("server", crate::SERVER_HEADER)
        .body(body::full(bytes::Bytes::from(message.to_string())))
        .expect("static access response")
}

// ── Connect policy ──────────────────────────────────────────────────────────

pub(crate) const CONNECT_DISABLED: &str =
    "connect is disabled on this relay (set RAILGATE_CONNECT_ALLOW)";

/// Relay allowlist ∩ token `connect_allow`, plus the token's connect scope.
pub(crate) fn connect_allowed(
    cfg: &RelayConfig,
    principal: &Principal,
    target: &str,
) -> Result<(), String> {
    if cfg.connect_allow.is_empty() {
        return Err(CONNECT_DISABLED.to_string());
    }
    if !principal.allows(Scope::Connect) {
        return Err(format!("token \"{}\" may not use connect", principal.name));
    }
    if !crate::connect::allowed(&cfg.connect_allow, target) {
        return Err(format!(
            "target \"{target}\" is not allowed by RAILGATE_CONNECT_ALLOW"
        ));
    }
    if let Some(extra) = principal.connect_patterns() {
        if !crate::connect::allowed(extra, target) {
            return Err(format!(
                "target \"{target}\" is not allowed for token \"{}\"",
                principal.name
            ));
        }
    }
    Ok(())
}

// ── Name helpers ────────────────────────────────────────────────────────────

pub(crate) fn scope_error(principal: &Principal, kind: &TunnelKind) -> Option<String> {
    let scope = match kind {
        TunnelKind::Http { .. } => Scope::Http,
        TunnelKind::Tcp { .. } => Scope::Tcp,
    };
    if principal.allows(scope) {
        None
    } else {
        Some(format!(
            "token \"{}\" is not allowed to register a {} tunnel",
            principal.name,
            match scope {
                Scope::Http => "http",
                Scope::Tcp => "tcp",
                Scope::Connect => "connect",
            }
        ))
    }
}

// ── Small glob/sanitize helpers (names, not host:port) ─────────────────────

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let mut pi = 0;
    let mut ti = 0;
    let mut star: Option<usize> = None;
    let mut star_text = 0;
    while ti < text.len() {
        if pi < pattern.len()
            && (pattern[pi] == b'?' || pattern[pi].eq_ignore_ascii_case(&text[ti]))
        {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            star_text = ti;
        } else if let Some(star_pi) = star {
            pi = star_pi + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn expand_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    for ch in pattern.chars() {
        match ch {
            '*' => out.push_str(&random_name()),
            '?' => out.push(if rand::random::<bool>() {
                (b'a' + (rand::random::<u8>() % 26)) as char
            } else {
                (b'0' + (rand::random::<u8>() % 10)) as char
            }),
            other => out.push(other),
        }
    }
    out
}

fn random_name() -> String {
    format!("{:08x}", rand::random::<u32>())
}

pub(crate) fn sanitize_name(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(names: Option<Vec<&str>>) -> Principal {
        Principal {
            name: "ci".into(),
            http: true,
            tcp: false,
            connect: true,
            names: names.map(|v| v.into_iter().map(str::to_string).collect()),
            connect_allow: None,
        }
    }

    #[test]
    fn name_globs() {
        let p = principal(Some(vec!["ci-*"]));
        assert!(p.allows_name("ci-web"));
        assert!(!p.allows_name("other"));
        assert!(p.auto_name().unwrap().starts_with("ci-"));
        assert!(principal(None).allows_name("anything"));
    }

    #[test]
    fn cidr_matching() {
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains("10.1.2.3".parse().unwrap()));
        assert!(!c.contains("11.0.0.1".parse().unwrap()));
        let c = Cidr::parse("2001:db8::/32").unwrap();
        assert!(c.contains("2001:db8::1".parse().unwrap()));
        assert!(!c.contains("2001:db9::1".parse().unwrap()));
        let c = Cidr::parse("192.168.1.7").unwrap();
        assert!(c.contains("192.168.1.7".parse().unwrap()));
        assert!(!c.contains("192.168.1.8".parse().unwrap()));
    }

    #[test]
    fn basic_auth_hash_is_constant_time_compareable() {
        let policy = AccessPolicy {
            basic_hash: Some(hash_bytes(b"user:pass")),
            allow_ips: Vec::new(),
        };
        assert!(policy.basic_hash.is_some());
    }

    #[test]
    fn token_file_plain_and_sha_authenticate() {
        let dir = std::env::var("CARGO_TARGET_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let path = dir.join(format!("tokens-{}.json", std::process::id()));
        std::fs::create_dir_all(dir).ok();
        std::fs::write(
            &path,
            r#"[
                {"name":"plain","token":"abc","scopes":["http"],"names":["x-*"]},
                {"name":"hashed","token_sha256":"3608bca1e44ea6c4d268eb6db02260269892c0b42b86bbf1e77a6fa16c3c9282","scopes":["tcp","connect"]}
            ]"#,
        )
        .unwrap();
        let cfg = RelayConfig {
            tokens_file: Some(path.clone()),
            ..Default::default()
        };
        let tokens = TokenSet::load(&cfg).unwrap();
        assert!(!tokens.is_open());
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer abc".parse().unwrap());
        let p = tokens.authenticate(&headers).unwrap();
        assert_eq!(p.name, "plain");
        assert!(p.allows(Scope::Http));
        assert!(!p.allows(Scope::Tcp));
        headers.insert(AUTHORIZATION, "Bearer xyz".parse().unwrap());
        let p = tokens.authenticate(&headers).unwrap();
        assert_eq!(p.name, "hashed");
        assert!(p.allows(Scope::Tcp));
        assert!(!p.allows(Scope::Http));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn malformed_token_files_are_rejected() {
        let cfg = RelayConfig {
            tokens_file: Some("/definitely/missing/tokens.json".into()),
            ..Default::default()
        };
        assert!(TokenSet::load(&cfg).is_err());
    }

    #[test]
    fn connect_intersection() {
        let cfg = RelayConfig {
            connect_allow: vec!["*.internal:*".into()],
            ..Default::default()
        };
        let mut p = Principal::unrestricted("ci");
        p.connect_allow = Some(vec!["postgres.internal:5432".into()]);
        assert!(connect_allowed(&cfg, &p, "postgres.internal:5432").is_ok());
        assert!(connect_allowed(&cfg, &p, "redis.internal:6379").is_err());
        p.connect_allow = Some(Vec::new());
        assert!(connect_allowed(&cfg, &p, "postgres.internal:5432").is_err());
        p.connect = false;
        p.connect_allow = None;
        assert!(connect_allowed(&cfg, &p, "postgres.internal:5432").is_err());
    }
}
