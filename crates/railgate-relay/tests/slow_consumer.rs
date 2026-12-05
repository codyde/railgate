mod support;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use http::header::HOST;
use http::{Method, Request};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use support::*;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// 50 MiB from the upstream, read slowly by the visitor. The relay must not
/// buffer the body: process RSS growth has to stay well below the payload.
#[tokio::test]
async fn slow_consumer_keeps_relay_memory_bounded() {
    let relay = TestRelay::start(None).await;
    let _tunnel = connect_tunnel(&relay, vec![http_spec("slow", Some("slow"))], "slow").await;

    // Warm up so allocator arenas and the tunnel session exist before the
    // baseline measurement.
    let (status, _, _) =
        http_request(relay.port, &relay.host("slow"), Method::GET, "/hello", None).await;
    assert_eq!(status, 200);

    let baseline = rss_kib();

    let peak = Arc::new(AtomicU64::new(baseline));
    let stop = CancellationToken::new();
    let monitor = {
        let peak = peak.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {
                        let now = rss_kib();
                        peak.fetch_max(now, Ordering::SeqCst);
                    }
                }
            }
        })
    };

    let stream = TcpStream::connect(("127.0.0.1", relay.port)).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .method(Method::GET)
        .uri("/slow")
        .header(HOST, relay.host("slow"))
        .body(Full::new(bytes::Bytes::new()))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), 200);

    let mut body = response.into_body();
    let mut total = 0usize;
    while let Some(frame) = body.frame().await {
        let frame = frame.expect("response body frame");
        if let Some(data) = frame.data_ref() {
            total += data.len();
            // A deliberately slow visitor (~64 KiB per 2 ms).
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    assert_eq!(
        total,
        50 * 1024 * 1024,
        "visitor must receive the whole body"
    );

    stop.cancel();
    monitor.await.unwrap();
    let peak = peak.load(Ordering::SeqCst);
    let growth = peak.saturating_sub(baseline);
    eprintln!("slow-consumer RSS: baseline {baseline} KiB, peak {peak} KiB, growth {growth} KiB");
    assert!(
        growth < 30 * 1024,
        "relay RSS grew {growth} KiB while streaming 50 MiB to a slow consumer"
    );

    relay.stop().await;
}

fn rss_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse()
                .unwrap_or(0);
        }
    }
    0
}
