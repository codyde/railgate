//! `railgate upgrade`: release resolution, CLI self-replace, plugin upgrades and
//! relay upgrades. See `docs/v2/UPGRADES.md`.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use railgate_plugin::host::plugins_dir;
use railgate_plugin::types::{Capability, DeployUpgradeParams};
use railgate_proto::PROTOCOL_VERSION;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config;
use crate::plugin_manifest;
use crate::pluginutil::{ensure_authenticated, require_capability, spawn_initialized};
use crate::relay_http::RelayHttp;
use crate::relay_url::normalize_relay_url;
use crate::ui::{print_info, print_success, print_table, print_warning, Style};

const DEFAULT_RELEASES_URL: &str = "https://api.github.com/repos/codyde/railgate/releases";
const UPDATE_CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const CHECK_UPDATES_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct UpgradeOptions {
    pub check: bool,
    pub pre: bool,
    pub version: Option<String>,
    pub yes: bool,
    pub cli: bool,
    pub plugins: bool,
    pub relays: bool,
    pub relay_name: Option<String>,
    /// Hidden test hook: replace this executable instead of the running one.
    pub exe_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseAsset {
    name: String,
    // GitHub assets carry both `url` (API endpoint) and `browser_download_url`;
    // aliasing them makes serde reject real responses as duplicate fields.
    #[serde(default)]
    browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub protocol: u32,
    #[serde(default)]
    pub min_relay_protocol: u32,
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub assets: HashMap<String, ManifestAsset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestAsset {
    pub url: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Direct,
    Npm,
    Cargo,
}

pub fn current_version() -> Result<Version> {
    Version::parse(env!("CARGO_PKG_VERSION")).context("crate version is not semver")
}

/// The relay's version from whoami. Relays before 0.7 (Node, protocol 2) don't
/// report one; they are treated as 0.6.0 so `upgrade` replaces them.
fn relay_version(whoami: &crate::relay_http::Whoami) -> Option<String> {
    whoami
        .version
        .clone()
        .or_else(|| whoami.is_v2_only().then(|| LEGACY_RELAY_VERSION.to_owned()))
}

const LEGACY_RELAY_VERSION: &str = "0.6.0";

pub fn parse_version(raw: &str) -> Result<Version> {
    Version::parse(raw.trim().trim_start_matches('v'))
        .with_context(|| format!("invalid version {raw:?}"))
}

fn parse_tag(tag: &str) -> Option<Version> {
    Version::parse(tag.trim().trim_start_matches('v')).ok()
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("railgate/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .build()
        .context("could not build HTTP client")
}

fn authorized(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    match std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
    {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

fn releases_url() -> String {
    std::env::var("RAILGATE_RELEASES_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASES_URL.to_owned())
}

pub(crate) async fn fetch_releases() -> Result<Vec<Release>> {
    let url = releases_url();
    let response = authorized(client()?.get(&url))
        .send()
        .await
        .with_context(|| format!("could not fetch releases from {url}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("releases request failed: {url} returned HTTP {status}");
    }
    response
        .json::<Vec<Release>>()
        .await
        .context("invalid releases JSON")
}

/// Pick the newest eligible release. Prereleases are skipped unless asked for;
/// `current` being a prerelease also opts in (per UPGRADES.md).
pub(crate) fn choose_release(
    releases: &[Release],
    _current: &Version,
    include_pre: bool,
    pinned: Option<&Version>,
) -> Result<(Version, Release)> {
    let mut candidates: Vec<(Version, Release)> = releases
        .iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            let version = parse_tag(&release.tag_name)?;
            match pinned {
                Some(pinned) if &version != pinned => None,
                Some(_) => Some((version, release.clone())),
                None if !include_pre && (release.prerelease || !version.pre.is_empty()) => None,
                None => Some((version, release.clone())),
            }
        })
        .collect();
    if candidates.is_empty() {
        match pinned {
            Some(version) => bail!("no release found for version {version}"),
            None => bail!("no eligible releases found"),
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(candidates.pop().expect("non-empty"))
}

async fn fetch_manifest(release: &Release) -> Result<Manifest> {
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == "manifest.json")
        .ok_or_else(|| {
            anyhow::anyhow!("release {} has no manifest.json asset", release.tag_name)
        })?;
    let response = authorized(client()?.get(&asset.browser_download_url))
        .send()
        .await
        .with_context(|| format!("could not download {}", asset.browser_download_url))?;
    if !response.status().is_success() {
        bail!(
            "manifest download failed: {} returned HTTP {}",
            asset.browser_download_url,
            response.status()
        );
    }
    response
        .json::<Manifest>()
        .await
        .context("invalid manifest.json")
}

/// Resolve a release manifest for the running version (or an explicit
/// version) — used by `plugin install <first-party-name>`.
pub(crate) async fn release_manifest_for(pinned: Option<&str>) -> Result<(Version, Manifest)> {
    let target = match pinned {
        Some(raw) => parse_version(raw)?,
        None => current_version()?,
    };
    let releases = fetch_releases().await?;
    let (_, release) = choose_release(&releases, &target, true, Some(&target))?;
    let manifest = fetch_manifest(&release).await?;
    let manifest_version = parse_version(&manifest.version)?;
    Ok((manifest_version, manifest))
}

/// Download one first-party plugin's bytes from a release and verify the
/// manifest checksums. Returns `(release_version, bytes, sha256)`.
pub(crate) async fn release_plugin_bytes(
    name: &str,
    pinned: Option<&str>,
) -> Result<(Version, Vec<u8>, String)> {
    let (version, manifest) = release_manifest_for(pinned).await?;
    if name == "railway" {
        let asset = manifest
            .assets
            .get("railway-plugin")
            .ok_or_else(|| anyhow::anyhow!("manifest has no railway-plugin asset"))?;
        let bytes = download_verified(asset).await?;
        let sha = sha256_hex(&bytes);
        return Ok((version, bytes, sha));
    }
    let platform =
        platform_target().ok_or_else(|| anyhow::anyhow!("no release asset for this platform"))?;
    let asset = manifest
        .assets
        .get(platform)
        .ok_or_else(|| anyhow::anyhow!("manifest has no asset for {platform}"))?;
    let archive = download_verified(asset).await?;
    let temp = tempfile::Builder::new()
        .prefix("railgate-plugin-release-")
        .tempdir()
        .context("could not create plugin download directory")?;
    extract_archive(&archive, &asset.url, temp.path())?;
    let file_name = format!("railgate-{name}");
    let path = find_file(temp.path(), &file_name)
        .ok_or_else(|| anyhow::anyhow!("release archive has no {file_name}"))?;
    let bytes = std::fs::read(path)?;
    let sha = sha256_hex(&bytes);
    Ok((version, bytes, sha))
}

async fn download_verified(asset: &ManifestAsset) -> Result<Vec<u8>> {
    let response = authorized(client()?.get(&asset.url))
        .send()
        .await
        .with_context(|| format!("could not download {}", asset.url))?;
    if !response.status().is_success() {
        bail!(
            "download failed: {} returned HTTP {}",
            asset.url,
            response.status()
        );
    }
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("could not read {}", asset.url))?
        .to_vec();
    let actual = sha256_hex(&bytes);
    let expected = asset.sha256.trim().to_ascii_lowercase();
    if actual != expected {
        bail!(
            "sha256 mismatch for {}: expected {expected}, got {actual}",
            asset.url
        );
    }
    Ok(bytes)
}

pub fn platform_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

pub fn install_kind(path: &Path) -> InstallKind {
    let text = path.to_string_lossy().replace('\\', "/");
    if text.split('/').any(|part| part == "node_modules") {
        return InstallKind::Npm;
    }
    if text.contains("/.cargo/bin/") || text.ends_with("/.cargo/bin/railgate") {
        return InstallKind::Cargo;
    }
    InstallKind::Direct
}

fn executable_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = std::env::var_os("RAILGATE_EXE_PATH").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    std::env::current_exe().context("could not determine the running executable")
}

fn extract_archive(bytes: &[u8], url: &str, destination: &Path) -> Result<()> {
    let is_zip = url.to_ascii_lowercase().ends_with(".zip") || bytes.starts_with(b"PK\x03\x04");
    if is_zip {
        let mut archive =
            zip::ZipArchive::new(Cursor::new(bytes)).context("invalid zip archive")?;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).context("reading zip entry")?;
            let Some(name) = entry.enclosed_name() else {
                continue;
            };
            let path = destination.join(name);
            if entry.is_dir() {
                std::fs::create_dir_all(&path)?;
                continue;
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = std::fs::File::create(&path)?;
            std::io::copy(&mut entry, &mut file)?;
            set_executable_if_binary(&path)?;
        }
        return Ok(());
    }
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    archive
        .unpack(destination)
        .context("invalid tar.gz archive")?;
    Ok(())
}

fn set_executable_if_binary(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        std::fs::set_permissions(path, permissions)?;
    }
    let _ = path;
    Ok(())
}

fn find_file(root: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().and_then(|file| file.to_str()) == Some(name) && path.is_file() {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        }
    }
    None
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn replace_executable(current: &Path, replacement: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent = current
            .parent()
            .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", current.display()))?;
        let temp = parent.join(format!(".railgate-upgrade.{}.tmp", std::process::id()));
        std::fs::copy(replacement, &temp)
            .with_context(|| format!("could not stage {}", temp.display()))?;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&temp, current)
            .with_context(|| format!("could not replace {}", current.display()))?;
    }
    #[cfg(windows)]
    {
        self_replace::self_replace(replacement)
            .with_context(|| format!("could not replace {}", current.display()))?;
    }
    Ok(())
}

