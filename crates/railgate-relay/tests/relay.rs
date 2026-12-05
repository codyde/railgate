mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{AUTHORIZATION, LOCATION, SET_COOKIE};
use http::Method;
use railgate_proto::{RelayControl, V2_CONNECT_PATH, WHOAMI_PATH};
use support::*;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn proxies_get_through_subdomain() {
    let relay = TestRelay::start(None).await;
    let tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("web"))], "one").await;

    assert_eq!(tunnel.registered[0].name, "web");
    let expected_url = format!("http://web.localhost:{}", relay.port);
    assert_eq!(
        tunnel.registered[0].url.as_deref(),
        Some(expected_url.as_str())
    );
    let expected_path = format!("http://localhost:{}/_t/web", relay.port);
    assert_eq!(
        tunnel.registered[0].path_url.as_deref(),
        Some(expected_path.as_str())
    );

    let (status, headers, body) =
        http_request(relay.port, &relay.host("web"), Method::GET, "/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello");
    assert_eq!(headers.get("x-upstream").unwrap().to_str().unwrap(), "one");
    assert!(
        headers.get("server").is_none(),
        "proxied responses must not get the relay Server header"
    );

    // Forwarded headers match server.ts' addForwardedHeaders.
    let (_, _, body) = http_request(
        relay.port,
        &relay.host("web"),
        Method::GET,
        "/headers",
        None,
    )
    .await;
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["host"], relay.host("web"));
    assert_eq!(parsed["x-forwarded-proto"], "http");
    assert_eq!(parsed["x-forwarded-host"], relay.host("web"));
    assert!(parsed["x-forwarded-for"]
        .as_str()
        .unwrap()
        .contains("127.0.0.1"));
    assert!(parsed["forwarded"].as_str().unwrap().contains("proto=http"));

    relay.stop().await;
}

#[tokio::test]
async fn posts_a_five_mib_body_intact() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("big"))], "one").await;

    let body: Vec<u8> = (0..5 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let (status, _, echoed) = http_request(
        relay.port,
        &relay.host("big"),
        Method::POST,
        "/echo",
        Some(Bytes::from(body.clone())),
    )
    .await;

    assert_eq!(status, 200);
    assert_eq!(echoed.len(), body.len());
    assert_eq!(&echoed[..], &body[..]);
    relay.stop().await;
}

#[tokio::test]
async fn path_mode_routes_and_rewrites() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("path"))], "one").await;

    let (status, _, body) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/path/hello",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello");

    let (status, headers, _) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_t/path/redirect",
        None,
    )
    .await;
    assert_eq!(status, 302);
    assert_eq!(
        headers.get(LOCATION).unwrap().to_str().unwrap(),
        "/_t/path/login"
    );
    assert_eq!(
        headers.get(SET_COOKIE).unwrap().to_str().unwrap(),
        "sid=1; Path=/_t/path/; HttpOnly"
    );

    relay.stop().await;
}

#[tokio::test]
async fn warns_once_when_a_request_escapes_the_path_prefix() {
    let relay = TestRelay::start(None).await;
    let mut tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("escape"))], "one").await;

    let referer = "http://localhost/_t/escape/page".to_string();
    http_request_with_headers(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/escaped.js",
        None,
        &[("referer", referer.as_str())],
    )
    .await;

    let notice = timeout(Duration::from_secs(3), tunnel.events.recv())
        .await
        .expect("expected a notice")
        .expect("control stream alive");
    match notice {
        RelayControl::Notice { code, message } => {
            assert_eq!(code.as_deref(), Some("path-escape"));
            assert!(message.contains("escaped the tunnel path prefix"));
        }
        other => panic!("unexpected control message: {other:?}"),
    }

    // Only once per session.
    http_request_with_headers(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/escaped-again.js",
        None,
        &[("referer", referer.as_str())],
    )
    .await;
    assert!(
        timeout(Duration::from_millis(400), tunnel.events.recv())
            .await
            .is_err(),
        "second escape must not warn"
    );

    relay.stop().await;
}

#[tokio::test]
async fn rejects_bad_tokens_on_connect_and_whoami() {
    let relay = TestRelay::start(Some("secret")).await;

    match ws_connect_status(relay.port, Some("wrong")).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }
    match ws_connect_status(relay.port, None).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), 401);
        }
        other => panic!("expected HTTP 401, got {other:?}"),
    }

    let (status, _, _) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        WHOAMI_PATH,
        None,
    )
    .await;
    assert_eq!(status, 401);

    // The right token still works and yields the compatibility shape.
    let (status, headers, body) = http_request_with_headers(
        relay.port,
        &relay.base_domain,
        Method::GET,
        WHOAMI_PATH,
        None,
        &[(AUTHORIZATION.as_str(), "Bearer secret")],
    )
    .await;
    assert_eq!(status, 200);
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["protocolVersion"], 3);
    assert_eq!(value["protocolVersions"], serde_json::json!([3]));
    assert_eq!(value["baseDomain"], relay.base_domain);
    assert_eq!(value["protocol"], "http");
    assert_eq!(value["openMode"], false);
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    assert!(headers
        .get("server")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("railgate/"));

    relay.stop().await;
}

