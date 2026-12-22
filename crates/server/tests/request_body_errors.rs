//! Requests whose body fails because of the client: the backend is not to
//! blame, so it stays in rotation.

mod util;

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame};
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Proxy to `backend` that takes it out for a minute after one failure.
fn proxy(backend: SocketAddr, options: &str) -> SocketAddr {
    util::spawn(&format!(
        "[upstream.api]\nbackends = [\"{backend}\"]\nretries = 0\n\
         passive = {{ fail_duration = \"1m\", max_fails = 1 }}\n{options}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@api\"\n"
    ))[0]
}

async fn assert_available(proxy: SocketAddr) {
    // The failed request may still be on its way.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, ..) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::OK, "the backend left the rotation");
}

/// Sends `request`, closes the sending side if `close`, and returns what
/// comes back.
async fn raw(proxy: SocketAddr, request: &str, close: bool) -> String {
    raw_parts(proxy, &[request], close).await
}

/// [`raw`] of a request sent in `parts`, 100ms apart.
async fn raw_parts(proxy: SocketAddr, parts: &[&str], close: bool) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    for part in parts {
        stream.write_all(part.as_bytes()).await.expect("request");
        // Lets it reach the backend first.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if close {
        stream.shutdown().await.expect("shutdown");
    }
    let mut response = Vec::new();
    let read = stream.read_to_end(&mut response);
    let _ = tokio::time::timeout(Duration::from_secs(3), read)
        .await
        .expect("answered or closed within 3s");
    String::from_utf8_lossy(&response).into_owned()
}

const CHUNKED: &str = "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
const SHORT: &str = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nabc";

#[tokio::test]
async fn malformed_chunk_is_a_400_and_no_backend_failure() {
    let (backend, _) = util::echo_backend().await;
    for options in ["", "request_buffers = 1024", "response_buffers = 1024"] {
        let proxy = proxy(backend, options);
        let response = raw(proxy, &format!("{CHUNKED}ZZ\r\n"), false).await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        assert_available(proxy).await;
        // After a first good chunk too.
        let response = raw(proxy, &format!("{CHUNKED}1\r\na\r\nZZ\r\n"), false).await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        assert_available(proxy).await;
    }
}

#[tokio::test]
async fn http1_upload_cut_short_is_no_backend_failure() {
    let (backend, _) = util::echo_backend().await;
    let proxy = proxy(backend, "");
    raw(proxy, SHORT, true).await;
    assert_available(proxy).await;
}

/// Backend that sends a response head at once and its body never.
async fn early_head_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::task::spawn(async move {
                let mut head = [0; 4096];
                let read = stream.read(&mut head).await.unwrap_or(0);
                let answer = if head[..read].starts_with(b"GET") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n"
                };
                let _ = stream.write_all(answer.as_bytes()).await;
                while let Ok(1..) = stream.read(&mut head).await {}
            });
        }
    });
    address
}

#[tokio::test]
async fn upload_failing_after_the_response_head_is_no_backend_failure() {
    let proxy = proxy(early_head_backend().await, "response_buffers = 1024");
    let parts = [&format!("{CHUNKED}1\r\na\r\n"), "ZZ\r\n"];
    let response = raw_parts(proxy, &parts, false).await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert_available(proxy).await;
}

/// Error of a client that gives up on its upload.
#[derive(Debug)]
struct GaveUp;

impl std::fmt::Display for GaveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("gave up")
    }
}

impl std::error::Error for GaveUp {}

/// Request body fed by the test.
struct Fed(mpsc::Receiver<Result<Frame<Bytes>, GaveUp>>);

impl Body for Fed {
    type Data = Bytes;
    type Error = GaveUp;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, GaveUp>>> {
        self.0.poll_recv(context)
    }
}

#[tokio::test]
async fn http2_upload_cut_short_is_no_backend_failure() {
    let (backend, _) = util::echo_backend().await;
    let proxy = proxy(backend, "");
    let stream = TcpStream::connect(proxy).await.expect("connect");
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("handshake");
    tokio::task::spawn(connection);

    let (frames, receiver) = mpsc::channel(1);
    let request = Request::post("http://localhost/")
        .body(Fed(receiver))
        .expect("request");
    let response = tokio::task::spawn(sender.send_request(request));
    let part = Frame::data(Bytes::from_static(b"part"));
    frames.send(Ok(part)).await.expect("sent");
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Resets the stream.
    frames.send(Err(GaveUp)).await.expect("sent");
    let _ = response.await.expect("join");
    assert_available(proxy).await;

    // A body that ends short of its `Content-Length`.
    let (frames, receiver) = mpsc::channel(1);
    let request = Request::post("http://localhost/")
        .header("content-length", "10")
        .body(Fed(receiver))
        .expect("request");
    let response = tokio::task::spawn(sender.send_request(request));
    let part = Frame::data(Bytes::from_static(b"part"));
    frames.send(Ok(part)).await.expect("sent");
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(frames);
    let _ = response.await.expect("join");
    assert_available(proxy).await;
}

#[tokio::test]
async fn backend_dying_during_an_upload_still_counts() {
    // Reads the head and part of the body, then hangs up.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let backend = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = [0; 4096];
            let _ = stream.read(&mut head).await;
        }
    });
    let proxy = proxy(backend, "");
    let response = raw(proxy, SHORT, false).await;
    assert!(response.starts_with("HTTP/1.1 502"), "{response}");
    let (status, ..) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn client_stalling_past_read_timeout_is_no_backend_failure() {
    let (backend, _) = util::echo_backend().await;
    let proxy = proxy(backend, "read_timeout = \"300ms\"");
    let response = raw(proxy, SHORT, false).await;
    assert!(response.starts_with("HTTP/1.1 408"), "{response}");
    assert_available(proxy).await;
}
