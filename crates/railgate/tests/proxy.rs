//! Real relay + `railgate proxy` integration: SOCKS5, HTTP proxy and a denied
//! target mapped to the SOCKS "not allowed by ruleset" reply.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
                        let body = br#"{"ok":true,"via":"proxy"}"#;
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

async fn wait_for_relay(url: &str) {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if client
            .get(format!("{url}/_railgate/whoami"))
            .bearer_auth("t")
            .send()
            .await
            .map(|response| response.status().is_success())
            .unwrap_or(false)
        {
            return;
        }
        assert!(Instant::now() < deadline, "relay did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn socks_connect(port: u16, target: u16) -> std::io::Result<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut greeting = [0u8; 2];
    stream.read_exact(&mut greeting).await?;
    assert_eq!(greeting, [5, 0]);
    let mut request = vec![5, 1, 0, 1];
    request.extend_from_slice(&Ipv4Addr::LOCALHOST.octets());
    request.extend_from_slice(&target.to_be_bytes());
    stream.write_all(&request).await?;
    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await?;
    if reply[1] == 0 {
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        assert!(
            String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200"),
            "unexpected upstream response"
        );
    }
    Ok(reply[1])
}

async fn http_absolute(port: u16, target: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(
            format!(
                "GET http://127.0.0.1:{target}/api HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

async fn http_connect(port: u16, target: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(
            format!("CONNECT 127.0.0.1:{target} HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(String::from_utf8_lossy(&head).contains("200 Connection Established"));
    stream
        .write_all(b"GET /api HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn proxy_egresses_through_the_real_relay() {
    let relay_port = free_port();
    let socks_port = free_port();
    let http_port = free_port();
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
            .env(
                "RAILGATE_CONNECT_ALLOW",
                format!("127.0.0.1:{}", upstream.port),
            )
            .env("RAILGATE_DATA_DIR", data_dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start relay"),
    );
    wait_for_relay(&relay_url).await;

    let _proxy = ChildGuard(
        Command::new(bin)
            .args([
                "proxy",
                "--socks5",
                &format!("127.0.0.1:{socks_port}"),
                "--http",
                &format!("127.0.0.1:{http_port}"),
                "-r",
                &format!("ws://127.0.0.1:{relay_port}"),
                "-t",
                "t",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start proxy"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let allowed_code = socks_connect(socks_port, upstream.port).await.unwrap_or(1);
        if allowed_code == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "SOCKS proxy did not become ready (code {allowed_code})"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let denied_port = free_port();
    assert_eq!(socks_connect(socks_port, denied_port).await.unwrap(), 0x02);

    let absolute = http_absolute(http_port, upstream.port).await;
    assert!(absolute.starts_with("HTTP/1.1 200"), "{absolute}");
    assert!(absolute.contains("\"via\":\"proxy\""), "{absolute}");

    let connected = http_connect(http_port, upstream.port).await;
    assert!(connected.starts_with("HTTP/1.1 200"), "{connected}");
    assert!(connected.contains("\"via\":\"proxy\""), "{connected}");
}