#[tokio::test]
async fn legacy_connect_path_returns_426_with_upgrade_hint() {
    let relay = TestRelay::start(None).await;
    let (status, _, body) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        V2_CONNECT_PATH,
        None,
    )
    .await;
    assert_eq!(status, 426);
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("protocol v3"), "body: {text}");
    assert!(text.contains("/_railgate/v3/connect"), "body: {text}");
    relay.stop().await;
}

#[tokio::test]
async fn unknown_tunnel_is_502() {
    let relay = TestRelay::start(None).await;
    let (status, _, body) =
        http_request(relay.port, &relay.host("nope"), Method::GET, "/", None).await;
    assert_eq!(status, 502);
    assert_eq!(
        String::from_utf8_lossy(&body),
        "No tunnel found for subdomain: nope\n"
    );
    relay.stop().await;
}

#[tokio::test]
async fn proxies_websocket_upgrades() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("ws", Some("ws"))], "one").await;

    let mut ws = ws_connect(relay.port, &relay.host("ws"), "/ws").await;
    ws.send(Message::Text("hello ws".into())).await.unwrap();
    let echoed = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for websocket echo")
        .expect("websocket stream ended")
        .expect("websocket error");
    assert_eq!(echoed, Message::Text("hello ws".into()));
    let _ = ws.close(None).await;
    relay.stop().await;
}

#[tokio::test]
async fn force_evicts_and_plain_conflicts() {
    let relay = TestRelay::start(None).await;
    let mut first = connect_tunnel(&relay, vec![http_spec("web", Some("dup"))], "first").await;

    let err = match try_connect(&relay, vec![http_spec("web2", Some("dup"))], "conflict").await {
        Ok(_) => panic!("duplicate name must conflict"),
        Err(err) => err,
    };
    assert!(err.contains("already in use"), "unexpected error: {err}");

    let mut forced = http_spec("web3", Some("dup"));
    forced.force = true;
    let _second = connect_tunnel(&relay, vec![forced], "second").await;

    let notice = timeout(Duration::from_secs(5), first.events.recv())
        .await
        .expect("expected reclaim notice")
        .expect("control stream alive");
    match notice {
        RelayControl::Notice { message, .. } => {
            assert!(
                message.contains("reclaimed"),
                "unexpected notice: {message}"
            );
        }
        other => panic!("unexpected control message: {other:?}"),
    }

    let (_, headers, body) =
        http_request(relay.port, &relay.host("dup"), Method::GET, "/hello", None).await;
    assert_eq!(&body[..], b"hello");
    assert_eq!(
        headers.get("x-upstream").unwrap().to_str().unwrap(),
        "second"
    );

    relay.stop().await;
}

#[tokio::test]
async fn reuses_pooled_tunnel_connections() {
    let relay = TestRelay::start(None).await;
    let tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("pool"))], "one").await;

    for _ in 0..3 {
        let (status, _, body) =
            http_request(relay.port, &relay.host("pool"), Method::GET, "/hello", None).await;
        assert_eq!(status, 200);
        assert_eq!(&body[..], b"hello");
    }

    assert_eq!(
        tunnel.streams_opened.load(Ordering::SeqCst),
        1,
        "sequential requests should reuse one tunnel HTTP connection"
    );
    relay.stop().await;
}

#[tokio::test]
async fn serves_dashboard_and_tunnels_api() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("dash"))], "one").await;
    // Give the 502-free path a request so counters move.
    let _ = http_request(relay.port, &relay.host("dash"), Method::GET, "/hello", None).await;

    let (status, headers, body) =
        http_request(relay.port, &relay.base_domain, Method::GET, "/", None).await;
    assert_eq!(status, 200);
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("<title>railgate</title>"));
    assert!(html.contains("Requests / Conns"));
    assert!(html.contains("tcpAddr"));
    assert_eq!(
        headers.get("server").unwrap().to_str().unwrap(),
        format!("railgate/{}", env!("CARGO_PKG_VERSION"))
    );

    let (status, headers, body) = http_request(
        relay.port,
        &relay.host("dashboard"),
        Method::GET,
        "/_railgate/api/tunnels",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    let data: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(data["baseDomain"], relay.base_domain);
    assert_eq!(data["protocol"], "http");
    assert_eq!(data["openMode"], true);
    assert_eq!(data["durableHistory"], false);
    let active = data["active"].as_array().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["subdomain"], "dash");
    assert_eq!(active[0]["kind"], "http");
    assert!(active[0].get("tcpAddr").is_none());
    assert_eq!(active[0]["requestCount"], 1);
    assert!(active[0]["url"].as_str().unwrap().contains("dash."));
    assert!(active[0]["wsConnections"].is_number());
    assert!(active[0]["pendingRequests"].is_number());
    assert!(data["history"].is_array());

    relay.stop().await;
}

