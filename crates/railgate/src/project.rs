//! `railgate.yml` (or any `-c` file) parsing and validation for `railgate up`.
//!
//! ```yaml
//! relay: default
//! tunnels:
//!   web:
//!     expose: "http://localhost:3000"
//!     subdomain: my-app
//!   db:
//!     expose: "tcp://localhost:5432"
//!     remote_port: 20001
//!   api:
//!     connect: "railway://api-service:8080"
//!     listen: "127.0.0.1:8080"
//! ```

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::connect::parse_listen;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// Named relay to use; otherwise the CLI/default relay.
    #[serde(default)]
    pub relay: Option<String>,
    #[serde(default)]
    pub tunnels: BTreeMap<String, Entry>,
    /// Optional local forward proxy run alongside the tunnels.
    #[serde(default)]
    pub proxy: Option<ProjectProxy>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectProxy {
    #[serde(default)]
    pub socks5: Option<String>,
    #[serde(default)]
    pub http: Option<String>,
    #[serde(default)]
    pub auth: Option<String>,
    #[serde(default)]
    pub allow_lan: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// `http://host:port`, `https://host:port` or `tcp://host:port`.
    #[serde(default)]
    pub expose: Option<String>,
    /// Provider URI or `host:port` for reverse connect.
    #[serde(default)]
    pub connect: Option<String>,
    /// Local listener for `connect`.
    #[serde(default)]
    pub listen: Option<String>,
    #[serde(default)]
    pub subdomain: Option<String>,
    #[serde(default)]
    pub remote_port: Option<u16>,
    #[serde(default)]
    pub host_header: Option<String>,
    /// `user:password` visitor protection for http tunnels.
    #[serde(default)]
    pub basic_auth: Option<String>,
    /// Visitor IP/CIDR allowlist for http and tcp tunnels.
    #[serde(default)]
    pub allow_ips: Vec<String>,
    /// Serve the local traffic inspector for this HTTP tunnel.
    #[serde(default)]
    pub inspect: bool,
}

/// A validated tunnel from the project file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTunnel {
    Http {
        name: String,
        target: String,
        subdomain: Option<String>,
        host_header: Option<String>,
        basic_auth: Option<String>,
        allow_ips: Vec<String>,
        inspect: bool,
    },
    Tcp {
        name: String,
        target: String,
        remote_port: Option<u16>,
        allow_ips: Vec<String>,
    },
    Connect {
        name: String,
        target: String,
        listen: SocketAddr,
    },
}

pub fn load(path: &Path) -> Result<Project> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("could not read project file {}", path.display()))?;
    parse(&raw).with_context(|| format!("invalid project file {}", path.display()))
}

pub fn parse(raw: &str) -> Result<Project> {
    let project: Project =
        serde_yaml::from_str(raw).context("could not parse YAML project file")?;
    if project.tunnels.is_empty() && project.proxy.is_none() {
        bail!("project file has no tunnels and no `proxy:` block");
    }
    Ok(project)
}

/// Validate the whole file, returning tunnels in file order.
pub fn validate(project: &Project) -> Result<Vec<ParsedTunnel>> {
    if project.tunnels.is_empty() && project.proxy.is_none() {
        bail!("project file has no tunnels and no `proxy:` block");
    }
    let mut tunnels = Vec::with_capacity(project.tunnels.len());
    for (name, entry) in &project.tunnels {
        if name.trim().is_empty() {
            bail!("tunnel names must not be empty");
        }
        tunnels.push(validate_entry(name, entry)?);
    }
    Ok(tunnels)
}

