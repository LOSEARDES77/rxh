//! Pool members resolved through DNS.

#![allow(clippy::unwrap_used)]

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use hyper::StatusCode;
use tokio::net::UdpSocket;

#[tokio::test(flavor = "multi_thread")]
async fn a_records_feed_the_pool() {
    let backend = util::backend("dynamic").await;
    let (proxies, registry) = util::spawn_with_registry(&format!(
        r#"
        [upstream.dns]
        backends = []
        dynamic = {{ a = "localhost:{}", versions = ["ipv4"], refresh = "100ms" }}

        [[server]]
        listen = "127.0.0.1:0"
        forward = "@dns"
        "#,
        backend.port()
    ));
    let _tasks = registry.start_background_tasks();

    let pool = registry.get("dns").unwrap();
    util::eventually(async || !pool.pool.upstreams().is_empty()).await;
    assert_eq!(pool.pool.upstreams()[0].address(), backend.to_string());

    let (status, _, body) = util::get(proxies[0], "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"dynamic");

    // Refreshes keep the same member, and with it its counters.
    let before = pool.pool.upstreams()[0].clone();
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert!(std::sync::Arc::ptr_eq(&before, &pool.pool.upstreams()[0]));
    assert_eq!(pool.pool.upstreams().len(), 1);
}

/// Type of `AAAA` records.
const AAAA: u16 = 28;

/// DNS server that knows 127.0.0.1 and ::1 for every name, and fails
/// (`SERVFAIL`) the queries of the type in the returned number.
async fn dns_server() -> (SocketAddr, Arc<AtomicU16>) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let failing: Arc<AtomicU16> = Arc::default();
    let broken = Arc::clone(&failing);
    tokio::task::spawn(async move {
        let mut buffer = [0; 1500];
        while let Ok((_, peer)) = socket.recv_from(&mut buffer).await {
            // The question comes after a head of 12 bytes: labels up to an
            // empty one, the type and the class.
            let labels = buffer[12..].iter().position(|byte| *byte == 0).unwrap();
            let end = 12 + labels + 5;
            let kind = u16::from_be_bytes([buffer[end - 4], buffer[end - 3]]);
            let fails = broken.load(Ordering::SeqCst) == kind;
            let data: &[u8] = match kind {
                AAAA => &std::net::Ipv6Addr::LOCALHOST.octets(),
                _ => &[127, 0, 0, 1],
            };
            let mut answer = buffer[..end].to_vec();
            // A response, with recursion; one question and maybe one answer.
            answer[2..4].copy_from_slice(&[0x81, if fails { 0x82 } else { 0x80 }]);
            answer[4..12].copy_from_slice(&[0, 1, 0, u8::from(!fails), 0, 0, 0, 0]);
            if !fails {
                // The name of the question, the type, the class IN, no time
                // to live, and the address.
                answer.extend([0xc0, 12]);
                answer.extend(kind.to_be_bytes());
                answer.extend([0, 1, 0, 0, 0, 0, 0, data.len() as u8]);
                answer.extend(data);
            }
            let _ = socket.send_to(&answer, peer).await;
        }
    });
    (address, failing)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_lookup_of_one_family_keeps_its_members() {
    let (dns, failing) = dns_server().await;
    let (_, registry) = util::spawn_with_registry(&format!(
        "[upstream.dns]\n\
         dynamic = {{ a = \"app.test.:80\", resolvers = [\"{dns}\"], refresh = \"50ms\" }}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@dns\""
    ));
    let _tasks = registry.start_background_tasks();
    let group = registry.get("dns").unwrap();
    let members = || {
        let upstreams = group.pool.upstreams();
        let addresses = upstreams.iter().map(|upstream| upstream.address());
        addresses.map(str::to_owned).collect::<Vec<String>>()
    };
    let both = ["127.0.0.1:80", "[::1]:80"];
    util::eventually(async || members() == both).await;

    for kind in [1, AAAA] {
        failing.store(kind, Ordering::SeqCst);
        // Many refreshes, all of them with one half that fails.
        for _ in 0..60 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(members(), both, "type {kind} failed");
        }
    }
}
