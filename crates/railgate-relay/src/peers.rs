//! Database-free relay peering.
//!
//! Replicas learn which one owns a tunnel name by asking each other's
//! authenticated internal endpoints and caching the answer briefly. Requests
//! that land on the wrong replica are proxied over HTTP/1.1 (upgrades
//! included) with an `x-railgate-hop: 1` marker so a request can never bounce
//! between replicas twice. TCP tunnels are deliberately not peered: their
//! ports are bound per replica.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::stream::{FuturesUnordered, StreamExt};
use http::header::{HeaderValue, CONNECTION, CONTENT_TYPE, HOST, UPGRADE};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use railgate_proto::RelayControl;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::{lookup_host, TcpStream};

use crate::body::{self, BoxError, ReqBody, RespBody};
use crate::config::RelayConfig;
use crate::dashboard::DashboardData;
use crate::state::{SharedState, Tunnel};

pub(crate) const PEER_SECRET_HEADER: &str = "x-railgate-peer-secret";
pub(crate) const INSTANCE_HEADER: &str = "x-railgate-instance";
pub(crate) const HOP_HEADER: &str = "x-railgate-hop";

const OWNER_TTL: Duration = Duration::from_secs(5);
const NEGATIVE_TTL: Duration = Duration::from_secs(1);
const OWNER_TIMEOUT: Duration = Duration::from_millis(300);
const EVICT_TIMEOUT: Duration = Duration::from_millis(500);
const CLUSTER_TIMEOUT: Duration = Duration::from_millis(1000);
const DNS_REFRESH: Duration = Duration::from_secs(10);
const PEER_BUF_SIZE: usize = 16 * 1024;

// ── Registry / cache ────────────────────────────────────────────────────────

struct CacheEntry {
    peer: Option<String>,
    expires: Instant,
}

pub(crate) struct PeerRegistry {
    instance: String,
    secret: String,
    secret_hash: [u8; 32],
    self_addr: Option<String>,
    static_peers: Vec<String>,
    dns: Option<String>,
    resolved: RwLock<Vec<String>>,
    cache: Mutex<HashMap<String, CacheEntry>>,
}

