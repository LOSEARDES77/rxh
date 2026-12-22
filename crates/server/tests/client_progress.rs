//! `read_body_timeout` and `send_timeout`: clients that stop sending a
//! request or taking a response are cut, slow and idle ones are not.

mod util;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::client::conn::http2::{self, SendRequest};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_server::{ShutdownState, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::mpsc;

/// The limit most tests set, and a pause it does not allow.
const LIMIT: &str = "400ms";
const PAUSE: Duration = Duration::from_millis(1300);

const HEAD: &str = "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";

/// Proxy to `backend` that takes it out for a minute after one failure.
fn proxy(backend: SocketAddr, pool: &str, server: &str) -> SocketAddr {
    util::spawn(&format!(
        "[upstream.api]\nbackends = [\"{backend}\"]\nretries = 0\n\
         passive = {{ fail_duration = \"1m\", max_fails = 1 }}\n{pool}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@api\"\n{server}\n"
    ))[0]
}

/// Backend that reads a request head, sends `answers` a [`PAUSE`] apart, and
/// tells the receiver when its connection ends.
async fn raw_backend(answers: Vec<Vec<u8>>) -> (SocketAddr, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (closed, receiver) = mpsc::channel(10);
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (answers, closed) = (answers.clone(), closed.clone());
            tokio::task::spawn(async move {
                let mut sink = [0; 4096];
                let _ = stream.read(&mut sink).await;
                for (index, answer) in answers.iter().enumerate() {
                    if index > 0 {
                        tokio::time::sleep(PAUSE).await;
                    }
                    if stream.write_all(answer).await.is_err() {
                        break;
                    }
                }
                while let Ok(1..) = stream.read(&mut sink).await {}
                let _ = closed.send(()).await;
            });
        }
    });
    (address, receiver)
}

/// Backend that answers with `size` bytes.
async fn large_backend(size: usize) -> (SocketAddr, mpsc::Receiver<()>) {
    let mut answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").into_bytes();
    answer.resize(answer.len() + size, b'x');
    raw_backend(vec![answer]).await
}

async fn closes(closed: &mut mpsc::Receiver<()>) {
    tokio::time::timeout(Duration::from_secs(4), closed.recv())
        .await
        .expect("the backend connection was closed")
        .expect("the backend runs");
}

/// What the proxy answers, or sends until it closes, within 4 seconds.
async fn read_all(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(4), stream.read_to_end(&mut response))
        .await
        .expect("closed within 4s");
    String::from_utf8_lossy(&response).into_owned()
}

/// HTTP/2 connection to `proxy` whose streams get `window` bytes of room.
async fn http2_client<B>(proxy: SocketAddr, window: u32) -> SendRequest<B>
where
    B: Body<Data = Bytes, Error = Infallible> + Send + Unpin + 'static,
{
    let stream = TcpStream::connect(proxy).await.expect("connect");
    let (sender, connection) = http2::Builder::new(TokioExecutor::new())
        .initial_stream_window_size(window)
        .handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::task::spawn(connection);
    sender
}

/// Request body fed by the test.
struct Fed(mpsc::Receiver<&'static str>);

impl Body for Fed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let next = self.0.poll_recv(context);
        next.map(|part| part.map(|part| Ok(Frame::data(Bytes::from(part)))))
    }
}

/// HTTP/2 only backend that echoes a request once it has it whole.
async fn h2c_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service_fn(|request: Request<Incoming>| async move {
                let body = request.into_body().collect().await?.to_bytes();
                Ok::<_, hyper::Error>(Response::new(Full::new(body)))
            });
            tokio::task::spawn(
                hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    address
}

#[tokio::test]
async fn stalled_http1_upload_is_a_408_and_no_backend_failure() {
    let timeout = format!("read_body_timeout = \"{LIMIT}\"");
    for pool in ["", "request_buffers = 1024", "retries = 2"] {
        for sent in [
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nabc",
            HEAD,
        ] {
            let (backend, mut closed) = raw_backend(Vec::new()).await;
            let pool = pool.replace("retries = 2", "retry_match = { method = [\"POST\"] }");
            let proxy = proxy(backend, &pool, &timeout);
            let started = Instant::now();
            let mut stream = TcpStream::connect(proxy).await.expect("connect");
            stream.write_all(sent.as_bytes()).await.expect("request");
            let response = read_all(&mut stream).await;
            assert!(response.starts_with("HTTP/1.1 408"), "{pool}: {response}");
            assert!(started.elapsed() >= Duration::from_millis(400));
            if !pool.contains("request_buffers") {
                closes(&mut closed).await;
            }
        }
    }

    // One failure would take the backend out.
    let (backend, _) = util::echo_backend().await;
    let proxy = proxy(backend, "", &timeout);
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(HEAD.as_bytes()).await.expect("request");
    assert!(read_all(&mut stream).await.starts_with("HTTP/1.1 408"));
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
}

