//! Host side of the plugin protocol: discovery, spawning, and JSON-RPC
//! plumbing used by the `railgate` CLI.
//!
//! Each plugin is an executable named `railgate-<name>`. The host spawns it per
//! command and speaks one JSON object per line over stdin/stdout. While a host
//! call is in flight the host also services plugin -> host `ui/*` requests, so
//! plugins never need (or get) the TTY.

use crate::types::{
    self, methods, AuthResult, DeployApplyParams, DeployApplyResult, DeployStatusParams,
    DeployStatusResult, DeployUpgradeParams, DnsRecordsDeleteParams, DnsRecordsDeleteResult,
    DnsRecordsListParams, DnsRecordsListResult, DnsRecordsUpsertParams, DnsRecordsUpsertResult,
    DnsZonesResult, DomainAddParams, DomainAddResult, DomainStatusResult, Empty, Id,
    InitializeParams, InitializeResult, ProviderRefParams, RpcError, TargetsListResult,
    TargetsResolveParams, TargetsResolveResult, TcpAllocateParams, TcpAllocateResult,
    TcpReleaseParams, UiConfirmParams, UiConfirmResult, UiLogParams, UiOpenUrlParams,
    UiProgressDoneParams, UiPromptParams, UiPromptResult, UiSelectParams, UiSelectResult,
};
use async_trait::async_trait;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

/// How long `shutdown` waits for the plugin to exit after `shutdown` is sent.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `shutdown` waits after killing the plugin.
const KILL_TIMEOUT: Duration = Duration::from_secs(2);
/// How many stderr lines to keep for [`PluginError::ProcessExited`] hints.
const STDERR_TAIL_LINES: usize = 40;

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// A discovered plugin executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInfo {
    /// Plugin name without the `railgate-` prefix.
    pub name: String,
    pub path: PathBuf,
}

/// Find `railgate-<name>` in `$RAILGATE_PLUGIN_DIR`, then the user config
/// plugins directory (`$XDG_CONFIG_HOME/railgate/plugins/`, defaulting to
/// `~/.config/railgate/plugins/`), then `PATH`.
pub fn find_plugin(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) {
        return None;
    }
    let file_name = plugin_file_name(name);
    search_dirs()
        .into_iter()
        .map(|dir| dir.join(&file_name))
        .find(|candidate| is_executable(candidate))
}

/// List all discoverable plugins, deduplicated by name (earliest search
/// directory wins), sorted by name.
pub fn list_plugins() -> Vec<PluginInfo> {
    let mut seen: HashMap<String, PathBuf> = HashMap::new();

    for dir in search_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_executable(&path) {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(name) = plugin_name_from_file(file_name) else {
                continue;
            };
            seen.entry(name).or_insert(path);
        }
    }

    let mut plugins: Vec<PluginInfo> = seen
        .into_iter()
        .map(|(name, path)| PluginInfo { name, path })
        .collect();
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    plugins
}

/// The user-level plugin directory, if a home directory can be determined.
pub fn plugins_dir() -> Option<PathBuf> {
    let config_base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some(config_base.join("railgate").join("plugins"))
}

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    if let Some(dir) = std::env::var_os("RAILGATE_PLUGIN_DIR") {
        if !dir.is_empty() {
            dirs.push(PathBuf::from(dir));
        }
    }

    if let Some(dir) = plugins_dir() {
        dirs.push(dir);
    }

    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path).filter(|dir| !dir.as_os_str().is_empty()));
    }

    dirs
}

fn plugin_file_name(name: &str) -> String {
    if cfg!(windows) {
        format!("railgate-{name}.exe")
    } else {
        format!("railgate-{name}")
    }
}

