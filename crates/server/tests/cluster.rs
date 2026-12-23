//! `[cluster]`: two daemons share their rate limit tokens and passive health
//! failures.

#![allow(clippy::unwrap_used)]

mod util;

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use hyper::StatusCode;
use rxh_server::Daemon;
use rxh_server::config::Config;
use rxh_test_util::free_address;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

/// How often the instances send their state in these tests.
const INTERVAL: Duration = Duration::from_millis(50);

/// Long enough for many sends: the state of one instance has reached the
/// other one by then.
const SETTLE: Duration = Duration::from_millis(1000);

const SECRET: &str = "0123456789abcdef";

/// A UDP port of localhost nothing listens on.
// ponytail: the port is released before the daemon binds it, so a test
// running in parallel could take it first; ephemeral ports are many.
fn free_udp_address() -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.local_addr().unwrap()
}

/// Aborts the daemon when the test ends.
struct Running(JoinHandle<Result<(), rxh_server::Error>>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts a daemon whose cluster listens on `listen`, sends to `peer` and
/// signs with `secret`, and whose first server listens on `proxy`.
async fn start(
    listen: SocketAddr,
    peer: SocketAddr,
    secret: &str,
    proxy: SocketAddr,
    servers: &str,
) -> Running {
    let text = format!(
        "[admin]\nenabled = false\n\n\
         [cluster]\nlisten = \"{listen}\"\npeers = [\"{peer}\"]\n\
         secret = \"{secret}\"\ninterval = \"{}ms\"\n\n{servers}",
        INTERVAL.as_millis()
    );
    let config = Config::from_toml(&text).unwrap_or_else(|err| panic!("{err}\n{text}"));
    let daemon = Running(tokio::task::spawn(Daemon::from_config(config).run()));
    util::eventually(async || TcpStream::connect(proxy).await.is_ok()).await;
    daemon
}

/// Two daemons that send their state to each other, signing with
/// `secrets`, with `servers` listening on the returned proxy addresses.
async fn pair(
    secrets: [&str; 2],
    servers: impl Fn(SocketAddr) -> String,
) -> ([Running; 2], [SocketAddr; 2]) {
    let (cluster_a, cluster_b) = (free_udp_address(), free_udp_address());
    let (proxy_a, proxy_b) = (free_address(), free_address());
    let a = start(cluster_a, cluster_b, secrets[0], proxy_a, &servers(proxy_a)).await;
    let b = start(cluster_b, cluster_a, secrets[1], proxy_b, &servers(proxy_b)).await;
    ([a, b], [proxy_a, proxy_b])
}

async fn status(proxy: SocketAddr) -> StatusCode {
    util::get(proxy, "/").await.0
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_taken_on_one_instance_are_gone_on_the_other() {
    let backend = util::backend("ok").await;
    let (_daemons, [a, b]) = pair([SECRET; 2], |proxy| {
        format!(
            "[[server]]\nlisten = \"{proxy}\"\nforward = \"{backend}\"\n\
             rate_limit = {{ rate = 1, per = \"1h\", burst = 3 }}\n"
        )
    })
    .await;

    for _ in 0..3 {
        assert_eq!(status(a).await, StatusCode::OK);
    }
    assert_eq!(status(a).await, StatusCode::TOO_MANY_REQUESTS);
    tokio::time::sleep(SETTLE).await;
    // Alone, b would still have its own 3 tokens.
    assert_eq!(
        status(b).await,
        StatusCode::TOO_MANY_REQUESTS,
        "the burst was spent on a"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tokens_of_both_instances_add_up() {
    let backend = util::backend("ok").await;
    let (_daemons, [a, b]) = pair([SECRET; 2], |proxy| {
        format!(
            "[[server]]\nlisten = \"{proxy}\"\nforward = \"{backend}\"\n\
             rate_limit = {{ rate = 1, per = \"1h\", burst = 4 }}\n"
        )
    })
    .await;

    assert_eq!(status(a).await, StatusCode::OK);
    assert_eq!(status(a).await, StatusCode::OK);
    assert_eq!(status(b).await, StatusCode::OK);
    tokio::time::sleep(SETTLE).await;
    // 3 of 4 tokens were taken between both: one is left, on either.
    assert_eq!(status(b).await, StatusCode::OK);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(status(a).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(status(b).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backend_failing_on_one_instance_is_avoided_by_the_other() {
    let dead = util::dead_address();
    let backend = util::backend("ok").await;
    let (_daemons, [a, b]) = pair([SECRET; 2], |proxy| {
        format!(
            "[upstream.web]\nbackends = [\"{dead}\", \"{backend}\"]\npolicy = \"first\"\n\
             retries = 0\npassive = {{ max_fails = 2, fail_duration = \"1m\" }}\n\n\
             [[server]]\nlisten = \"{proxy}\"\nforward = \"@web\"\n"
        )
    })
    .await;

    // Without retries a refused connection is a 502: one failure each.
    assert_eq!(status(a).await, StatusCode::BAD_GATEWAY);
    assert_eq!(status(a).await, StatusCode::BAD_GATEWAY);
    assert_eq!(status(a).await, StatusCode::OK, "a reached max_fails");
    tokio::time::sleep(SETTLE).await;
    // Alone, b would try the dead backend first and fail.
    assert_eq!(
        status(b).await,
        StatusCode::OK,
        "b counts the failures seen by a"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_with_another_secret_is_ignored() {
    let backend = util::backend("ok").await;
    let (_daemons, [a, b]) = pair([SECRET, "another secret, 16+"], |proxy| {
        format!(
            "[[server]]\nlisten = \"{proxy}\"\nforward = \"{backend}\"\n\
             rate_limit = {{ rate = 1, per = \"1h\", burst = 1 }}\n"
        )
    })
    .await;

    assert_eq!(status(a).await, StatusCode::OK);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(status(b).await, StatusCode::OK, "b kept its own token");
}

#[tokio::test(flavor = "multi_thread")]
async fn datagrams_with_another_secret_are_counted() {
    let (admin, cluster) = (free_address(), free_udp_address());
    let text = format!(
        "[admin]\nlisten = \"{admin}\"\n\n\
         [cluster]\nlisten = \"{cluster}\"\npeers = [\"127.0.0.1:1\"]\nsecret = \"{SECRET}\"\n"
    );
    let config = Config::from_toml(&text).unwrap();
    let _daemon = Running(tokio::task::spawn(Daemon::from_config(config).run()));
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;
    let count = async |line: &str| {
        let (_, _, body) = util::get(admin, "/metrics").await;
        String::from_utf8_lossy(&body).contains(line)
    };
    let secret = "rxh_cluster_refused_datagrams_total{reason=\"secret\"}";
    assert!(count(&format!("{secret} 0\n")).await);

    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    for _ in 0..3 {
        stranger.send_to(&[7; 200], cluster).unwrap();
    }
    util::eventually(async || count(&format!("{secret} 3\n")).await).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_cluster_address_fails_startup() {
    let taken = UdpSocket::bind("127.0.0.1:0").unwrap();
    let text = format!(
        "[admin]\nenabled = false\n\n\
         [cluster]\nlisten = \"{}\"\npeers = [\"127.0.0.1:1\"]\nsecret = \"{SECRET}\"\n",
        taken.local_addr().unwrap()
    );
    let result = Daemon::from_config(Config::from_toml(&text).unwrap())
        .run()
        .await;
    let err = result.expect_err("the port is taken").to_string();
    assert!(err.contains("cluster on 127.0.0.1:"), "{err}");
}
