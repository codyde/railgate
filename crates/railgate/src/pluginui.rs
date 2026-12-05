//! [`PluginUi`] implementation for the terminal.
//!
//! Plugins never touch the TTY; they ask the host to prompt. Prompts are
//! driven with `cliclack` (the Rust mirror of `@clack/prompts` used by the
//! Node CLI) from blocking threads so the plugin's JSON-RPC reader keeps
//! running while a prompt is open.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use railgate_plugin::types::{
    LogLevel, RpcError, UiConfirmParams, UiConfirmResult, UiLogParams, UiOpenUrlParams,
    UiProgressDoneParams, UiPromptParams, UiPromptResult, UiSelectParams, UiSelectResult,
    INTERNAL_ERROR,
};
use railgate_plugin::PluginUi;

use crate::ui::Style;

/// Terminal-backed plugin UI, including plugin-initiated spinners.
#[derive(Clone)]
pub struct TerminalUi {
    style: Style,
    spinner: Arc<Mutex<Option<cliclack::ProgressBar>>>,
}

impl TerminalUi {
    pub fn new(style: Style) -> Self {
        Self {
            style,
            spinner: Arc::new(Mutex::new(None)),
        }
    }

    fn stop_spinner(&self) {
        let bar = self
            .spinner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(bar) = bar {
            bar.clear();
        }
    }
}

fn ui_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(INTERNAL_ERROR, error.to_string())
}

#[async_trait]
impl PluginUi for TerminalUi {
    async fn prompt(&self, params: UiPromptParams) -> Result<UiPromptResult, RpcError> {
        let message = params.message;
        let placeholder = params.placeholder;
        let default = params.default;
        let secret = params.secret;
        let value = tokio::task::spawn_blocking(move || {
            if secret {
                // Password has no placeholder API; include it in the prompt.
                let text = match placeholder.as_deref() {
                    Some(placeholder) => format!("{message} ({placeholder})"),
                    None => message,
                };
                cliclack::password(text)
                    .allow_empty()
                    .interact()
                    .map_err(|err| err.to_string())
            } else {
                let mut prompt = cliclack::input(message);
                if let Some(placeholder) = placeholder.as_deref() {
                    prompt = prompt.placeholder(placeholder);
                }
                if let Some(default) = default.as_deref() {
                    prompt = prompt.default_input(default);
                }
                prompt.interact::<String>().map_err(|err| err.to_string())
            }
        })
        .await
        .map_err(|err| ui_error(format!("prompt task failed: {err}")))?
        .map_err(ui_error)?;
        Ok(UiPromptResult { value })
    }

    async fn confirm(&self, params: UiConfirmParams) -> Result<UiConfirmResult, RpcError> {
        let message = params.message;
        let default = params.default.unwrap_or(false);
        let value = tokio::task::spawn_blocking(move || {
            cliclack::confirm(message)
                .initial_value(default)
                .interact()
                .map_err(|err| err.to_string())
        })
        .await
        .map_err(|err| ui_error(format!("prompt task failed: {err}")))?
        .map_err(ui_error)?;
        Ok(UiConfirmResult { value })
    }

    async fn select(&self, params: UiSelectParams) -> Result<UiSelectResult, RpcError> {
        let message = params.message;
        let options = params.options;
        if options.is_empty() {
            return Err(RpcError::new(
                INTERNAL_ERROR,
                "plugin requested a selection with no options",
            ));
        }
        let value = tokio::task::spawn_blocking(move || {
            let mut prompt = cliclack::select::<String>(message);
            for option in options {
                prompt = prompt.item(option.value, option.label, option.hint.unwrap_or_default());
            }
            prompt.interact().map_err(|err| err.to_string())
        })
        .await
        .map_err(|err| ui_error(format!("prompt task failed: {err}")))?
        .map_err(ui_error)?;
        Ok(UiSelectResult { value })
    }

    async fn open_url(&self, params: UiOpenUrlParams) -> Result<(), RpcError> {
        if !params.url.starts_with("http://") && !params.url.starts_with("https://") {
            return Err(RpcError::new(
                INTERNAL_ERROR,
                format!("refusing to open non-HTTP URL: {}", params.url),
            ));
        }
        if open_in_browser(&params.url).await {
            Ok(())
        } else {
            self.stop_spinner();
            println!();
            println!(
                "  {}",
                self.style.dim("Could not open your browser. Visit:")
            );
            println!("  {}", params.url);
            println!();
            Ok(())
        }
    }

    fn log(&self, params: UiLogParams) {
        self.stop_spinner();
        let message = params.message;
        match params.level {
            LogLevel::Info => println!("  {}", self.style.dim(&message)),
            LogLevel::Warn => println!("  {}", self.style.yellow(&format!("⚠ {message}"))),
            LogLevel::Error => println!("  {}", self.style.red(&format!("✗ {message}"))),
            LogLevel::Success => println!("  {}", self.style.green(&format!("✓ {message}"))),
        }
    }

    fn progress(&self, message: String) {
        let mut guard = self.spinner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(bar) => bar.set_message(message),
            None => {
                let bar = cliclack::spinner();
                bar.start(message);
                *guard = Some(bar);
            }
        }
    }

    fn progress_done(&self, params: UiProgressDoneParams) {
        let bar = self
            .spinner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(bar) = bar {
            match params.message {
                Some(message) if params.ok => bar.stop(message),
                Some(message) => bar.error(message),
                None => bar.clear(),
            }
        }
    }
}

/// Best-effort browser launch. Returns false when no opener worked.
async fn open_in_browser(url: &str) -> bool {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "cmd";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";

    let mut command = tokio::process::Command::new(program);
    #[cfg(target_os = "windows")]
    command.args(["/C", "start", ""]).arg(url);
    #[cfg(not(target_os = "windows"))]
    command.arg(url);

    matches!(command.status().await, Ok(status) if status.success())
}