fn safe_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn write_plugin_bytes(name: &str, bytes: &[u8]) -> Result<()> {
    if !safe_plugin_name(name) {
        bail!("refusing unsafe plugin name {name:?}");
    }
    let dir = plugins_dir().ok_or_else(|| {
        anyhow::anyhow!("cannot determine the plugin directory (set HOME or XDG_CONFIG_HOME)")
    })?;
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(format!("railgate-{name}"));
    let temp = dir.join(format!(".railgate-{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))?;
    }
    if target.exists() {
        std::fs::remove_file(&target)?;
    }
    std::fs::rename(&temp, &target)?;
    Ok(())
}

pub async fn run(style: Style, options: UpgradeOptions) -> Result<i32> {
    let current = current_version()?;
    let include_pre = options.pre || !current.pre.is_empty();
    let pinned = options.version.as_deref().map(parse_version).transpose()?;
    let releases = fetch_releases().await?;
    let (_release_version, release) =
        choose_release(&releases, &current, include_pre, pinned.as_ref())?;
    let manifest = fetch_manifest(&release).await?;
    let target = parse_version(&manifest.version).context("manifest version is not semver")?;
    if manifest.protocol != PROTOCOL_VERSION {
        bail!(
            "release {} uses protocol {}, but this CLI speaks protocol {}",
            target,
            manifest.protocol,
            PROTOCOL_VERSION
        );
    }
    if manifest.min_relay_protocol > manifest.protocol {
        bail!(
            "manifest requires relay protocol {} but declares protocol {}",
            manifest.min_relay_protocol,
            manifest.protocol
        );
    }

    let explicit = options.cli || options.plugins || options.relays;
    let do_cli = !explicit || options.cli;
    let do_plugins = !explicit || options.plugins;
    let do_relays = !explicit || options.relays;

    if options.check {
        return check(
            style, &options, &current, &target, do_cli, do_plugins, do_relays,
        )
        .await;
    }

    let exe = executable_path(options.exe_path.as_deref())?;
    let mut changed = false;
    if do_cli {
        changed |= upgrade_cli(style, &exe, &current, &target, &manifest).await?;
    }
    if do_plugins {
        changed |= upgrade_plugins(style, &target, &manifest).await?;
    }
    if do_relays {
        changed |= upgrade_relays(style, &options, &target, &manifest).await?;
    }
    if !changed {
        print_info(style, &format!("railgate {} is already current", current));
    }
    Ok(0)
}

async fn upgrade_cli(
    style: Style,
    exe: &Path,
    current: &Version,
    target: &Version,
    manifest: &Manifest,
) -> Result<bool> {
    if target <= current {
        print_info(style, &format!("cli {current} is up to date"));
        return Ok(false);
    }
    match install_kind(exe) {
        InstallKind::Npm => {
            print_info(style, "this railgate came from npm; upgrade with:");
            println!("  {}", style.bold(&format!("npm i -g railgate@{target}")));
            return Ok(true);
        }
        InstallKind::Cargo => {
            print_info(style, "this railgate came from cargo; upgrade with:");
            println!(
                "  {}",
                style.bold(&format!(
                    "cargo install --git https://github.com/codyde/railgate --tag v{target} --locked railgate"
                ))
            );
            return Ok(true);
        }
        InstallKind::Direct => {}
    }
    let platform =
        platform_target().ok_or_else(|| anyhow::anyhow!("no release asset for this platform"))?;
    let asset = manifest
        .assets
        .get(platform)
        .ok_or_else(|| anyhow::anyhow!("manifest has no asset for {platform}"))?;
    let bytes = download_verified(asset).await?;
    let temp = tempfile::Builder::new()
        .prefix("railgate-upgrade-")
        .tempdir()
        .context("could not create upgrade temporary directory")?;
    extract_archive(&bytes, &asset.url, temp.path())?;
    let binary_name = if cfg!(windows) {
        "railgate.exe"
    } else {
        "railgate"
    };
    let new_binary = find_file(temp.path(), binary_name)
        .ok_or_else(|| anyhow::anyhow!("archive did not contain {binary_name}"))?;
    replace_executable(exe, &new_binary)?;
    print_success(style, &format!("upgraded railgate {current} → {target}"));
    Ok(true)
}

async fn upgrade_plugins(style: Style, target: &Version, manifest: &Manifest) -> Result<bool> {
    let mut installed = plugin_manifest::load()?;
    if installed.plugins.is_empty() {
        print_info(
            style,
            "no plugins installed through `railgate plugin install`",
        );
        return Ok(false);
    }

    let mut needed_rust = false;
    let mut needed_railway = false;
    for plugin in &installed.plugins {
        if !plugin_manifest::is_release(&plugin.source) {
            continue;
        }
        let version = Version::parse(&plugin.version).ok();
        if version.as_ref().is_some_and(|version| version >= target) {
            continue;
        }
        if plugin.name == "railway" {
            needed_railway = true;
        } else {
            needed_rust = true;
        }
    }
    if !needed_rust && !needed_railway {
        print_info(style, &format!("plugins are up to date ({target})"));
        return Ok(false);
    }

    let mut archive_dir = None;
    let mut changed = false;
    if needed_rust {
        let platform = platform_target()
            .ok_or_else(|| anyhow::anyhow!("no release asset for this platform"))?;
        let asset = manifest
            .assets
            .get(platform)
            .ok_or_else(|| anyhow::anyhow!("manifest has no asset for {platform}"))?;
        let bytes = download_verified(asset).await?;
        let temp = tempfile::Builder::new()
            .prefix("railgate-plugins-")
            .tempdir()
            .context("could not create plugin temporary directory")?;
        extract_archive(&bytes, &asset.url, temp.path())?;
        archive_dir = Some(temp);
    }

    let railway_asset = manifest.assets.get("railway-plugin");
    for plugin in &mut installed.plugins {
        if !plugin_manifest::is_release(&plugin.source) {
            print_info(
                style,
                &format!("left plugin {} alone ({})", plugin.name, plugin.source),
            );
            continue;
        }
        let version = Version::parse(&plugin.version).ok();
        if version.as_ref().is_some_and(|version| version >= target) {
            continue;
        }
        if plugin.name == "railway" {
            let Some(asset) = railway_asset else {
                print_warning(style, "manifest has no railway-plugin asset");
                continue;
            };
            let bytes = download_verified(asset).await?;
            write_plugin_bytes("railway", &bytes)?;
            plugin.version = target.to_string();
            plugin.sha256 = sha256_hex(&bytes);
            changed = true;
            print_success(style, &format!("upgraded plugin railway → {target}"));
            continue;
        }

        if !safe_plugin_name(&plugin.name) {
            print_warning(
                style,
                &format!("refusing unsafe plugin name {:?}", plugin.name),
            );
            continue;
        }
        let Some(dir) = archive_dir.as_ref() else {
            continue;
        };
        let file_name = format!("railgate-{}", plugin.name);
        let Some(source) = find_file(dir.path(), &file_name) else {
            print_warning(
                style,
                &format!("release archive has no {file_name}; left unchanged"),
            );
            continue;
        };
        let bytes = std::fs::read(&source)?;
        write_plugin_bytes(&plugin.name, &bytes)?;
        plugin.version = target.to_string();
        plugin.sha256 = sha256_hex(&bytes);
        changed = true;
        print_success(
            style,
            &format!("upgraded plugin {} → {target}", plugin.name),
        );
    }
    if changed {
        plugin_manifest::save(&installed)?;
    }
    Ok(changed)
}

async fn upgrade_relays(
    style: Style,
    options: &UpgradeOptions,
    target: &Version,
    manifest: &Manifest,
) -> Result<bool> {
    let config = config::load()?;
    let relays: Vec<(String, config::RelayConfig)> = match &options.relay_name {
        Some(name) => match config.relays.get(name) {
            Some(relay) => vec![(name.clone(), relay.clone())],
            None => bail!("no relay named {name:?}"),
        },
        None => config
            .relays
            .iter()
            .map(|(name, relay)| (name.clone(), relay.clone()))
            .collect(),
    };
    if relays.is_empty() {
        print_info(style, "no relays configured");
        return Ok(false);
    }

    let image = manifest
        .image
        .clone()
        .unwrap_or_else(|| format!("ghcr.io/codyde/railgate-relay:{target}"));
    let mut changed = false;
    for (name, relay) in relays {
        let http_url = match normalize_relay_url(&relay.url) {
            Ok(relay) => relay.http_url,
            Err(error) => {
                print_warning(style, &format!("relay {name}: invalid URL: {error}"));
                continue;
            }
        };
        let client =
            RelayHttp::new(&http_url, relay.token.as_deref()).map_err(anyhow::Error::msg)?;
        let whoami = match client.whoami(Duration::from_secs(5)).await {
            Ok(whoami) => whoami,
            Err(error) => {
                print_warning(style, &format!("relay {name}: {error}"));
                continue;
            }
        };
        let version_text = relay_version(&whoami);
        let Some(version_text) = version_text.as_deref() else {
            print_warning(style, &format!("relay {name}: whoami has no version"));
            continue;
        };
        let version = match parse_version(version_text) {
            Ok(version) => version,
            Err(error) => {
                print_warning(style, &format!("relay {name}: {error}"));
                continue;
            }
        };
        if version >= *target {
            print_info(style, &format!("relay {name} {version} is up to date"));
            continue;
        }
        println!(
            "  relay {} {} → {}",
            style.bold(&name),
            version,
            style.green(&target.to_string())
        );

        if !options.yes {
            let confirmed = cliclack::confirm(format!("Upgrade relay {name} to {target}?"))
                .initial_value(false)
                .interact()
                .context("cancelled")?;
            if !confirmed {
                print_info(style, &format!("skipped relay {name}"));
                continue;
            }
        }

        let (Some(provider), Some(provider_ref)) =
            (relay.provider.as_deref(), relay.provider_ref.as_ref())
        else {
            print_manual_relay_instructions(style, &image, target);
            changed = true;
            continue;
        };
        let (process, info) = spawn_initialized(provider, style).await?;
        let result = async {
            require_capability(&info, Capability::Deploy, "deploy/upgrade")?;
            ensure_authenticated(&process, &info).await?;
            process
                .deploy_upgrade(DeployUpgradeParams {
                    provider_ref: provider_ref.clone(),
                    version: Some(target.to_string()),
                    image: Some(image.clone()),
                })
                .await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = process.shutdown().await;
        result?;
        print_success(
            style,
            &format!("relay {name} upgrade requested via {provider}"),
        );
        changed = true;
    }
    Ok(changed)
}

fn print_manual_relay_instructions(style: Style, image: &str, target: &Version) {
    println!();
    println!(
        "  {}",
        style.bold(&format!(
            "Relay {target} is self-hosted; upgrade it manually:"
        ))
    );
    println!("    docker pull {image}");
    println!("    docker stop railgate && docker rm railgate && docker run -d --name railgate \\");
    println!("      -p 3000:3000 -v railgate-data:/data {image}");
    println!("    # systemd: replace the railgate binary, then `systemctl restart railgate`");
    println!();
}

async fn check(
    style: Style,
    options: &UpgradeOptions,
    current: &Version,
    target: &Version,
    do_cli: bool,
    do_plugins: bool,
    do_relays: bool,
) -> Result<i32> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut upgradable = false;

    if do_cli {
        let state = if target > current {
            upgradable = true;
            "upgrade available"
        } else {
            "up to date"
        };
        rows.push(vec![
            "cli".to_owned(),
            current.to_string(),
            target.to_string(),
            state.to_owned(),
        ]);
    }

    if do_plugins {
        let installed = plugin_manifest::load()?;
        for plugin in installed.plugins {
            let current_version = Version::parse(&plugin.version)
                .map(|version| version.to_string())
                .unwrap_or_else(|_| plugin.version.clone());
            let (available, state) = if plugin_manifest::is_release(&plugin.source) {
                if Version::parse(&plugin.version)
                    .map(|version| version < *target)
                    .unwrap_or(true)
                {
                    upgradable = true;
                    (target.to_string(), "upgrade available")
                } else {
                    (target.to_string(), "up to date")
                }
            } else {
                ("-".to_owned(), "left alone (path/url)")
            };
            rows.push(vec![
                format!("plugin:{}", plugin.name),
                current_version,
                available,
                state.to_owned(),
            ]);
        }
    }

    if do_relays {
        let config = config::load()?;
        let relays: Vec<(String, config::RelayConfig)> = match &options.relay_name {
            Some(name) => config
                .relays
                .get(name)
                .cloned()
                .map(|relay| vec![(name.clone(), relay)])
                .unwrap_or_default(),
            None => config
                .relays
                .iter()
                .map(|(name, relay)| (name.clone(), relay.clone()))
                .collect(),
        };
        for (name, relay) in relays {
            let (current_version, state) = match normalize_relay_url(&relay.url) {
                Ok(url) => {
                    let client = RelayHttp::new(&url.http_url, relay.token.as_deref())
                        .map_err(anyhow::Error::msg)?;
                    match client.whoami(Duration::from_secs(5)).await {
                        Ok(whoami) => match relay_version(&whoami).as_deref() {
                            Some(text) => match parse_version(text) {
                                Ok(version) if version < *target => {
                                    upgradable = true;
                                    (
                                        version.to_string(),
                                        if relay.provider.is_some() {
                                            "upgrade available (provider)"
                                        } else {
                                            "upgrade available (manual)"
                                        },
                                    )
                                }
                                Ok(version) => (version.to_string(), "up to date"),
                                Err(_) => (text.to_owned(), "unknown version"),
                            },
                            None => ("-".to_owned(), "unknown version"),
                        },
                        Err(error) => {
                            print_warning(style, &format!("relay {name}: {error}"));
                            ("-".to_owned(), "unreachable")
                        }
                    }
                }
                Err(_) => ("-".to_owned(), "invalid URL"),
            };
            rows.push(vec![
                format!("relay:{name}"),
                current_version,
                target.to_string(),
                state.to_owned(),
            ]);
        }
    }

    if rows.is_empty() {
        print_info(style, "no components to check");
        return Ok(0);
    }
    print_table(
        style,
        2,
        &["COMPONENT", "CURRENT", "AVAILABLE", "STATUS"],
        &rows,
    );
    if upgradable {
        println!();
        print_info(style, "run `railgate upgrade` to apply (exit 10)");
        Ok(10)
    } else {
        Ok(0)
    }
}

// ── Update notices ──────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct NoticeCache {
    checked_at: u64,
    latest: String,
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })?;
    Some(base.join("railgate").join("update-check.json"))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn update_check_disabled() -> bool {
    std::env::var("RAILGATE_NO_UPDATE_CHECK")
        .map(|value| value == "1")
        .unwrap_or(false)
}

