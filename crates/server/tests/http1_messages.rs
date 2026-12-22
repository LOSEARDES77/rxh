//! What HTTP/1.1 clients get of the parts of a backend's answer around its
//! head and body: version, trailers and `100 Continue`.

mod util;

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Longest any step here may take.
const DEADLINE: Duration = Duration::from_secs(20);

const TRAILERS: &[u8] =
    b"HTTP/1.1 200 OK\r\nConnection: close\r\nTrailer: X-Sum\r\nTransfer-Encoding: chunked\r\n\r\n\
                          2\r\nok\r\n0\r\nX-Sum: 42\r\n\r\n";

/// Reads from `stream` until what it read contains `end`, or the peer closes.
async fn read_until(stream: &mut TcpStream, end: &str) -> String {
    let mut data = Vec::new();
    let read = async {
        let mut buffer = [0; 4096];
        while !String::from_utf8_lossy(&data).contains(end) {
            match stream.read(&mut buffer).await {
                Ok(read) if read > 0 => data.extend_from_slice(&buffer[..read]),
                _ => break,
            }
        }
    };
    tokio::time::timeout(DEADLINE, read)
        .await
        .expect("the peer answers or closes");
    String::from_utf8_lossy(&data).into_owned()
}

/// Backend that reads a head, waits `pause`, writes `answer` and then reports
/// what else it gets on the connection, with an empty text once the proxy
/// closes it.
async fn backend(pause: Duration, answer: &'static [u8]) -> (SocketAddr, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (sender, receiver) = mpsc::channel(8);
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sender = sender.clone();
            tokio::task::spawn(async move {
                let head = read_until(&mut stream, "\r\n\r\n").await;
                tokio::time::sleep(pause).await;
                let _ = stream.write_all(answer).await;
                if answer.starts_with(b"HTTP/1.0") || answer == TRAILERS {
                    return;
                }
                assert!(head.ends_with("\r\n\r\n"), "body before the answer: {head}");
                let mut buffer = [0; 1024];
                loop {
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    if sender.send(text).await.is_err() || read == 0 {
                        return;
                    }
                }
            });
        }
    });
    (address, receiver)
}

fn proxy(backend: SocketAddr, options: &str) -> SocketAddr {
    util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n{options}"
    ))[0]
}

async fn exchange(proxy: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    read_until(&mut stream, "never sent").await
}

fn get(version: &str, headers: &str) -> String {
    format!("GET / HTTP/{version}\r\nHost: a.test\r\nConnection: close\r\n{headers}\r\n")
}

#[tokio::test]
async fn the_version_of_the_backend_stays_behind() {
    let (backend, _) = backend(Duration::ZERO, b"HTTP/1.0 200 OK\r\n\r\nhello").await;
    let proxy = proxy(backend, "response.headers.via = { extend = true }\n");

    let response = exchange(proxy, &get("1.1", "")).await;
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(
        response.contains("transfer-encoding: chunked"),
        "{response}"
    );
    assert!(response.ends_with("5\r\nhello\r\n0\r\n\r\n"), "{response}");
    assert!(response.contains("via: 1.0 "), "{response}");

    let response = exchange(proxy, &get("1.0", "")).await;
    assert!(response.starts_with("HTTP/1.0 200 OK\r\n"), "{response}");
    assert!(response.ends_with("\r\n\r\nhello"), "{response}");
}

#[tokio::test]
async fn trailers_reach_http1_clients_that_take_them() {
    let (backend, _) = backend(Duration::ZERO, TRAILERS).await;
    let plain = proxy(backend, "");
    // A stored response has no trailers, so this one is not stored.
    let cached = proxy(backend, "cache = { enabled = true }\n");
    for proxy in [plain, cached, cached] {
        let response = exchange(proxy, &get("1.1", "TE: gzip, trailers\r\n")).await;
        assert!(
            response.to_lowercase().contains("\r\ntrailer: x-sum\r\n"),
            "{response}"
        );
        assert!(
            response.ends_with("2\r\nok\r\n0\r\nx-sum: 42\r\n\r\n"),
            "{response}"
        );
    }

    let response = exchange(plain, &get("1.1", "")).await;
    assert!(response.ends_with("2\r\nok\r\n0\r\n\r\n"), "{response}");
    assert!(!response.to_lowercase().contains("trailer"), "{response}");
}

