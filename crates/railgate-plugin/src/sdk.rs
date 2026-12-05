//! SDK for writing railgate plugins in Rust.
//!
//! Implement [`Plugin`] and call [`serve`] from `main`:
//!
//! ```no_run
//! use railgate_plugin::sdk::{self, async_trait, HostHandle, Plugin};
//! use railgate_plugin::types::*;
//! use serde_json::{json, Value};
//!
//! struct MyPlugin;
//!
//! #[async_trait]
//! impl Plugin for MyPlugin {
//!     fn info(&self) -> InitializeResult {
//!         InitializeResult {
//!             name: "my-plugin".into(),
//!             version: env!("CARGO_PKG_VERSION").into(),
//!             display_name: "My Plugin".into(),
//!             capabilities: vec![Capability::Dns],
//!             uri_schemes: vec![],
//!         }
//!     }
//!
//!     async fn handle(
//!         &self,
//!         method: &str,
//!         _params: Value,
//!         _host: &HostHandle,
//!     ) -> Result<Value, RpcError> {
//!         match method {
//!             methods::DNS_ZONES => Ok(json!({"zones": []})),
//!             other => Err(RpcError::method_not_found(other)),
//!         }
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     sdk::serve(MyPlugin).await
//! }
//! ```
//!
//! ## stdout is owned by the runtime
//!
//! The SDK serializes every JSON-RPC message through a single writer task that
//! owns stdout. Plugin code (and libraries it calls) must **never** write to
//! stdout with `println!`, `print!`, `dbg!` or by spawning a child that
//! inherits stdout: that corrupts the protocol stream. Use [`HostHandle::log`]
//! (which surfaces via the host's `ui/log`) or `eprintln!` for diagnostics.

use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{mpsc, oneshot};

pub use crate::types::*;
pub use async_trait::async_trait;

/// Implement this trait and hand the value to [`serve`].
#[async_trait]
pub trait Plugin: Send + Sync {
    /// Identity and capabilities, returned for `initialize`.
    fn info(&self) -> InitializeResult;

    /// Whether this plugin implements `method`.
    ///
    /// The default returns `true`, which lets a plugin do its own dispatch and
    /// return [`RpcError::method_not_found`] for unknown methods. Override it
    /// to have the SDK answer `-32601` automatically for unlisted methods.
    fn handles(&self, _method: &str) -> bool {
        true
    }

    /// Handle one host request. `params` is the raw JSON value of the method's
    /// params object; `host` is how the plugin talks to the user.
    async fn handle(
        &self,
        method: &str,
        params: Value,
        host: &HostHandle,
    ) -> Result<Value, RpcError>;
}

/// Plugin-side handle for calling back into the host (UI, progress, logs).
#[derive(Clone)]
pub struct HostHandle {
    conn: Arc<Connection>,
}

impl HostHandle {
    /// Ask the host to prompt the user. `params.secret` hides the input.
    pub async fn prompt(&self, params: UiPromptParams) -> Result<UiPromptResult, RpcError> {
        let value = self
            .conn
            .request(methods::UI_PROMPT, to_value(params)?)
            .await?;
        from_value(value)
    }

    pub async fn confirm(&self, params: UiConfirmParams) -> Result<UiConfirmResult, RpcError> {
        let value = self
            .conn
            .request(methods::UI_CONFIRM, to_value(params)?)
            .await?;
        from_value(value)
    }

    pub async fn select(&self, params: UiSelectParams) -> Result<UiSelectResult, RpcError> {
        let value = self
            .conn
            .request(methods::UI_SELECT, to_value(params)?)
            .await?;
        from_value(value)
    }

    pub async fn open_url(&self, params: UiOpenUrlParams) -> Result<(), RpcError> {
        self.conn
            .request(methods::UI_OPEN_URL, to_value(params)?)
            .await
            .map(|_| ())
    }

    /// Fire-and-forget `ui/log` notification.
    pub fn log(&self, level: LogLevel, message: impl Into<String>) {
        let params = UiLogParams {
            level,
            message: message.into(),
        };
        if let Ok(value) = serde_json::to_value(params) {
            self.conn.notify(methods::UI_LOG, value);
        }
    }