impl PeerRegistry {
    /// Build the peer layer. `None` when no peers are configured.
    pub(crate) async fn from_config(cfg: &RelayConfig) -> anyhow::Result<Option<Arc<Self>>> {
        if cfg.peers.is_empty() && cfg.peers_dns.is_none() {
            return Ok(None);
        }
        let secret = cfg
            .peer_secret
            .clone()
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "RAILGATE_PEER_SECRET is required when RAILGATE_PEERS or RAILGATE_PEERS_DNS is set"
                )
            })?;

        let mut static_peers = Vec::new();
        for peer in &cfg.peers {
            let peer = normalize_peer(peer)?;
            if !is_self(&peer, cfg.self_addr.as_deref()) {
                static_peers.push(peer);
            }
        }

        let registry = Arc::new(Self {
            instance: format!("{:016x}", rand::random::<u64>()),
            secret_hash: Sha256::digest(secret.as_bytes()).into(),
            secret,
            self_addr: cfg.self_addr.clone(),
            static_peers: static_peers.clone(),
            dns: cfg.peers_dns.clone(),
            resolved: RwLock::new(static_peers),
            cache: Mutex::new(HashMap::new()),
        });

        if let Some(dns) = &registry.dns {
            registry.refresh_dns().await;
            spawn_dns_refresh(Arc::downgrade(&registry), dns.clone());
        }
        Ok(Some(registry))
    }

    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    pub(crate) fn local_label(&self) -> String {
        self.self_addr
            .clone()
            .unwrap_or_else(|| "local".to_string())
    }

    fn current_peers(&self) -> Vec<String> {
        self.resolved.read().unwrap().clone()
    }

    fn cache_get(&self, name: &str) -> Option<Option<String>> {
        let mut cache = self.cache.lock().unwrap();
        let entry = cache.get(name)?;
        if entry.expires <= Instant::now() {
            cache.remove(name);
            return None;
        }
        Some(entry.peer.clone())
    }

    fn cache_set(&self, name: &str, peer: Option<String>) {
        let ttl = if peer.is_some() {
            OWNER_TTL
        } else {
            NEGATIVE_TTL
        };
        self.cache.lock().unwrap().insert(
            name.to_string(),
            CacheEntry {
                peer,
                expires: Instant::now() + ttl,
            },
        );
    }

    pub(crate) fn invalidate(&self, name: &str) {
        self.cache.lock().unwrap().remove(name);
    }

    /// Fresh peer lookup (used by registration conflict checks).
    async fn lookup_fresh(&self, name: &str) -> Option<String> {
        let found = self.fanout_owner(name).await;
        self.cache_set(name, found.clone());
        found
    }

    /// Cached lookup for the visitor request path.
    pub(crate) async fn owner(&self, name: &str, use_cache: bool) -> Option<String> {
        if use_cache {
            if let Some(cached) = self.cache_get(name) {
                return cached;
            }
        }
        self.lookup_fresh(name).await
    }

    async fn fanout_owner(&self, name: &str) -> Option<String> {
        let peers = self.current_peers();
        if peers.is_empty() {
            return None;
        }
        let mut calls = FuturesUnordered::new();
        for peer in peers {
            let secret = self.secret.clone();
            let instance = self.instance.clone();
            let name = name.to_string();
            calls.push(async move { owner_call(peer, name, secret, instance).await });
        }
        let deadline = tokio::time::Instant::now() + OWNER_TIMEOUT;
        loop {
            let next = tokio::time::timeout_at(deadline, calls.next()).await;
            match next {
                Ok(Some(Some((peer, _)))) => return Some(peer),
                Ok(Some(None)) => continue,
                Ok(None) | Err(_) => return None,
            }
        }
    }

    pub(crate) async fn evict_on(&self, peer: &str, name: &str) -> bool {
        let path = format!("/_railgate/internal/evict/{name}");
        match tokio::time::timeout(
            EVICT_TIMEOUT,
            peer_request(peer, Method::POST, &path, &self.secret, EVICT_TIMEOUT),
        )
        .await
        {
            Ok(Ok((status, _, _))) => status.is_success(),
            _ => false,
        }
    }

    pub(crate) fn authorize(&self, headers: &HeaderMap) -> bool {
        let Some(provided) = headers
            .get(PEER_SECRET_HEADER)
            .and_then(|value| value.to_str().ok())
        else {
            return false;
        };
        let digest: [u8; 32] = Sha256::digest(provided.as_bytes()).into();
        digest.ct_eq(&self.secret_hash).into()
    }

    async fn refresh_dns(&self) {
        let Some(target) = &self.dns else {
            return;
        };
        let resolved = match tokio::time::timeout(Duration::from_secs(2), lookup_host(target)).await
        {
            Ok(Ok(addrs)) => {
                let mut out = BTreeSet::new();
                for addr in addrs {
                    let peer = match addr.ip() {
                        std::net::IpAddr::V4(ip) => format!("http://{ip}:{}", addr.port()),
                        std::net::IpAddr::V6(ip) => format!("http://[{ip}]:{}", addr.port()),
                    };
                    if !is_self(&peer, self.self_addr.as_deref()) {
                        out.insert(peer);
                    }
                }
                out
            }
            Ok(Err(err)) => {
                tracing::warn!(target = %target, error = %err, "peer DNS lookup failed");
                return;
            }
            Err(_) => {
                tracing::warn!(target = %target, "peer DNS lookup timed out");
                return;
            }
        };

        let merged: Vec<String> = self.static_peers.iter().cloned().chain(resolved).collect();
        *self.resolved.write().unwrap() = dedupe(merged);
    }
}

fn spawn_dns_refresh(registry: Weak<PeerRegistry>, dns: String) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(DNS_REFRESH).await;
            let Some(registry) = registry.upgrade() else {
                return;
            };
            if registry.dns.as_deref() != Some(dns.as_str()) {
                return;
            }
            registry.refresh_dns().await;
        }
    });
}

