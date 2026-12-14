//! Request smuggling defences of the HTTP proxy: message framing toward
//! pooled backends, `Host` checks, untrusted forwarding headers and `h2c`
//! upgrades.

mod util;

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Empty;
use hyper::header;
use hyper::{Request, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time;

const LIMIT: Duration = Duration::from_secs(5);

/// One request as a backend that frames by `Content-Length` saw it: the
/// lowercase head and the body.
#[derive(Debug)]
struct Seen {
    head: String,
    body: Vec<u8>,
}

/// Raw HTTP/1.1 backend that frames requests by `Content-Length` like a
/// strict server, answers each one as soon as its head arrives (before the
/// body, as servers rejecting a request do) and reports what it read. A
/// head that promises more bytes than are sent makes it read the next
/// request as body.
async fn recording_backend() -> (SocketAddr, mpsc::UnboundedReceiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sender = sender.clone();
            tokio::task::spawn(async move {
                let mut buffer: Vec<u8> = Vec::new();
                loop {
                    let end = loop {
                        if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                            break at + 4;
                        }
                        if !read_more(&mut stream, &mut buffer).await {
                            return;
                        }
                    };
                    let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    if stream.write_all(answer).await.is_err() {
                        return;
                    }
                    while buffer.len() < end + length {
                        if !read_more(&mut stream, &mut buffer).await {
                            return;
                        }
                    }
                    let body = buffer[end..end + length].to_vec();
                    buffer.drain(..end + length);
                    let _ = sender.send(Seen { head, body });
                }
            });
        }
    });
    (address, receiver)
}

async fn read_more(stream: &mut TcpStream, buffer: &mut Vec<u8>) -> bool {
    let mut chunk = [0; 4096];
    match stream.read(&mut chunk).await {
        Ok(0) | Err(_) => false,
        Ok(read) => {
            buffer.extend_from_slice(&chunk[..read]);
            true
        }
    }
}

/// Writes `request` on a new connection and returns everything the proxy
/// answers until it closes. Requests carry `Connection: close`.
async fn exchange(proxy: SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut response = Vec::new();
    time::timeout(LIMIT, stream.read_to_end(&mut response))
        .await
        .expect("the proxy answers and closes")
        .expect("read");
    String::from_utf8_lossy(&response).into_owned()
}

/// Status code of a raw response.
fn status(response: &str) -> &str {
    response.split_whitespace().nth(1).unwrap_or_default()
}

async fn next(requests: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
    time::timeout(LIMIT, requests.recv())
        .await
        .expect("the backend gets a request")
        .expect("backend running")
}

#[tokio::test]
async fn upgrade_request_with_a_body_cannot_desync_the_backend_connection() {
    let (backend, mut requests) = recording_backend().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];

    // Forwarded without its body but with its length, it would leave the
    // pooled connection waiting for 20 bytes: the next request's.
    let response = exchange(
        proxy,
        b"POST /up HTTP/1.1\r\nHost: a\r\nConnection: Upgrade, close\r\nUpgrade: foo\r\n\
          Content-Length: 20\r\n\r\n01234567890123456789",
    )
    .await;
    assert!(status(&response) == "400", "{response}");

    // A body-less upgrade still goes through, without a length; the backend
    // declines it and the connection stays usable.
    let response = exchange(
        proxy,
        b"POST /empty HTTP/1.1\r\nHost: a\r\nConnection: Upgrade, close\r\nUpgrade: foo\r\n\
          Content-Length: 0\r\n\r\n",
    )
    .await;
    assert!(status(&response) == "200", "{response}");
    let seen = next(&mut requests).await;
    assert!(seen.head.starts_with("post /empty "), "{seen:?}");
    assert!(seen.head.contains("upgrade: foo"), "{seen:?}");
    assert!(!seen.head.contains("content-length"), "{seen:?}");

    let response = exchange(
        proxy,
        b"GET /next HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(status(&response) == "200", "{response}");
    let seen = next(&mut requests).await;
    assert!(seen.head.starts_with("get /next "), "{seen:?}");
    assert!(seen.body.is_empty(), "{seen:?}");
}

#[tokio::test]
async fn host_is_required_single_and_never_dropped() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];

    for request in [
        &b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n"[..],
        b"GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\nConnection: close\r\n\r\n",
        b"GET / HTTP/1.0\r\nHost: a\r\nHost: b\r\n\r\n",
    ] {
        let response = exchange(proxy, request).await;
        assert!(status(&response) == "400", "{response}");
    }

    // HTTP/1.0 may omit it; the HTTP/1.1 backend gets the local address.
    let response = exchange(proxy, b"GET / HTTP/1.0\r\n\r\n").await;
    assert!(status(&response) == "200", "{response}");
    let upstream = requests.recv().await.expect("request");
    assert_eq!(upstream.headers[header::HOST], proxy.to_string().as_str());

    // `Connection` may not list `Host` away.
    let response = exchange(
        proxy,
        b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: Host, close\r\n\r\n",
    )
    .await;
    assert!(status(&response) == "200", "{response}");
    let upstream = requests.recv().await.expect("request");
    assert_eq!(upstream.headers[header::HOST], "example.com");
    assert_eq!(upstream.headers["x-forwarded-host"], "example.com");
}