#[tokio::test]
async fn stalled_http2_upload_is_a_408_and_no_backend_failure() {
    let (http1, _) = util::echo_backend().await;
    for (backend, pool) in [(http1, ""), (h2c_echo().await, "h2c = true")] {
        let proxy = proxy(backend, pool, &format!("read_body_timeout = \"{LIMIT}\""));
        let mut client = http2_client(proxy, 65535).await;
        let (parts, body) = mpsc::channel(1);
        let request = Request::post("http://localhost/").body(Fed(body));
        let response = client.send_request(request.expect("request"));
        parts.send("part").await.expect("sent");
        let response = tokio::time::timeout(Duration::from_secs(4), response)
            .await
            .expect("answered within 4s")
            .expect("response");
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT, "{pool}");

        // The connection and the backend still serve.
        let (parts, body) = mpsc::channel(1);
        let request = Request::post("http://localhost/").body(Fed(body));
        parts.send("whole").await.expect("sent");
        drop(parts);
        let response = client.send_request(request.expect("request")).await;
        let response = response.expect("response");
        assert_eq!(response.status(), StatusCode::OK, "{pool}");
    }
}

#[tokio::test]
async fn slow_upload_that_keeps_moving_is_not_cut() {
    let (backend, _) = util::echo_backend().await;
    let proxy = proxy(backend, "", "read_body_timeout = \"600ms\"");
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(HEAD.as_bytes()).await.expect("head");
    // Twice the limit in total.
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stream.write_all(b"1\r\na\r\n").await.expect("chunk");
    }
    stream.write_all(b"0\r\n\r\n").await.expect("end");
    let mut status = [0; 12];
    stream.read_exact(&mut status).await.expect("response");
    assert_eq!(&status, b"HTTP/1.1 200");
}

#[tokio::test]
async fn grpc_stream_may_stay_silent() {
    let backend = h2c_echo().await;
    let proxy = proxy(
        backend,
        "h2c = true",
        &format!("read_body_timeout = \"{LIMIT}\""),
    );
    let mut client = http2_client(proxy, 65535).await;
    for (content_type, expected) in [
        ("application/grpc+proto", StatusCode::OK),
        ("application/grpc-web", StatusCode::REQUEST_TIMEOUT),
    ] {
        let (parts, body) = mpsc::channel(1);
        let request = Request::post("http://localhost/")
            .header("content-type", content_type)
            .body(Fed(body));
        let response = tokio::task::spawn(client.send_request(request.expect("request")));
        tokio::time::sleep(PAUSE).await;
        let _ = parts.send("late").await;
        drop(parts);
        let response = response.await.expect("join").expect("response");
        assert_eq!(response.status(), expected, "{content_type}");
    }
}

#[tokio::test]
async fn upload_may_pause_while_its_response_streams() {
    let (backend, mut closed) = raw_backend(vec![
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n".to_vec(),
        b"3\r\nbye\r\n0\r\n\r\n".to_vec(),
    ])
    .await;
    let proxy = proxy(backend, "", &format!("read_body_timeout = \"{LIMIT}\""));
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(HEAD.as_bytes()).await.expect("head");
    // The client still owes its body once the response is over: then it is
    // cut, on both sides.
    let response = read_all(&mut stream).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("bye"), "{response}");
    closes(&mut closed).await;
}

/// Connects with a receive buffer as small as the system allows.
async fn connect_small(proxy: SocketAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().expect("socket");
    socket.set_recv_buffer_size(4096).expect("buffer size");
    socket.connect(proxy).await.expect("connect")
}

#[tokio::test]
async fn http1_client_that_stops_reading_is_cut_and_a_slow_one_is_not() {
    let (backend, mut closed) = large_backend(40_000_000).await;
    let proxy = proxy(backend, "", "send_timeout = \"600ms\"");
    let mut stream = connect_small(proxy).await;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("request");
    // Far too slow to empty the socket buffer of the proxy within the limit.
    let mut chunk = [0; 2048];
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        stream.read_exact(&mut chunk).await.expect("still served");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(closed.try_recv().is_err(), "a slow client was cut");
    closes(&mut closed).await;
}

