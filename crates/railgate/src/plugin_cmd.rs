//! `railgate plugin list|path|install`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use railgate_plugin::host::{find_plugin, list_plugins, plugins_dir, NoopUi, PluginProcess};
use railgate_plugin::types::{Capability, InitializeResult};
use sha2::{Digest, Sha256};

use crate::plugin_manifest;
use crate::ui::{print_success, print_table, Style};

pub async fn list(style: Style) -> Result<()> {
    let plugins = list_plugins();
    if plugins.is_empty() {
        println!("  {}", style.dim("no railgate plugins found"));
        println!();
        print_search_paths(style);
        return Ok(());
    }

    let mut rows = Vec::new();
    for plugin in plugins {
        let ui: Arc<dyn railgate_plugin::PluginUi> = Arc::new(NoopUi);
        let path = plugin.path.clone();
        let result = tokio::time::timeout(Duration::from_secs(5), async move {
            let process = PluginProcess::spawn(&path, ui).await?;
            let info = process.initialize().await?;
            let _ = process.shutdown().await;
            Ok::<_, railgate_plugin::PluginError>(info)
        })
        .await;

        let (version, capabilities) = match result {
            Ok(Ok(info)) => (info.version.clone(), capabilities_label(&info)),
            Ok(Err(err)) => ("?".to_owned(), format!("error: {err}")),
            Err(_) => (
                "?".to_owned(),
                "error: initialize timed out after 5s".to_owned(),
            ),
        };
        rows.push(vec![
            plugin.name,
            version,
            capabilities,
            plugin.path.display().to_string(),
        ]);
    }

    print_table(
        style,
        2,
        &["NAME", "VERSION", "CAPABILITIES", "PATH"],
        &rows,
    );
    println!();
    print_search_paths(style);
    Ok(())
}

pub fn path(style: Style) -> Result<()> {
    print_search_paths(style);
    Ok(())
}

/// First-party plugins that can be installed from a railgate release.
pub fn is_first_party(name: &str) -> bool {
    matches!(name, "cloudflare" | "namecheap" | "railway")
}

/// Install a plugin. A bare first-party name (`cloudflare`, `namecheap`,
/// `railway`) installs that component from the release matching the running
/// CLI; anything else is treated as a local executable path or http(s) URL.
pub async fn install(
    style: Style,
    source: String,
    sha256: Option<String>,
    version: Option<String>,
) -> Result<()> {
    let source = source.trim().to_owned();
    if source.is_empty() {
        bail!("expected a plugin name, a `railgate-<name>` executable, or an http(s) URL");
    }

    if is_first_party(&source) && !source.contains(['/', '\\']) && !is_http_url(&source) {
        if sha256.is_some() {
            bail!(
                "--sha256 applies to path/URL installs; release assets use manifest.json checksums"
            );
        }
        return install_release_named(style, &source, version.as_deref()).await;
    }
    if version.is_some() {
        bail!("--version applies to first-party release installs (cloudflare, namecheap, railway)");
    }

    let name = plugin_name_from_source(&source)?;
    let expected_hash = sha256.as_deref().map(parse_sha256).transpose()?;

    let source_record = if is_http_url(&source) {
        format!("url:{source}")
    } else {
        if source.contains("://") {
            bail!("unsupported URL scheme; only http:// and https:// downloads are supported");
        }
        let absolute = std::fs::canonicalize(&source).unwrap_or_else(|_| PathBuf::from(&source));
        format!("path:{}", absolute.display())
    };
    let bytes = if is_http_url(&source) {
        download(&source).await?
    } else {
        std::fs::read(&source)
            .with_context(|| format!("could not read plugin executable {source:?}"))?
    };
    let installed_sha256 = sha256_hex(&bytes);

    if let Some(expected) = expected_hash {
        let actual = sha256_hex(&bytes);
        if actual != expected {
            bail!("sha256 mismatch: expected {expected}, got {actual}");
        }
    }

    install_verified(style, &name, bytes, source_record, installed_sha256, None).await
}

