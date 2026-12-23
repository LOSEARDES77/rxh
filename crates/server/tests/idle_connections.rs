//! `max_connections` with idle clients: the ones idle for longest are closed
//! for new clients, and no other connection is.

#![allow(clippy::unwrap_used)]

mod util;

use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{Empty, Full};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_test_util::free_address;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// Time after which a connection without requests counts as idle, and some.
const IDLE: Duration = Duration::from_millis(1100);

/// Backend that answers at once, but `/hold` only once the semaphore has a
/// permit for it. The other semaphore gets one for each `/hold` that arrives.
async fn holding_backend() -> (SocketAddr, Arc<Semaphore>, Arc<Semaphore>) {
    let (release, arrived) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
    let (wait, count) = (Arc::clone(&release), Arc::clone(&arrived));
    let address = util::backend_with(move |request| {
        let (wait, count) = (Arc::clone(&wait), Arc::clone(&count));
        async move {
            if request.uri().path() == "/hold" {
                count.add_permits(1);
                wait.acquire().await.unwrap().forget();
            }
            Response::new(Full::new(Bytes::from_static(b"ok")))
        }
    })
    .await;
    (address, release, arrived)
}

/// Sends `GET path` on `stream` and reads the answer, whose body is `ok`.
async fn get_on(stream: &mut TcpStream, path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    while !answer.ends_with("\r\n\r\nok") {
        let mut buffer = [0; 1024];
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0, "closed after {answer:?}");
        answer.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
    }
    answer
}

/// A connection that keeps its `/hold` request in flight.
fn hold(proxy: SocketAddr) -> JoinHandle<StatusCode> {
    tokio::task::spawn(async move { util::get(proxy, "/hold").await.0 })
}

/// Whether the proxy has closed `stream`, on which nothing is unread.
fn is_closed(stream: &TcpStream) -> bool {
    match stream.try_read(&mut [0; 1]) {
        Ok(read) => read == 0,
        Err(err) => err.kind() != std::io::ErrorKind::WouldBlock,
    }
}

async fn within<T>(limit: u64, what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(limit), future)
        .await
        .unwrap_or_else(|_| panic!("{what} within {limit} s"))
}

#[tokio::test]
async fn idle_connections_of_every_kind_make_room_and_busy_ones_stay() {
    let (backend, release, arrived) = holding_backend().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nmax_connections = 4\nforward = \"{backend}\""
    ))[0];
    let next = async || within(10, "a held request", arrived.acquire()).await;

    // The oldest of all, but with a request in flight.
    let busy = hold(proxy);
    next().await.unwrap().forget();
    let mut between_requests = TcpStream::connect(proxy).await.unwrap();
    get_on(&mut between_requests, "/").await;
    let silent = TcpStream::connect(proxy).await.unwrap();
    let stream = TcpStream::connect(proxy).await.unwrap();
    let (mut sender, http2) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    let http2 = tokio::task::spawn(http2);
    let request = Request::get(format!("http://{proxy}/"))
        .body(Empty::<Bytes>::new())
        .unwrap();
    assert_eq!(sender.send_request(request).await.unwrap().status(), 200);
    tokio::time::sleep(IDLE).await;
    // Nobody waits: nobody is closed.
    assert!(!is_closed(&between_requests) && !is_closed(&silent) && !http2.is_finished());

    // Each new client keeps its place, so each one needs another.
    let mut new = Vec::new();
    for _ in 0..3 {
        new.push(hold(proxy));
        next().await.unwrap().forget();
    }
    assert!(is_closed(&between_requests), "HTTP/1.1 between requests");
    assert!(is_closed(&silent), "a connection without a first request");
    // Closed in order, after a GOAWAY.
    let ended = within(10, "the end of the HTTP/2 connection", http2).await;
    ended.unwrap().unwrap();

    // All four are busy: a fifth client waits, and none of them is cut.
    tokio::time::sleep(IDLE).await;
    let fifth = hold(proxy);
    let served = tokio::time::timeout(Duration::from_millis(500), arrived.acquire()).await;
    assert!(served.is_err(), "served over the limit");
    release.add_permits(5);
    for held in [busy, fifth].into_iter().chain(new) {
        assert_eq!(within(10, "an answer", held).await.unwrap(), StatusCode::OK);
    }
}

