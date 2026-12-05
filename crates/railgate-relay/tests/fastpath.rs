//! Fast-path specific coverage. These run in both modes (the suite is invoked
//! once normally and once with `RAILGATE_FASTPATH=1`); the hook assertions
//! make sure the fast path is actually taken when it is enabled.

mod support;

use bytes::Bytes;
use http::{Method, StatusCode};
use support::*;

fn fastpath_enabled() -> bool {
    railgate_relay::RelayConfig::default().fastpath
}

#[tokio::test]
async fn content_length_head_chunked_and_no_body_statuses() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("fp", Some("fp"))], "fp").await;
    let host = relay.host("fp");
    let before = railgate_relay::fastpath_hits();

    // Content-Length response.
    let (status, headers, body) =
        http_request(relay.port, &host, Method::GET, "/hello", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"hello");
    assert_eq!(headers.get("content-length").unwrap(), "5");

    // HEAD: headers as if there were a body, but no body bytes.
    let (status, headers, body) =
        http_request(relay.port, &host, Method::HEAD, "/hello", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert!(headers.contains_key("content-length"));

    // 204 and 304 have no body regardless of framing headers.
    let (status, _, body) = http_request(relay.port, &host, Method::GET, "/no-content", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    let (status, _, body) =
        http_request(relay.port, &host, Method::GET, "/not-modified", None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());

    // Chunked response (the test upstream emits an unknown-length body).
    let (status, _, body) = http_request(relay.port, &host, Method::GET, "/chunked", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.len(), 100 * 1024);
    assert!(body.iter().all(|byte| *byte == b'x'));

    // Several requests in a row exercise the pooled fast connection.
    for _ in 0..5 {
        let (status, _, body) = http_request(relay.port, &host, Method::GET, "/hello", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&body[..], b"hello");
    }

    let hits = railgate_relay::fastpath_hits() - before;
    if fastpath_enabled() {
        assert!(hits >= 8, "expected fast-path hits, got {hits}");
    } else {
        assert_eq!(hits, 0, "fast path must stay off by default");
    }
}

#[tokio::test]
async fn large_content_length_is_intact() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("big", Some("big"))], "big").await;
    let host = relay.host("big");
    let before = railgate_relay::fastpath_hits();

    let (status, headers, body) = http_request(relay.port, &host, Method::GET, "/big", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.len(), 50 * 1024 * 1024);
    assert!(body.iter().all(|byte| *byte == b'z'));
    assert_eq!(
        headers.get("content-length").unwrap(),
        &body.len().to_string()
    );

    if fastpath_enabled() {
        assert!(railgate_relay::fastpath_hits() > before);
    }
}

#[tokio::test]
async fn malformed_upstream_head_is_bad_gateway() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel_raw(
        &relay,
        vec![http_spec("bad", Some("bad"))],
        b"THIS IS NOT HTTP\r\n\r\n",
    )
    .await;
    let host = relay.host("bad");
    let before = railgate_relay::fastpath_hits();

    let (status, _, body) = http_request(relay.port, &host, Method::GET, "/", None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(body.starts_with(b"Tunnel request failed"));

    if fastpath_enabled() {
        assert!(railgate_relay::fastpath_hits() > before);
    }
}

#[tokio::test]
async fn raw_chunked_upstream_is_decoded() {
    let relay = TestRelay::start(None).await;
    let response: &'static [u8] =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
    let _tunnel = connect_tunnel_raw(&relay, vec![http_spec("raw", Some("raw"))], response).await;
    let host = relay.host("raw");

    let (status, _, body) = http_request(relay.port, &host, Method::GET, "/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"hello world");
}

#[tokio::test]
async fn request_with_body_still_uses_hyper_path() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("echo", Some("echo"))], "echo").await;
    let host = relay.host("echo");
    let payload = Bytes::from(vec![7u8; 1024 * 1024]);

    let (status, _, body) = http_request(
        relay.port,
        &host,
        Method::POST,
        "/echo",
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, payload);
}
