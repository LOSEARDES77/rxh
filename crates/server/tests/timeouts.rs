//! Upstream and client timeouts.

mod util;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_test_util::{Fault, FlakyBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Backend whose response head does not come within any test's timeouts.
async fn silent_backend() -> SocketAddr {
    FlakyBackend::spawn(Fault::SlowHeaders(Duration::from_secs(60)))
        .await
        .address()
}

/// Reads until the peer closes the connection, failing after 3s.
async fn closed_within_3s(stream: &mut TcpStream) -> Duration {
    let started = Instant::now();
    let mut buffer = [0; 1024];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
            .await
            .expect("connection should have been closed");
        if !matches!(read, Ok(read) if read > 0) {
            return started.elapsed();
        }
    }
}

#[tokio::test]
async fn slow_backend_gets_a_504() {
    let backend = FlakyBackend::spawn(Fault::SlowHeaders(Duration::from_millis(600))).await;
    let proxy = |timeout: &str| {
        util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{}\"], response_header_timeout = \"{timeout}\" }}",
            backend.address()
        ))[0]
    };

    let started = Instant::now();
    let (status, _, _) = util::get(proxy("200ms"), "/").await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert!(started.elapsed() < Duration::from_millis(500));

    // The same backend is fine when the timeout leaves it enough time.
    let (status, _, body) = util::get(proxy("3s"), "/").await;
    assert_eq!(
        (status, &body[..]),
        (StatusCode::OK, rxh_test_util::SLOW_BODY.as_bytes())
    );
}

#[tokio::test]
async fn backend_that_never_answers_gets_a_504() {
    // Accepts and holds every connection without a byte of answer.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let backend = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"], response_header_timeout = \"300ms\" }}"
    ))[0];

    let (status, _, _) = tokio::time::timeout(Duration::from_secs(3), util::get(proxy, "/"))
        .await
        .expect("answered within 3s");
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
}

/// Sends a 5 byte body through `proxy`, one byte every 200ms, and returns
/// the response.
async fn slow_upload(proxy: SocketAddr) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 5\r\n\r\n")
        .await
        .expect("head");
    for byte in b"hello" {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The response may already be there.
        let _ = stream.write_all(&[*byte]).await;
    }
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .expect("answered within 3s")
        .expect("response");
    response
}

#[tokio::test]
async fn uploads_may_take_longer_than_the_upstream_timeouts() {
    let (backend, _) = util::echo_backend().await;
    for timeout in ["response_header_timeout", "read_timeout"] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"], {timeout} = \"500ms\" }}"
        ))[0];
        let response = slow_upload(proxy).await;
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "{timeout}: {response}"
        );
        assert!(response.ends_with("hello"), "{timeout}: {response}");
    }
}

#[tokio::test]
async fn backend_silent_after_a_slow_upload_gets_a_504() {
    let backend = silent_backend().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"], response_header_timeout = \"500ms\" }}"
    ))[0];
    let started = Instant::now();
    let response = slow_upload(proxy).await;
    assert!(response.starts_with("HTTP/1.1 504"), "{response}");
    // The 1s of the upload, then the timeout.
    assert!(started.elapsed() >= Duration::from_millis(1400));
}

#[tokio::test]
async fn backend_that_stops_reading_an_upload_gets_a_504() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let backend = listener.local_addr().expect("address");
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"], response_header_timeout = \"500ms\" }}"
    ))[0];
    let client = TcpStream::connect(proxy).await.expect("connect");
    let (mut receive, mut send) = client.into_split();
    let upload = tokio::task::spawn(async move {
        let head = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1000000000\r\n\r\n";
        let _ = send.write_all(head.as_bytes()).await;
        while send.write_all(&[0; 65536]).await.is_ok() {}
    });
    let _held = listener.accept().await.expect("accept");
    let mut status = [0; 12];
    tokio::time::timeout(Duration::from_secs(5), receive.read_exact(&mut status))
        .await
        .expect("answered within 5s")
        .expect("response");
    assert_eq!(&status, b"HTTP/1.1 504");
    upload.abort();
}

