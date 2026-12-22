//! Upstream connection handling of `http/transport.rs`: the shared h2c
//! connections, idle pool limits and expiry.

mod util;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::Notify;

/// HTTP/2 cleartext backend answering with the request version and URI.
/// `x-connection` is the number of the connection that carried the request.
/// `close` drops every open connection. Returns the address and the number
/// of accepted connections.
async fn h2c_backend(close: Arc<Notify>) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    h2c_backend_on(listener, close)
}

/// [`h2c_backend`] accepting from `listener`.
fn h2c_backend_on(listener: TcpListener, close: Arc<Notify>) -> (SocketAddr, Arc<AtomicUsize>) {
    let address = listener.local_addr().expect("address");
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let number = accepted.fetch_add(1, Ordering::SeqCst);
            let close = Arc::clone(&close);
            tokio::task::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| async move {
                    let body = format!("{:?} {}", request.version(), request.uri());
                    let mut response = Response::new(Full::<Bytes>::from(body));
                    response.headers_mut().insert("x-connection", number.into());
                    Ok::<_, Infallible>(response)
                });
                let connection = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service);
                tokio::select! {
                    _ = connection => {}
                    () = close.notified() => {}
                }
            });
        }
    });
    (address, connections)
}

fn proxy(forward_options: &str, backend: SocketAddr) -> SocketAddr {
    util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"]{forward_options} }}"
    ))[0]
}

async fn body_of(proxy: SocketAddr, uri: &str) -> String {
    let (status, _, body) = util::get(proxy, uri).await;
    assert_eq!(status, StatusCode::OK);
    String::from_utf8_lossy(&body).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn h2c_shares_one_connection_and_redials_once_it_closes() {
    let close = Arc::new(Notify::new());
    let (backend, connections) = h2c_backend(Arc::clone(&close)).await;
    let proxy = proxy(", h2c = true", backend);

    for _ in 0..5 {
        let body = body_of(proxy, "/path?q=1").await;
        // HTTP/2 to the backend, with an absolute URI.
        assert!(body.starts_with("HTTP/2.0 http://"), "{body}");
        assert!(body.ends_with("/path?q=1"), "{body}");
    }
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "one shared connection"
    );

    // Once the backend drops it, the next request opens a new one.
    close.notify_waiters();
    util::eventually(async || {
        let (status, ..) = util::get(proxy, "/again").await;
        status == StatusCode::OK && connections.load(Ordering::SeqCst) == 2
    })
    .await;
    body_of(proxy, "/again").await;
    assert_eq!(connections.load(Ordering::SeqCst), 2);
}

/// Sends `count` requests at once and returns how many each backend
/// connection carried, by connection number.
async fn burst(proxy: SocketAddr, count: usize) -> BTreeMap<String, usize> {
    let requests: Vec<_> = (0..count)
        .map(|_| tokio::task::spawn(util::get(proxy, "/")))
        .collect();
    let mut carried = BTreeMap::new();
    for request in requests {
        let (status, headers, _) = request.await.expect("join");
        assert_eq!(status, StatusCode::OK);
        let number = headers["x-connection"].to_str().expect("ascii").to_owned();
        *carried.entry(number).or_default() += 1;
    }
    carried
}