#[tokio::test]
async fn absolute_form_target_is_routed_and_forwarded_on_its_authority() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        r#"
        [[server]]
        listen = "127.0.0.1:0"
        host = "other.example"
        forward = "{backend}"
        "#
    ))[0];

    let response = exchange(
        proxy,
        b"GET http://other.example/x HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(status(&response) == "200", "{response}");
    let upstream = requests.recv().await.expect("request");
    assert_eq!(upstream.uri, "/x");
    assert_eq!(upstream.headers[header::HOST], "other.example");

    let response = exchange(
        proxy,
        b"GET http://x/x HTTP/1.1\r\nHost: other.example\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(status(&response) == "404", "{response}");
}

#[tokio::test]
async fn client_forwarding_headers_are_only_kept_from_trusted_proxies() {
    let (backend, mut requests) = util::interceptor().await;
    let proxies = util::spawn(&format!(
        r#"
        [[server]]
        listen = "127.0.0.1:0"
        forward = "{backend}"

        [[server]]
        listen = "127.0.0.1:0"
        trusted_proxies = ["127.0.0.1/32"]
        forward = "{backend}"
        "#
    ));
    let request = || {
        Request::get("/")
            .header(header::HOST, "example.com")
            .header(header::FORWARDED, "for=6.6.6.6")
            .header("x-real-ip", "6.6.6.6")
            .header("x-forwarded-port", "1")
            .header("x-forwarded-prefix", "/admin")
            .header("x-forwarded-server", "spoofed")
            .body(Empty::<Bytes>::new())
            .expect("valid request")
    };
    let spoofable = [
        "x-real-ip",
        "x-forwarded-port",
        "x-forwarded-prefix",
        "x-forwarded-server",
    ];

    assert_eq!(util::send(proxies[0], request()).await.0, StatusCode::OK);
    let upstream = requests.recv().await.expect("request");
    let forwarded = upstream.headers[header::FORWARDED].to_str().expect("text");
    assert!(forwarded.starts_with("for=\"127.0.0.1:"), "{forwarded}");
    assert!(!forwarded.contains("6.6.6.6"), "{forwarded}");
    for name in spoofable {
        assert!(
            !upstream.headers.contains_key(name),
            "{name} reached the backend"
        );
    }

    assert_eq!(util::send(proxies[1], request()).await.0, StatusCode::OK);
    let upstream = requests.recv().await.expect("request");
    let forwarded = upstream.headers[header::FORWARDED].to_str().expect("text");
    assert!(
        forwarded.starts_with("for=6.6.6.6, for=\"127.0.0.1:"),
        "{forwarded}"
    );
    assert_eq!(upstream.headers["x-real-ip"], "6.6.6.6");
}

#[tokio::test]
async fn h2c_upgrades_are_not_forwarded() {
    let (backend, mut requests) = util::body_interceptor(200).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];

    // `curl --http2` on a cleartext URL: an ordinary request for the backend,
    // body included.
    let response = exchange(
        proxy,
        b"POST /p HTTP/1.1\r\nHost: a\r\nConnection: Upgrade, HTTP2-Settings, close\r\n\
          Upgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQCAAAAAAIAAAAA\r\n\
          Content-Length: 5\r\n\r\nhello",
    )
    .await;
    assert!(status(&response) == "200", "{response}");
    let (upstream, body) = time::timeout(LIMIT, requests.recv())
        .await
        .expect("the backend gets the request")
        .expect("request");
    assert_eq!(body, "hello");
    assert!(!upstream.headers.contains_key(header::UPGRADE));
    assert!(!upstream.headers.contains_key("http2-settings"));
    assert!(!upstream.headers.contains_key(header::CONNECTION));

    // Other protocols of the list are still offered.
    let response = exchange(
        proxy,
        b"GET /ws HTTP/1.1\r\nHost: a\r\nConnection: Upgrade, close\r\nUpgrade: h2c, foo\r\n\r\n",
    )
    .await;
    assert!(status(&response) == "200", "{response}");
    let (upstream, _) = requests.recv().await.expect("request");
    assert_eq!(upstream.headers[header::UPGRADE], "foo");
}