/// Backend that reads everything and answers `done` at the end of the input.
async fn sink_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::task::spawn(async move {
                let mut received = Vec::new();
                let _ = stream.read_to_end(&mut received).await;
                let _ = stream.write_all(b"done").await;
            });
        }
    });
    address
}

#[tokio::test]
async fn read_timeout_spares_tcp_uploads_but_not_silence() {
    let backend = sink_backend().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let unix = dir.path().join("sink.sock");
    let listener = tokio::net::UnixListener::bind(&unix).expect("bind");
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut received = Vec::new();
            let _ = stream.read_to_end(&mut received).await;
            let _ = stream.write_all(b"done").await;
        }
    });
    // TCP backends are spliced, unix sockets go through a buffer.
    for backend in [backend.to_string(), format!("unix/{}", unix.display())] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = {{ backends = [\"{backend}\"], read_timeout = \"400ms\" }}"
        ))[0];
        let mut stream = TcpStream::connect(proxy).await.expect("connect");
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            stream.write_all(b"x").await.expect("still open");
        }
        stream.shutdown().await.expect("shutdown");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.expect("answer");
        assert_eq!(answer, "done", "{backend}");

        let mut silent = TcpStream::connect(proxy).await.expect("connect");
        let elapsed = closed_within_3s(&mut silent).await;
        assert!(elapsed >= Duration::from_millis(350), "{elapsed:?}");
    }
}

#[tokio::test]
async fn upstream_read_timeout_fails_the_request() {
    let backend = silent_backend().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"], read_timeout = \"200ms\" }}"
    ))[0];

    let started = Instant::now();
    let (status, _, _) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn idle_tcp_connections_are_closed() {
    let echo = util::tcp_echo("").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nidle_timeout = \"400ms\"\nforward = \"{echo}\""
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    // Traffic keeps the connection open past the idle time.
    for _ in 0..5 {
        stream.write_all(b"x").await.expect("still open");
        let mut byte = [0; 1];
        stream.read_exact(&mut byte).await.expect("echo");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    closed_within_3s(&mut stream).await;
}

#[tokio::test]
async fn tcp_stream_timeout_caps_the_lifetime() {
    let echo = util::tcp_echo("").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nstream_timeout = \"300ms\"\nforward = \"{echo}\""
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    let started = Instant::now();
    loop {
        if stream.write_all(b"x").await.is_err() {
            break;
        }
        let mut byte = [0; 1];
        if !matches!(stream.read(&mut byte).await, Ok(1)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(started.elapsed() < Duration::from_secs(3), "never closed");
    }
    assert!(started.elapsed() >= Duration::from_millis(250));
}

#[tokio::test]
async fn upgraded_tunnels_end_after_stream_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let backend = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut head = [0; 4096];
        let _ = stream.read(&mut head).await.expect("request");
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: testproto\r\n\r\n",
            )
            .await
            .expect("101");
        // Hold the tunnel open.
        let _ = stream.read(&mut head).await;
    });

    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nstream_timeout = \"300ms\"\nforward = \"{backend}\""
    ))[0];
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream
        .write_all(
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: testproto\r\n\r\n",
        )
        .await
        .expect("request");
    let mut head = [0; 4096];
    let read = stream.read(&mut head).await.expect("101");
    assert!(String::from_utf8_lossy(&head[..read]).starts_with("HTTP/1.1 101"));

    let elapsed = closed_within_3s(&mut stream).await;
    assert!(elapsed >= Duration::from_millis(150), "{elapsed:?}");
}

#[tokio::test]
async fn partial_request_heads_are_cut_off() {
    let backend = util::backend("ok").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nread_header_timeout = \"200ms\"\nforward = \"{backend}\""
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(b"GET / HT").await.expect("partial line");
    closed_within_3s(&mut stream).await;

    // Complete requests are unaffected.
    let (status, _, body) = util::get(proxy, "/").await;
    assert_eq!((status, &body[..]), (StatusCode::OK, &b"ok"[..]));
}

