//! HTTP retries go to another backend, even under a policy that keeps
//! picking the same one.

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::Empty;
use hyper::{Request, StatusCode};
use rxh_core::pool::BackendState;
use rxh_server::Registry;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Proxy with `policy = "first"` and one retry over `backends`, in order.
fn first_policy_proxy(backends: &[SocketAddr]) -> SocketAddr {
    let list: Vec<String> = backends.iter().map(|b| format!("\"{b}\"")).collect();
    util::spawn(&format!(
        r#"
        [upstream.api]
        policy = "first"
        retries = 1
        try_interval = "1ms"
        retry_match = {{ status = [503] }}
        backends = [{}]

        [[server]]
        listen = "127.0.0.1:0"
        forward = "@api"
        "#,
        list.join(", ")
    ))[0]
}

/// Backend that reads a request and closes the connection without an
/// answer, and the number of connections it took.
async fn closing_backend() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let connections: Arc<AtomicUsize> = Arc::default();
    let counter = Arc::clone(&connections);
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buffer = [0; 1024];
            let _ = stream.read(&mut buffer).await;
        }
    });
    (address, connections)
}

#[tokio::test]
async fn status_retry_goes_to_another_backend_under_first_policy() {
    let failing = util::status_backend(503).await;
    let (healthy, healthy_counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let proxy = first_policy_proxy(&[failing, healthy]);

    let (status, _, body) = util::get(proxy, "/").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the retry hit the 503 backend again"
    );
    assert_eq!(body, healthy.to_string());
    assert_eq!(healthy_counters.requests(), 1);
}

#[tokio::test]
async fn failed_round_trip_retries_another_backend_under_first_policy() {
    let (closing, connections) = closing_backend().await;
    let (healthy, healthy_counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let proxy = first_policy_proxy(&[closing, healthy]);

    let (status, _, body) = util::get(proxy, "/").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the retry hit the closing backend again"
    );
    assert_eq!(body, healthy.to_string());
    assert_eq!(
        (
            connections.load(Ordering::SeqCst),
            healthy_counters.requests()
        ),
        (1, 1)
    );
}

#[tokio::test]
async fn retries_are_counted_on_the_backend_they_leave() {
    let healthy = util::status_backend(200).await;
    let failing = util::status_backend(503).await;
    let (closing, _) = closing_backend().await;
    for (cause, bad) in [
        ("refused connection", util::dead_address()),
        ("status", failing),
        ("failed round trip", closing),
    ] {
        let (proxies, registry) = util::spawn_with_registry(&format!(
            r#"
            [upstream.api]
            policy = "first"
            retries = 1
            try_interval = "1ms"
            retry_match = {{ status = [503] }}
            backends = ["{bad}", "{healthy}"]

            [[server]]
            listen = "127.0.0.1:0"
            forward = "@api"
            "#
        ));
        let (status, ..) = util::get(proxies[0], "/").await;
        assert_eq!(status, StatusCode::OK, "{cause}");
        let group = registry.get("api").expect("pool");
        let retries: Vec<u64> = group
            .pool
            .upstreams()
            .iter()
            .map(|upstream| upstream.total_retries())
            .collect();
        assert_eq!(retries, [1, 0], "{cause}");
    }
}

/// Proxy over a `first` pool of `backends` with `options`, which waits half a
/// minute before it repeats a backend: longer than any test takes.
fn slow_to_repeat(backends: &[SocketAddr], options: &str) -> (SocketAddr, Arc<Registry>) {
    let list: Vec<String> = backends.iter().map(|b| format!("\"{b}\"")).collect();
    let (proxies, registry) = util::spawn_with_registry(&format!(
        r#"
        [upstream.api]
        policy = "first"
        try_interval = "30s"
        backends = [{}]
        {options}

        [[server]]
        listen = "127.0.0.1:0"
        forward = "@api"
        "#,
        list.join(", ")
    ));
    (proxies[0], registry)
}