/// Install a first-party plugin from a release manifest.
pub async fn install_release_named(style: Style, name: &str, version: Option<&str>) -> Result<()> {
    if !is_first_party(name) {
        bail!("{name:?} is not a first-party plugin (cloudflare, namecheap, railway)");
    }
    let (release_version, bytes, sha256) =
        crate::upgrade::release_plugin_bytes(name, version).await?;
    install_verified(
        style,
        name,
        bytes,
        plugin_manifest::SOURCE_RELEASE.to_owned(),
        sha256,
        Some(release_version.to_string()),
    )
    .await
}

/// Offer to install a missing first-party plugin before a command that needs
/// it (`setup --provider`, `domain add --dns`).
pub async fn ensure_plugin_installed(name: &str, style: Style) -> Result<()> {
    if find_plugin(name).is_some() {
        return Ok(());
    }
    if !is_first_party(name) {
        bail!("{}", crate::pluginutil::missing_plugin_message(name));
    }
    if !crate::ui::stdout_is_tty() || !crate::ui::stderr_is_tty() {
        bail!("{}", crate::pluginutil::missing_plugin_message(name));
    }
    let confirmed = cliclack::confirm(format!(
        "Plugin railgate-{name} is not installed. Install it from the current railgate release?"
    ))
    .initial_value(true)
    .interact()
    .context("cancelled")?;
    if !confirmed {
        bail!("plugin railgate-{name} is not installed");
    }
    install_release_named(style, name, None).await
}