fn plugin_name_from_file(file_name: &str) -> Option<String> {
    let stem = if cfg!(windows) {
        file_name.strip_suffix(".exe").unwrap_or(file_name)
    } else {
        file_name
    };
    let name = stem.strip_prefix("railgate-")?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ---------------------------------------------------------------------------
// UI bridge
// ---------------------------------------------------------------------------

/// UI callbacks invoked by the host on behalf of the plugin. The host owns the
/// terminal so plugins do not have to.
#[async_trait]
pub trait PluginUi: Send + Sync {
    async fn prompt(&self, params: UiPromptParams) -> Result<UiPromptResult, RpcError>;
    async fn confirm(&self, params: UiConfirmParams) -> Result<UiConfirmResult, RpcError>;
    async fn select(&self, params: UiSelectParams) -> Result<UiSelectResult, RpcError>;
    async fn open_url(&self, params: UiOpenUrlParams) -> Result<(), RpcError>;

    /// `ui/log` notification. Fire-and-forget.
    fn log(&self, _params: UiLogParams) {}

    /// `ui/progress` notification: spinner text.
    fn progress(&self, _message: String) {}

    /// `ui/progress_done` notification.
    fn progress_done(&self, _params: UiProgressDoneParams) {}
}

/// A [`PluginUi`] that performs no I/O. Interactive requests fail with
/// [`types::UNSUPPORTED`] so plugins can fall back to non-interactive behavior.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopUi;

#[async_trait]
impl PluginUi for NoopUi {
    async fn prompt(&self, _params: UiPromptParams) -> Result<UiPromptResult, RpcError> {
        Err(RpcError::new(
            types::UNSUPPORTED,
            "interactive prompt requested but no interactive UI is available",
        ))
    }

    async fn confirm(&self, _params: UiConfirmParams) -> Result<UiConfirmResult, RpcError> {
        Err(RpcError::new(
            types::UNSUPPORTED,
            "confirmation requested but no interactive UI is available",
        ))
    }

    async fn select(&self, _params: UiSelectParams) -> Result<UiSelectResult, RpcError> {
        Err(RpcError::new(
            types::UNSUPPORTED,
            "selection requested but no interactive UI is available",
        ))
    }

    async fn open_url(&self, _params: UiOpenUrlParams) -> Result<(), RpcError> {
        Ok(())
    }
}

/// A recorded call, useful for asserting plugin behavior in tests.
#[derive(Debug, Clone, PartialEq)]
pub enum UiCall {
    Prompt(UiPromptParams),
    Confirm(UiConfirmParams),
    Select(UiSelectParams),
    OpenUrl(UiOpenUrlParams),
    Log(UiLogParams),
    Progress(String),
    ProgressDone(UiProgressDoneParams),
}

/// Deterministic, programmable [`PluginUi`] for tests.
#[derive(Debug, Default)]
pub struct ScriptedUi {
    prompts: StdMutex<VecDeque<Result<UiPromptResult, RpcError>>>,
    confirms: StdMutex<VecDeque<bool>>,
    selects: StdMutex<VecDeque<String>>,
    calls: StdMutex<Vec<UiCall>>,
}

impl ScriptedUi {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a successful prompt answer (in the order prompts arrive).
    pub fn with_prompt(self, value: impl Into<String>) -> Self {
        self.prompts
            .lock()
            .expect("prompt queue poisoned")
            .push_back(Ok(UiPromptResult {
                value: value.into(),
            }));
        self
    }

    /// Queue a prompt failure.
    pub fn with_prompt_error(self, code: i64, message: impl Into<String>) -> Self {
        self.prompts
            .lock()
            .expect("prompt queue poisoned")
            .push_back(Err(RpcError::new(code, message)));
        self
    }

    pub fn with_confirm(self, value: bool) -> Self {
        self.confirms
            .lock()
            .expect("confirm queue poisoned")
            .push_back(value);
        self
    }

    pub fn with_select(self, value: impl Into<String>) -> Self {
        self.selects
            .lock()
            .expect("select queue poisoned")
            .push_back(value.into());
        self
    }

    /// Every UI interaction observed so far, in order.
    pub fn calls(&self) -> Vec<UiCall> {
        self.calls.lock().expect("call log poisoned").clone()
    }

    fn record(&self, call: UiCall) {
        self.calls.lock().expect("call log poisoned").push(call);
    }
}

#[async_trait]
impl PluginUi for ScriptedUi {
    async fn prompt(&self, params: UiPromptParams) -> Result<UiPromptResult, RpcError> {
        self.record(UiCall::Prompt(params.clone()));
        let queued = self
            .prompts
            .lock()
            .expect("prompt queue poisoned")
            .pop_front();
        queued.unwrap_or_else(|| {
            Ok(UiPromptResult {
                value: params.default.unwrap_or_default(),
            })
        })
    }

    async fn confirm(&self, params: UiConfirmParams) -> Result<UiConfirmResult, RpcError> {
        self.record(UiCall::Confirm(params.clone()));
        let queued = self
            .confirms
            .lock()
            .expect("confirm queue poisoned")
            .pop_front();
        Ok(UiConfirmResult {
            value: queued.unwrap_or_else(|| params.default.unwrap_or(false)),
        })
    }

    async fn select(&self, params: UiSelectParams) -> Result<UiSelectResult, RpcError> {
        self.record(UiCall::Select(params.clone()));
        let queued = self
            .selects
            .lock()
            .expect("select queue poisoned")
            .pop_front();
        match queued {
            Some(value) => Ok(UiSelectResult { value }),
            None => params
                .options
                .first()
                .map(|option| UiSelectResult {
                    value: option.value.clone(),
                })
                .ok_or_else(|| {
                    RpcError::new(
                        types::UNSUPPORTED,
                        "ui/select has no options to choose from",
                    )
                }),
        }
    }

    async fn open_url(&self, params: UiOpenUrlParams) -> Result<(), RpcError> {
        self.record(UiCall::OpenUrl(params));
        Ok(())
    }

    fn log(&self, params: UiLogParams) {
        self.record(UiCall::Log(params));
    }

    fn progress(&self, message: String) {
        self.record(UiCall::Progress(message));
    }

    fn progress_done(&self, params: UiProgressDoneParams) {
        self.record(UiCall::ProgressDone(params));
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors surfaced by [`PluginProcess`].
#[derive(Debug)]
pub enum PluginError {
    /// The plugin returned a JSON-RPC error. `message` is user-facing.
    Rpc {
        code: i64,
        message: String,
    },
    Io(std::io::Error),
    Protocol(String),
    /// The plugin died (or closed its stdout) while calls were outstanding.
    ProcessExited {
        stderr: Option<String>,
    },
}

impl PluginError {
    /// The captured tail of the plugin's stderr, if any (mostly useful on
    /// [`PluginError::ProcessExited`]).
    pub fn stderr(&self) -> Option<&str> {
        match self {
            PluginError::ProcessExited { stderr } => stderr.as_deref(),
            _ => None,
        }
    }
}

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginError::Rpc { message, .. } => f.write_str(message),
            PluginError::Io(err) => write!(f, "plugin i/o error: {err}"),
            PluginError::Protocol(message) => write!(f, "plugin protocol error: {message}"),
            PluginError::ProcessExited { stderr } => {
                f.write_str("plugin process exited unexpectedly")?;
                if let Some(stderr) = stderr.as_deref().filter(|s| !s.trim().is_empty()) {
                    write!(f, "\nplugin stderr:\n{stderr}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for PluginError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PluginError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for PluginError {
    fn from(err: std::io::Error) -> Self {
        PluginError::Io(err)
    }
}

/// Alias so callers can write `PluginResult<T>`.
pub type PluginResult<T> = Result<T, PluginError>;

// ---------------------------------------------------------------------------
// Process plumbing
// ---------------------------------------------------------------------------

type Pending = HashMap<Id, oneshot::Sender<Result<Value, PluginError>>>;

struct Shared {
    pending: StdMutex<Pending>,
    /// `None` once the host has closed the plugin's stdin.
    tx: StdMutex<Option<mpsc::UnboundedSender<Value>>>,
    closed: AtomicBool,
    stderr_tail: StdMutex<VecDeque<String>>,
}

impl Shared {
    fn new(tx: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            pending: StdMutex::new(HashMap::new()),
            tx: StdMutex::new(Some(tx)),
            closed: AtomicBool::new(false),
            stderr_tail: StdMutex::new(VecDeque::new()),
        }
    }

    fn send(&self, message: Value) -> bool {
        let guard = self.tx.lock().expect("plugin sender poisoned");
        match guard.as_ref() {
            Some(tx) => tx.send(message).is_ok(),
            None => false,
        }
    }

    fn close_writer(&self) {
        self.tx.lock().expect("plugin sender poisoned").take();
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.close_writer();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn push_stderr(&self, line: String) {
        let mut tail = self.stderr_tail.lock().expect("stderr tail poisoned");
        while tail.len() >= STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }

    fn stderr_tail(&self) -> Option<String> {
        let tail = self.stderr_tail.lock().expect("stderr tail poisoned");
        if tail.is_empty() {
            None
        } else {
            Some(tail.iter().cloned().collect::<Vec<_>>().join("\n"))
        }
    }

    fn fail_all(&self, stderr: Option<String>) {
        let mut pending = self.pending.lock().expect("pending map poisoned");
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(PluginError::ProcessExited {
                stderr: stderr.clone(),
            }));
        }
    }
}

/// A spawned plugin process plus its JSON-RPC connection.
///
/// Dropping the value kills the child process (`kill_on_drop`). Prefer
/// [`PluginProcess::shutdown`] for a graceful exit.
pub struct PluginProcess {
    child: AsyncMutex<Child>,
    shared: Arc<Shared>,
    next_id: AtomicI64,
}

impl PluginProcess {
    /// Spawn `path` and set up the reader/writer/stderr tasks.
    pub async fn spawn(path: &Path, ui: Arc<dyn PluginUi>) -> PluginResult<Self> {
        let mut command = Command::new(path);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(PluginError::Io)?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| PluginError::Protocol("plugin stdin was not piped".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PluginError::Protocol("plugin stdout was not piped".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| PluginError::Protocol("plugin stderr was not piped".into()))?;

        let (tx, rx) = mpsc::unbounded_channel::<Value>();
        let shared = Arc::new(Shared::new(tx));

        tokio::spawn(writer_loop(rx, stdin, Arc::downgrade(&shared)));
        tokio::spawn(stderr_loop(stderr, Arc::clone(&shared)));
        tokio::spawn(reader_loop(stdout, Arc::clone(&shared), ui));

        Ok(Self {
            child: AsyncMutex::new(child),
            shared,
            next_id: AtomicI64::new(1),
        })
    }

    /// Convenience: discover `railgate-<name>`, spawn it and initialize.
    pub async fn connect(
        name: &str,
        ui: Arc<dyn PluginUi>,
    ) -> PluginResult<(Self, InitializeResult)> {
        let path = find_plugin(name).ok_or_else(|| {
            PluginError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("plugin {} not found on this system", plugin_file_name(name)),
            ))
        })?;
        let process = Self::spawn(&path, ui).await?;
        let info = process.initialize().await?;
        Ok((process, info))
    }

    /// Send `initialize` and return the plugin's declared identity.
    pub async fn initialize(&self) -> PluginResult<InitializeResult> {
        self.initialize_with_version(env!("CARGO_PKG_VERSION"))
            .await
    }

    /// Same as [`PluginProcess::initialize`] but with an explicit host version.
    pub async fn initialize_with_version(
        &self,
        host_version: impl Into<String>,
    ) -> PluginResult<InitializeResult> {
        self.call(
            methods::INITIALIZE,
            InitializeParams {
                protocol: types::PROTOCOL_VERSION,
                host_version: host_version.into(),
            },
        )
        .await
    }

    /// Generic JSON-RPC call. Params are serialized, the result is deserialized.
    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: P,
    ) -> PluginResult<R> {
        let params = serde_json::to_value(params).map_err(|err| {
            PluginError::Protocol(format!("could not serialize {method} params: {err}"))
        })?;
        let result = self.call_value(method, params).await?;
        serde_json::from_value(result).map_err(|err| {
            PluginError::Protocol(format!("could not decode {method} result: {err}"))
        })
    }

    async fn call_value(&self, method: &str, params: Value) -> PluginResult<Value> {
        if self.shared.is_closed() {
            return Err(PluginError::ProcessExited {
                stderr: self.shared.stderr_tail(),
            });
        }

        let id = Id::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = serde_json::to_value(types::Request::new(id.clone(), method, params))
            .map_err(|err| PluginError::Protocol(format!("could not build request: {err}")))?;

        let (tx, rx) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .expect("pending map poisoned")
            .insert(id.clone(), tx);

        if !self.shared.send(request) {
            self.shared
                .pending
                .lock()
                .expect("pending map poisoned")
                .remove(&id);
            return Err(PluginError::ProcessExited {
                stderr: self.shared.stderr_tail(),
            });
        }

        match rx.await {
            Ok(result) => result,
            Err(_) => Err(PluginError::ProcessExited {
                stderr: self.shared.stderr_tail(),
            }),
        }
    }

    /// Send `shutdown`, wait briefly for a clean exit, then kill if needed.
    pub async fn shutdown(&self) -> PluginResult<()> {
        if !self.shared.is_closed() {
            let _ = tokio::time::timeout(
                SHUTDOWN_TIMEOUT,
                self.call::<_, IgnoredAny>(methods::SHUTDOWN, Empty {}),
            )
            .await;
        }

        // Closing our end of stdin lets a plugin that ignores `shutdown` still
        // observe EOF and exit.
        self.shared.close_writer();

        let mut child = self.child.lock().await;
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            _ => {
                let _ = child.kill().await;
                let _ = tokio::time::timeout(KILL_TIMEOUT, child.wait()).await;
                Ok(())
            }
        }
    }

    // -- typed helpers, one per host -> plugin method -----------------------

    pub async fn auth_login(&self) -> PluginResult<AuthResult> {
        self.call(methods::AUTH_LOGIN, Empty {}).await
    }

    pub async fn auth_logout(&self) -> PluginResult<AuthResult> {
        self.call(methods::AUTH_LOGOUT, Empty {}).await
    }

    pub async fn auth_whoami(&self) -> PluginResult<AuthResult> {
        self.call(methods::AUTH_WHOAMI, Empty {}).await
    }

    pub async fn deploy_apply(&self, params: DeployApplyParams) -> PluginResult<DeployApplyResult> {
        self.call(methods::DEPLOY_APPLY, params).await
    }

    pub async fn deploy_status(
        &self,
        params: DeployStatusParams,
    ) -> PluginResult<DeployStatusResult> {
        self.call(methods::DEPLOY_STATUS, params).await
    }

    pub async fn deploy_upgrade(&self, params: DeployUpgradeParams) -> PluginResult<()> {
        self.call::<_, IgnoredAny>(methods::DEPLOY_UPGRADE, params)
            .await
            .map(|_| ())
    }

    pub async fn deploy_destroy(&self, params: ProviderRefParams) -> PluginResult<()> {
        self.call::<_, IgnoredAny>(methods::DEPLOY_DESTROY, params)
            .await
            .map(|_| ())
    }

    pub async fn domains_add(&self, params: DomainAddParams) -> PluginResult<DomainAddResult> {
        self.call(methods::DOMAINS_ADD, params).await
    }

    pub async fn domains_status(
        &self,
        params: ProviderRefParams,
    ) -> PluginResult<DomainStatusResult> {
        self.call(methods::DOMAINS_STATUS, params).await
    }

    pub async fn domains_remove(
        &self,
        params: ProviderRefParams,
    ) -> PluginResult<DomainStatusResult> {
        self.call(methods::DOMAINS_REMOVE, params).await
    }

    pub async fn tcp_allocate(&self, params: TcpAllocateParams) -> PluginResult<TcpAllocateResult> {
        self.call(methods::TCP_ALLOCATE, params).await
    }

    pub async fn tcp_release(&self, params: TcpReleaseParams) -> PluginResult<()> {
        self.call::<_, IgnoredAny>(methods::TCP_RELEASE, params)
            .await
            .map(|_| ())
    }

    pub async fn targets_list(&self, params: ProviderRefParams) -> PluginResult<TargetsListResult> {
        self.call(methods::TARGETS_LIST, params).await
    }

    pub async fn targets_resolve(
        &self,
        params: TargetsResolveParams,
    ) -> PluginResult<TargetsResolveResult> {
        self.call(methods::TARGETS_RESOLVE, params).await
    }

    pub async fn dns_zones(&self) -> PluginResult<DnsZonesResult> {
        self.call(methods::DNS_ZONES, Empty {}).await
    }

    pub async fn dns_records_list(
        &self,
        params: DnsRecordsListParams,
    ) -> PluginResult<DnsRecordsListResult> {
        self.call(methods::DNS_RECORDS_LIST, params).await
    }

    pub async fn dns_records_upsert(
        &self,
        params: DnsRecordsUpsertParams,
    ) -> PluginResult<DnsRecordsUpsertResult> {
        self.call(methods::DNS_RECORDS_UPSERT, params).await
    }

    pub async fn dns_records_delete(
        &self,
        params: DnsRecordsDeleteParams,
    ) -> PluginResult<DnsRecordsDeleteResult> {
        self.call(methods::DNS_RECORDS_DELETE, params).await
    }
}

