//! Opt-in real Railway end-to-end suite. Never runs in normal `cargo test`.
//!
//! ```sh
//! RAILGATE_LIVE=1 RAILWAY_API_TOKEN=... cargo test -p railgate --test live_railway -- --nocapture
//! ```
//!
//! Safety: only projects named `railgate-e2e-*` in the configured workspace are
//! created/deleted; a guard deletes the project on every exit path.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const WORKSPACE: &str = "ef713e4f-b0af-4e96-aa9d-7e26a438e93c";
const GRAPHQL: &str = "https://backboard.railway.com/graphql/v2";
const NODE_SERVER: &str = r#"
const http = require("http");
const net = require("net");
const crypto = require("crypto");
const httpPort = Number(process.env.HTTP_PORT);
const tcpPort = Number(process.env.TCP_PORT);
const server = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", (d) => chunks.push(d));
  req.on("end", () => {
    const body = Buffer.concat(chunks);
    if (req.url.endsWith("/redirect")) {
      res.writeHead(302, { Location: "/" });
      return res.end();
    }
    if (req.url.endsWith("/missing")) {
      res.writeHead(404);
      return res.end("missing");
    }
    if (req.method === "POST" && req.url.endsWith("/upload")) {
      res.writeHead(200, { "content-type": "application/json" });
      return res.end(JSON.stringify({
        size: body.length,
        sha256: crypto.createHash("sha256").update(body).digest("hex"),
      }));
    }
    res.writeHead(200, { "content-type": "text/plain" });
    res.end("live-e2e-ok");
  });
});
server.on("upgrade", (req, socket) => {
  const key = req.headers["sec-websocket-key"];
  const accept = crypto
    .createHash("sha1")
    .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
    .digest("base64");
  socket.write(
    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n" +
      "Sec-WebSocket-Accept: " + accept + "\r\n\r\n"
  );
  let buf = Buffer.alloc(0);
  socket.on("data", (data) => {
    buf = Buffer.concat([buf, data]);
    for (;;) {
      if (buf.length < 2) return;
      const b0 = buf[0];
      const b1 = buf[1];
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let len = b1 & 0x7f;
      let off = 2;
      if (len === 126) {
        if (buf.length < 4) return;
        len = buf.readUInt16BE(2);
        off = 4;
      } else if (len === 127) {
        if (buf.length < 10) return;
        len = Number(buf.readBigUInt64BE(2));
        off = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (buf.length < off + maskLen + len) return;
      const mask = masked ? buf.slice(off, off + 4) : null;
      off += maskLen;
      const payload = Buffer.from(buf.slice(off, off + len));
      if (masked) for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i % 4];
      buf = buf.slice(off + len);
      if (opcode === 8) { socket.end(); return; }
      if (opcode === 9) {
        const out = Buffer.alloc(2 + payload.length);
        out[0] = 0x8a; out[1] = payload.length; payload.copy(out, 2);
        socket.write(out); continue;
      }
      if (opcode === 1 || opcode === 2) {
        const out = Buffer.alloc(2 + payload.length);
        out[0] = 0x80 | opcode; out[1] = payload.length; payload.copy(out, 2);
        socket.write(out);
      }
    }
  });
});
server.listen(httpPort, "127.0.0.1");
net.createServer((s) => s.pipe(s)).listen(tcpPort, "127.0.0.1");
"#;

fn live_enabled() -> bool {
    std::env::var("RAILGATE_LIVE").ok().as_deref() == Some("1")
}

fn free_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn log(message: &str) {
    println!("[live-e2e] {message}");
}

