//! The access line is written once the response ended, with what was sent.

mod util;

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use rxh_server::Daemon;
use rxh_test_util::free_address;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Between the parts of the slow responses of [`backend`].
const PAUSE: Duration = Duration::from_millis(400);

/// Backend whose answer depends on the path.
async fn backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::task::spawn(answer(stream));
        }
    });
    address
}

async fn answer(mut stream: TcpStream) -> std::io::Result<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or_default();
    match path {
        "/cut" => {
            let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n12345";
            stream.write_all(cut).await?;
            tokio::time::sleep(PAUSE).await;
        }
        "/streamed" | "/endless" => {
            let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n";
            stream.write_all(head).await?;
            tokio::time::sleep(PAUSE).await;
            if path == "/endless" {
                loop {
                    stream.write_all(b"4\r\nabcd\r\n").await?;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            stream.write_all(b"4\r\nefgh\r\n0\r\n\r\n").await?;
        }
        "/silent" => {
            let _ = stream.read_u8().await;
        }
        "/upgrade" => {
            let switch = b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\n\
                           Upgrade: echo\r\n\r\n";
            stream.write_all(switch).await?;
            let byte = stream.read_u8().await?;
            stream.write_all(&[byte]).await?;
            let _ = stream.read_u8().await;
        }
        _ => {
            let body = if head.starts_with("HEAD") {
                ""
            } else {
                "hello"
            };
            let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n{body}");
            stream.write_all(answer.as_bytes()).await?;
        }
    }
    Ok(())
}

struct Proxy {
    address: SocketAddr,
    log: PathBuf,
    _directory: tempfile::TempDir,
}

impl Proxy {
    async fn start(format: &str) -> Self {
        let backend = backend().await;
        let (admin, address) = (free_address(), free_address());
        let directory = tempfile::tempdir().expect("temp dir");
        let log = directory.path().join("access.log");
        let config = directory.path().join("rxh.toml");
        fs::write(
            &config,
            format!(
                "[admin]\nlisten = \"{admin}\"\n[log]\nformat = \"{format}\"\noutput = '{}'\n\
                 [[server]]\nlisten = \"{address}\"\nforward = \"{backend}\"\n",
                log.display()
            ),
        )
        .expect("write config");
        tokio::task::spawn(Daemon::new(&config).run());
        util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;
        Self {
            address,
            log,
            _directory: directory,
        }
    }

    /// Sends a request and returns the open connection.
    async fn open(&self, method: &str, path: &str, headers: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).await.expect("connect");
        let request = format!("{method} {path} HTTP/1.1\r\nHost: a.test\r\n{headers}\r\n");
        stream.write_all(request.as_bytes()).await.expect("write");
        stream
    }

    async fn exchange(&self, method: &str, path: &str) {
        let mut stream = self.open(method, path, "Connection: close\r\n").await;
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    }

    fn lines(&self) -> Vec<String> {
        let log = fs::read_to_string(&self.log).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    /// The only line, of `path`, there is after the first `before` ones.
    async fn line_after(&self, before: usize, path: &str) -> Value {
        util::eventually(async || self.lines().len() > before).await;
        let lines = self.lines();
        assert_eq!(lines.len(), before + 1, "{lines:?}");
        let line: Value = serde_json::from_str(&lines[before]).expect("JSON");
        assert_eq!(line["uri"], path);
        line
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lines_tell_what_was_sent_and_whether_it_was_cut() {
    let proxy = Proxy::start("json").await;
    let pause = PAUSE.as_secs_f64() * 1000.0;

    proxy.exchange("GET", "/whole").await;
    let line = proxy.line_after(0, "/whole").await;
    assert_eq!(
        (&line["bytes_sent"], &line["cut"]),
        (&5.into(), &false.into())
    );

    proxy.exchange("GET", "/streamed").await;
    let line = proxy.line_after(1, "/streamed").await;
    assert_eq!(
        (&line["bytes_sent"], &line["cut"]),
        (&8.into(), &false.into())
    );
    assert!(
        line["duration_ms"].as_f64().expect("number") >= pause,
        "{line}"
    );

    proxy.exchange("GET", "/cut").await;
    let line = proxy.line_after(2, "/cut").await;
    assert_eq!(line["status"], 200);
    assert_eq!(
        (&line["bytes_sent"], &line["cut"]),
        (&5.into(), &true.into())
    );

    proxy.exchange("HEAD", "/head").await;
    let line = proxy.line_after(3, "/head").await;
    assert_eq!(
        (&line["bytes_sent"], &line["cut"]),
        (&0.into(), &false.into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn clients_that_leave_early_get_one_line() {
    let proxy = Proxy::start("json").await;

    // Before the response.
    let client = proxy.open("GET", "/silent", "").await;
    tokio::time::sleep(PAUSE).await;
    assert!(proxy.lines().is_empty(), "no line before the end");
    drop(client);
    let line = proxy.line_after(0, "/silent").await;
    assert_eq!(line["status"], 499);
    assert_eq!(
        (&line["bytes_sent"], &line["cut"]),
        (&0.into(), &true.into())
    );
    assert!(line["upstream"].is_null());

    // In the middle of it.
    let mut client = proxy.open("GET", "/endless", "").await;
    client.read_u8().await.expect("the response starts");
    assert_eq!(proxy.lines().len(), 1, "no line before the end");
    drop(client);
    let line = proxy.line_after(1, "/endless").await;
    assert_eq!((&line["status"], &line["cut"]), (&200.into(), &true.into()));
    assert!(line["bytes_sent"].as_u64().expect("number") >= 4, "{line}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_gets_one_line_when_it_opens() {
    let proxy = Proxy::start("json").await;
    let upgrade = "Connection: upgrade\r\nUpgrade: echo\r\n";
    let mut client = proxy.open("GET", "/upgrade", upgrade).await;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(client.read_u8().await.expect("response head"));
    }
    let line = proxy.line_after(0, "/upgrade").await;
    assert_eq!(
        (&line["status"], &line["cut"]),
        (&101.into(), &false.into())
    );
    client.write_all(b"x").await.expect("write");
    assert_eq!(client.read_u8().await.expect("echo"), b'x');
    drop(client);
    tokio::time::sleep(PAUSE).await;
    proxy.line_after(0, "/upgrade").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn text_lines_say_when_a_response_was_cut() {
    let proxy = Proxy::start("text").await;
    proxy.exchange("GET", "/whole").await;
    util::eventually(async || proxy.lines().len() == 1).await;
    proxy.exchange("GET", "/cut").await;
    util::eventually(async || proxy.lines().len() == 2).await;
    let lines = proxy.lines();
    assert!(lines[0].contains(" GET /whole HTTP 200 OK "), "{lines:?}");
    assert!(!lines[0].contains("cut"), "{lines:?}");
    assert!(lines[1].contains(" GET /cut HTTP 200 OK "), "{lines:?}");
    assert!(lines[1].ends_with(" (cut after 5 bytes)"), "{lines:?}");
}