// ---------------------------------------------------------------------------
// Background tasks
// ---------------------------------------------------------------------------

async fn writer_loop(
    mut rx: mpsc::UnboundedReceiver<Value>,
    stdin: tokio::process::ChildStdin,
    shared: Weak<Shared>,
) {
    let mut out = BufWriter::new(stdin);
    while let Some(message) = rx.recv().await {
        let mut line = match serde_json::to_vec(&message) {
            Ok(line) => line,
            Err(_) => continue,
        };
        line.push(b'\n');
        if out.write_all(&line).await.is_err() || out.flush().await.is_err() {
            // Do not hold a strong reference while waiting on `rx`: it would
            // keep the sender inside `Shared` alive and the channel open
            // forever if the plugin is dropped without a graceful shutdown.
            if let Some(shared) = shared.upgrade() {
                shared.close();
                shared.fail_all(shared.stderr_tail());
            }
            break;
        }
    }
    let _ = out.shutdown().await;
}

async fn stderr_loop(stderr: tokio::process::ChildStderr, shared: Arc<Shared>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // The protocol says stderr is passed through to the user's terminal.
        eprintln!("{line}");
        shared.push_stderr(line);
    }
}

async fn reader_loop(
    stdout: tokio::process::ChildStdout,
    shared: Arc<Shared>,
    ui: Arc<dyn PluginUi>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(message) => dispatch_incoming(message, &shared, &ui).await,
            Err(err) => {
                let response = types::Response::error(
                    Id::Null,
                    RpcError::new(types::PARSE_ERROR, format!("invalid JSON: {err}")),
                );
                if let Ok(value) = serde_json::to_value(response) {
                    shared.send(value);
                }
            }
        }
    }

    shared.close();
    shared.fail_all(shared.stderr_tail());
}