#[tokio::test]
async fn http2_stream_without_room_is_reset_and_the_others_go_on() {
    let (backend, mut closed) = large_backend(1_000_000).await;
    let proxy = proxy(backend, "", &format!("send_timeout = \"{LIMIT}\""));
    let mut client = http2_client::<Empty<Bytes>>(proxy, 100_000).await;
    let request = || {
        let request = Request::get("http://localhost/").body(Empty::new());
        request.expect("request")
    };
    let stalled = client.send_request(request()).await.expect("response");
    // Reads slower than the limit in total, and always takes something.
    let mut slow = client.send_request(request()).await.expect("response");
    let started = Instant::now();
    let mut received = 0;
    while let Some(frame) = slow.body_mut().frame().await {
        received += frame.expect("not reset").into_data().expect("data").len();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(received, 1_000_000);
    assert!(started.elapsed() > Duration::from_millis(800));
    closes(&mut closed).await;
    let cut = stalled.into_body().collect().await;
    assert!(
        cut.is_err(),
        "the stalled response ended as if it were whole"
    );
}

#[tokio::test]
async fn idle_event_stream_is_not_cut() {
    let events = || {
        vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: 1\n\n".to_vec(),
            b"data: 2\n\n".to_vec(),
        ]
    };
    let options = format!("send_timeout = \"{LIMIT}\"\nread_body_timeout = \"{LIMIT}\"");
    let (backend, _closed) = raw_backend(events()).await;
    let proxy = proxy(backend, "", &options);

    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .expect("request");
    let mut client = http2_client::<Empty<Bytes>>(proxy, 65535).await;
    let request = Request::get("http://localhost/").body(Empty::new());
    let response = client.send_request(request.expect("request")).await;
    let mut body = response.expect("response").into_body();

    let both = async {
        let mut http1 = Vec::new();
        while !http1.ends_with(b"data: 2\n\n\r\n") {
            assert_ne!(stream.read_buf(&mut http1).await.expect("read"), 0);
        }
        let mut http2 = Vec::new();
        while !http2.ends_with(b"data: 2\n\n") {
            let frame = body.frame().await.expect("not ended").expect("not reset");
            http2.extend_from_slice(&frame.into_data().expect("data"));
        }
    };
    tokio::time::timeout(Duration::from_secs(4), both)
        .await
        .expect("both events within 4s");
}

#[tokio::test]
async fn upgraded_connection_has_no_send_timeout() {
    const SIZE: usize = 20_000_000;
    let mut answer =
        b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: raw\r\n\r\n".to_vec();
    let head = answer.len();
    answer.resize(head + SIZE, b'x');
    let (backend, _closed) = raw_backend(vec![answer]).await;
    let proxy = proxy(backend, "", &format!("send_timeout = \"{LIMIT}\""));
    let mut stream = connect_small(proxy).await;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: raw\r\n\r\n")
        .await
        .expect("request");
    tokio::time::sleep(PAUSE).await;

    let mut received = Vec::new();
    while !received.windows(4).take(1000).any(|end| end == b"\r\n\r\n") {
        assert_ne!(stream.read_buf(&mut received).await.expect("read"), 0);
    }
    assert!(received.starts_with(b"HTTP/1.1 101"));
    let head = received
        .windows(4)
        .position(|end| end == b"\r\n\r\n")
        .expect("the end of the head");
    let mut left = SIZE - (received.len() - head - 4);
    let mut chunk = vec![0; 65536];
    while left > 0 {
        let read = stream.read(&mut chunk).await.expect("not cut");
        assert_ne!(read, 0, "cut with {left} bytes left");
        left -= read;
    }
}

#[tokio::test]
async fn end_of_a_response_nobody_takes_does_not_hold_a_shutdown() {
    let (backend, _closed) = large_backend(5000).await;
    let (proxy, stop, mut state) = util::spawn_controlled(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\nsend_timeout = \"{LIMIT}\"\n"
    ));
    let mut client = http2_client::<Empty<Bytes>>(proxy, 100).await;
    let request = Request::get("http://localhost/").body(Empty::new());
    let response = client.send_request(request.expect("request")).await;
    let _unread = response.expect("response");
    tokio::time::sleep(Duration::from_millis(100)).await;
    stop();
    let done = state.wait_for(|state| *state == State::ShuttingDown(ShutdownState::Done));
    tokio::time::timeout(Duration::from_secs(4), done)
        .await
        .expect("stopped within 4s")
        .expect("the server runs");
}
