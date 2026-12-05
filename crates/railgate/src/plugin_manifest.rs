//! `~/.config/railgate/plugins/installed.json`: what `railgate plugin install`
//! and `railgate upgrade` installed, and where it came from.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use railgate_plugin::host::plugins_dir;

pub const MANIFEST_VERSION: u32 = 1;
pub const SOURCE_RELEASE: &str = "release";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    pub name: String,
    /// Version reported by the plugin's `initialize`.
    pub version: String,
    /// `release`, `path:<absolute-path>` or `url:<url>`.
    pub source: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub plugins: Vec<InstalledPlugin>,
}

fn default_version() -> u32 {
    MANIFEST_VERSION
}

impl Default for PluginManifest {
    fn default() -> Self {
        Self {
            version: MANIFEST_VERSION,
            plugins: Vec::new(),
        }
    }
}

impl PluginManifest {
    pub fn upsert(&mut self, plugin: InstalledPlugin) {
        if let Some(existing) = self
            .plugins
            .iter_mut()
            .find(|existing| existing.name == plugin.name)
        {
            *existing = plugin;
        } else {
            self.plugins.push(plugin);
        }
        self.plugins.sort_by(|a, b| a.name.cmp(&b.name));
    }
}

pub fn manifest_path() -> Result<PathBuf> {
    let dir = plugins_dir().ok_or_else(|| {
        anyhow::anyhow!("cannot determine the plugin directory (set HOME or XDG_CONFIG_HOME)")
    })?;
    Ok(dir.join("installed.json"))
}

pub fn is_release(source: &str) -> bool {
    source == SOURCE_RELEASE
}

pub fn load() -> Result<PluginManifest> {
    let path = manifest_path()?;
    match std::fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .with_context(|| format!("invalid plugin manifest {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PluginManifest::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn save(manifest: &PluginManifest) -> Result<()> {
    let path = manifest_path()?;
    let dir = path.parent().expect("manifest path has a parent");
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating plugin directory {}", dir.display()))?;
    let temp = dir.join(format!(".installed.json.{}.tmp", std::process::id()));
    let mut json = serde_json::to_string_pretty(manifest).context("serializing plugin manifest")?;
    json.push('\n');
    std::fs::write(&temp, json).with_context(|| format!("writing {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

pub fn record(name: &str, version: &str, source: String, sha256: String) -> Result<()> {
    let mut manifest = load()?;
    manifest.upsert(InstalledPlugin {
        name: name.to_owned(),
        version: version.to_owned(),
        source,
        sha256,
    });
    save(&manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_replaces_by_name_and_sorts() {
        let mut manifest = PluginManifest::default();
        manifest.upsert(InstalledPlugin {
            name: "zeta".into(),
            version: "1".into(),
            source: "release".into(),
            sha256: "a".into(),
        });
        manifest.upsert(InstalledPlugin {
            name: "alpha".into(),
            version: "1".into(),
            source: "release".into(),
            sha256: "b".into(),
        });
        manifest.upsert(InstalledPlugin {
            name: "zeta".into(),
            version: "2".into(),
            source: "path:/tmp/zeta".into(),
            sha256: "c".into(),
        });
        assert_eq!(
            manifest
                .plugins
                .iter()
                .map(|plugin| (plugin.name.as_str(), plugin.version.as_str()))
                .collect::<Vec<_>>(),
            vec![("alpha", "1"), ("zeta", "2")]
        );
    }

    #[test]
    fn parses_sources() {
        assert!(is_release("release"));
        assert!(!is_release("url:https://x/y"));
    }
}