fn validate_entry(name: &str, entry: &Entry) -> Result<ParsedTunnel> {
    match (&entry.expose, &entry.connect) {
        (Some(_), Some(_)) => {
            bail!("tunnel {name:?}: use exactly one of `expose` or `connect`, not both")
        }
        (None, None) => {
            bail!("tunnel {name:?}: needs either `expose` (http://localhost:3000) or `connect`")
        }
        (Some(url), None) => {
            let (scheme, target) = split_expose(url)
                .with_context(|| format!("tunnel {name:?}: invalid `expose` URL {url:?}"))?;
            match scheme {
                ExposeScheme::Http => {
                    if entry.remote_port.is_some() {
                        bail!("tunnel {name:?}: `remote_port` only applies to tcp:// tunnels");
                    }
                    Ok(ParsedTunnel::Http {
                        name: name.to_owned(),
                        target,
                        subdomain: entry.subdomain.clone().filter(|s| !s.is_empty()),
                        host_header: entry.host_header.clone().filter(|s| !s.is_empty()),
                        basic_auth: entry.basic_auth.clone().filter(|s| !s.is_empty()),
                        allow_ips: entry.allow_ips.clone(),
                        inspect: entry.inspect,
                    })
                }
                ExposeScheme::Tcp => {
                    if entry.subdomain.is_some() {
                        bail!("tunnel {name:?}: `subdomain` only applies to http tunnels");
                    }
                    if entry.host_header.is_some() {
                        bail!("tunnel {name:?}: `host_header` only applies to http tunnels");
                    }
                    if entry.basic_auth.is_some() {
                        bail!("tunnel {name:?}: `basic_auth` only applies to http tunnels");
                    }
                    if entry.inspect {
                        bail!("tunnel {name:?}: `inspect` only applies to http tunnels");
                    }
                    if entry.remote_port == Some(0) {
                        bail!("tunnel {name:?}: `remote_port` must be greater than zero");
                    }
                    Ok(ParsedTunnel::Tcp {
                        name: name.to_owned(),
                        target,
                        remote_port: entry.remote_port,
                        allow_ips: entry.allow_ips.clone(),
                    })
                }
            }
        }
        (None, Some(target)) => {
            let target = target.trim();
            if target.is_empty() {
                bail!("tunnel {name:?}: `connect` target must not be empty");
            }
            if entry.subdomain.is_some()
                || entry.remote_port.is_some()
                || entry.host_header.is_some()
                || entry.basic_auth.is_some()
                || !entry.allow_ips.is_empty()
                || entry.inspect
            {
                bail!(
                    "tunnel {name:?}: `subdomain`, `remote_port`, `host_header`, `basic_auth`, `allow_ips` and `inspect` do not apply to `connect`"
                );
            }
            let listen = entry.listen.as_deref().ok_or_else(|| {
                anyhow::anyhow!("tunnel {name:?}: `connect` needs a `listen` address")
            })?;
            let listen = parse_listen(listen)
                .with_context(|| format!("tunnel {name:?}: invalid `listen` address"))?;
            Ok(ParsedTunnel::Connect {
                name: name.to_owned(),
                target: target.to_owned(),
                listen,
            })
        }
    }
}

enum ExposeScheme {
    Http,
    Tcp,
}

fn split_expose(url: &str) -> Result<(ExposeScheme, String)> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").ok_or_else(|| {
        anyhow::anyhow!("expected http://host:port, https://host:port or tcp://host:port")
    })?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => ExposeScheme::Http,
        "tcp" => ExposeScheme::Tcp,
        other => bail!("unsupported expose scheme {other:?}"),
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        bail!("missing host:port");
    }
    if rest.contains('/') {
        bail!("expected host:port, not a path");
    }
    validate_host_port(rest)?;
    Ok((scheme, rest.to_owned()))
}

