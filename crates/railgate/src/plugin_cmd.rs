//! `railgate plugin list|path|install`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use railgate_plugin::host::{list_plugins, plugins_dir, NoopUi, PluginProcess};
use railgate_plugin::types::{Capability, InitializeResult};

use crate::ui::{print_table, Style};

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

pub fn install(style: Style, name: Option<String>) -> Result<()> {
    let file = match name.as_deref().filter(|name| !name.trim().is_empty()) {
        Some(name) => format!("railgate-{name}"),
        None => "railgate-<name>".to_owned(),
    };
    println!("  {}", style.yellow("plugin install is coming soon."));
    println!();
    println!("  To install a plugin today, put an executable named");
    println!("  {} in one of these directories:", style.bold(&file));
    println!();
    print_search_paths(style);
    println!();
    println!(
        "  {}",
        style.dim("plugins speak JSON-RPC over stdio; see docs/v2/DESIGN.md")
    );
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