    /// Fire-and-forget spinner text.
    pub fn progress(&self, message: impl Into<String>) {
        let params = UiProgressParams {
            message: message.into(),
        };
        if let Ok(value) = serde_json::to_value(params) {
            self.conn.notify(methods::UI_PROGRESS, value);
        }
    }

    /// Fire-and-forget completion of a progress spinner.
    pub fn progress_done(&self, ok: bool, message: Option<String>) {
        let params = UiProgressDoneParams { message, ok };
        if let Ok(value) = serde_json::to_value(params) {
            self.conn.notify(methods::UI_PROGRESS_DONE, value);
        }
    }
}

/// Serve a plugin on the real stdin/stdout. Call from `main`; returns after
/// the host sends `shutdown` or closes stdin.
pub async fn serve<P>(plugin: P) -> anyhow::Result<()>
where
    P: Plugin + 'static,
{
    serve_with_io(plugin, tokio::io::stdin(), tokio::io::stdout()).await
}

/// [`serve`] over arbitrary streams. Useful for embedding and tests.
pub async fn serve_with_io<P, R, W>(plugin: P, reader: R, writer: W) -> anyhow::Result<()>
where
    P: Plugin + 'static,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel::<Value>();
    let conn = Arc::new(Connection::new(tx));
    let writer_task = tokio::spawn(writer_loop(rx, writer));
    let plugin = Arc::new(plugin);
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(err) => {
                send_message(
                    &conn,
                    Response::error(
                        Id::Null,
                        RpcError::new(PARSE_ERROR, format!("invalid JSON: {err}")),
                    ),
                );
                continue;
            }
        };

        let id = match message.get("id") {
            Some(Value::Null) | None => None,
            Some(value) => serde_json::from_value::<Id>(value.clone()).ok(),
        };

        let method = match message.get("method").and_then(Value::as_str) {
            Some(method) => method.to_owned(),
            None => {
                resolve_response(&conn, id, message);
                continue;
            }
        };

        let params = message.get("params").cloned().unwrap_or(Value::Null);

        if method == methods::INITIALIZE {
            if let Some(id) = id {
                let response = match serde_json::to_value(plugin.info()) {
                    Ok(value) => Response::success(id, value),
                    Err(err) => Response::error(
                        id,
                        RpcError::new(
                            INTERNAL_ERROR,
                            format!("could not encode initialize result: {err}"),
                        ),
                    ),
                };
                send_message(&conn, response);
            }
            continue;
        }

        if method == methods::SHUTDOWN {
            if let Some(id) = id {
                send_message(
                    &conn,
                    Response::success(id, Value::Object(Default::default())),
                );
            }
            break;
        }

        let Some(id) = id else {
            // No plugin-to-plugin notifications are defined; ignore.
            continue;
        };

        let conn = Arc::clone(&conn);
        let plugin = Arc::clone(&plugin);
        tokio::spawn(async move {
            let result = if plugin.handles(&method) {
                let host = HostHandle {
                    conn: Arc::clone(&conn),
                };
                plugin.handle(&method, params, &host).await
            } else {
                Err(RpcError::method_not_found(&method))
            };

            let response = match result {
                Ok(value) => Response::success(id, value),
                Err(error) => Response::error(id, error),
            };
            send_message(&conn, response);
        });
    }

    // Closing our sender lets the writer flush buffered responses and exit.
    conn.close();
    let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
    Ok(())
}

struct Connection {
    tx: StdMutex<Option<mpsc::UnboundedSender<Value>>>,
    pending: StdMutex<HashMap<Id, oneshot::Sender<Result<Value, RpcError>>>>,
    next_id: AtomicI64,
}

impl Connection {
    fn new(tx: mpsc::UnboundedSender<Value>) -> Self {
        Self {
            tx: StdMutex::new(Some(tx)),
            pending: StdMutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
        }
    }

    fn send(&self, message: Value) -> bool {
        let guard = self.tx.lock().expect("writer channel poisoned");
        match guard.as_ref() {
            Some(tx) => tx.send(message).is_ok(),
            None => false,
        }
    }

    fn close(&self) {
        self.tx.lock().expect("writer channel poisoned").take();
    }