struct ChildGuard {
    child: Child,
    name: String,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.name.starts_with("railgate-e2e-") {
            let _ = Command::new("railway")
                .args(["delete", "-p", &self.name, "-y", "--json"])
                .env(
                    "RAILWAY_API_TOKEN",
                    std::env::var("RAILWAY_API_TOKEN").unwrap_or_default(),
                )
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

struct ProjectGuard {
    name: String,
    project_id: Arc<Mutex<Option<String>>>,
}

fn force_delete_sync(token: String, project_id: String) {
    let _ = std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async {
            for _ in 0..20 {
                if graphql_delete_force(&token, &project_id).await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
    })
    .join();
}

impl Drop for ProjectGuard {
    fn drop(&mut self) {
        if !self.name.starts_with("railgate-e2e-") {
            return;
        }
        let token = std::env::var("RAILWAY_API_TOKEN").unwrap_or_default();
        let _ = Command::new("railway")
            .args(["delete", "-p", &self.name, "-y", "--json"])
            .env("RAILWAY_API_TOKEN", &token)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let known = self
            .project_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(id) = known {
            force_delete_sync(token, id);
        }
    }
}

fn railway_list(token: &str) -> Result<Vec<Value>> {
    let output = Command::new("railway")
        .args(["list", "--json"])
        .env("RAILWAY_API_TOKEN", token)
        .output()
        .context("running railway list")?;
    if !output.status.success() {
        bail!(
            "railway list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(serde_json::from_slice(&output.stdout).unwrap_or_default())
}

async fn graphql_delete_force(token: &str, project_id: &str) -> bool {
    gql(
        token,
        "mutation($id: String!){ projectScheduleDeleteForce(id:$id) }",
        json!({"id": project_id}),
    )
    .await
    .is_ok()
}

fn janitor(token: &str, keep: &str) {
    let Ok(projects) = railway_list(token) else {
        return;
    };
    let now = SystemTime::now();
    for project in projects {
        let name = project["name"].as_str().unwrap_or("");
        if !name.starts_with("railgate-e2e-") || name == keep {
            continue;
        }
        let old = project["createdAt"]
            .as_str()
            .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
            .map(|created| {
                now.duration_since(
                    std::time::UNIX_EPOCH + Duration::from_secs(created.timestamp() as u64),
                )
                .map(|age| age > Duration::from_secs(2 * 60 * 60))
                .unwrap_or(false)
            })
            .unwrap_or(false);
        if old {
            log(&format!("janitor: deleting stale {name}"));
            let _ = Command::new("railway")
                .args(["delete", "-p", name, "-y", "--json"])
                .env("RAILWAY_API_TOKEN", token)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if let Some(id) = project["id"].as_str() {
                let token = token.to_owned();
                let id = id.to_owned();
                let _ = std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        for _ in 0..20 {
                            if graphql_delete_force(&token, &id).await {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    });
                })
                .join();
            }
        }
    }
}

fn command(bin: &Path, plugin_dir: &Path, xdg: &Path, token: &str) -> Command {
    let mut command = Command::new(bin);
    command
        .env("RAILGATE_PLUGIN_DIR", plugin_dir)
        .env("XDG_CONFIG_HOME", xdg)
        .env("RAILWAY_API_TOKEN", token);
    command
}

async fn gql(token: &str, query: &str, variables: Value) -> Result<Value> {
    let response = reqwest::Client::new()
        .post(GRAPHQL)
        .bearer_auth(token)
        .json(&json!({ "query": query, "variables": variables }))
        .send()
        .await?;
    let body: Value = response.json().await?;
    if let Some(errors) = body.get("errors") {
        bail!("Railway GraphQL error: {errors}");
    }
    body.get("data")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Railway GraphQL returned no data"))
}

/// Wait until `deployment_id` is SUCCESS and no other deployment of the
/// service is still serving or starting.
async fn wait_sole_deployment(
    token: &str,
    service_id: &str,
    environment_id: &str,
    deployment_id: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let data = gql(
            token,
            "query($s:String!,$e:String!){ deployments(first:10, input:{serviceId:$s, environmentId:$e}){ edges{ node{ id status } } } }",
            json!({ "s": service_id, "e": environment_id }),
        )
        .await?;
        let deployments: Vec<(String, String)> = data["deployments"]["edges"]
            .as_array()
            .map(|edges| {
                edges
                    .iter()
                    .map(|e| {
                        (
                            e["node"]["id"].as_str().unwrap_or("").to_owned(),
                            e["node"]["status"].as_str().unwrap_or("").to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let ours = deployments
            .iter()
            .find(|(id, _)| id == deployment_id)
            .map(|(_, s)| s.as_str());
        if matches!(ours, Some("FAILED" | "CRASHED")) {
            bail!("relay redeploy {deployment_id} ended {}", ours.unwrap());
        }
        let others_live = deployments.iter().any(|(id, status)| {
            id != deployment_id
                && matches!(
                    status.as_str(),
                    "SUCCESS"
                        | "DEPLOYING"
                        | "BUILDING"
                        | "INITIALIZING"
                        | "WAITING"
                        | "QUEUED"
                        | "REMOVING"
                )
        });
        if ours == Some("SUCCESS") && !others_live {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("relay redeploy did not settle: {deployments:?}");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// GET `url` and fail with status, server header and body if it isn't `expected`.
async fn expect_status(client: &reqwest::Client, url: &str, expected: u16) -> Result<()> {
    let response = client.get(url).send().await?;
    let status = response.status().as_u16();
    if status == expected {
        return Ok(());
    }
    let server = response
        .headers()
        .get("server")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_owned();
    let body = response.text().await.unwrap_or_default();
    bail!(
        "GET {url}: expected {expected}, got {status} (server: {server}): {}",
        body.chars().take(300).collect::<String>()
    )
}

async fn wait_health(base: &str, token: &str, expected: &str) -> Result<Value> {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        let whoami = client
            .get(format!("{base}/_railgate/whoami"))
            .bearer_auth(token)
            .send()
            .await
            .ok()
            .and_then(|response| response.status().is_success().then_some(response));
        if let Some(response) = whoami {
            if let Ok(body) = response.json::<Value>().await {
                if body["version"] == expected {
                    return Ok(body);
                }
            }
        }
        if Instant::now() > deadline {
            bail!("relay at {base} never reported {expected}");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

fn http_base(ws: &str) -> String {
    ws.replacen("wss://", "https://", 1)
        .replacen("ws://", "http://", 1)
}

fn wait_port(addr: SocketAddr) -> bool {
    for _ in 0..300 {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn plugin_call(
    plugin: &Path,
    xdg: &Path,
    token: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    let mut child = Command::new(plugin)
        .env("RAILWAY_API_TOKEN", token)
        .env("XDG_CONFIG_HOME", xdg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut call = |id: u64, method: &str, params: Value| -> Result<Value> {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }))?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        loop {
            let mut response = String::new();
            if reader.read_line(&mut response)? == 0 {
                bail!("plugin exited before answering {method}");
            }
            let value: Value = serde_json::from_str(response.trim())?;
            if let Some(plugin_method) = value.get("method").and_then(Value::as_str) {
                if let Some(plugin_id) = value.get("id").cloned() {
                    let result = match plugin_method {
                        "ui/confirm" => json!({"value": true}),
                        "ui/prompt" => json!({"value": ""}),
                        "ui/select" => {
                            let first = value["params"]["options"][0]["value"].clone();
                            json!({"value": first})
                        }
                        "ui/open_url" => json!({}),
                        _ => json!({}),
                    };
                    let reply = json!({"jsonrpc": "2.0", "id": plugin_id, "result": result});
                    writeln!(stdin, "{reply}")?;
                    stdin.flush()?;
                }
                continue;
            }
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    bail!("plugin {method} failed: {error}");
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    };
    call(
        1,
        "initialize",
        json!({"protocol": 1, "host_version": env!("CARGO_PKG_VERSION")}),
    )?;
    let result = call(2, method, params);
    let _ = call(3, "shutdown", json!({}));
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn start_node_server(http_port: u16, tcp_port: u16) -> Result<Child> {
    let mut child = Command::new("node")
        .arg("-e")
        .arg(NODE_SERVER)
        .env("HTTP_PORT", http_port.to_string())
        .env("TCP_PORT", tcp_port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting Node test server")?;
    if !wait_port(SocketAddr::from(([127, 0, 0, 1], http_port)))
        || !wait_port(SocketAddr::from(([127, 0, 0, 1], tcp_port)))
    {
        let _ = child.kill();
        bail!("Node test server did not start");
    }
    Ok(child)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_railway_end_to_end() -> Result<()> {
    if !live_enabled() {
        println!("[live-e2e] SKIPPED (set RAILGATE_LIVE=1)");
        return Ok(());
    }
    let Ok(token) = std::env::var("RAILWAY_API_TOKEN") else {
        println!("[live-e2e] SKIPPED (RAILWAY_API_TOKEN not set)");
        return Ok(());
    };
    if token.trim().is_empty() {
        println!("[live-e2e] SKIPPED (empty RAILWAY_API_TOKEN)");
        return Ok(());
    }

    let start = Instant::now();
    let bin = PathBuf::from(
        std::env::var("RAILGATE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_railgate").to_owned()),
    );
    let plugin_dir = PathBuf::from(std::env::var("RAILGATE_PLUGIN_DIR").unwrap_or_else(|_| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/railway/dist")
            .to_string_lossy()
            .into_owned()
    }));
    let plugin = plugin_dir.join("railgate-railway");
    if !plugin.is_file() {
        panic!(
            "missing Railway plugin at {} (run npm run build --workspace=@railgate/railway)",
            plugin.display()
        );
    }
    let from_version =
        std::env::var("RAILGATE_E2E_FROM_VERSION").unwrap_or_else(|_| "0.7.0-alpha.3".into());
    let to_version =
        std::env::var("RAILGATE_E2E_TO_VERSION").unwrap_or_else(|_| "0.7.0-alpha.4".into());
    let workspace =
        std::env::var("RAILGATE_RAILWAY_WORKSPACE").unwrap_or_else(|_| WORKSPACE.into());
    let name = format!("railgate-e2e-{}", uuid_like());
    let project_id_slot = Arc::new(Mutex::new(None));
    let _project = ProjectGuard {
        name: name.clone(),
        project_id: project_id_slot.clone(),
    };
    janitor(&token, &name);
    log(&format!(
        "project {name} from {from_version} → {to_version}"
    ));

    let root = tempfile::tempdir().context("tempdir")?;
    let xdg = root.path().join("xdg");
    fs::create_dir_all(&xdg)?;
    let setup_log = root.path().join("setup.log");
    let setup = command(&bin, &plugin_dir, &xdg, &token)
        .args([
            "setup",
            "--provider",
            "railway",
            "--name",
            &name,
            "--project-name",
            &name,
            "--workspace",
            &workspace,
            "--image",
            &format!("ghcr.io/codyde/railgate-relay:{from_version}"),
            "--yes",
        ])
        .stdout(Stdio::from(fs::File::create(&setup_log)?))
        .stderr(Stdio::from(fs::File::create(
            root.path().join("setup.err"),
        )?))
        .status()
        .context("running setup")?;
    if !setup.success() {
        bail!("setup failed (see temp log; output not shown to avoid leaking the token)");
    }
    let config_path = xdg.join("railgate/config.json");
    let config: Value = serde_json::from_slice(&fs::read(&config_path)?)?;
    let relay = config["relays"][&name].clone();
    let relay_url = relay["url"].as_str().unwrap();
    let relay_token = relay["token"].as_str().unwrap();
    let base = http_base(relay_url);
    let provider_ref = relay["provider_ref"].clone();
    let project_id = provider_ref["projectId"].as_str().unwrap().to_owned();
    *project_id_slot.lock().unwrap() = Some(project_id.clone());
    let environment_id = provider_ref["environmentId"].as_str().unwrap().to_owned();
    let service_id = provider_ref["serviceId"].as_str().unwrap().to_owned();
    log(&format!("setup complete in {}s", start.elapsed().as_secs()));
    wait_health(&base, relay_token, &from_version).await?;

    // Enable TCP and private-network connect on the relay.
    gql(&token, "mutation($input: VariableCollectionUpsertInput!){ variableCollectionUpsert(input:$input) }", json!({
        "input": {
            "projectId": project_id,
            "environmentId": environment_id,
            "serviceId": service_id,
            "variables": {
                "RAILGATE_TCP_PORTS": "20000-20010",
                "RAILGATE_CONNECT_ALLOW": "*.railway.internal:*"
            },
            // Without this the upsert starts its own deployment, racing ours.
            "skipDeploys": true
        }
    })).await?;
    let deployed = gql(&token, "mutation($serviceId: String!, $environmentId: String!){ serviceInstanceDeployV2(serviceId:$serviceId, environmentId:$environmentId) }", json!({
        "serviceId": service_id, "environmentId": environment_id
    })).await?;
    let deployment_id = deployed["serviceInstanceDeployV2"]
        .as_str()
        .context("serviceInstanceDeployV2 returned no deployment id")?
        .to_owned();
    // The old deployment reports the same version, so health alone can't tell
    // them apart: wait until ours is live and every other one is gone, or the
    // tunnel tests race Railway's switchover.
    wait_sole_deployment(&token, &service_id, &environment_id, &deployment_id).await?;
    wait_health(&base, relay_token, &from_version).await?;
    log("relay env applied (TCP ports, connect allow)");

    let http_port = free_port();
    let tcp_port = free_port();
    let node = start_node_server(http_port, tcp_port)?;
    let _node = ChildGuard {
        child: node,
        name: "node-server".into(),
    };
    let subdomain = format!("live-{}", &uuid_like()[..8]);
    let tunnel_log = root.path().join("http.log");
    let mut http_tunnel = command(&bin, &plugin_dir, &xdg, &token)
        .args([
            "http",
            &format!("127.0.0.1:{http_port}"),
            "-s",
            &subdomain,
            "-r",
            relay_url,
            "-t",
            relay_token,
        ])
        .env("CLICOLOR_FORCE", "1")
        .stdout(Stdio::from(fs::File::create(&tunnel_log)?))
        .stderr(Stdio::from(fs::File::create(root.path().join("http.err"))?))
        .spawn()?;
    let path_base = format!("{base}/_t/{subdomain}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    // A brand-new Railway domain can answer from one edge node and 404 from
    // another for a short while; require a run of successes, not just one.
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut streak = 0;
    while streak < 5 {
        let ok = client
            .get(format!("{path_base}/"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false);
        streak = if ok { streak + 1 } else { 0 };
        if Instant::now() > deadline {
            bail!("HTTP tunnel did not become consistently reachable");
        }
        tokio::time::sleep(Duration::from_millis(if ok { 300 } else { 500 })).await;
    }
    log("HTTP tunnel active");

    expect_status(&client, &format!("{path_base}/"), 200).await?;
    expect_status(&client, &format!("{path_base}/redirect"), 302).await?;
    expect_status(&client, &format!("{path_base}/missing"), 404).await?;
    let payload: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let expected = hex(&Sha256::digest(&payload));
    let upload = client
        .post(format!("{path_base}/upload"))
        .body(payload)
        .send()
        .await?;
    let status = upload.status();
    let text = upload.text().await?;
    let response: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    assert_eq!(
        response["size"],
        5 * 1024 * 1024,
        "5 MiB upload returned {status}: {}",
        text.chars().take(300).collect::<String>()
    );
    assert_eq!(response["sha256"], expected);
    let ws_target = format!(
        "wss://{}/_t/{subdomain}/ws",
        relay_url.trim_start_matches("wss://")
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_target).await?;
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        "ws-echo".into(),
    ))
    .await?;
    let echoed = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .context("WebSocket echo timed out")?;
    match echoed {
        Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
            assert_eq!(text, "ws-echo")
        }
        Some(Ok(other)) => bail!("unexpected WebSocket reply: {other:?}"),
        Some(Err(error)) => bail!("WebSocket error: {error}"),
        None => bail!("WebSocket closed before echo"),
    }
    log("HTTP GET/302/404, 5 MiB POST and WebSocket verified");

    // TCP tunnel through Railway's TCP proxy.
    log("allocating Railway TCP proxy");
    let tcp_public = plugin_call(
        &plugin,
        &xdg,
        &token,
        "tcp/allocate",
        json!({"provider_ref": provider_ref, "internal_port": 20000}),
    )?;
    let tcp_addr = tcp_public["public_addr"]
        .as_str()
        .context("tcp public_addr")?
        .to_owned();
    log(&format!("TCP proxy allocated at {tcp_addr}"));
    let tcp_log = root.path().join("tcp.log");
    let mut tcp_tunnel = command(&bin, &plugin_dir, &xdg, &token)
        .args([
            "tcp",
            &format!("127.0.0.1:{tcp_port}"),
            "--remote-port",
            "20000",
            "-r",
            relay_url,
            "-t",
            relay_token,
        ])
        .stdout(Stdio::from(fs::File::create(&tcp_log)?))
        .stderr(Stdio::from(fs::File::create(root.path().join("tcp.err"))?))
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let text = fs::read_to_string(&tcp_log).unwrap_or_default();
        if text.contains("railgate tunnel active") {
            break;
        }
        if text.contains('✗') || Instant::now() > deadline {
            bail!(
                "TCP tunnel did not register: {}",
                text.lines().rev().take(5).collect::<Vec<_>>().join(" | ")
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let bulk: Vec<u8> = (0..10 * 1024 * 1024).map(|i| (i % 239) as u8).collect();
    let mut verified = false;
    let mut last_error = String::new();
    for attempt in 0..4 {
        let socket = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::TcpStream::connect(&tcp_addr),
        )
        .await;
        let Ok(Ok(mut socket)) = socket else {
            last_error = "connection failed".into();
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        log(&format!(
            "connected to Railway TCP proxy (attempt {attempt}); sending 10 MiB"
        ));
        if let Err(error) = socket.write_all(&bulk).await {
            last_error = format!("write: {error}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let mut echoed_bulk = vec![0u8; bulk.len()];
        if let Err(error) = socket.read_exact(&mut echoed_bulk).await {
            last_error = format!("read: {error}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        assert_eq!(
            hex(&Sha256::digest(&echoed_bulk)),
            hex(&Sha256::digest(&bulk))
        );
        verified = true;
        break;
    }
    if !verified {
        bail!("TCP 10 MiB round-trip failed after retries: {last_error}");
    }
    log(&format!("TCP 10 MiB round-trip via {tcp_addr} verified"));

    // Connect through the private network to a second service.
    let echo_name = format!("railgate-e2e-echo-{}", &uuid_like()[..8]);
    let created = gql(&token, "mutation($input: ServiceCreateInput!){ serviceCreate(input:$input){ id name } }", json!({
        "input": {"projectId": project_id, "name": echo_name, "source": {"image": "mendhak/http-https-echo:latest"}}
    })).await?;
    log(&format!(
        "created private echo service {}",
        created["serviceCreate"]["id"].as_str().unwrap_or("?")
    ));
    tokio::time::sleep(Duration::from_secs(8)).await;
    let connect_local = free_port();
    let connect_log = root.path().join("connect.log");
    let mut connect = command(&bin, &plugin_dir, &xdg, &token)
        .args([
            "connect",
            &format!("railway://{echo_name}:8080"),
            "-l",
            &format!("127.0.0.1:{connect_local}"),
            "-r",
            relay_url,
            "-t",
            relay_token,
        ])
        .stdout(Stdio::from(fs::File::create(&connect_log)?))
        .stderr(Stdio::from(fs::File::create(
            root.path().join("connect.err"),
        )?))
        .spawn()?;
    if !wait_port(SocketAddr::from(([127, 0, 0, 1], connect_local))) {
        bail!("connect listener did not bind");
    }
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        let ok = client
            .get(format!("http://127.0.0.1:{connect_local}/"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false);
        if ok {
            break;
        }
        if Instant::now() > deadline {
            bail!("private-network connect never answered");
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    log(&format!("connect railway://{echo_name}:8080 verified"));

    // Upgrade the relay to the target release.
    let upgrade_log = root.path().join("upgrade.log");
    let upgrade = command(&bin, &plugin_dir, &xdg, &token)
        .args(["upgrade", "--relays", "--version", &to_version, "--yes"])
        .env("CLICOLOR_FORCE", "1")
        .stdout(Stdio::from(fs::File::create(&upgrade_log)?))
        .stderr(Stdio::from(fs::File::create(
            root.path().join("upgrade.err"),
        )?))
        .status()?;
    if !upgrade.success() {
        bail!("railgate upgrade failed");
    }
    log(&format!(
        "upgrade command completed in {}s",
        start.elapsed().as_secs()
    ));
    wait_health(&base, relay_token, &to_version).await?;
    // The new version answering doesn't mean the old deployment stopped
    // taking traffic; wait for the switchover before testing tunnels again.
    let latest = gql(
        &token,
        "query($s:String!,$e:String!){ deployments(first:1, input:{serviceId:$s, environmentId:$e}){ edges{ node{ id } } } }",
        json!({ "s": service_id, "e": environment_id }),
    )
    .await?["deployments"]["edges"][0]["node"]["id"]
        .as_str()
        .context("no deployment after upgrade")?
        .to_owned();
    wait_sole_deployment(&token, &service_id, &environment_id, &latest).await?;
    log(&format!("relay reports {to_version}"));

    // Tunnel still works and durable history survived the upgrade.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if client
            .get(format!("{path_base}/"))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
        {
            break;
        }
        if Instant::now() > deadline {
            bail!("HTTP tunnel did not recover after upgrade");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let tunnels: Value = client
        .get(format!("{base}/_railgate/api/tunnels"))
        .bearer_auth(relay_token)
        .send()
        .await?
        .json()
        .await?;
    if tunnels["durableHistory"] != true {
        bail!("relay history is not durable after upgrade: {tunnels}");
    }
    if tunnels["history"]
        .as_array()
        .map(|h| h.is_empty())
        .unwrap_or(true)
    {
        bail!("relay history is empty after upgrade: {tunnels}");
    }
    log("tunnel recovered; durable history and prior rows present");

    // Cleanup through the CLI, then verify the project is gone.
    let reset = command(&bin, &plugin_dir, &xdg, &token)
        .args(["reset", "--yes"])
        .stdout(Stdio::from(fs::File::create(
            root.path().join("reset.log"),
        )?))
        .stderr(Stdio::from(fs::File::create(
            root.path().join("reset.err"),
        )?))
        .status()?;
    if !reset.success() {
        bail!("railgate reset failed");
    }
    let _ = http_tunnel.kill();
    let _ = tcp_tunnel.kill();
    let _ = connect.kill();
    let _ = http_tunnel.wait();
    let _ = tcp_tunnel.wait();
    let _ = connect.wait();
    let projects = railway_list(&token)?;
    assert!(
        !projects.iter().any(|p| p["id"] == project_id),
        "project {name} still exists after reset"
    );
    log(&format!(
        "project destroyed; total {}s",
        start.elapsed().as_secs()
    ));
    janitor(&token, "");
    let after = railway_list(&token)?;
    let remaining: Vec<&str> = after
        .iter()
        .filter_map(|p| p["name"].as_str())
        .filter(|name| name.starts_with("railgate-e2e-"))
        .collect();
    assert!(
        remaining.is_empty(),
        "railgate-e2e projects remain: {remaining:?}"
    );
    log("no railgate-e2e projects remain");
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn uuid_like() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 6];
    rand::rng().fill_bytes(&mut bytes);
    hex(&bytes)
}
