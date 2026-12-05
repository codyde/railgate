//! A tiny in-process mock of the Cloudflare API v4 endpoints the plugin uses.
//!
//! It records every request (method, path, query, JSON body) so tests can
//! assert exactly what the plugin sent, and it can force an error response to
//! exercise error mapping.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct MockRecord {
    pub id: String,
    pub zone_id: String,
    pub record_type: String,
    pub name: String,
    pub content: String,
    pub ttl: u32,
    pub proxied: bool,
}

impl MockRecord {
    pub fn new(
        id: impl Into<String>,
        zone_id: impl Into<String>,
        record_type: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            zone_id: zone_id.into(),
            record_type: record_type.into(),
            name: name.into(),
            content: content.into(),
            ttl: 1,
            proxied: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub body: Option<Value>,
}

pub struct MockState {
    pub token: String,
    pub valid_token: bool,
    pub zones: Vec<(String, String)>,
    pub records: Vec<MockRecord>,
    pub calls: Vec<Call>,
    pub zone_page_size: usize,
    pub record_page_size: usize,
    /// When set, every API request returns this status + Cloudflare error.
    pub forced_error: Option<(u16, String)>,
    pub next_id: u64,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            token: "test-token".to_owned(),
            valid_token: true,
            zones: Vec::new(),
            records: Vec::new(),
            calls: Vec::new(),
            zone_page_size: 50,
            record_page_size: 100,
            forced_error: None,
            next_id: 1,
        }
    }
}

impl MockState {
    fn next_record_id(&mut self) -> String {
        let id = format!("rec-{}", self.next_id);
        self.next_id += 1;
        id
    }
}

pub struct MockServer {
    addr: SocketAddr,
    state: Arc<Mutex<MockState>>,
    task: JoinHandle<()>,
}