/// Validate `host:port` without doing DNS resolution.
pub fn validate_host_port(input: &str) -> Result<()> {
    if input.contains(char::is_whitespace) {
        bail!("`{input}` contains whitespace");
    }
    let (host, port) = if let Some(rest) = input.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| anyhow::anyhow!("`{input}` has an unterminated IPv6 address"))?;
        let host = &rest[..end];
        let port = rest[end + 1..]
            .strip_prefix(':')
            .ok_or_else(|| anyhow::anyhow!("`{input}` is missing a port"))?;
        (host, port)
    } else {
        input
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("`{input}` is missing a port (expected host:port)"))?
    };
    if host.is_empty() {
        bail!("`{input}` has an empty host");
    }
    let port: u16 = port
        .parse()
        .map_err(|_| anyhow::anyhow!("`{input}` has an invalid port"))?;
    if port == 0 {
        bail!("`{input}` has port 0");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> &'static str {
        r#"
relay: prod
tunnels:
  web:
    expose: "http://localhost:3000"
    subdomain: my-app
    host_header: localhost:3000
  db:
    expose: "tcp://localhost:5432"
    remote_port: 20001
  api:
    connect: "railway://api-service:8080"
    listen: "127.0.0.1:8080"
"#
    }

    #[test]
    fn parses_all_tunnel_kinds() {
        let project = parse(sample()).unwrap();
        assert_eq!(project.relay.as_deref(), Some("prod"));
        let tunnels = validate(&project).unwrap();
        assert_eq!(tunnels.len(), 3);
        // BTreeMap order is deterministic (alphabetical by tunnel name).
        assert_eq!(
            tunnels[0],
            ParsedTunnel::Connect {
                name: "api".into(),
                target: "railway://api-service:8080".into(),
                listen: "127.0.0.1:8080".parse().unwrap(),
            }
        );
        assert_eq!(
            tunnels[1],
            ParsedTunnel::Tcp {
                name: "db".into(),
                target: "localhost:5432".into(),
                remote_port: Some(20001),
                allow_ips: Vec::new(),
            }
        );
        assert_eq!(
            tunnels[2],
            ParsedTunnel::Http {
                name: "web".into(),
                target: "localhost:3000".into(),
                subdomain: Some("my-app".into()),
                host_header: Some("localhost:3000".into()),
                basic_auth: None,
                allow_ips: Vec::new(),
                inspect: false,
            }
        );
    }

    #[test]
    fn parses_per_tunnel_access_fields() {
        let project = parse(
            r#"
tunnels:
  web:
    expose: "http://localhost:3000"
    basic_auth: "user:pass"
    allow_ips: ["203.0.113.0/24", "10.0.0.0/8"]
  db:
    expose: "tcp://localhost:5432"
    allow_ips: ["10.0.0.0/8"]
"#,
        )
        .unwrap();
        let tunnels = validate(&project).unwrap();
        match &tunnels[0] {
            ParsedTunnel::Tcp { allow_ips, .. } => {
                assert_eq!(allow_ips, &vec!["10.0.0.0/8".to_string()]);
            }
            other => panic!("unexpected tunnel: {other:?}"),
        }
        match &tunnels[1] {
            ParsedTunnel::Http {
                basic_auth,
                allow_ips,
                ..
            } => {
                assert_eq!(basic_auth.as_deref(), Some("user:pass"));
                assert_eq!(
                    allow_ips,
                    &vec!["203.0.113.0/24".to_string(), "10.0.0.0/8".to_string()]
                );
            }
            other => panic!("unexpected tunnel: {other:?}"),
        }
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let error = parse(
            r#"
tunnels:
  web:
    expse: "http://localhost:3000"
"#,
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("expse") || error.contains("unknown field"),
            "{error}"
        );
    }

    #[test]
    fn missing_expose_or_connect_is_a_clear_error() {
        let project = parse(
            r#"
tunnels:
  web: {}
"#,
        )
        .unwrap();
        let error = validate(&project).unwrap_err().to_string();
        assert!(error.contains("web"), "{error}");
        assert!(error.contains("expose"), "{error}");
        assert!(error.contains("connect"), "{error}");
    }

    #[test]
    fn rejects_fields_that_do_not_apply() {
        let project = parse(
            r#"
tunnels:
  web:
    expose: "http://localhost:3000"
    remote_port: 1234
"#,
        )
        .unwrap();
        assert!(validate(&project)
            .unwrap_err()
            .to_string()
            .contains("remote_port"));

        let project = parse(
            r#"
tunnels:
  db:
    expose: "tcp://localhost:5432"
    subdomain: nope
"#,
        )
        .unwrap();
        assert!(validate(&project)
            .unwrap_err()
            .to_string()
            .contains("subdomain"));
    }

    #[test]
    fn parses_proxy_block() {
        let project = parse(
            r#"
proxy:
  socks5: 127.0.0.1:1080
  http: 127.0.0.1:8080
  auth: "user:pass"
  allow_lan: false
"#,
        )
        .unwrap();
        let proxy = project.proxy.as_ref().unwrap();
        assert_eq!(proxy.socks5.as_deref(), Some("127.0.0.1:1080"));
        assert_eq!(proxy.http.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(proxy.auth.as_deref(), Some("user:pass"));
        assert!(!proxy.allow_lan);
        assert!(validate(&project).unwrap().is_empty());
    }

    #[test]
    fn inspect_only_applies_to_http_tunnels() {
        let project = parse(
            r#"
tunnels:
  web:
    expose: "http://localhost:3000"
    inspect: true
"#,
        )
        .unwrap();
        match &validate(&project).unwrap()[0] {
            ParsedTunnel::Http { inspect, .. } => assert!(*inspect),
            other => panic!("unexpected tunnel: {other:?}"),
        }

        let project = parse(
            r#"
tunnels:
  db:
    expose: "tcp://localhost:5432"
    inspect: true
"#,
        )
        .unwrap();
        assert!(validate(&project)
            .unwrap_err()
            .to_string()
            .contains("inspect"));
    }

    #[test]
    fn connect_requires_listen() {
        let project = parse(
            r#"
tunnels:
  api:
    connect: "railway://api:8080"
"#,
        )
        .unwrap();
        assert!(validate(&project)
            .unwrap_err()
            .to_string()
            .contains("listen"));
    }

    #[test]
    fn expose_requires_scheme_and_host_port() {
        let project = parse(
            r#"
tunnels:
  web:
    expose: "localhost:3000"
"#,
        )
        .unwrap();
        assert!(validate(&project).is_err());

        let project = parse(
            r#"
tunnels:
  web:
    expose: "http://localhost"
"#,
        )
        .unwrap();
        assert!(validate(&project).is_err());
    }
}