async fn post(proxy: SocketAddr) -> StatusCode {
    let status = post_raw(proxy, "Content-Length: 5", b"order").await;
    let code = status.strip_prefix("HTTP/1.1 ").expect("an answer");
    code.parse().expect("a status")
}

/// The version and the status of the answer to a `POST` with `body`, which
/// is written as is after a head with the header `framing`.
async fn post_raw(proxy: SocketAddr, framing: &str, body: &[u8]) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("connects");
    let head = format!("POST / HTTP/1.1\r\nHost: a.test\r\n{framing}\r\n\r\n");
    stream.write_all(head.as_bytes()).await.expect("sends");
    stream.write_all(body).await.expect("sends");
    let mut status = [0; 12];
    stream.read_exact(&mut status).await.expect("an answer");
    String::from_utf8_lossy(&status).into_owned()
}

/// Accepts connections and never answers. Counts them.
async fn silent_backend() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let connections: Arc<AtomicUsize> = Arc::default();
    let counter = Arc::clone(&connections);
    tokio::task::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            open.push(stream);
        }
    });
    (address, connections)
}

#[tokio::test]
async fn a_refused_connection_goes_to_the_other_backends_by_default() {
    let (healthy, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let dead = [util::dead_address(), util::dead_address()];
    let (proxy, registry) = slow_to_repeat(&[dead[0], dead[1], healthy], "");

    let started = Instant::now();
    assert_eq!(post(proxy).await, StatusCode::OK, "any method");
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(20), "it waited");
    assert_eq!(counters.requests(), 2);
    let group = registry.get("api").expect("pool");
    let failures: Vec<u64> = group
        .pool
        .upstreams()
        .iter()
        .map(|upstream| upstream.total_failures())
        .collect();
    assert_eq!(failures, [2, 2, 0], "each one once per request");

    // Nobody left: the error, without starting over.
    let (proxy, registry) = slow_to_repeat(&dead, "");
    assert_eq!(post(proxy).await, StatusCode::BAD_GATEWAY);
    assert!(started.elapsed() < Duration::from_secs(20), "it waited");
    let group = registry.get("api").expect("pool");
    assert_eq!(group.pool.upstreams()[1].total_failures(), 1);
}

#[tokio::test]
async fn the_next_backend_gets_the_whole_body() {
    let (healthy, mut received) = util::body_interceptor(200).await;
    let (proxy, _) = slow_to_repeat(&[util::dead_address(), util::dead_address(), healthy], "");
    // Far more than any buffer on the way.
    let body: Vec<u8> = (0..3_000_000_u32)
        .map(|index| (index % 251) as u8)
        .collect();
    // With a length, and in chunks without one.
    let whole = (format!("Content-Length: {}", body.len()), body.clone());
    let mut chunks: Vec<u8> = Vec::new();
    for chunk in body.chunks(100_000) {
        chunks.extend(format!("{:x}\r\n", chunk.len()).as_bytes());
        chunks.extend(chunk);
        chunks.extend(b"\r\n");
    }
    chunks.extend(b"0\r\n\r\n");
    let chunked = (String::from("Transfer-Encoding: chunked"), chunks);
    for (framing, sent) in [whole, chunked] {
        assert_eq!(post_raw(proxy, &framing, &sent).await, "HTTP/1.1 200");
        let (_, got) = received.recv().await.expect("a request");
        assert!(got == body, "{framing}: got {} bytes", got.len());
    }
}

