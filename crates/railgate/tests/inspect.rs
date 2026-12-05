//! Real relay + client + inspector smoke test.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Upstream {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Upstream {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buffer = [0u8; 4096];
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        if read == 0 {
                            continue;
                        }
                        let body = br#"{"ok":true,"service":"upstream"}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(body);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

async fn wait_for_relay(url: &str, token: &str) -> reqwest::Client {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let ok = client
            .get(format!("{url}/_railgate/whoami"))
            .bearer_auth(token)
            .send()
            .await
            .map(|response| response.status().is_success())
            .unwrap_or(false);
        if ok {
            return client;
        }
        assert!(Instant::now() < deadline, "relay did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn inspect_endpoint_records_requests_through_the_real_relay() {
    let relay_port = free_port();
    let inspect_port = free_port();
    let upstream = Upstream::start();
    let data_dir = tempfile::tempdir().unwrap();
    let relay_url = format!("http://127.0.0.1:{relay_port}");
    let bin = env!("CARGO_BIN_EXE_railgate");

    let _relay = ChildGuard(
        Command::new(bin)
            .arg("serve")
            .env("PORT", relay_port.to_string())
            .env("RAILGATE_TOKEN", "t")
            .env("BASE_DOMAIN", format!("127.0.0.1:{relay_port}"))
            .env("RAILGATE_DATA_DIR", data_dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start relay"),
    );
    let client = wait_for_relay(&relay_url, "t").await;

    let _tunnel = ChildGuard(
        Command::new(bin)
            .args([
                "http",
                &format!("127.0.0.1:{}", upstream.port),
                "-s",
                "demo",
                "-r",
                &format!("ws://127.0.0.1:{relay_port}"),
                "-t",
                "t",
                &format!("--inspect=127.0.0.1:{inspect_port}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start tunnel"),
    );

    let inspect = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = client
            .get(format!("{relay_url}/_t/demo/hello?x=1"))
            .send()
            .await
            .map(|response| response.status().as_u16())
            .ok();
        if status == Some(200) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "tunnel never came up (last status {status:?})"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let list = loop {
        let list = inspect
            .get(format!("http://127.0.0.1:{inspect_port}/api/requests"))
            .send()
            .await
            .expect("inspector request")
            .json::<serde_json::Value>()
            .await
            .expect("inspector json");
        if list
            .as_array()
            .map(|items| !items.is_empty())
            .unwrap_or(false)
        {
            break list;
        }
        assert!(
            Instant::now() < deadline,
            "inspector never recorded the request"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let first = &list.as_array().unwrap()[0];
    assert_eq!(first["method"], "GET");
    assert_eq!(first["status"], 200);
    assert!(first["path"].as_str().unwrap().contains("/hello?x=1"));

    let detail: serde_json::Value = inspect
        .get(format!(
            "http://127.0.0.1:{inspect_port}/api/requests/{}",
            first["id"]
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        detail["response"]["body"]["text"],
        r#"{"ok":true,"service":"upstream"}"#
    );
    let headers = detail["response"]["headers"].as_array().unwrap();
    assert!(
        headers.iter().any(|header| header["name"]
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("content-type")),
        "missing content-type: {headers:?}"
    );
}
