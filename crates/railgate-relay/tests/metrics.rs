//! Prometheus scrape tests with a tiny text-format parser.

mod support;

use bytes::Bytes;
use http::header::AUTHORIZATION;
use http::Method;
use support::*;

fn metric(text: &str, name_and_labels: &str) -> f64 {
    for line in text.lines() {
        if line.starts_with(name_and_labels) {
            let value = line.rsplit_once(' ').map(|(_, value)| value).unwrap_or("");
            return value
                .parse()
                .unwrap_or_else(|_| panic!("could not parse metric line: {line:?}"));
        }
    }
    panic!("missing metric {name_and_labels}\n{text}");
}

fn family_present(text: &str, name: &str) -> bool {
    text.lines().any(|line| line.starts_with(name))
}

#[tokio::test]
async fn scrape_reports_traffic_histogram_bytes_and_auth_failures() {
    let relay = TestRelay::start(Some("metrics-token")).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("web", Some("metrics"))], "one").await;
    let host = relay.host("metrics");

    let (status, _, _) = http_request(relay.port, &host, Method::GET, "/hello", None).await;
    assert_eq!(status, 200);
    let payload = Bytes::from(vec![b'x'; 4096]);
    let (status, _, _) = http_request(
        relay.port,
        &host,
        Method::POST,
        "/echo",
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, 200);

    // Basic-auth and IP-denial counters.
    let _basic = connect_tunnel(
        &relay,
        vec![http_spec_access(
            "basic",
            Some("metrics-basic"),
            Some("user:pass"),
            &[],
        )],
        "basic",
    )
    .await;
    let (status, _, _) = http_request(
        relay.port,
        &relay.host("metrics-basic"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 401);

    let _ip = connect_tunnel(
        &relay,
        vec![http_spec_access(
            "ip",
            Some("metrics-ip"),
            None,
            &["203.0.113.0/24"],
        )],
        "ip",
    )
    .await;
    let (status, _, _) = http_request(
        relay.port,
        &relay.host("metrics-ip"),
        Method::GET,
        "/hello",
        None,
    )
    .await;
    assert_eq!(status, 403);

    // Metrics require the bearer token by default.
    let (status, _, _) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_railgate/metrics",
        None,
    )
    .await;
    assert_eq!(status, 401);

    let (status, headers, body) = http_request_with_headers(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_railgate/metrics",
        None,
        &[(AUTHORIZATION.as_str(), "Bearer metrics-token")],
    )
    .await;
    assert_eq!(status, 200);
    let content_type = headers.get("content-type").unwrap().to_str().unwrap();
    assert!(content_type.starts_with("text/plain; version=0.0.4"));
    let text = String::from_utf8(body.to_vec()).unwrap();

    assert_eq!(metric(&text, "railgate_tunnels_active{kind=\"http\"}"), 3.0);
    assert!(metric(&text, "railgate_sessions_active{protocol=\"v3\"}") >= 1.0);
    assert!(
        metric(
            &text,
            "railgate_requests_total{tunnel_kind=\"http\",status_class=\"2xx\"}"
        ) >= 2.0
    );
    let histogram_count = metric(&text, "railgate_request_duration_seconds_count");
    assert!(histogram_count >= 2.0);
    assert!(
        metric(
            &text,
            "railgate_request_duration_seconds_bucket{le=\"+Inf\"}"
        ) >= histogram_count
    );
    assert!(metric(&text, "railgate_request_duration_seconds_bucket{le=\"1\"}") > 0.0);
    assert!(metric(&text, "railgate_bytes_total{direction=\"in\"}") >= payload.len() as f64);
    assert!(metric(&text, "railgate_bytes_total{direction=\"out\"}") > 0.0);
    assert!(metric(&text, "railgate_auth_failures_total{kind=\"token\"}") >= 1.0);
    assert!(metric(&text, "railgate_auth_failures_total{kind=\"basic\"}") >= 1.0);
    assert!(metric(&text, "railgate_auth_failures_total{kind=\"ip\"}") >= 1.0);
    assert!(metric(&text, "process_resident_memory_bytes") > 0.0);
    assert!(text.contains("railgate_build_info{version=\""));
    for family in [
        "railgate_tcp_connections_total",
        "railgate_connect_total",
        "railgate_peer_forwards_total",
    ] {
        assert!(family_present(&text, family), "missing {family}");
    }

    relay.stop().await;
}

#[tokio::test]
async fn metrics_can_be_public_without_a_token() {
    let relay = TestRelay::start_cfg(0, Some("secret"), |cfg| {
        cfg.metrics_public = true;
    })
    .await;
    let (status, _, body) = http_request(
        relay.port,
        &relay.base_domain,
        Method::GET,
        "/_railgate/metrics",
        None,
    )
    .await;
    assert_eq!(status, 200);
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("railgate_build_info"));
    relay.stop().await;
}
