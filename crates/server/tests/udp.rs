//! UDP sessions: the address answers leave from, and what happens to them
//! when their backend is lost or slow to resolve.

#![allow(clippy::unwrap_used)]

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use rxh_server::Registry;
use rxh_server::pool::BackendState;
use tokio::net::UdpSocket;

/// Sends `text` to `address` and returns the answer and where it came from.
async fn ask(client: &UdpSocket, address: SocketAddr, text: &str) -> (String, SocketAddr) {
    client.send_to(text.as_bytes(), address).await.unwrap();
    answer(client).await
}

async fn answer(client: &UdpSocket) -> (String, SocketAddr) {
    let mut buffer = [0; 128];
    let received = tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer));
    let (read, from) = received.await.expect("an answer within 5 s").unwrap();
    (String::from_utf8_lossy(&buffer[..read]).into_owned(), from)
}

async fn client() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

fn server(listen: &str, forward: &str) -> String {
    format!("[[server]]\nlisten = \"{listen}\"\nprotocol = \"udp\"\nforward = {forward}\n")
}

// The whole of 127.0.0.0/8 is local on Linux only.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn wildcard_listeners_answer_from_the_address_the_client_used() {
    let backend = util::udp_echo("e:").await;
    let forward = format!("\"{backend}\"");
    // `[::]` serves IPv4 clients too, as mapped addresses.
    for listen in ["0.0.0.0:0", "[::]:0", "127.0.0.2:0"] {
        let port = util::spawn(&server(listen, &forward))[0].port();
        let client = client().await;
        let two = SocketAddr::from(([127, 0, 0, 2], port));
        assert_eq!(
            ask(&client, two, "x").await,
            ("e:x".into(), two),
            "{listen}"
        );
        if listen == "127.0.0.2:0" {
            continue;
        }
        // The same client socket on another address is another session.
        let three = SocketAddr::from(([127, 0, 0, 3], port));
        assert_eq!(
            ask(&client, three, "y").await,
            ("e:y".into(), three),
            "{listen}"
        );
        assert_eq!(
            ask(&client, two, "z").await,
            ("e:z".into(), two),
            "{listen}"
        );
        if listen == "[::]:0" {
            let client = UdpSocket::bind("[::1]:0").await.unwrap();
            let loopback = SocketAddr::new("::1".parse().unwrap(), port);
            assert_eq!(ask(&client, loopback, "6").await, ("e:6".into(), loopback));
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn wildcard_listeners_keep_answering_right_after_a_reload() {
    let backend = util::udp_echo("e:").await;
    for runtime in ["shared", "per_core"] {
        let admin = rxh_test_util::free_address();
        let port = {
            let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
            socket.local_addr().unwrap().port()
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rxh.toml");
        let text = format!(
            "runtime = \"{runtime}\"\n[admin]\nlisten = \"{admin}\"\n{}",
            server(&format!("0.0.0.0:{port}"), &format!("\"{backend}\""))
        );
        std::fs::write(&path, text).unwrap();
        let _daemon = util::admin::start(&path, admin).await;
        let address = SocketAddr::from(([127, 0, 0, 2], port));
        let client = client().await;
        for _ in 0..2 {
            assert_eq!(ask(&client, address, "x").await, ("e:x".into(), address));
            let (status, body) = util::admin::send(admin, hyper::Method::POST, "/reload", "").await;
            assert!(status.is_success(), "{runtime}: {body}");
        }
        assert_eq!(ask(&client, address, "x").await, ("e:x".into(), address));
    }
}

/// A proxy over the backends `a:` and `b:`, which prefers the first, and the
/// address of the first.
async fn two_backends(options: &str) -> (SocketAddr, Arc<Registry>, String) {
    let (a, b) = (util::udp_echo("a:").await, util::udp_echo("b:").await);
    let (proxies, registry) = util::spawn_with_registry(&format!(
        "[upstream.u]\npolicy = \"first\"\nbackends = [\"{a}\", \"{b}\"]\n{options}\n{}",
        server("127.0.0.1:0", "\"@u\"")
    ));
    (proxies[0], registry, a.to_string())
}

#[tokio::test]
async fn sessions_leave_a_backend_that_is_lost_but_not_one_that_drains() {
    let (proxy, registry, a) = two_backends("").await;
    let pool = &registry.get("u").unwrap().pool;
    let first = Arc::clone(&pool.upstreams()[0]);
    let client = client().await;
    assert_eq!(ask(&client, proxy, "1").await.0, "a:1");

    pool.set_state(&a, BackendState::Drain);
    assert_eq!(ask(&client, proxy, "2").await.0, "a:2");

    // Unhealthy, by its active checks.
    first.record_check(/* passed= */ false, 1, 1);
    assert_eq!(ask(&client, proxy, "3").await.0, "b:3");
    // The old session is over, so the drained backend can be stopped.
    util::eventually(async || first.active_requests() == 0).await;

    // Healthy again: sessions do not move without a reason.
    first.record_check(/* passed= */ true, 1, 1);
    pool.set_state(&a, BackendState::Ready);
    assert_eq!(ask(&client, proxy, "4").await.0, "b:4");
}

#[tokio::test]
async fn sessions_leave_a_removed_backend_and_one_in_maintenance() {
    for removed in [true, false] {
        let (proxy, registry, a) = two_backends("").await;
        let pool = &registry.get("u").unwrap().pool;
        let client = client().await;
        assert_eq!(ask(&client, proxy, "1").await.0, "a:1");
        if removed {
            assert!(pool.remove(&a));
        } else {
            pool.set_state(&a, BackendState::Maintenance);
        }
        assert_eq!(
            ask(&client, proxy, "2").await.0,
            "b:2",
            "removed: {removed}"
        );
    }
}

#[tokio::test]
async fn a_moved_session_leaves_its_place_in_max_connections() {
    let (a, b) = (util::udp_echo("a:").await, util::udp_echo("b:").await);
    let (proxies, registry) = util::spawn_with_registry(&format!(
        "[upstream.u]\npolicy = \"first\"\nbackends = [\"{a}\", \"{b}\"]\n{}max_connections = 1\n",
        server("127.0.0.1:0", "\"@u\"")
    ));
    let pool = &registry.get("u").unwrap().pool;
    let client = client().await;
    assert_eq!(ask(&client, proxies[0], "1").await.0, "a:1");
    pool.set_state(&a.to_string(), BackendState::Maintenance);
    assert_eq!(ask(&client, proxies[0], "2").await.0, "b:2");
}

/// The lookup of a host name is held back by a runtime whose only thread for
/// blocking work is busy.
#[test]
fn a_slow_lookup_delays_only_the_clients_of_that_backend() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        // Whatever `localhost` resolves to first.
        let slow = UdpSocket::bind("[::]:0").await.unwrap();
        let port = slow.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buffer = [0; 64];
            while let Ok((read, peer)) = slow.recv_from(&mut buffer).await {
                let _ = slow.send_to(&buffer[..read], peer).await;
            }
        });
        let fast = util::udp_echo("fast:").await;
        let proxy = util::spawn(&server(
            "127.0.0.1:0",
            &format!(
                "{{ policy = \"round_robin\", dial_timeout = \"1m\", \
                 backends = [\"localhost:{port}\", \"{fast}\"] }}"
            ),
        ))[0];
        let (release, released) = mpsc::channel::<()>();
        let busy = tokio::task::spawn_blocking(move || {
            let _ = released.recv();
        });

        let (waiting, other) = (client().await, client().await);
        for text in ["1", "2", "3"] {
            waiting.send_to(text.as_bytes(), proxy).await.unwrap();
        }
        assert_eq!(ask(&other, proxy, "x").await.0, "fast:x");

        // What the first client sent meanwhile was kept, in order.
        release.send(()).unwrap();
        busy.await.unwrap();
        for text in ["1", "2", "3"] {
            assert_eq!(answer(&waiting).await.0, text);
        }
    });
}