/// Spawn the non-blocking 24h update check. Intended only for interactive
/// commands; callers must skip non-TTY output.
pub fn spawn_update_notice(style: Style) {
    if update_check_disabled() || !crate::ui::stdout_is_tty() {
        return;
    }
    tokio::spawn(async move {
        let _ = update_notice(style).await;
    });
}

async fn update_notice(style: Style) -> Result<()> {
    let current = current_version()?;
    if let Some(path) = cache_path() {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(cache) = serde_json::from_str::<NoticeCache>(&raw) {
                if now_secs().saturating_sub(cache.checked_at) < UPDATE_CACHE_MAX_AGE.as_secs() {
                    if let Ok(latest) = Version::parse(&cache.latest) {
                        if latest > current {
                            print_notice_line(style, &latest);
                        }
                    }
                    return Ok(());
                }
            }
        }
    }

    let include_pre = !current.pre.is_empty();
    let releases = match tokio::time::timeout(CHECK_UPDATES_TIMEOUT, fetch_releases()).await {
        Ok(Ok(releases)) => releases,
        _ => return Ok(()),
    };
    let Ok((latest, _)) = choose_release(&releases, &current, include_pre, None) else {
        return Ok(());
    };
    if let Some(path) = cache_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string(&NoticeCache {
            checked_at: now_secs(),
            latest: latest.to_string(),
        }) {
            let _ = std::fs::write(path, json);
        }
    }
    if latest > current {
        print_notice_line(style, &latest);
    }
    Ok(())
}