impl MockServer {
    pub async fn start(state: MockState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let state = Arc::new(Mutex::new(state));
        let task = tokio::spawn({
            let state = Arc::clone(&state);
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let state = Arc::clone(&state);
                    tokio::spawn(async move {
                        let service = service_fn(move |request: Request<Incoming>| {
                            let state = Arc::clone(&state);
                            async move { Ok::<_, Infallible>(handle(state, request).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            }
        });
        Self { addr, state, task }
    }

    pub fn api_base(&self) -> String {
        format!("http://{}/client/v4", self.addr)
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn records(&self) -> Vec<MockRecord> {
        self.state.lock().unwrap().records.clone()
    }

    pub fn set_valid_token(&self, valid: bool) {
        self.state.lock().unwrap().valid_token = valid;
    }

    pub fn set_forced_error(&self, status: u16, message: &str) {
        self.state.lock().unwrap().forced_error = Some((status, message.to_owned()));
    }

    pub fn calls_to(&self, method: &str, path_suffix: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| {
                call.method == method
                    && (call.path == path_suffix || call.path.ends_with(path_suffix))
            })
            .collect()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle(state: Arc<Mutex<MockState>>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let query = parse_query(request.uri().query().unwrap_or(""));
    let auth = request
        .headers()
        .get(hyper::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = request
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    let body_json: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };

    {
        let mut state = state.lock().unwrap();
        state.calls.push(Call {
            method: method.to_string(),
            path: path.clone(),
            query: query.clone(),
            body: body_json.clone(),
        });
        if let Some((status, message)) = &state.forced_error {
            return error_response(*status, "forced", message);
        }
    }

    let expected = {
        let state = state.lock().unwrap();
        (state.token.clone(), state.valid_token)
    };
    if !expected.1 || auth.as_deref() != Some(format!("Bearer {}", expected.0).as_str()) {
        return error_response(401, "invalid_token", "Invalid API Token");
    }

    let relative = path.strip_prefix("/client/v4").unwrap_or(&path);
    let segments: Vec<&str> = relative
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    if method == Method::GET && segments.as_slice() == ["user", "tokens", "verify"] {
        return ok(json!({"id": "token-id", "status": "active"}));
    }

    if method == Method::GET && segments.as_slice() == ["zones"] {
        return list_zones(&state, &query);
    }

    if segments.len() >= 3 && segments[0] == "zones" && segments[2] == "dns_records" {
        let zone_id = segments[1].to_owned();
        match (method, segments.len()) {
            (Method::GET, 3) => return list_records(&state, &zone_id, &query),
            (Method::POST, 3) => return create_record(&state, &zone_id, body_json),
            (Method::PUT, 4) => return update_record(&state, &zone_id, segments[3], body_json),
            (Method::DELETE, 4) => return delete_record(&state, &zone_id, segments[3]),
            _ => {}
        }
    }

    error_response(404, "not_found", "mock has no route for this request")
}

fn list_zones(
    state: &Arc<Mutex<MockState>>,
    query: &BTreeMap<String, String>,
) -> Response<Full<Bytes>> {
    let state = state.lock().unwrap();
    let name = query.get("name").map(|value| value.trim_end_matches('.'));
    let filtered: Vec<&(String, String)> = state
        .zones
        .iter()
        .filter(|(_, zone_name)| match name {
            Some(name) => zone_name.eq_ignore_ascii_case(name),
            None => true,
        })
        .collect();
    let per_page = query_per_page(query).min(state.zone_page_size).max(1);
    let page = query_page(query);
    let (items, info) = page_slice(&filtered, page, per_page);
    let zones: Vec<Value> = items
        .iter()
        .map(|item| {
            let (id, name) = *item;
            json!({"id": id, "name": name})
        })
        .collect();
    ok_page(Value::Array(zones), info)
}

fn list_records(
    state: &Arc<Mutex<MockState>>,
    zone_id: &str,
    query: &BTreeMap<String, String>,
) -> Response<Full<Bytes>> {
    let state = state.lock().unwrap();
    let name = query.get("name");
    let record_type = query.get("type");
    let filtered: Vec<&MockRecord> = state
        .records
        .iter()
        .filter(|record| {
            record.zone_id == zone_id
                && name
                    .map(|name| record.name.eq_ignore_ascii_case(name))
                    .unwrap_or(true)
                && record_type
                    .map(|kind| record.record_type.eq_ignore_ascii_case(kind))
                    .unwrap_or(true)
        })
        .collect();
    let per_page = query_per_page(query).min(state.record_page_size).max(1);
    let page = query_page(query);
    let (items, info) = page_slice(&filtered, page, per_page);
    let records: Vec<Value> = items.iter().map(|record| record_json(record)).collect();
    ok_page(Value::Array(records), info)
}

fn create_record(
    state: &Arc<Mutex<MockState>>,
    zone_id: &str,
    body: Option<Value>,
) -> Response<Full<Bytes>> {
    let Some(body) = body else {
        return error_response(400, "bad_request", "missing JSON body");
    };
    let mut state = state.lock().unwrap();
    let id = state.next_record_id();
    let record = MockRecord {
        id: id.clone(),
        zone_id: zone_id.to_owned(),
        record_type: field(&body, "type"),
        name: field(&body, "name"),
        content: field(&body, "content"),
        ttl: body.get("ttl").and_then(Value::as_u64).unwrap_or(1) as u32,
        proxied: body.get("proxied").and_then(Value::as_bool).unwrap_or(true),
    };
    let value = record_json(&record);
    state.records.push(record);
    ok(value)
}

fn update_record(
    state: &Arc<Mutex<MockState>>,
    zone_id: &str,
    record_id: &str,
    body: Option<Value>,
) -> Response<Full<Bytes>> {
    let Some(body) = body else {
        return error_response(400, "bad_request", "missing JSON body");
    };
    let mut state = state.lock().unwrap();
    let Some(record) = state
        .records
        .iter_mut()
        .find(|record| record.zone_id == zone_id && record.id == record_id)
    else {
        return error_response(404, "not_found", "record not found");
    };
    record.record_type = field(&body, "type");
    record.name = field(&body, "name");
    record.content = field(&body, "content");
    record.ttl = body.get("ttl").and_then(Value::as_u64).unwrap_or(1) as u32;
    record.proxied = body.get("proxied").and_then(Value::as_bool).unwrap_or(true);
    ok(record_json(record))
}

fn delete_record(
    state: &Arc<Mutex<MockState>>,
    zone_id: &str,
    record_id: &str,
) -> Response<Full<Bytes>> {
    let mut state = state.lock().unwrap();
    let before = state.records.len();
    state
        .records
        .retain(|record| !(record.zone_id == zone_id && record.id == record_id));
    if state.records.len() == before {
        return error_response(404, "not_found", "record not found");
    }
    ok(json!({"id": record_id}))
}

fn record_json(record: &MockRecord) -> Value {
    json!({
        "id": record.id,
        "zone_id": record.zone_id,
        "type": record.record_type,
        "name": record.name,
        "content": record.content,
        "ttl": record.ttl,
        "proxied": record.proxied,
    })
}

fn field(body: &Value, key: &str) -> String {
    body.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn query_page(query: &BTreeMap<String, String>) -> usize {
    query
        .get("page")
        .and_then(|value| value.parse().ok())
        .unwrap_or(1)
        .max(1)
}

fn query_per_page(query: &BTreeMap<String, String>) -> usize {
    query
        .get("per_page")
        .and_then(|value| value.parse().ok())
        .unwrap_or(20)
        .max(1)
}

fn page_slice<T>(items: &[T], page: usize, per_page: usize) -> (Vec<&T>, Value) {
    let total = items.len();
    let total_pages = if total == 0 {
        1
    } else {
        total.div_ceil(per_page)
    };
    let start = (page.saturating_sub(1)) * per_page;
    let page_items: Vec<&T> = items.iter().skip(start).take(per_page).collect();
    let info = json!({
        "page": page,
        "per_page": per_page,
        "count": page_items.len(),
        "total_count": total,
        "total_pages": total_pages,
    });
    (page_items, info)
}

fn parse_query(raw: &str) -> BTreeMap<String, String> {
    let mut query = BTreeMap::new();
    for pair in raw.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(key), percent_decode(value));
    }
    query
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = hex(bytes[index + 1]);
                let low = hex(bytes[index + 2]);
                match (high, low) {
                    (Some(high), Some(low)) => {
                        out.push(high * 16 + low);
                        index += 3;
                    }
                    _ => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn ok(result: Value) -> Response<Full<Bytes>> {
    respond(
        StatusCode::OK,
        json!({"success": true, "errors": [], "messages": [], "result": result}),
    )
}

fn ok_page(result: Value, info: Value) -> Response<Full<Bytes>> {
    respond(
        StatusCode::OK,
        json!({
            "success": true,
            "errors": [],
            "messages": [],
            "result": result,
            "result_info": info,
        }),
    )
}

fn error_response(status: u16, code: &str, message: &str) -> Response<Full<Bytes>> {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    respond(
        status,
        json!({
            "success": false,
            "errors": [{"code": 1000, "message": message, "code_string": code}],
            "messages": [],
            "result": null,
        }),
    )
}

fn respond(status: StatusCode, value: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(value.to_string())))
        .expect("mock response")
}