#[tokio::test(flavor = "multi_thread")]
async fn h2c_keeps_the_configured_connections_and_uses_them_in_turn() {
    let close = Arc::new(Notify::new());
    let (backend, connections) = h2c_backend(Arc::clone(&close)).await;
    let proxy = proxy(", h2c = true, http2_conns_per_host = 3", backend);

    // The first requests open the connections, one each.
    for _ in 0..3 {
        body_of(proxy, "/").await;
    }
    assert_eq!(connections.load(Ordering::SeqCst), 3);

    // From then on requests share them evenly, and no more are opened.
    let carried = burst(proxy, 30).await;
    let expected: BTreeMap<String, usize> =
        ["0", "1", "2"].map(|number| (number.to_owned(), 10)).into();
    assert_eq!(carried, expected);
    assert_eq!(connections.load(Ordering::SeqCst), 3);

    // Closed connections are replaced, up to the same number.
    close.notify_waiters();
    util::eventually(async || {
        let (status, ..) = util::get(proxy, "/").await;
        status == StatusCode::OK && connections.load(Ordering::SeqCst) == 6
    })
    .await;
    let carried = burst(proxy, 30).await;
    assert_eq!(carried.len(), 3, "{carried:?}");
    assert_eq!(connections.load(Ordering::SeqCst), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn h2c_burst_on_a_cold_pool_keeps_only_the_configured_connections() {
    let (backend, connections) = h2c_backend(Arc::new(Notify::new())).await;
    let proxy = proxy(", h2c = true, http2_conns_per_host = 2", backend);

    burst(proxy, 20).await;
    assert!(connections.load(Ordering::SeqCst) >= 2);
    // Connections opened beyond the limit carried one request and are gone.
    let carried = burst(proxy, 20).await;
    assert_eq!(carried.len(), 2, "{carried:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn h2c_dial_failures_free_their_slot() {
    // Bound but not listening yet: every dial is refused.
    let socket = TcpSocket::new_v4().expect("socket");
    socket
        .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .expect("bind");
    let backend = socket.local_addr().expect("address");
    let proxy = proxy(", h2c = true, http2_conns_per_host = 2", backend);
    for _ in 0..4 {
        assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);
    }

    // Once the backend is up, both slots are still there to be filled.
    h2c_backend_on(socket.listen(64).expect("listen"), Arc::new(Notify::new()));
    body_of(proxy, "/").await;
    body_of(proxy, "/").await;
    let carried = burst(proxy, 20).await;
    assert_eq!(carried.len(), 2, "{carried:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn h2c_backend_that_is_down_is_a_bad_gateway() {
    let proxy = proxy(", h2c = true", util::dead_address());
    let (status, ..) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_pooling_opens_one_connection_per_request() {
    for options in [
        ", keepalive = \"0s\"",
        ", keepalive_idle_conns_per_host = 0",
    ] {
        let (backend, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
        let proxy = proxy(options, backend);
        for _ in 0..4 {
            assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
        }
        assert_eq!(counters.requests(), 4, "{options}");
        assert_eq!(counters.connections(), 4, "{options}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_connections_expire_after_keepalive() {
    let (backend, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let proxy = proxy(", keepalive = \"1s\"", backend);

    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    assert_eq!(counters.connections(), 1, "reused within keepalive");

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    assert_eq!(counters.connections(), 2, "expired connection not reused");
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_connections_closed_by_read_timeout_are_replaced() {
    let (backend, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let proxy = proxy(", read_timeout = \"100ms\"", backend);

    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    // The pooled connection times out while idle; the next request must not
    // fail on it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    assert_eq!(counters.requests(), 2);
    assert_eq!(counters.connections(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_pool_keeps_at_most_the_configured_connections() {
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let backend = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            tokio::task::spawn(async move {
                // Slow enough that a burst needs one connection per request.
                let service = service_fn(|_| async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok::<_, Infallible>(Response::new(Full::<Bytes>::from("slow")))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    let proxy = proxy(", keepalive_idle_conns_per_host = 1", backend);

    let burst = async || {
        let requests: Vec<_> = (0..3)
            .map(|_| tokio::task::spawn(util::get(proxy, "/")))
            .collect();
        for request in requests {
            assert_eq!(request.await.expect("join").0, StatusCode::OK);
        }
    };
    burst().await;
    assert_eq!(connections.load(Ordering::SeqCst), 3);
    // Let the finished connections return to the pool.
    tokio::time::sleep(Duration::from_millis(100)).await;
    burst().await;
    assert_eq!(
        connections.load(Ordering::SeqCst),
        5,
        "only one idle connection was kept for the second burst"
    );
}

/// How a [`refusing_backend`] refuses the first request it gets.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refusal {
    /// `GOAWAY` naming no processed stream, as a restarting server.
    GoAway,
    /// `RST_STREAM` with `REFUSED_STREAM`. The connection goes on.
    RefusedStream,
}

/// HTTP/2 frame.
fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("small").to_be_bytes();
    let mut frame = length[1..].to_vec();
    frame.extend([kind, flags]);
    frame.extend(stream.to_be_bytes());
    frame.extend(payload);
    frame
}

/// Waits for the end of the next request on `stream`, and returns its
/// stream ID.
async fn next_request(stream: &mut TcpStream) -> std::io::Result<u32> {
    loop {
        let mut head = [0; 9];
        stream.read_exact(&mut head).await?;
        let length = u32::from_be_bytes([0, head[0], head[1], head[2]]);
        let mut payload = vec![0; length as usize];
        stream.read_exact(&mut payload).await?;
        let (kind, flags) = (head[3], head[4]);
        // HEADERS or DATA with END_STREAM.
        if matches!(kind, 0 | 1) && flags & 1 != 0 {
            return Ok(u32::from_be_bytes([head[5], head[6], head[7], head[8]]));
        }
    }
}

/// HTTP/2 cleartext backend that refuses the first request of its first
/// `refusing` connections, and answers the others with their method and
/// body. Returns the address and the number of accepted connections.
async fn refusing_backend(refusal: Refusal, refusing: usize) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if accepted.fetch_add(1, Ordering::SeqCst) >= refusing {
                let service = service_fn(|request: Request<Incoming>| async move {
                    let method = request.method().clone();
                    let body = request.into_body().collect().await?.to_bytes();
                    let body = format!("{method} {}", String::from_utf8_lossy(&body));
                    Ok::<_, hyper::Error>(Response::new(Full::<Bytes>::from(body)))
                });
                let connection = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service);
                tokio::task::spawn(connection);
                continue;
            }
            tokio::task::spawn(async move {
                let mut preface = [0; 24];
                stream.read_exact(&mut preface).await?;
                // SETTINGS and WINDOW_UPDATE with room for 1 MiB more, then
                // the acknowledgement of the client's settings.
                let settings = frame(4, 0, 0, &[0, 4, 0, 0x10, 0, 0]);
                stream.write_all(&settings).await?;
                stream.write_all(&frame(8, 0, 0, &[0, 0x10, 0, 0])).await?;
                stream.write_all(&frame(4, 1, 0, &[])).await?;
                let id = next_request(&mut stream).await?;
                match refusal {
                    Refusal::GoAway => {
                        // Last stream 0, NO_ERROR.
                        stream.write_all(&frame(7, 0, 0, &[0; 8])).await?;
                    }
                    Refusal::RefusedStream => {
                        stream.write_all(&frame(3, 0, id, &[0, 0, 0, 7])).await?;
                        while let Ok(id) = next_request(&mut stream).await {
                            // `:status: 200`, END_STREAM and END_HEADERS.
                            stream.write_all(&frame(1, 5, id, &[0x88])).await?;
                        }
                    }
                }
                let _ = next_request(&mut stream).await;
                std::io::Result::Ok(())
            });
        }
    });
    (address, connections)
}

/// Proxy to an `h2c` backend taken out for a minute after one failure.
fn strict_proxy(backend: SocketAddr) -> SocketAddr {
    proxy(
        ", h2c = true, passive = { fail_duration = \"1m\", max_fails = 1 }",
        backend,
    )
}

/// `POST` of `body` through `proxy`.
async fn post(proxy: SocketAddr, body: Bytes) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(proxy).await.expect("connect");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::task::spawn(connection);
    let request = Request::post("/")
        .header("host", "localhost")
        .body(Full::new(body))
        .expect("request");
    let response = sender.send_request(request).await.expect("response");
    let status = response.status();
    let body = response.into_body().collect().await.expect("body");
    (status, body.to_bytes())
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_an_h2c_backend_refuses_are_sent_again() {
    for refusal in [Refusal::GoAway, Refusal::RefusedStream] {
        let (backend, _) = refusing_backend(refusal, 1).await;
        let proxy = strict_proxy(backend);
        let (status, _, body) = util::get(proxy, "/").await;
        assert_eq!(status, StatusCode::OK, "{refusal:?}");
        if refusal == Refusal::GoAway {
            assert_eq!(&body[..], b"GET ");
        }

        let (backend, _) = refusing_backend(refusal, 1).await;
        let proxy = strict_proxy(backend);
        let (status, body) = post(proxy, Bytes::from_static(b"payload")).await;
        assert_eq!(status, StatusCode::OK, "{refusal:?}");
        if refusal == Refusal::GoAway {
            assert_eq!(&body[..], b"POST payload");
        }
        // No failure was counted.
        assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_upload_too_long_to_repeat_is_a_502_without_a_failure() {
    let (backend, _) = refusing_backend(Refusal::GoAway, 1).await;
    let proxy = strict_proxy(backend);
    let (status, _) = post(proxy, Bytes::from(vec![b'x'; 200_000])).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn backend_that_refuses_everything_counts_as_failing() {
    let (backend, connections) = refusing_backend(Refusal::GoAway, usize::MAX).await;
    let proxy = strict_proxy(backend);
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);
    assert!(connections.load(Ordering::SeqCst) <= 4, "bounded attempts");
    assert_eq!(
        util::get(proxy, "/").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

/// HTTP/2 backend whose first connection hangs after its first stream: that
/// one gets a response head and then a byte every 100 ms, and no other stream
/// gets an answer. Later connections answer everything with `204`.
async fn hanging_backend() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let hangs = accepted.fetch_add(1, Ordering::SeqCst) == 0;
            tokio::task::spawn(async move {
                stream.read_exact(&mut [0; 24]).await?;
                stream.write_all(&frame(4, 0, 0, &[])).await?;
                if !hangs {
                    loop {
                        let id = next_request(&mut stream).await?;
                        // `0x89` is `:status: 204` in the static table.
                        stream.write_all(&frame(1, 5, id, &[0x89])).await?;
                    }
                }
                let id = next_request(&mut stream).await?;
                stream.write_all(&frame(1, 4, id, &[0x88])).await?;
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    stream.write_all(&frame(0, 0, id, b"x")).await?;
                }
                #[allow(unreachable_code)]
                Ok::<_, std::io::Error>(())
            });
        }
    });
    (address, connections)
}

#[tokio::test(flavor = "multi_thread")]
async fn hung_h2c_connection_is_replaced_and_its_streams_go_on() {
    let (backend, connections) = hanging_backend().await;
    let proxy = proxy(", h2c = true, response_header_timeout = \"1s\"", backend);

    let mut healthy = TcpStream::connect(proxy).await.expect("connect");
    healthy
        .write_all(b"GET /stream HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("write");
    // The head of a response, so that the stream is open.
    let mut buffer = [0; 1024];
    assert!(healthy.read(&mut buffer).await.expect("read") > 0);

    let (status, ..) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    for _ in 0..3 {
        let (status, ..) = util::get(proxy, "/").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert_eq!(connections.load(Ordering::SeqCst), 2);

    // What was sent before the hung connection left the pool, then more.
    let mut received = 0;
    let more = async {
        while received < 200 {
            let read = healthy.read(&mut buffer).await.expect("read");
            assert!(read > 0, "the stream was cut");
            received += read;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), more)
        .await
        .expect("the stream goes on");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_slow_request_does_not_replace_a_working_h2c_connection() {
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let backend = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            let service = service_fn(|request: Request<Incoming>| async move {
                if request.uri().path() == "/slow" {
                    std::future::pending::<()>().await;
                }
                Ok::<_, Infallible>(Response::new(Full::<Bytes>::from("ok")))
            });
            tokio::task::spawn(
                hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    let proxy = proxy(", h2c = true, response_header_timeout = \"2s\"", backend);

    assert_eq!(body_of(proxy, "/").await, "ok");
    let slow = tokio::task::spawn(async move { util::get(proxy, "/slow").await.0 });
    while !slow.is_finished() {
        assert_eq!(body_of(proxy, "/").await, "ok");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(slow.await.expect("task"), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(body_of(proxy, "/").await, "ok");
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}
