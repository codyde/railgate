//! Relay URL normalization.
//!
//! Users paste relay URLs in many shapes: bare `host`, `host:port`,
//! `https://…`, `wss://…`, sometimes with a trailing slash or a
//! `/_railgate/v3/connect` path. The CLI stores the `ws(s)://origin` form and
//! uses the `http(s)://origin` form for `/_railgate/whoami` and the tunnels
//! API.

use anyhow::{bail, Result};

/// Both origin forms for a relay URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedRelay {
    /// `http://` or `https://` origin (no path).
    pub http_url: String,
    /// `ws://` or `wss://` origin (no path).
    pub ws_url: String,
    /// True for localhost/127.0.0.1/[::1].
    pub is_local: bool,
}

/// Normalize any accepted relay URL form. Secure schemes are preserved;
/// a bare host defaults to secure unless it is clearly local.
pub fn normalize_relay_url(input: &str) -> Result<NormalizedRelay> {
    let raw = input.trim();
    if raw.is_empty() {
        bail!("relay URL is empty");
    }

    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => (scheme.trim().to_ascii_lowercase(), rest),
        None => (String::new(), raw),
    };
    let scheme = match scheme.as_str() {
        "" => "",
        "http" | "https" | "ws" | "wss" => scheme.as_str(),
        other => bail!(
            "unsupported relay URL scheme {other:?}; use http(s)://, ws(s)://, or a bare host"
        ),
    };

    // Keep the authority only: strip any path, query or fragment.
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .trim();
    if authority.is_empty() {
        bail!("relay URL {input:?} has no host");
    }
    if authority.contains(char::is_whitespace) {
        bail!("relay URL {input:?} contains whitespace");
    }

    let host = hostname(authority).to_ascii_lowercase();
    let is_local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]");
    let secure = match scheme {
        "https" | "wss" => true,
        "http" | "ws" => false,
        // Bare hosts default to TLS except for local development.
        _ => !is_local,
    };

    Ok(NormalizedRelay {
        http_url: format!("{}://{authority}", if secure { "https" } else { "http" }),
        ws_url: format!("{}://{authority}", if secure { "wss" } else { "ws" }),
        is_local,
    })
}

fn hostname(authority: &str) -> &str {
    // `[::1]:3000` — keep the brackets out of the comparison.
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    authority
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
        .map(|(host, _)| host)
        .unwrap_or(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_localhost_is_plain_http() {
        let relay = normalize_relay_url("localhost:3000").unwrap();
        assert_eq!(relay.http_url, "http://localhost:3000");
        assert_eq!(relay.ws_url, "ws://localhost:3000");
        assert!(relay.is_local);
    }

    #[test]
    fn bare_public_host_defaults_to_tls() {
        let relay = normalize_relay_url("relay.example.com").unwrap();
        assert_eq!(relay.http_url, "https://relay.example.com");
        assert_eq!(relay.ws_url, "wss://relay.example.com");
        assert!(!relay.is_local);
    }

    #[test]
    fn ws_and_http_forms_map_to_a_common_origin() {
        let a = normalize_relay_url("wss://relay.example.com/_railgate/v3/connect").unwrap();
        let b = normalize_relay_url("https://relay.example.com/").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.ws_url, "wss://relay.example.com");
        assert_eq!(a.http_url, "https://relay.example.com");
    }

    #[test]
    fn local_http_stays_http() {
        let relay = normalize_relay_url("http://127.0.0.1:8080/some/path").unwrap();
        assert_eq!(relay.http_url, "http://127.0.0.1:8080");
        assert_eq!(relay.ws_url, "ws://127.0.0.1:8080");
        assert!(relay.is_local);
    }

    #[test]
    fn ipv6_localhost_is_local() {
        let relay = normalize_relay_url("http://[::1]:3000").unwrap();
        assert!(relay.is_local);
        assert_eq!(relay.ws_url, "ws://[::1]:3000");
    }

    #[test]
    fn rejects_empty_and_unknown_schemes() {
        assert!(normalize_relay_url("   ").is_err());
        assert!(normalize_relay_url("ftp://relay.example.com").is_err());
        assert!(normalize_relay_url("https://").is_err());
    }
}