fn dedupe(peers: Vec<String>) -> Vec<String> {
    let mut set = BTreeSet::new();
    for peer in peers {
        set.insert(peer);
    }
    set.into_iter().collect()
}

// ── Registration conflict hook ──────────────────────────────────────────────

pub(crate) enum PeerNameCheck {
    Clear,
    Evicted,
    Conflict(String),
    EvictionFailed(String),
}

/// Ask peers whether they own `name`; force evicts the owner.
pub(crate) async fn check_name(state: &SharedState, name: &str, force: bool) -> PeerNameCheck {
    let Some(peers) = &state.peers else {
        return PeerNameCheck::Clear;
    };
    let Some(owner) = peers.lookup_fresh(name).await else {
        return PeerNameCheck::Clear;
    };
    if !force {
        return PeerNameCheck::Conflict(format!("Subdomain \"{name}\" is already in use"));
    }
    if peers.evict_on(&owner, name).await {
        peers.invalidate(name);
        PeerNameCheck::Evicted
    } else {
        PeerNameCheck::EvictionFailed(format!(
            "Subdomain \"{name}\" is held by replica {owner} and could not be evicted"
        ))
    }
}

// ── Internal endpoints ──────────────────────────────────────────────────────

pub(crate) async fn handle_internal(
    state: &SharedState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> Response<RespBody> {
    let Some(peers) = &state.peers else {
        return plain(StatusCode::NOT_FOUND, "Not found\n", "");
    };
    if !peers.authorize(headers) {
        return plain(
            StatusCode::UNAUTHORIZED,
            "Invalid peer secret\n",
            peers.instance(),
        );
    }

    let rest = path
        .strip_prefix("/_railgate/internal/")
        .unwrap_or_default();
    if rest == "tunnels" && method == Method::GET {
        let data = crate::server::dashboard_data(state, None).await;
        return json(StatusCode::OK, &data, peers.instance());
    }
    if let Some(name) = rest.strip_prefix("owner/") {
        if method == Method::GET {
            let owner = state
                .tunnel(name)
                .map(|tunnel| tunnel.is_live())
                .unwrap_or(false);
            let body = serde_json::json!({ "owner": owner });
            return json(
                if owner {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                },
                &body,
                peers.instance(),
            );
        }
        return plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method not allowed\n",
            peers.instance(),
        );
    }
    if let Some(name) = rest.strip_prefix("evict/") {
        if method != Method::POST {
            return plain(
                StatusCode::METHOD_NOT_ALLOWED,
                "Method not allowed\n",
                peers.instance(),
            );
        }
        let mut evicted = false;
        if let Some(tunnel) = state.tunnel(name) {
            if tunnel.is_live() {
                evict_local(state, &tunnel);
                evicted = true;
            }
        }
        let body = serde_json::json!({ "evicted": evicted });
        return json(StatusCode::OK, &body, peers.instance());
    }
    plain(StatusCode::NOT_FOUND, "Not found\n", peers.instance())
}

fn evict_local(state: &SharedState, tunnel: &Arc<Tunnel>) {
    if tunnel.v2.is_none() {
        if let Some(session) = tunnel.session.upgrade() {
            session.notify(RelayControl::Notice {
                message: format!(
                    "Subdomain \"{}\" was reclaimed by a new tunnel",
                    tunnel.name
                ),
                code: Some("reclaimed".to_string()),
            });
        }
    }
    state.retire_tunnel(tunnel, "subdomain reclaimed");
}

fn plain(status: StatusCode, message: &str, instance: &str) -> Response<RespBody> {
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain")
        .header("server", crate::SERVER_HEADER)
        .body(body::full(Bytes::from(message.to_string())))
        .expect("peer response");
    if !instance.is_empty() {
        if let Ok(value) = HeaderValue::from_str(instance) {
            response.headers_mut().insert(INSTANCE_HEADER, value);
        }
    }
    response
}