#[tokio::test]
async fn idle_http_connections_are_closed_but_busy_ones_are_not() {
    let backend = silent_backend().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nidle_timeout = \"200ms\"\nforward = {{ backends = [\"{backend}\"], response_header_timeout = \"700ms\" }}"
    ))[0];

    // A request waiting for a slow backend outlives the idle time.
    let (status, _, _) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);

    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    let elapsed = closed_within_3s(&mut stream).await;
    assert!(elapsed >= Duration::from_millis(150), "{elapsed:?}");
}

#[tokio::test]
async fn idle_http2_connections_are_closed() {
    let backend = util::backend("ok").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nidle_timeout = \"200ms\"\nforward = \"{backend}\""
    ))[0];

    let stream = TcpStream::connect(proxy).await.expect("connect");
    let (mut sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake(TokioIo::new(stream))
        .await
        .expect("h2c handshake");
    let connection = tokio::task::spawn(connection);
    let response = sender
        .send_request(
            Request::get("http://localhost/")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .expect("response");
    let body = response.into_body().collect().await.expect("body");
    assert_eq!(body.to_bytes(), "ok");

    // No stream in flight: the proxy closes the connection.
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(3), connection)
        .await
        .expect("closed within 3s")
        .expect("connection task")
        .ok();
    assert!(started.elapsed() >= Duration::from_millis(150));
}

#[tokio::test]
async fn per_route_response_header_timeout_overrides_the_pool() {
    // Backend that always delays responding.
    let slow = FlakyBackend::spawn(Fault::SlowHeaders(Duration::from_secs(60))).await;
    let fast = util::backend("ok").await;

    // Pool has a generous timeout but the route tightens it.
    let proxy = util::spawn(&format!(
        r#"
        [upstream.api]
        response_header_timeout = "10s"
        backends = ["{slow}"]

        [[server]]
        listen = "127.0.0.1:0"
        [[server.match]]
        path = "/slow"
        response_header_timeout = "200ms"
        forward = "@api"
        [[server.match]]
        forward = "{fast}"
        "#,
        slow = slow.address(),
        fast = fast,
    ))[0];

    // /slow hits the pool with the tight per-route timeout: 504.
    let started = Instant::now();
    let (status, _, _) = util::get(proxy, "/slow").await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "per-route timeout did not fire in time"
    );

    // Other paths use the pool's generous timeout and reach the fast backend.
    let (status, _, body) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"ok");
}

/// Connects and sends nothing; the proxy must hang up on its own.
async fn silent_client_is_dropped(config: &str) {
    let proxy = util::spawn(config)[0];
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    closed_within_3s(&mut stream).await;
}

#[tokio::test]
async fn silent_http1_clients_are_dropped() {
    let backend = util::backend("ok").await;
    silent_client_is_dropped(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nread_header_timeout = \"200ms\"\nforward = \"{backend}\""
    ))
    .await;
}

#[tokio::test]
async fn silent_http2_capable_clients_are_dropped() {
    let backend = util::backend("ok").await;
    silent_client_is_dropped(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nhttp2 = true\nread_header_timeout = \"200ms\"\nforward = \"{backend}\""
    ))
    .await;
}

#[tokio::test]
async fn silent_tls_clients_are_dropped() {
    let backend = util::backend("ok").await;
    let dir = tempfile::tempdir().expect("temp dir");
    let certificate =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("certificate");
    let cert = dir.path().join("cert.pem");
    let key = dir.path().join("key.pem");
    std::fs::write(&cert, certificate.cert.pem()).expect("write cert");
    std::fs::write(&key, certificate.signing_key.serialize_pem()).expect("write key");
    for protocol in ["http", "tcp"] {
        silent_client_is_dropped(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"{protocol}\"\n\
             read_header_timeout = \"200ms\"\nforward = \"{backend}\"\n\
             tls = {{ cert = {cert:?}, key = {key:?} }}"
        ))
        .await;
    }
}
