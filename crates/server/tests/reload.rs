//! Reloads next to open connections: UDP sockets are handed to the new
//! configuration, and a reload that cannot bind an address leaves the
//! running configuration as it was.

mod util;

use std::fs;
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::Path;
use std::time::Duration;

use hyper::{Method, StatusCode};
use rxh_test_util::free_address;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use util::admin::{get, send, start};

const RUNTIMES: [&str; 2] = ["shared", "per_core"];

/// Loopback addresses of both families on one port that is free for UDP.
fn free_udp_port() -> (SocketAddr, SocketAddr) {
    for _ in 0..100 {
        let v4 = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let v4 = v4.local_addr().expect("address");
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, v4.port()));
        if UdpSocket::bind(v6).is_ok() {
            return (v4, v6);
        }
    }
    panic!("no UDP port is free on 127.0.0.1 and [::1]");
}

fn udp_server(listen: impl std::fmt::Display, backend: SocketAddr) -> String {
    format!("[[server]]\nlisten = \"{listen}\"\nprotocol = \"udp\"\nforward = \"{backend}\"\n")
}

/// Writes `config` and reloads, which must not wait for open connections.
async fn reload(path: &Path, admin: SocketAddr, config: &str) -> (StatusCode, Value) {
    fs::write(path, config).expect("write config");
    tokio::time::timeout(
        Duration::from_secs(3),
        send(admin, Method::POST, "/reload", ""),
    )
    .await
    .expect("the reload completes within 3 s")
}

/// Answer to one datagram from a new client, empty if there is none.
async fn exchange(address: SocketAddr) -> String {
    let local = if address.is_ipv4() {
        "127.0.0.1:0"
    } else {
        "[::1]:0"
    };
    let socket = tokio::net::UdpSocket::bind(local).await.expect("bind");
    ask(&socket, address, "hi").await
}

async fn ask(socket: &tokio::net::UdpSocket, address: SocketAddr, text: &str) -> String {
    socket
        .send_to(text.as_bytes(), address)
        .await
        .expect("send");
    let mut buffer = [0; 64];
    match tokio::time::timeout(Duration::from_millis(500), socket.recv(&mut buffer)).await {
        Ok(Ok(read)) => String::from_utf8_lossy(&buffer[..read]).into_owned(),
        _ => String::new(),
    }
}

/// A connection to the `tcp` server on `address` that stays open.
async fn hold(address: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.expect("connects");
    assert_eq!(echo(&mut stream).await, "t:x");
    stream
}

async fn echo(stream: &mut TcpStream) -> String {
    stream.write_all(b"x").await.expect("writes");
    let mut buffer = [0; 3];
    stream.read_exact(&mut buffer).await.expect("reads");
    String::from_utf8_lossy(&buffer).into_owned()
}