fn json<T: serde::Serialize>(status: StatusCode, value: &T, instance: &str) -> Response<RespBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let mut response = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header("server", crate::SERVER_HEADER)
        .body(body::full(Bytes::from(bytes)))
        .expect("peer json");
    if !instance.is_empty() {
        if let Ok(value) = HeaderValue::from_str(instance) {
            response.headers_mut().insert(INSTANCE_HEADER, value);
        }
    }
    response
}

// ── Cluster dashboard ───────────────────────────────────────────────────────

pub(crate) async fn cluster_data(state: &SharedState) -> DashboardData {
    let Some(peers) = &state.peers else {
        return crate::server::dashboard_data(state, None).await;
    };
    let label = peers.local_label();
    let mut data = crate::server::dashboard_data(state, Some(label)).await;
    let instance = peers.instance().to_string();
    let secret = peers.secret.clone();

    let mut calls = FuturesUnordered::new();
    for peer in peers.current_peers() {
        let secret = secret.clone();
        let instance = instance.clone();
        calls.push(async move { peer_tunnels(peer, secret, instance).await });
    }
    while let Some(result) = calls.next().await {
        let Some((peer, remote_instance, mut remote)) = result else {
            continue;
        };
        if remote_instance == instance {
            continue;
        }
        for mut tunnel in remote.active.drain(..) {
            tunnel.replica = Some(peer.clone());
            data.active.push(tunnel);
        }
    }
    data.active.sort_by(|a, b| {
        a.subdomain
            .cmp(&b.subdomain)
            .then_with(|| a.replica.cmp(&b.replica))
    });
    data
}

async fn peer_tunnels(
    peer: String,
    secret: String,
    instance: String,
) -> Option<(String, String, DashboardData)> {
    let result = tokio::time::timeout(
        CLUSTER_TIMEOUT,
        peer_request(
            &peer,
            Method::GET,
            "/_railgate/internal/tunnels",
            &secret,
            CLUSTER_TIMEOUT,
        ),
    )
    .await
    .ok()?
    .ok()?;
    let (status, headers, body) = result;
    if !status.is_success() {
        return None;
    }
    let remote_instance = headers
        .get(INSTANCE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if remote_instance == instance {
        return None;
    }
    let data: DashboardData = serde_json::from_slice(&body).ok()?;
    Some((peer, remote_instance, data))
}

// ── Visitor hop proxy ───────────────────────────────────────────────────────

pub(crate) struct PeerForward {
    pub(crate) method: Method,
    pub(crate) uri: String,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Incoming,
    pub(crate) on_upgrade: Option<hyper::upgrade::OnUpgrade>,
}

pub(crate) async fn proxy(
    state: SharedState,
    peer: &str,
    forward: PeerForward,
) -> Response<RespBody> {
    let metrics = state.metrics.clone();
    let response = proxy_inner(state, peer, forward).await;
    let status = response.status();
    metrics.peer_forward(
        status.is_success() || status.is_redirection() || status == StatusCode::SWITCHING_PROTOCOLS,
    );
    response
}

async fn proxy_inner(state: SharedState, peer: &str, forward: PeerForward) -> Response<RespBody> {
    if forward.headers.contains_key(HOP_HEADER) {
        return plain(
            StatusCode::BAD_GATEWAY,
            "Tunnel request loop detected\n",
            "",
        );
    }
    let Some((host, port)) = peer_origin(peer) else {
        return plain(StatusCode::BAD_GATEWAY, "Invalid peer address\n", "");
    };
    let stream = match tokio::time::timeout(
        Duration::from_secs(10),
        TcpStream::connect((host.as_str(), port)),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        _ => return plain(StatusCode::BAD_GATEWAY, "Tunnel replica unreachable\n", ""),
    };
    let _ = stream.set_nodelay(true);

    let mut builder = hyper::client::conn::http1::Builder::new();
    builder.max_buf_size(PEER_BUF_SIZE);
    let (mut sender, connection) = match builder.handshake(TokioIo::new(stream)).await {
        Ok(pair) => pair,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "Tunnel replica unreachable\n", ""),
    };
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });

    let is_upgrade = forward.headers.contains_key(UPGRADE);
    let mut headers = forward.headers;
    strip_hop_by_hop(&mut headers, is_upgrade);
    headers.insert(HOP_HEADER, HeaderValue::from_static("1"));

    let uri = match forward.uri.parse::<Uri>() {
        Ok(uri) => uri,
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Bad request path\n", ""),
    };
    let body: ReqBody = forward
        .body
        .map_err(|err| Box::new(err) as BoxError)
        .boxed();
    let mut outbound = Request::new(body);
    *outbound.method_mut() = forward.method;
    *outbound.uri_mut() = uri;
    *outbound.headers_mut() = headers;

    let response = match tokio::time::timeout(
        state.cfg.request_timeout,
        sender.send_request(outbound),
    )
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => {
            tracing::debug!(error = %err, peer = %peer, "peer proxy failed");
            return plain(
                StatusCode::BAD_GATEWAY,
                "Tunnel replica request failed\n",
                "",
            );
        }
        Err(_) => {
            return plain(
                StatusCode::GATEWAY_TIMEOUT,
                "Tunnel replica timed out\n",
                "",
            )
        }
    };

    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return proxy_upgrade(response, forward.on_upgrade, sender);
    }

    let status = response.status();
    let (mut parts, response_body) = response.into_parts();
    strip_hop_by_hop(&mut parts.headers, false);
    let body = response_body
        .map_err(|err| Box::new(err) as BoxError)
        .boxed();
    let mut proxy_response = Response::new(body);
    *proxy_response.status_mut() = status;
    *proxy_response.headers_mut() = parts.headers;
    proxy_response
}