async fn dispatch_incoming(message: Value, shared: &Arc<Shared>, ui: &Arc<dyn PluginUi>) {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let id = match message.get("id") {
        Some(Value::Null) | None => None,
        Some(value) => serde_json::from_value::<Id>(value.clone()).ok(),
    };

    match method {
        Some(method) => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if let Some(id) = id {
                tokio::spawn(handle_plugin_request(
                    id,
                    method,
                    params,
                    Arc::clone(ui),
                    Arc::clone(shared),
                ));
            } else {
                handle_plugin_notification(&method, params, ui.as_ref());
            }
        }
        None => {
            let Some(id) = id else {
                return;
            };
            let outcome = match message.get("error") {
                Some(error) => serde_json::from_value::<RpcError>(error.clone())
                    .map_err(|err| PluginError::Protocol(format!("invalid error object: {err}")))
                    .and_then(|error| {
                        Err(PluginError::Rpc {
                            code: error.code,
                            message: error.message,
                        })
                    }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            if let Some(tx) = shared
                .pending
                .lock()
                .expect("pending map poisoned")
                .remove(&id)
            {
                let _ = tx.send(outcome);
            }
        }
    }
}

async fn handle_plugin_request(
    id: Id,
    method: String,
    params: Value,
    ui: Arc<dyn PluginUi>,
    shared: Arc<Shared>,
) {
    let response = match method.as_str() {
        methods::UI_PROMPT => match serde_json::from_value::<UiPromptParams>(params) {
            Ok(params) => match ui.prompt(params).await {
                Ok(result) => success(id, result),
                Err(error) => types::Response::error(id, error),
            },
            Err(err) => invalid_params(id, methods::UI_PROMPT, err),
        },
        methods::UI_CONFIRM => match serde_json::from_value::<UiConfirmParams>(params) {
            Ok(params) => match ui.confirm(params).await {
                Ok(result) => success(id, result),
                Err(error) => types::Response::error(id, error),
            },
            Err(err) => invalid_params(id, methods::UI_CONFIRM, err),
        },
        methods::UI_SELECT => match serde_json::from_value::<UiSelectParams>(params) {
            Ok(params) => match ui.select(params).await {
                Ok(result) => success(id, result),
                Err(error) => types::Response::error(id, error),
            },
            Err(err) => invalid_params(id, methods::UI_SELECT, err),
        },
        methods::UI_OPEN_URL => match serde_json::from_value::<UiOpenUrlParams>(params) {
            Ok(params) => match ui.open_url(params).await {
                Ok(()) => success(id, Value::Object(Default::default())),
                Err(error) => types::Response::error(id, error),
            },
            Err(err) => invalid_params(id, methods::UI_OPEN_URL, err),
        },
        other => types::Response::error(
            id,
            RpcError::new(
                types::METHOD_NOT_FOUND,
                format!("host does not implement method {other}"),
            ),
        ),
    };

    if let Ok(value) = serde_json::to_value(response) {
        shared.send(value);
    }
}

fn success<T: Serialize>(id: Id, value: T) -> types::Response {
    match serde_json::to_value(value) {
        Ok(value) => types::Response::success(id, value),
        Err(err) => types::Response::error(
            id,
            RpcError::new(
                types::INTERNAL_ERROR,
                format!("could not serialize result: {err}"),
            ),
        ),
    }
}

fn invalid_params(id: Id, method: &str, err: serde_json::Error) -> types::Response {
    types::Response::error(
        id,
        RpcError::new(
            types::INVALID_PARAMS,
            format!("invalid params for {method}: {err}"),
        ),
    )
}

fn handle_plugin_notification(method: &str, params: Value, ui: &dyn PluginUi) {
    match method {
        methods::UI_LOG => {
            if let Ok(params) = serde_json::from_value::<UiLogParams>(params) {
                ui.log(params);
            }
        }
        methods::UI_PROGRESS => {
            if let Ok(params) = serde_json::from_value::<types::UiProgressParams>(params) {
                ui.progress(params.message);
            }
        }
        methods::UI_PROGRESS_DONE => {
            if let Ok(params) = serde_json::from_value::<UiProgressDoneParams>(params) {
                ui.progress_done(params);
            }
        }
        _ => {
            // Unknown notifications are ignored per JSON-RPC.
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TempDir {
        path: PathBuf,
    }

    fn temp_base() -> PathBuf {
        // Prefer the cargo target dir over /tmp: sandboxes and CI runners can
        // have a small tmpfs quota, and this crate's tests only need scratch
        // files. Falls back to the workspace `target/` when the env var is
        // unset (e.g. running the test binary directly).
        let target = match std::env::var_os("CARGO_TARGET_DIR") {
            Some(dir) => {
                let dir = PathBuf::from(dir);
                if dir.is_absolute() {
                    dir
                } else {
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../..")
                        .join(dir)
                }
            }
            None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"),
        };
        let base = target.join("plugin-test-tmp");
        let _ = std::fs::create_dir_all(&base);
        base
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::AtomicU64;
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = temp_base().join(format!(
                "railgate-plugin-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn write_executable(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).expect("create bin dir");
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod executable");
        }
        let _ = path;
    }

    struct EnvGuard {
        key: &'static str,
        original: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let original = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.original.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn find_plugin_prefers_plugin_dir_then_config_then_path() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());

        let plugin_dir = TempDir::new("plugin-dir");
        let config_home = TempDir::new("config-home");
        let path_dir = TempDir::new("path-dir");

        write_executable(plugin_dir.path(), "railgate-alpha");
        write_executable(
            &config_home.path().join("railgate/plugins"),
            "railgate-alpha",
        );
        write_executable(
            &config_home.path().join("railgate/plugins"),
            "railgate-beta",
        );
        write_executable(path_dir.path(), "railgate-gamma");

        let _plugin_dir = EnvGuard::set("RAILGATE_PLUGIN_DIR", plugin_dir.path());
        let _config = EnvGuard::set("XDG_CONFIG_HOME", config_home.path());
        let _path = EnvGuard::set("PATH", path_dir.path());

        assert_eq!(
            find_plugin("alpha"),
            Some(plugin_dir.path().join("railgate-alpha"))
        );
        assert_eq!(
            find_plugin("beta"),
            Some(config_home.path().join("railgate/plugins/railgate-beta"))
        );
        assert_eq!(
            find_plugin("gamma"),
            Some(path_dir.path().join("railgate-gamma"))
        );
        assert_eq!(find_plugin("missing"), None);

        let plugins = list_plugins();
        let names: Vec<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta", "gamma"]);
        // dedupe keeps the first (highest precedence) path
        assert_eq!(plugins[0].path, plugin_dir.path().join("railgate-alpha"));
    }

    #[test]
    fn find_plugin_skips_non_executable_files() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let plugin_dir = TempDir::new("non-exec");
        let config_home = TempDir::new("empty-config");
        let path_dir = TempDir::new("empty-path");
        std::fs::write(plugin_dir.path().join("railgate-notexec"), b"data").unwrap();
        let _plugin_dir = EnvGuard::set("RAILGATE_PLUGIN_DIR", plugin_dir.path());
        let _config = EnvGuard::set("XDG_CONFIG_HOME", config_home.path());
        let _path = EnvGuard::set("PATH", path_dir.path());

        assert_eq!(find_plugin("notexec"), None);
        assert!(list_plugins().is_empty());
    }

    #[test]
    fn list_plugins_dedupes_and_ignores_unrelated_binaries() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let plugin_dir = TempDir::new("dedupe");
        let path_dir = TempDir::new("dedupe-path");
        let config_home = TempDir::new("dedupe-config");

        write_executable(plugin_dir.path(), "railgate-one");
        write_executable(plugin_dir.path(), "other-tool");
        write_executable(path_dir.path(), "railgate-one");

        let _plugin_dir = EnvGuard::set("RAILGATE_PLUGIN_DIR", plugin_dir.path());
        let _config = EnvGuard::set("XDG_CONFIG_HOME", config_home.path());
        let _path = EnvGuard::set("PATH", path_dir.path());

        let plugins = list_plugins();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "one");
        assert_eq!(plugins[0].path, plugin_dir.path().join("railgate-one"));
    }
}