#[tokio::test]
async fn zero_retries_turns_the_default_off() {
    let healthy = util::status_backend(200).await;
    let backends = [util::dead_address(), healthy];
    let (proxy, _) = slow_to_repeat(&backends, "retries = 0");
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn a_request_a_backend_may_have_read_is_not_sent_again_by_default() {
    let (closing, _) = closing_backend().await;
    let (healthy, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let (proxy, _) = slow_to_repeat(&[closing, healthy], "");
    assert_eq!(post(proxy).await, StatusCode::BAD_GATEWAY);
    // Not even with retries.
    let (proxy, _) = slow_to_repeat(&[closing, healthy], "retries = 3");
    assert_eq!(post(proxy).await, StatusCode::BAD_GATEWAY);
    assert_eq!(counters.requests(), 0);
}

#[tokio::test]
async fn try_interval_is_only_waited_before_a_backend_is_repeated() {
    let healthy = util::status_backend(200).await;
    let failing = util::status_backend(503).await;
    let (closing, _) = closing_backend().await;
    let started = Instant::now();
    for bad in [util::dead_address(), failing, closing] {
        for limit in ["", "try_duration = \"5s\""] {
            let options = format!("retries = 1\nretry_match = {{ status = [503] }}\n{limit}");
            let (proxy, _) = slow_to_repeat(&[bad, healthy], &options);
            assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK, "{options}");
        }
    }
    assert!(started.elapsed() < Duration::from_secs(20), "it waited");

    let dead = util::dead_address();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\n\
         forward = {{ backends = [\"{dead}\"], retries = 1, try_interval = \"1s\" }}"
    ))[0];
    let started = Instant::now();
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);
    assert!(started.elapsed() >= Duration::from_secs(1), "no wait");
}

#[tokio::test]
async fn an_answer_that_does_not_come_in_time_is_asked_of_another_backend() {
    let (silent, connections) = silent_backend().await;
    let (healthy, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let timeout = "response_header_timeout = \"200ms\"";
    let any = "retry_match = { method = [\"GET\", \"POST\"] }";
    let post = |options: &str| {
        let proxy = slow_to_repeat(&[silent, healthy], options).0;
        let request = Request::post("/").body(Empty::<Bytes>::new());
        async move { util::send(proxy, request.expect("valid")).await.0 }
    };

    let (proxy, _) = slow_to_repeat(&[silent, healthy], &format!("{timeout}\nretries = 1"));
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    assert_eq!(counters.requests(), 1);

    // It may be running there, so what is not idempotent is not repeated,
    // even if `retry_match` lists it.
    let status = post(&format!("{timeout}\nretries = 1\n{any}")).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    // Nor is anything without retries.
    let (proxy, _) = slow_to_repeat(&[silent, healthy], timeout);
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(counters.requests(), 1);

    // As many times as `retries` says.
    let (other, others) = silent_backend().await;
    let backends = [silent, other, healthy];
    let before = connections.load(Ordering::SeqCst);
    let (proxy, _) = slow_to_repeat(&backends, &format!("{timeout}\nretries = 1"));
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::GATEWAY_TIMEOUT);
    let after = connections.load(Ordering::SeqCst);
    assert_eq!((after - before, others.load(Ordering::SeqCst)), (1, 1));
    assert_eq!(counters.requests(), 1);
}

#[tokio::test]
async fn a_backup_serves_only_while_the_others_cannot() {
    let main = util::backend("main").await;
    let backup = util::backend("backup").await;
    let (proxies, registry) = util::spawn_with_registry(&format!(
        r#"
        [upstream.api]
        backends = [{{ address = "{backup}", backup = true }}, "{main}"]

        [upstream.down]
        backends = ["{}", {{ address = "{backup}", backup = true }}]

        [[server]]
        listen = "127.0.0.1:0"
        forward = "@api"

        [[server]]
        listen = "127.0.0.1:0"
        forward = "@down"
        "#,
        util::dead_address()
    ));
    let serves = async |proxy, name: &str| {
        for _ in 0..4 {
            assert_eq!(util::get(proxy, "/").await.2, name);
        }
    };
    serves(proxies[0], "main").await;
    let group = registry.get("api").expect("pool");
    let main = main.to_string();
    for state in [BackendState::Drain, BackendState::Maintenance] {
        group.pool.set_state(&main, state);
        serves(proxies[0], "backup").await;
    }
    group.pool.set_state(&main, BackendState::Ready);
    serves(proxies[0], "main").await;

    // A refused connection is enough, with no health checks.
    serves(proxies[1], "backup").await;
}
