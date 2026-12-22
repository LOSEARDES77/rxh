//! HTTP retries go to another backend, even under a policy that keeps
//! picking the same one.

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use hyper::StatusCode;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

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