async fn install_verified(
    style: Style,
    name: &str,
    bytes: Vec<u8>,
    source_record: String,
    sha256: String,
    record_version: Option<String>,
) -> Result<()> {
    let dir = plugins_dir().ok_or_else(|| {
        anyhow::anyhow!("cannot determine the user plugin directory (set HOME or XDG_CONFIG_HOME)")
    })?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("could not create plugin directory {}", dir.display()))?;
    let target = dir.join(format!("railgate-{name}"));
    let temp = dir.join(format!(".railgate-{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, &bytes).with_context(|| format!("could not write {}", temp.display()))?;
    set_executable(&temp)?;
    if target.exists() {
        std::fs::remove_file(&target)
            .with_context(|| format!("could not replace {}", target.display()))?;
    }
    std::fs::rename(&temp, &target)
        .with_context(|| format!("could not install {}", target.display()))?;

    let ui: Arc<dyn railgate_plugin::PluginUi> = Arc::new(NoopUi);
    let verify_path = target.clone();
    let verified = tokio::time::timeout(Duration::from_secs(5), async move {
        let process = PluginProcess::spawn(&verify_path, ui).await?;
        let info = process.initialize().await?;
        let _ = process.shutdown().await;
        Ok::<_, railgate_plugin::PluginError>(info)
    })
    .await;

    let info = match verified {
        Ok(Ok(info)) => info,
        Ok(Err(err)) => {
            let _ = std::fs::remove_file(&target);
            bail!("the plugin failed its initialize handshake: {err}");
        }
        Err(_) => {
            let _ = std::fs::remove_file(&target);
            bail!("the plugin did not answer initialize within 5s; not installed");
        }
    };

    plugin_manifest::record(
        &info.name,
        record_version.as_deref().unwrap_or(&info.version),
        source_record,
        sha256,
    )?;
    print_success(
        style,
        &format!(
            "installed {} {} [{}] at {}",
            info.name,
            info.version,
            capabilities_label(&info),
            target.display()
        ),
    );
    Ok(())
}

fn is_http_url(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn plugin_name_from_source(source: &str) -> Result<String> {
    let file_name = if is_http_url(source) {
        source
            .split(['?', '#'])
            .next()
            .unwrap_or(source)
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
    } else {
        Path::new(source)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
    };
    let Some(stem) = file_name.strip_prefix("railgate-") else {
        bail!(
            "plugin executable must be named `railgate-<name>` or              `railgate-<name>-<version>[.js]`, got {file_name:?}"
        );
    };
    let stem = stem
        .strip_suffix(".js")
        .or_else(|| stem.strip_suffix(".exe"))
        .unwrap_or(stem);
    // Release assets are `railgate-<name>-<semver>.js`. Strip the rightmost
    // suffix that parses as semver, leaving hyphens that belong to the name.
    let mut name = stem;
    for (index, _) in stem.match_indices('-').rev() {
        if let Ok(version) = semver::Version::parse(&stem[index + 1..]) {
            if !version.to_string().is_empty() {
                name = &stem[..index];
                break;
            }
        }
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        bail!("plugin name {name:?} must match `[a-z0-9-]+`");
    }
    Ok(name.to_owned())
}

fn parse_sha256(raw: &str) -> Result<String> {
    let hash = raw.trim().to_ascii_lowercase();
    if hash.len() != 64 || !hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("--sha256 must be 64 hexadecimal characters");
    }
    Ok(hash)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn download(url: &str) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("railgate/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("could not build HTTP client")?;
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("could not download {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("download failed: {url} returned HTTP {status}");
    }
    Ok(response
        .bytes()
        .await
        .with_context(|| format!("could not read download from {url}"))?
        .to_vec())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("could not chmod {}", path.display()))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn print_search_paths(style: Style) {
    println!("  {}", style.bold("Plugin search path:"));
    let mut printed = false;
    if let Some(dir) = std::env::var_os("RAILGATE_PLUGIN_DIR").filter(|value| !value.is_empty()) {
        println!(
            "    {}  {}",
            PathBuf::from(dir).display(),
            style.dim("$RAILGATE_PLUGIN_DIR")
        );
        printed = true;
    }
    if let Some(dir) = plugins_dir() {
        println!("    {}  {}", dir.display(), style.dim("user plugins"));
        printed = true;
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()) {
            println!("    {}", dir.display());
            printed = true;
        }
    }
    if !printed {
        println!("    {}", style.dim("(none)"));
    }
}

fn capabilities_label(info: &InitializeResult) -> String {
    if info.capabilities.is_empty() {
        return "-".to_owned();
    }
    info.capabilities
        .iter()
        .map(|capability| match capability {
            Capability::Auth => "auth",
            Capability::Deploy => "deploy",
            Capability::Domains => "domains",
            Capability::TcpEndpoints => "tcp_endpoints",
            Capability::Targets => "targets",
            Capability::Dns => "dns",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_names_from_paths_and_urls() {
        assert_eq!(
            plugin_name_from_source("/tmp/railgate-cloudflare").unwrap(),
            "cloudflare"
        );
        assert_eq!(
            plugin_name_from_source("https://example.com/bin/railgate-namecheap?raw=1").unwrap(),
            "namecheap"
        );
        assert!(plugin_name_from_source("/tmp/not-a-plugin").is_err());
        assert!(plugin_name_from_source("/tmp/railgate-").is_err());
        assert!(plugin_name_from_source("/tmp/railgate-Cloudflare").is_err());
        assert!(plugin_name_from_source("https://example.com/").is_err());
        assert_eq!(
            plugin_name_from_source("/tmp/railgate-railway-0.7.0-alpha.2.js").unwrap(),
            "railway"
        );
        assert_eq!(
            plugin_name_from_source("/tmp/railgate-my-plugin-1.2.3").unwrap(),
            "my-plugin"
        );
    }

    #[test]
    fn sha256_requires_64_hex_characters() {
        let hash = "a".repeat(64);
        assert_eq!(parse_sha256(&hash).unwrap(), hash);
        assert!(parse_sha256("abc").is_err());
        assert!(parse_sha256(&"z".repeat(64)).is_err());
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