#[tokio::test]
async fn an_unfinished_handshake_or_head_makes_room() {
    let backend = util::backend("ok").await;
    let directory = tempfile::tempdir().unwrap();
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let (cert, key) = (
        directory.path().join("cert.pem"),
        directory.path().join("key.pem"),
    );
    fs::write(&cert, certificate.cert.pem()).unwrap();
    fs::write(&key, certificate.signing_key.serialize_pem()).unwrap();
    let tls = format!("tls = {{ cert = {cert:?}, key = {key:?} }}\nhttp3 = false");
    // A TLS client that says nothing, and half of a request.
    for (options, sent) in [(&*tls, ""), ("", "GET / HTTP/1.1\r\nHost: a")] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nmax_connections = 1\n{options}\n\
             forward = \"{backend}\""
        ))[0];
        let mut stuck = TcpStream::connect(proxy).await.unwrap();
        stuck.write_all(sent.as_bytes()).await.unwrap();
        tokio::time::sleep(IDLE).await;

        // Plain HTTP on the TLS listener gets a 400: it was served.
        let (status, ..) = within(5, "an answer", util::get(proxy, "/")).await;
        assert_eq!(status == StatusCode::OK, options.is_empty(), "{status}");
        assert!(is_closed(&stuck), "{options}");
    }
}

#[tokio::test]
async fn tcp_connections_are_never_closed_for_others() {
    let echo = util::tcp_echo("t:").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nmax_connections = 1\n\
         forward = \"{echo}\""
    ))[0];
    let mut first = TcpStream::connect(proxy).await.unwrap();
    let mut reply = [0; 3];
    first.write_all(b"a").await.unwrap();
    first.read_exact(&mut reply).await.unwrap();
    tokio::time::sleep(IDLE).await;

    let mut second = TcpStream::connect(proxy).await.unwrap();
    second.write_all(b"b").await.unwrap();
    let served = tokio::time::timeout(Duration::from_millis(500), second.read(&mut reply)).await;
    assert!(served.is_err(), "served over the limit");

    first.write_all(b"c").await.unwrap();
    first.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"t:c");
    drop(first);
    within(5, "the place", second.read_exact(&mut reply))
        .await
        .unwrap();
    assert_eq!(&reply, b"t:b");
}

#[tokio::test(flavor = "multi_thread")]
async fn both_runtimes_make_room_before_and_after_a_reload() {
    let backend = util::backend("ok").await;
    for runtime in ["shared", "per_core"] {
        let (admin, web) = (free_address(), free_address());
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rxh.toml");
        let name = format!("idle-{runtime}");
        fs::write(
            &path,
            format!(
                "runtime = \"{runtime}\"\n[admin]\nlisten = \"{admin}\"\n[[server]]\n\
                 name = \"{name}\"\nlisten = \"{web}\"\nmax_connections = 8\n\
                 forward = \"{backend}\"\n"
            ),
        )
        .unwrap();
        let _daemon = util::admin::start(&path, admin).await;
        // In both generations, idle clients take every place, those that wait
        // in the accept queue of the socket that is handed over included.
        let mut idle = Vec::new();
        for generation in ["first", "second"] {
            for _ in 0..8 {
                idle.push(TcpStream::connect(web).await.unwrap());
            }
            tokio::time::sleep(IDLE).await;
            for _ in 0..12 {
                let answer = within(10, "an answer", util::get(web, "/")).await;
                assert_eq!(answer.0, StatusCode::OK, "{runtime}, {generation}");
            }
            let (status, json) = util::admin::send(admin, Method::POST, "/reload", "").await;
            assert_eq!(status, StatusCode::OK, "{runtime}: {json}");
        }

        let request = Request::get("/metrics").header("host", admin.to_string());
        let request = request.body(Empty::<Bytes>::new()).unwrap();
        let (_, _, metrics) = util::send(admin, request).await;
        let metrics = String::from_utf8(metrics.to_vec()).unwrap();
        for metric in [
            "rxh_max_connections_reached_total",
            "rxh_idle_connections_closed_total",
        ] {
            let prefix = format!("{metric}{{server=\"{name}\"}} ");
            let value = metrics.lines().find_map(|line| line.strip_prefix(&prefix));
            let value: Option<u64> = value.and_then(|value| value.parse().ok());
            assert!(value.is_some_and(|value| value > 0), "{prefix}: {metrics}");
        }
    }
}