#[tokio::test]
async fn emits_request_logs_on_the_control_stream() {
    let relay = TestRelay::start(None).await;
    let mut tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("log"))], "one").await;

    let (status, _, body) =
        http_request(relay.port, &relay.host("log"), Method::GET, "/hello", None).await;
    assert_eq!(status, 200);
    assert_eq!(&body[..], b"hello");

    let log = timeout(Duration::from_secs(3), async {
        loop {
            match tunnel.events.recv().await {
                Some(RelayControl::RequestLog(log)) => return log,
                Some(_) => continue,
                None => panic!("control stream closed"),
            }
        }
    })
    .await
    .expect("expected a RequestLog");
    assert_eq!(log.tunnel, "web");
    assert_eq!(log.method, "GET");
    assert_eq!(log.path, "/hello");
    assert_eq!(log.status, 200);
    assert_eq!(log.bytes_in, 0);
    assert_eq!(log.bytes_out, 5);
    assert!(log.duration_ms >= 0.0);

    relay.stop().await;
}

#[tokio::test]
async fn supports_multiple_tunnels_per_session() {
    let relay = TestRelay::start(None).await;
    let tunnel = connect_tunnel(
        &relay,
        vec![
            http_spec("a", Some("multi-a")),
            http_spec("b", Some("multi-b")),
        ],
        "multi",
    )
    .await;
    assert_eq!(tunnel.registered.len(), 2);

    for name in ["multi-a", "multi-b"] {
        let (status, _, body) =
            http_request(relay.port, &relay.host(name), Method::GET, "/hello", None).await;
        assert_eq!(status, 200);
        assert_eq!(&body[..], b"hello");
    }
    relay.stop().await;
}

#[tokio::test]
async fn rejects_declared_bodies_over_the_limit() {
    let relay = TestRelay::start_with(None, 1024, Duration::from_secs(5)).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("limit"))], "one").await;

    let (status, _, body) = http_request(
        relay.port,
        &relay.host("limit"),
        Method::POST,
        "/echo",
        Some(Bytes::from(vec![b'x'; 4096])),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(&body[..], b"Request body too large\n");
    relay.stop().await;
}

#[tokio::test]
async fn times_out_when_the_tunnel_never_responds() {
    let relay = TestRelay::start_with(None, 100 * 1024 * 1024, Duration::from_millis(300)).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("hang"))], "one").await;

    let (status, _, body) =
        http_request(relay.port, &relay.host("hang"), Method::GET, "/hang", None).await;
    assert_eq!(status, 504);
    assert_eq!(&body[..], "Tunnel request timed out\n".as_bytes());
    relay.stop().await;
}

#[tokio::test]
async fn tcp_registration_reports_configuration_and_port_errors() {
    // No RAILGATE_TCP_PORTS: clearly disabled.
    let relay = TestRelay::start(None).await;
    let err = match try_connect(&relay, vec![tcp_spec("tcp", Some("tcp-off"), None)], "one").await {
        Ok(_) => panic!("tcp must be disabled without RAILGATE_TCP_PORTS"),
        Err(err) => err,
    };
    assert!(err.contains("disabled"), "unexpected error: {err}");
    relay.stop().await;

    // With a range: a requested port is honored, a second claim is rejected,
    // and ports outside the range are rejected.
    let relay = TestRelay::start_cfg(0, None, |cfg| {
        cfg.tcp_ports = Some("61610-61620".to_string());
        cfg.tcp_host = Some("127.0.0.1".to_string());
    })
    .await;

    let first = connect_tunnel(
        &relay,
        vec![tcp_spec("tcp", Some("tcp-one"), Some(61610))],
        "one",
    )
    .await;
    assert_eq!(first.registered[0].kind, "tcp");
    assert_eq!(
        first.registered[0].tcp_addr.as_deref(),
        Some("127.0.0.1:61610")
    );

    let err = match try_connect(
        &relay,
        vec![tcp_spec("tcp", Some("tcp-two"), Some(61610))],
        "two",
    )
    .await
    {
        Ok(_) => panic!("the port is already taken"),
        Err(err) => err,
    };
    assert!(err.contains("unavailable"), "unexpected error: {err}");

    let err = match try_connect(
        &relay,
        vec![tcp_spec("tcp", Some("tcp-out"), Some(61000))],
        "three",
    )
    .await
    {
        Ok(_) => panic!("port outside RAILGATE_TCP_PORTS must fail"),
        Err(err) => err,
    };
    assert!(err.contains("unavailable"), "unexpected error: {err}");

    relay.stop().await;
}

#[tokio::test]
async fn reserves_the_dashboard_subdomain() {
    let relay = TestRelay::start(None).await;
    let err = match try_connect(&relay, vec![http_spec("d", Some("dashboard"))], "x").await {
        Ok(_) => panic!("dashboard must be reserved"),
        Err(err) => err,
    };
    assert!(err.contains("reserved"), "unexpected error: {err}");
    relay.stop().await;
}