async fn body_of(address: SocketAddr) -> String {
    let answer = tokio::time::timeout(Duration::from_secs(2), util::get(address, "/")).await;
    let (_, _, body) = answer.expect("an answer within 2 s");
    String::from_utf8_lossy(&body).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_udp_server_does_not_make_a_reload_wait_for_open_connections() {
    let (old, new) = (util::backend("old").await, util::backend("new").await);
    let tcp = util::tcp_echo("t:").await;
    let (one, two) = (util::udp_echo("1:").await, util::udp_echo("2:").await);
    for runtime in RUNTIMES {
        let (admin, web, stream) = (free_address(), free_address(), free_address());
        let (udp, _) = free_udp_port();
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("rxh.toml");
        let config = |web_backend, udp_backend| {
            format!(
                "runtime = \"{runtime}\"\n[admin]\nlisten = \"{admin}\"\n\
                 [[server]]\nlisten = \"{web}\"\nforward = \"{web_backend}\"\n\
                 [[server]]\nlisten = \"{stream}\"\nprotocol = \"tcp\"\nforward = \"{tcp}\"\n{}",
                udp_server(udp, udp_backend)
            )
        };
        fs::write(&path, config(old, one)).expect("write");
        let _daemon = start(&path, admin).await;
        let mut held = hold(stream).await;
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind");
        assert_eq!(ask(&client, udp, "a").await, "1:a");

        let (status, json) = reload(&path, admin, &config(new, two)).await;

        assert_eq!(status, StatusCode::OK, "{runtime}: {json}");
        assert_eq!(body_of(web).await, "new", "{runtime}");
        // The session of the client ended with the old configuration: its
        // next datagram goes to the new backend.
        assert_eq!(ask(&client, udp, "b").await, "2:b", "{runtime}");
        assert_eq!(echo(&mut held).await, "t:x", "{runtime}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_onto_a_busy_port_changes_nothing() {
    let (first, second) = (util::backend("first").await, util::backend("second").await);
    let tcp = util::tcp_echo("t:").await;
    let one = util::udp_echo("1:").await;
    let busy_tcp = TcpListener::bind("127.0.0.1:0").expect("bind");
    let busy_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
    let conflicts = [
        format!(
            "[[server]]\nlisten = \"{}\"\nforward = \"{first}\"\n",
            busy_tcp.local_addr().expect("address")
        ),
        udp_server(busy_udp.local_addr().expect("address"), one),
    ];
    for runtime in RUNTIMES {
        let (admin, web, stream) = (free_address(), free_address(), free_address());
        let (udp, _) = free_udp_port();
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("rxh.toml");
        let config = format!(
            "runtime = \"{runtime}\"\n[admin]\nlisten = \"{admin}\"\n\
             [upstream.api]\nbackends = [\"{first}\"]\n\
             [[server]]\nname = \"web\"\nlisten = \"{web}\"\nforward = \"@api\"\n\
             [[server]]\nlisten = \"{stream}\"\nprotocol = \"tcp\"\nforward = \"{tcp}\"\n{}",
            udp_server(udp, one)
        );
        fs::write(&path, &config).expect("write");
        let _daemon = start(&path, admin).await;
        let mut held = hold(stream).await;
        let client = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind");
        assert_eq!(ask(&client, udp, "a").await, "1:a");
        // Live changes: `second` in, `first` out.
        let change = |address| format!("{{\"address\": \"{address}\"}}");
        for (method, address) in [(Method::POST, second), (Method::DELETE, first)] {
            let uri = "/pools/api/upstreams";
            let (status, json) = send(admin, method, uri, &change(address)).await;
            assert!(status.is_success(), "{json}");
        }

        for conflict in &conflicts {
            // The addresses in use move too: they must not be given up.
            let next = format!("{config}{conflict}").replace(
                &format!("listen = \"{udp}\""),
                &format!("listen = \"0.0.0.0:{}\"", udp.port()),
            );
            let (status, json) = reload(&path, admin, &next).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{runtime}: {json}");
            let error = json["error"].as_str().expect("error message");
            assert!(error.contains("in use"), "{runtime}: {error}");

            assert_eq!(body_of(web).await, "second", "{runtime}");
            assert_eq!(echo(&mut held).await, "t:x", "{runtime}");
            assert_eq!(ask(&client, udp, "b").await, "1:b", "{runtime}");
            let (_, pool) = get(admin, "/pools/api").await;
            let members = pool["upstreams"].as_array().expect("upstream list");
            assert_eq!(members.len(), 1, "{runtime}: {pool}");
            assert_eq!(members[0]["address"], second.to_string(), "{runtime}");
            let (_, status) = get(admin, "/status").await;
            let servers = status["servers"].as_array().expect("servers");
            assert_eq!(servers.len(), 3, "{runtime}: {status}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn udp_servers_come_go_and_move_between_overlapping_addresses() {
    let (one, two) = (util::udp_echo("1:").await, util::udp_echo("2:").await);
    for runtime in RUNTIMES {
        let admin = free_address();
        let (v4, v6) = free_udp_port();
        let port = v4.port();
        let (any_v4, any_v6) = (format!("0.0.0.0:{port}"), format!("[::]:{port}"));
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("rxh.toml");
        let head = format!("runtime = \"{runtime}\"\n[admin]\nlisten = \"{admin}\"\n");
        fs::write(&path, &head).expect("write");
        let _daemon = start(&path, admin).await;

        let steps = [
            ("added", udp_server(v4, one), ["1:hi", ""]),
            ("to a wildcard", udp_server(&any_v4, two), ["2:hi", ""]),
            ("to IPv6", udp_server(&any_v6, one), ["1:hi", "1:hi"]),
            ("kept on IPv6", udp_server(&any_v6, two), ["2:hi", "2:hi"]),
            ("to one address", udp_server(v6, one), ["", "1:hi"]),
            (
                "a second one",
                udp_server(v6, one) + &udp_server(v4, two),
                ["2:hi", "1:hi"],
            ),
            ("removed", String::new(), ["", ""]),
            ("back at once", udp_server(v4, one), ["1:hi", ""]),
        ];
        for (step, servers, answers) in steps {
            let (status, json) = reload(&path, admin, &format!("{head}{servers}")).await;
            assert_eq!(status, StatusCode::OK, "{runtime}, {step}: {json}");
            assert_eq!(exchange(v4).await, answers[0], "{runtime}, {step}");
            assert_eq!(exchange(v6).await, answers[1], "{runtime}, {step}");
        }

        // Two servers that a restart could not bind are refused here too.
        let both = udp_server(v4, one) + &udp_server(&any_v4, two);
        let (status, json) = reload(&path, admin, &format!("{head}{both}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{runtime}: {json}");
        assert_eq!(exchange(v4).await, "1:hi", "{runtime}");

        // Nothing else can take part of the datagrams after the changes.
        let thief = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)
            .expect("socket");
        #[cfg(unix)]
        thief.set_reuse_port(true).expect("option");
        assert!(thief.bind(&v4.into()).is_err(), "{runtime}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_keeps_the_health_and_counters_of_unchanged_backends() {
    let (bad, good) = (util::status_backend(503).await, util::backend("good").await);
    for runtime in RUNTIMES {
        let (admin, passive, breaker) = (free_address(), free_address(), free_address());
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("rxh.toml");
        let config = |fail_duration: &str| {
            let pool = |name: &str, listen: SocketAddr, options: &str| {
                format!(
                    "[upstream.{name}]\npolicy = \"first\"\nbackends = [\"{bad}\", \"{good}\"]\n\
                     {options}\n[[server]]\nlisten = \"{listen}\"\nforward = \"@{name}\"\n"
                )
            };
            format!(
                "runtime = \"{runtime}\"\n[admin]\nlisten = \"{admin}\"\n{}{}",
                pool(
                    "passive",
                    passive,
                    &format!(
                        "passive = {{ fail_duration = \"{fail_duration}\", \
                         unhealthy_status = [\"5xx\"] }}"
                    )
                ),
                pool(
                    "breaker",
                    breaker,
                    "circuit_breaker = { error_ratio = 0.5, min_requests = 1, \
                     open_duration = \"1h\" }"
                )
            )
        };
        fs::write(&path, config("1h")).expect("write");
        let _daemon = start(&path, admin).await;
        // The first request takes the first backend out.
        for address in [passive, breaker] {
            assert_eq!(util::get(address, "/").await.0, 503);
            assert_eq!(body_of(address).await, "good");
        }

        let (status, json) = reload(&path, admin, &config("1h")).await;

        assert_eq!(status, StatusCode::OK, "{runtime}: {json}");
        for (name, address) in [("passive", passive), ("breaker", breaker)] {
            assert_eq!(body_of(address).await, "good", "{runtime}: {name}");
            let (_, pool) = get(admin, &format!("/pools/{name}")).await;
            let [first, second] = [&pool["upstreams"][0], &pool["upstreams"][1]];
            assert_eq!(first["healthy"], false, "{runtime}: {pool}");
            assert_eq!(first["total_requests"], 1, "{runtime}: {pool}");
            assert_eq!(second["total_requests"], 2, "{runtime}: {pool}");
        }

        // Another way to judge the backends: they start afresh in that pool,
        // and stay as they were in the other one.
        let (status, json) = reload(&path, admin, &config("2h")).await;
        assert_eq!(status, StatusCode::OK, "{runtime}: {json}");
        let healthy = async |name: &str| {
            let (_, pool) = get(admin, &format!("/pools/{name}")).await;
            pool["upstreams"][0]["healthy"].clone()
        };
        assert_eq!(healthy("passive").await, true, "{runtime}");
        assert_eq!(healthy("breaker").await, false, "{runtime}");
    }
}