    fn notify(&self, method: &str, params: Value) {
        if let Ok(value) = serde_json::to_value(Notification::new(method, params)) {
            self.send(value);
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = Id::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending map poisoned")
            .insert(id.clone(), tx);

        let request = Request::new(id.clone(), method, params);
        let sent = serde_json::to_value(request)
            .ok()
            .map(|value| self.send(value))
            .unwrap_or(false);
        if !sent {
            self.pending
                .lock()
                .expect("pending map poisoned")
                .remove(&id);
            return Err(RpcError::new(INTERNAL_ERROR, "host connection is closed"));
        }

        match rx.await {
            Ok(result) => result,
            Err(_) => Err(RpcError::new(
                INTERNAL_ERROR,
                "host connection closed before replying",
            )),
        }
    }
}

fn resolve_response(conn: &Connection, id: Option<Id>, message: Value) {
    let Some(id) = id else {
        return;
    };
    let outcome: Result<Value, RpcError> = match message.get("error") {
        Some(error) => serde_json::from_value::<RpcError>(error.clone())
            .map_err(|err| RpcError::new(INTERNAL_ERROR, format!("invalid error object: {err}")))
            .and_then(Err),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    };
    let sender = conn
        .pending
        .lock()
        .expect("pending map poisoned")
        .remove(&id);
    if let Some(sender) = sender {
        let _ = sender.send(outcome);
    }
}

fn send_message(conn: &Connection, response: Response) {
    if let Ok(value) = serde_json::to_value(response) {
        conn.send(value);
    }
}

fn to_value<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|err| RpcError::new(INTERNAL_ERROR, format!("could not encode request: {err}")))
}

fn from_value<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value)
        .map_err(|err| RpcError::new(INTERNAL_ERROR, format!("could not decode response: {err}")))
}

async fn writer_loop<W>(mut rx: mpsc::UnboundedReceiver<Value>, writer: W)
where
    W: AsyncWrite + Unpin,
{
    let mut out = BufWriter::new(writer);
    while let Some(message) = rx.recv().await {
        let mut line = match serde_json::to_vec(&message) {
            Ok(line) => line,
            Err(_) => continue,
        };
        line.push(b'\n');
        if out.write_all(&line).await.is_err() || out.flush().await.is_err() {
            break;
        }
    }
    let _ = out.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Dummy;

    #[async_trait]
    impl Plugin for Dummy {
        fn info(&self) -> InitializeResult {
            InitializeResult {
                name: "dummy".into(),
                version: "0.0.0".into(),
                display_name: "Dummy".into(),
                capabilities: vec![Capability::Auth],
                uri_schemes: vec![],
            }
        }

        fn handles(&self, method: &str) -> bool {
            matches!(method, methods::INITIALIZE | "ping")
        }

        async fn handle(
            &self,
            method: &str,
            _params: Value,
            _host: &HostHandle,
        ) -> Result<Value, RpcError> {
            match method {
                "ping" => Ok(json!({"pong": true})),
                other => Err(RpcError::method_not_found(other)),
            }
        }
    }

    async fn exchange(
        request: Value,
        reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
        writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) -> Value {
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        writer.write_all(&line).await.unwrap();
        writer.flush().await.unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).await.unwrap();
        serde_json::from_str(response.trim()).unwrap()
    }

    #[tokio::test]
    async fn sdk_responds_to_known_methods_and_rejects_unknown() {
        let (host_side, plugin_side) = tokio::io::duplex(8192);
        let (plugin_read, plugin_write) = tokio::io::split(plugin_side);
        let serve_task =
            tokio::spawn(async move { serve_with_io(Dummy, plugin_read, plugin_write).await });

        let (host_read, mut host_write) = tokio::io::split(host_side);
        let mut host_reader = BufReader::new(host_read);

        let response = exchange(
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {}}),
            &mut host_reader,
            &mut host_write,
        )
        .await;
        assert_eq!(response["result"]["pong"], true);

        let response = exchange(
            json!({"jsonrpc": "2.0", "id": "abc", "method": "nope", "params": {}}),
            &mut host_reader,
            &mut host_write,
        )
        .await;
        assert_eq!(response["id"], "abc");
        assert_eq!(response["error"]["code"], METHOD_NOT_FOUND);

        let response = exchange(
            json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown", "params": {}}),
            &mut host_reader,
            &mut host_write,
        )
        .await;
        assert_eq!(response["result"], json!({}));

        serve_task.await.unwrap().unwrap();
    }
}