fn upload(length: usize) -> String {
    format!(
        "POST / HTTP/1.1\r\nHost: a.test\r\nExpect: 100-continue\r\nContent-Length: {length}\r\n\r\n"
    )
}

#[tokio::test]
async fn a_backend_that_rejects_an_upload_never_gets_it() {
    let (backend, mut rest) = backend(
        Duration::ZERO,
        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\n\r\nno",
    )
    .await;
    // One connection at most: the second request needs the first one's place.
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\n\
         forward = {{ backends = [\"{backend}\"], max_conns_per_host = 1 }}\n"
    ))[0];

    for _ in 0..2 {
        let mut client = TcpStream::connect(proxy).await.expect("connect");
        client
            .write_all(upload(100_000).as_bytes())
            .await
            .expect("write");
        let response = read_until(&mut client, "\r\n\r\nno").await;
        assert!(response.starts_with("HTTP/1.1 401 "), "{response}");
        // The client keeps its connection open and does not send the body.
        let received = tokio::time::timeout(DEADLINE, rest.recv())
            .await
            .expect("the backend connection is closed");
        assert_eq!(received.as_deref(), Some(""), "no body");
    }
}

#[tokio::test]
async fn the_client_is_told_to_continue_when_the_backend_says_so() {
    let (backend, mut rest) =
        backend(Duration::from_millis(100), b"HTTP/1.1 100 Continue\r\n\r\n").await;
    let proxy = proxy(backend, "");
    let mut client = TcpStream::connect(proxy).await.expect("connect");
    client.write_all(upload(5).as_bytes()).await.expect("write");
    let interim = read_until(&mut client, "\r\n\r\n").await;
    assert_eq!(interim, "HTTP/1.1 100 Continue\r\n\r\n");
    client.write_all(b"12345").await.expect("write");
    let received = tokio::time::timeout(DEADLINE, rest.recv()).await;
    assert_eq!(received.expect("in time").as_deref(), Some("12345"));
}

#[tokio::test]
async fn a_backend_that_ignores_the_expectation_gets_the_body_anyway() {
    // Reads the body before it answers anything.
    let backend = util::backend_with(|request| async move {
        use http_body_util::BodyExt;

        let request: hyper::Request<hyper::body::Incoming> = request;
        assert!(!request.headers().contains_key("expect"));
        let body = request.into_body().collect().await.expect("body");
        hyper::Response::new(http_body_util::Full::new(body.to_bytes()))
    })
    .await;
    // Without the header the backend cannot answer it: rxh does, at once.
    let proxy = proxy(backend, "request.headers.remove = [\"Expect\"]\n");
    let mut client = TcpStream::connect(proxy).await.expect("connect");
    client.write_all(upload(5).as_bytes()).await.expect("write");
    let interim = read_until(&mut client, "\r\n\r\n").await;
    assert_eq!(interim, "HTTP/1.1 100 Continue\r\n\r\n");
    client.write_all(b"12345").await.expect("write");
    let response = read_until(&mut client, "12345").await;
    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");

    // One that gets the header and says nothing, like old servers.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let silent = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let got = read_until(&mut stream, "12345").await;
        assert!(got.to_lowercase().contains("expect: 100-continue"), "{got}");
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone";
        stream.write_all(answer).await.expect("write");
        read_until(&mut stream, "never sent").await;
    });
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{silent}\"\n"
    ))[0];
    let mut client = TcpStream::connect(proxy).await.expect("connect");
    client.write_all(upload(5).as_bytes()).await.expect("write");
    let interim = read_until(&mut client, "\r\n\r\n").await;
    assert_eq!(interim, "HTTP/1.1 100 Continue\r\n\r\n");
    client.write_all(b"12345").await.expect("write");
    let response = read_until(&mut client, "done").await;
    assert!(response.ends_with("done"), "{response}");
}