fn proxy_upgrade(
    mut response: Response<Incoming>,
    inbound: Option<hyper::upgrade::OnUpgrade>,
    sender: SendRequest<ReqBody>,
) -> Response<RespBody> {
    let Some(inbound) = inbound else {
        return plain(
            StatusCode::BAD_GATEWAY,
            "Tunnel replica request failed\n",
            "",
        );
    };
    let outbound = hyper::upgrade::on(&mut response);
    let parts = response.into_parts().0;
    tokio::spawn(async move {
        let _sender = sender;
        if let (Ok(inbound), Ok(outbound)) = tokio::join!(inbound, outbound) {
            let mut inbound = TokioIo::new(inbound);
            let mut outbound = TokioIo::new(outbound);
            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
        }
    });
    Response::from_parts(parts, body::empty())
}

fn strip_hop_by_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    const HOP: [&str; 8] = [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    if let Some(connection) = headers
        .get(CONNECTION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
    {
        for token in connection.split(',') {
            let name = token.trim();
            if name.is_empty() {
                continue;
            }
            if keep_upgrade
                && (name.eq_ignore_ascii_case("upgrade") || name.eq_ignore_ascii_case("keep-alive"))
            {
                continue;
            }
            headers.remove(name);
        }
    }
    for name in HOP {
        if keep_upgrade && (name == "connection" || name == "upgrade") {
            continue;
        }
        headers.remove(name);
    }
}

// ── Peer HTTP helpers ───────────────────────────────────────────────────────

async fn owner_call(
    peer: String,
    name: String,
    secret: String,
    instance: String,
) -> Option<(String, String)> {
    let path = format!("/_railgate/internal/owner/{name}");
    let result = tokio::time::timeout(
        OWNER_TIMEOUT,
        peer_request(&peer, Method::GET, &path, &secret, OWNER_TIMEOUT),
    )
    .await
    .ok()?
    .ok()?;
    let (status, headers, _) = result;
    if status != StatusCode::OK {
        return None;
    }
    let remote_instance = headers
        .get(INSTANCE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if remote_instance == instance {
        return None;
    }
    Some((peer, remote_instance))
}

async fn peer_request(
    peer: &str,
    method: Method,
    path: &str,
    secret: &str,
    timeout: Duration,
) -> Result<(StatusCode, HeaderMap, Bytes), String> {
    let Some((host, port)) = peer_origin(peer) else {
        return Err("invalid peer address".to_string());
    };
    let host_header = peer
        .parse::<Uri>()
        .ok()
        .and_then(|uri| uri.authority().map(|authority| authority.to_string()))
        .unwrap_or_else(|| host.clone());
    let stream = tokio::time::timeout(timeout, TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| "peer connect timed out".to_string())?
        .map_err(|err| err.to_string())?;
    let _ = stream.set_nodelay(true);

    let mut builder = hyper::client::conn::http1::Builder::new();
    builder.max_buf_size(PEER_BUF_SIZE);
    let (mut sender, connection) = builder
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|err| err.to_string())?;
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(PEER_SECRET_HEADER, secret)
        .header(HOST, host_header)
        .body(body::empty())
        .map_err(|err| err.to_string())?;
    let (status, headers, response_body) = tokio::time::timeout(timeout, async {
        let response = sender.send_request(request).await?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await?.to_bytes();
        Ok::<_, BoxError>((status, headers, body))
    })
    .await
    .map_err(|_| "peer request timed out".to_string())?
    .map_err(|err| err.to_string())?;
    Ok((status, headers, response_body))
}

fn peer_origin(peer: &str) -> Option<(String, u16)> {
    let uri: Uri = peer.parse().ok()?;
    let host = uri.host()?.to_string();
    let port = uri.port_u16().unwrap_or(80);
    Some((host, port))
}

fn normalize_peer(raw: &str) -> anyhow::Result<String> {
    let raw = raw.trim().trim_end_matches('/');
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let uri: Uri = with_scheme
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid peer URL {raw:?}"))?;
    if uri.scheme_str() != Some("http") {
        anyhow::bail!("peer URL {raw:?} must use http:// (private-network traffic is plaintext)");
    }
    let authority = uri
        .authority()
        .ok_or_else(|| anyhow::anyhow!("peer URL {raw:?} needs a host:port"))?;
    Ok(format!("http://{authority}"))
}

fn is_self(peer: &str, self_addr: Option<&str>) -> bool {
    let Some(self_addr) = self_addr else {
        return false;
    };
    let Some((peer_host, peer_port)) = peer_origin(peer) else {
        return false;
    };
    let normalized = if self_addr.contains("://") {
        self_addr.to_string()
    } else {
        format!("http://{self_addr}")
    };
    match peer_origin(&normalized) {
        Some((self_host, self_port)) => {
            peer_port == self_port && peer_host.eq_ignore_ascii_case(&self_host)
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_peer_urls() {
        assert_eq!(
            normalize_peer("http://10.0.0.2:3000/").unwrap(),
            "http://10.0.0.2:3000"
        );
        assert_eq!(
            normalize_peer("10.0.0.2:3000").unwrap(),
            "http://10.0.0.2:3000"
        );
        assert!(normalize_peer("https://10.0.0.2:3000").is_err());
        assert!(normalize_peer("not a url").is_err());
    }

    #[test]
    fn self_detection() {
        assert!(is_self("http://127.0.0.1:3000", Some("127.0.0.1:3000")));
        assert!(is_self(
            "http://127.0.0.1:3000",
            Some("http://127.0.0.1:3000/")
        ));
        assert!(!is_self("http://127.0.0.1:3001", Some("127.0.0.1:3000")));
    }

    #[tokio::test]
    async fn peers_require_a_secret() {
        let cfg = RelayConfig {
            peers: vec!["http://127.0.0.1:1".to_string()],
            ..Default::default()
        };
        assert!(PeerRegistry::from_config(&cfg).await.is_err());
    }

    #[test]
    fn hop_header_name_is_internal() {
        assert_eq!(HOP_HEADER, "x-railgate-hop");
        assert_eq!(INSTANCE_HEADER, "x-railgate-instance");
    }
}