fn print_notice_line(style: Style, latest: &Version) {
    println!(
        "  {}",
        style.dim(&format!(
            "railgate {latest} is available — run railgate upgrade"
        ))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, prerelease: bool, draft: bool) -> Release {
        Release {
            tag_name: tag.into(),
            draft,
            prerelease,
            assets: Vec::new(),
        }
    }

    #[test]
    fn semver_prerelease_selection_uses_real_ordering() {
        let releases = vec![
            release("v1.2.0", false, false),
            release("v1.3.0-alpha.1", true, false),
            release("v1.2.1", false, false),
            release("v9.0.0", false, true),
        ];
        let current = Version::parse("1.2.0").unwrap();
        let (stable, _) = choose_release(&releases, &current, false, None).unwrap();
        assert_eq!(stable, Version::parse("1.2.1").unwrap());
        let (pre, _) = choose_release(&releases, &current, true, None).unwrap();
        assert_eq!(pre, Version::parse("1.3.0-alpha.1").unwrap());
        let pinned = Version::parse("1.2.0").unwrap();
        let (picked, _) = choose_release(&releases, &current, false, Some(&pinned)).unwrap();
        assert_eq!(picked, pinned);
    }

    #[test]
    fn current_prerelease_includes_prereleases() {
        let releases = vec![
            release("v0.8.0", false, false),
            release("v0.9.0-alpha.1", true, false),
        ];
        let current = Version::parse("0.7.0-alpha.1").unwrap();
        let include_pre = !current.pre.is_empty();
        let (picked, _) = choose_release(&releases, &current, include_pre, None).unwrap();
        assert_eq!(picked, Version::parse("0.9.0-alpha.1").unwrap());
    }

    #[test]
    fn detects_install_kinds() {
        assert_eq!(
            install_kind(Path::new("/home/u/node_modules/railgate/bin/x")),
            InstallKind::Npm
        );
        assert_eq!(
            install_kind(Path::new("/home/u/.cargo/bin/railgate")),
            InstallKind::Cargo
        );
        assert_eq!(
            install_kind(Path::new("/usr/local/bin/railgate")),
            InstallKind::Direct
        );
    }

    #[test]
    fn parses_manifest_assets() {
        let manifest: Manifest = serde_json::from_str(
            r#"{"version":"9.9.9","protocol":3,"min_relay_protocol":3,"image":"ghcr.io/x:9.9.9","assets":{"x86_64-unknown-linux-musl":{"url":"http://x/a.tgz","sha256":"abc"}}}"#,
        )
        .unwrap();
        assert_eq!(manifest.version, "9.9.9");
        assert_eq!(manifest.assets["x86_64-unknown-linux-musl"].sha256, "abc");
    }

    #[test]
    fn legacy_relays_without_version_are_treated_as_0_6() {
        let whoami =
            |json: &str| -> crate::relay_http::Whoami { serde_json::from_str(json).unwrap() };
        // What a Node 0.6 relay actually returns.
        let legacy = whoami(
            r#"{"ok":true,"baseDomain":"x","protocol":"https","protocolVersion":2,"openMode":false}"#,
        );
        assert_eq!(relay_version(&legacy).as_deref(), Some("0.6.0"));
        let current = whoami(
            r#"{"ok":true,"protocolVersion":3,"protocolVersions":[3],"version":"0.7.0-alpha.4"}"#,
        );
        assert_eq!(relay_version(&current).as_deref(), Some("0.7.0-alpha.4"));
        let v3_unversioned = whoami(r#"{"ok":true,"protocolVersion":3,"protocolVersions":[3]}"#);
        assert_eq!(relay_version(&v3_unversioned), None);
    }

    #[test]
    fn parses_github_release_assets_with_api_and_download_urls() {
        // Shape of a real GitHub releases API response (trimmed).
        let releases: Vec<Release> = serde_json::from_str(
            r#"[{"tag_name":"v0.7.0-alpha.2","draft":false,"prerelease":true,
                "assets":[{"url":"https://api.github.com/repos/codyde/railgate/releases/assets/1",
                           "name":"manifest.json",
                           "browser_download_url":"https://github.com/codyde/railgate/releases/download/v0.7.0-alpha.2/manifest.json"}]}]"#,
        )
        .unwrap();
        assert_eq!(
            releases[0].assets[0].browser_download_url,
            "https://github.com/codyde/railgate/releases/download/v0.7.0-alpha.2/manifest.json"
        );
    }
}
