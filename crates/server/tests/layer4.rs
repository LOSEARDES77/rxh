//! TCP and UDP (layer 4) proxying, layer 4 routing and PROXY protocol input.

#![allow(clippy::unwrap_used)]

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Empty;
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

async fn tcp_round_trip(proxy: std::net::SocketAddr, message: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(proxy).await.expect("proxy accepts");
    stream.write_all(message).await.expect("write");
    let mut buffer = vec![0; 1024];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
        .await
        .expect("echo answers")
        .expect("read");
    buffer.truncate(read);
    buffer
}

#[tokio::test]
async fn tcp_round_robin_across_backends() {
    let one = util::tcp_echo("one:").await;
    let two = util::tcp_echo("two:").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = {{ policy = \"round_robin\", backends = [\"{one}\", \"{two}\"] }}"
    ))[0];

    let replies = [
        tcp_round_trip(proxy, b"ping").await,
        tcp_round_trip(proxy, b"ping").await,
        tcp_round_trip(proxy, b"ping").await,
    ];
    assert_eq!(replies[0], b"one:ping");
    assert_eq!(replies[1], b"two:ping");
    assert_eq!(replies[2], b"one:ping");
}

#[tokio::test]
async fn tcp_retries_dead_backend_and_ip_hash_sticks() {
    let alive = util::tcp_echo("alive:").await;
    let dead = util::dead_address();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = {{ policy = \"ip_hash\", retries = 1, try_interval = \"1ms\", passive = {{ fail_duration = \"1m\" }}, backends = [\"{dead}\", \"{alive}\"] }}"
    ))[0];

    for _ in 0..5 {
        assert_eq!(tcp_round_trip(proxy, b"x").await, b"alive:x");
    }
}

#[tokio::test]
async fn tcp_first_policy_retries_on_the_next_backend_without_health_checks() {
    let alive = util::tcp_echo("alive:").await;
    let dead = util::dead_address();
    // The last one without `retries`: the default.
    for options in ["retries = 2, try_interval = \"1ms\",", ""] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
             forward = {{ policy = \"first\", {options} backends = [\"{dead}\", \"{alive}\"] }}"
        ))[0];
        for _ in 0..3 {
            assert_eq!(tcp_round_trip(proxy, b"x").await, b"alive:x");
        }
    }
}

#[tokio::test]
async fn tcp_drained_backend_share_goes_to_every_other() {
    let backends = [
        util::tcp_echo("a:").await,
        util::tcp_echo("b:").await,
        util::tcp_echo("c:").await,
    ];
    let [a, b, c] = backends;
    let (proxies, registry) = util::spawn_with_registry(&format!(
        "[upstream.rr]\npolicy = \"round_robin\"\nbackends = [\"{a}\", \"{b}\", \"{c}\"]\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"@rr\""
    ));
    let pool = &registry.get("rr").unwrap().pool;
    assert!(pool.set_state(&a.to_string(), rxh_server::pool::BackendState::Drain));

    let mut replies = Vec::new();
    for _ in 0..6 {
        replies.push(tcp_round_trip(proxies[0], b"x").await);
    }
    let count = |reply: &[u8]| replies.iter().filter(|r| r.as_slice() == reply).count();
    assert_eq!([count(b"a:x"), count(b"b:x"), count(b"c:x")], [0, 3, 3]);
}

#[tokio::test]
async fn tcp_pool_with_huge_weights_starts_and_follows_them() {
    let one = util::tcp_echo("one:").await;
    let two = util::tcp_echo("two:").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = {{ backends = [\
         {{ address = \"{one}\", weight = 4000000000 }}, {{ address = \"{two}\", weight = 3999999999 }}] }}"
    ))[0];

    let mut replies = Vec::new();
    for _ in 0..4 {
        replies.push(tcp_round_trip(proxy, b"x").await);
    }
    assert_eq!(replies, [b"one:x", b"two:x", b"one:x", b"two:x"]);
}

#[tokio::test]
async fn tcp_sends_proxy_protocol_header() {
    let (backend, mut captured) = util::tcp_capture(16).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nproxy_protocol = \"v2\"\nforward = \"{backend}\""
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(b"payload").await.unwrap();
    let header = captured.recv().await.unwrap();
    assert_eq!(&header[..12], b"\r\n\r\n\0\r\nQUIT\n");
    assert_eq!(header[13], 0x11, "TCP over IPv4");
}

#[tokio::test]
async fn udp_sessions_are_balanced_and_sticky() {
    let one = util::udp_echo("one:").await;
    let two = util::udp_echo("two:").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\nudp_idle_timeout = \"2s\"\nforward = {{ policy = \"round_robin\", backends = [\"{one}\", \"{two}\"] }}"
    ))[0];

    let mut tags = Vec::new();
    for _ in 0..2 {
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut seen = Vec::new();
        for round in 0..3 {
            client
                .send_to(format!("m{round}").as_bytes(), proxy)
                .await
                .unwrap();
            let mut buffer = [0; 128];
            let (read, _) =
                tokio::time::timeout(Duration::from_secs(5), client.recv_from(&mut buffer))
                    .await
                    .expect("UDP echo answers")
                    .unwrap();
            let reply = String::from_utf8_lossy(&buffer[..read]).into_owned();
            assert!(reply.ends_with(&format!("m{round}")), "{reply}");
            seen.push(reply.split(':').next().unwrap().to_owned());
        }
        assert!(
            seen.iter().all(|tag| tag == &seen[0]),
            "a client session must stick: {seen:?}"
        );
        tags.push(seen[0].clone());
    }
    assert_ne!(
        tags[0], tags[1],
        "two clients should land on different backends"
    );
}

/// TLS server with a fresh certificate for `name` that writes `name` once
/// the handshake is done. Returns its address and certificate.
async fn tls_backend(name: &'static str) -> (SocketAddr, CertificateDer<'static>) {
    let certificate = rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
    let der = CertificateDer::from(certificate.cert.der().to_vec());
    let key = PrivateKeyDer::try_from(certificate.signing_key.serialize_der()).unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::task::spawn(async move {
                if let Ok(mut stream) = acceptor.accept(stream).await {
                    let _ = stream.write_all(name.as_bytes()).await;
                    let _ = stream.flush().await;
                    let _ = stream.read(&mut [0; 16]).await;
                }
            });
        }
    });
    (address, der)
}

#[tokio::test]
async fn tcp_routes_tls_passthrough_by_sni() {
    let (a, a_cert) = tls_backend("a.test").await;
    let (b, b_cert) = tls_backend("b.test").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nmatch = [\n\
         {{ sni = \"a.test\", forward = \"{a}\" }},\n\
         {{ sni = \"*.b.test\", forward = \"{b}\" }},\n\
         {{ sni = \"b.test\", alpn = \"h2\", forward = \"{b}\" }},\n]"
    ))[0];

    let mut roots = RootCertStore::empty();
    roots.add(a_cert.clone()).unwrap();
    roots.add(b_cert.clone()).unwrap();
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));

    let connect = |name: &'static str| {
        let connector = connector.clone();
        async move {
            let stream = TcpStream::connect(proxy).await.unwrap();
            let name = ServerName::try_from(name).unwrap();
            tokio::time::timeout(Duration::from_secs(5), connector.connect(name, stream))
                .await
                .expect("handshake finishes")
        }
    };

    for (name, certificate) in [("a.test", &a_cert), ("b.test", &b_cert)] {
        let mut stream = connect(name).await.expect("handshake through the proxy");
        let received = &stream.get_ref().1.peer_certificates().unwrap()[0];
        assert_eq!(received, certificate, "{name} reaches its own backend");
        let mut tag = vec![0; name.len()];
        stream.read_exact(&mut tag).await.unwrap();
        assert_eq!(tag, name.as_bytes());
    }

    // No entry matches: the proxy closes the connection.
    assert!(connect("c.test").await.is_err());
}

#[tokio::test]
async fn tcp_routes_http_by_host() {
    let a = util::backend("site a").await;
    let b = util::backend("site b").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nmatch = [\n\
         {{ protocol = \"ssh\", forward = \"{}\" }},\n\
         {{ protocol = \"http\", http_host = \"a.test\", forward = \"{a}\" }},\n\
         {{ forward = \"{b}\" }},\n]",
        util::dead_address()
    ))[0];

    for (host, body) in [
        ("a.test", "site a"),
        ("A.TEST:80", "site a"),
        ("b.test", "site b"),
    ] {
        let request = Request::get("/")
            .header("host", host)
            .body(Empty::<Bytes>::new())
            .unwrap();
        let (_, _, received) = util::send(proxy, request).await;
        assert_eq!(received, body, "Host {host}");
    }
}

#[tokio::test]
async fn tcp_routes_by_remote_ip() {
    let inside = util::tcp_echo("inside:").await;
    let outside = util::tcp_echo("outside:").await;
    // The PROXY header stands in for clients from other networks.
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nproxy_protocol_in = true\n\
         match = [\n\
         {{ remote_ip = [\"203.0.113.0/24\", \"2001:db8::/32\"], forward = \"{inside}\" }},\n\
         {{ forward = \"{outside}\" }},\n]"
    ))[0];
    for (header, reply) in [
        (
            "PROXY TCP4 203.0.113.7 127.0.0.1 40000 80\r\n",
            "inside:ping",
        ),
        ("PROXY TCP6 2001:db8::1 ::1 40000 80\r\n", "inside:ping"),
        (
            "PROXY TCP4 198.51.100.7 127.0.0.1 40000 80\r\n",
            "outside:ping",
        ),
    ] {
        let message = format!("{header}ping");
        let received = tcp_round_trip(proxy, message.as_bytes()).await;
        assert_eq!(received, reply.as_bytes(), "{header:?}");
    }

    // The peer address itself, and no entry for anyone else: closed.
    let proxies = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
         remote_ip = [\"127.0.0.0/8\"]\nforward = \"{inside}\"\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
         remote_ip = [\"10.0.0.0/8\"]\nforward = \"{inside}\""
    ));
    assert_eq!(tcp_round_trip(proxies[0], b"ping").await, b"inside:ping");
    let mut stream = TcpStream::connect(proxies[1]).await.unwrap();
    stream.write_all(b"ping").await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut [0; 16]))
        .await
        .expect("the proxy closes in time");
    assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
}

#[tokio::test]
async fn tcp_routes_by_regexp_postgres_and_subroute() {
    let postgres = util::tcp_echo("postgres:").await;
    let socks = util::tcp_echo("socks:").await;
    let never = util::tcp_echo("never:").await;
    let other = util::tcp_echo("other:").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nmatch_timeout = \"300ms\"\n\
         match = [\n\
         {{ remote_ip = [\"10.0.0.0/8\"], subroute = [{{ forward = \"{never}\" }}] }},\n\
         {{ remote_ip = [\"127.0.0.0/8\"], subroute = [\n\
             {{ protocol = \"postgres\", forward = \"{postgres}\" }},\n\
             {{ regexp = '^\\x05[\\x01-\\xff]', regexp_count = 2, forward = \"{socks}\" }},\n\
         ] }},\n\
         {{ forward = \"{other}\" }},\n]"
    ))[0];

    let ssl_request = b"\x00\x00\x00\x08\x04\xd2\x16\x2f";
    let startup = b"\x00\x00\x00\x13\x00\x03\x00\x00user\0rxh\0\0";
    for (message, prefix) in [
        (&ssl_request[..], &b"postgres:"[..]),
        (startup, b"postgres:"),
        (b"\x05\x01\x00", b"socks:"),
        // Nothing in the subroute matches: the outer list goes on.
        (b"\x05\x00\x00", b"other:"),
        (b"hello", b"other:"),
        // Fewer bytes than `regexp_count`, after `match_timeout`.
        (b"\x05", b"other:"),
    ] {
        let received = tcp_round_trip(proxy, message).await;
        assert_eq!(received, [prefix, message].concat(), "{message:?}");
    }
}

/// Opens a connection to `address` that starts with `preamble`, then sends
/// `GET /` and returns the response status.
async fn get_after(address: SocketAddr, preamble: &[u8]) -> Option<hyper::StatusCode> {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(preamble).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .ok()?;
    tokio::task::spawn(connection);
    let request = Request::get("/")
        .header("host", "x.test")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
        .await
        .expect("answer or close in time");
    response.ok().map(|response| response.status())
}

#[tokio::test]
async fn http_server_takes_client_address_from_proxy_protocol() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nproxy_protocol_in = true\nforward = \"{backend}\""
    ))[0];

    let status = get_after(proxy, b"PROXY TCP4 203.0.113.7 127.0.0.1 40000 80\r\n").await;
    assert_eq!(status, Some(hyper::StatusCode::OK));
    let parts = requests.recv().await.unwrap();
    assert_eq!(parts.headers["x-forwarded-for"], "203.0.113.7");

    // v2 LOCAL keeps the real peer.
    let local = b"\r\n\r\n\0\r\nQUIT\n\x20\x00\x00\x00";
    assert_eq!(get_after(proxy, local).await, Some(hyper::StatusCode::OK));
    let parts = requests.recv().await.unwrap();
    assert_eq!(parts.headers["x-forwarded-for"], "127.0.0.1");

    // Without a header the connection is closed.
    assert_eq!(get_after(proxy, b"").await, None);
}

#[tokio::test]
async fn proxy_protocol_in_rejects_untrusted_peers() {
    let backend = util::backend("ok").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nproxy_protocol_in = true\n\
         trusted_proxies = [\"10.0.0.0/8\"]\nforward = \"{backend}\""
    ))[0];
    let header = b"PROXY TCP4 203.0.113.7 127.0.0.1 40000 80\r\n";
    assert_eq!(get_after(proxy, header).await, None);
}

#[tokio::test]
async fn tcp_forwards_proxy_protocol_source_upstream() {
    let (backend, mut captured) = util::tcp_capture(23).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nproxy_protocol_in = true\n\
         proxy_protocol = \"v1\"\nforward = \"{backend}\""
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    let mut header = b"\r\n\r\n\0\r\nQUIT\n\x21\x11\x00\x0c".to_vec();
    header.extend_from_slice(&[203, 0, 113, 7, 127, 0, 0, 1, 0x9c, 0x40, 0, 80]);
    header.extend_from_slice(b"payload");
    stream.write_all(&header).await.unwrap();
    let received = captured.recv().await.unwrap();
    assert_eq!(received, b"PROXY TCP4 203.0.113.7 ");
}

#[tokio::test]
async fn tcp_forwards_proxy_protocol_destination_upstream() {
    let expected = b"PROXY TCP4 203.0.113.7 10.0.0.1 40000 443\r\n";
    let (backend, mut captured) = util::tcp_capture(expected.len()).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nproxy_protocol_in = true\n\
         proxy_protocol = \"v1\"\nforward = \"{backend}\""
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(b"PROXY TCP4 203.0.113.7 10.0.0.1 40000 443\r\npayload")
        .await
        .unwrap();
    let received = captured.recv().await.unwrap();
    assert_eq!(
        received,
        expected,
        "{:?}",
        String::from_utf8_lossy(&received)
    );
}

#[tokio::test]
async fn tcp_proxy_protocol_keeps_an_ipv6_client_with_an_ipv4_destination() {
    // The announced destination is IPv4 written as IPv4-mapped IPv6.
    let proxy_header_from = |source: [u8; 16]| {
        let mut header = b"\r\n\r\n\0\r\nQUIT\n\x21\x21\x00\x24".to_vec();
        header.extend_from_slice(&source);
        header.extend_from_slice(&std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets());
        header.extend_from_slice(&[0x9c, 0x40, 0, 80]);
        header.extend_from_slice(b"payload");
        header
    };
    let client: std::net::Ipv6Addr = "2001:db8::7".parse().unwrap();

    // Version 2: TCP over IPv6, the destination mapped to IPv6.
    let (backend, mut captured) = util::tcp_capture(16 + 36).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nproxy_protocol_in = true\n\
         proxy_protocol = \"v2\"\nforward = \"{backend}\""
    ))[0];
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(&proxy_header_from(client.octets()))
        .await
        .unwrap();
    let received = captured.recv().await.unwrap();
    assert_eq!(&received[12..16], &[0x21, 0x21, 0, 36]);
    assert_eq!(&received[16..32], &client.octets());
    let listener = std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped();
    assert_eq!(&received[32..48], &listener.octets());
    assert_eq!(&received[48..50], &40000_u16.to_be_bytes());

    // Version 1: TCP6.
    let expected = format!("PROXY TCP6 {client} {listener} 40000 ");
    let (backend, mut captured) = util::tcp_capture(expected.len()).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nproxy_protocol_in = true\n\
         proxy_protocol = \"v1\"\nforward = \"{backend}\""
    ))[0];
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(&proxy_header_from(client.octets()))
        .await
        .unwrap();
    let received = captured.recv().await.unwrap();
    assert_eq!(String::from_utf8(received).unwrap(), expected);
}

#[tokio::test]
async fn tcp_with_tls_termination_routes_by_handshake_sni() {
    let dir = tempfile::tempdir().unwrap();
    let certificate =
        rcgen::generate_simple_self_signed(vec![String::from("a.test"), String::from("b.test")])
            .unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::write(&cert, certificate.cert.pem()).unwrap();
    std::fs::write(&key, certificate.signing_key.serialize_pem()).unwrap();

    let a = util::tcp_echo("a:").await;
    let b = util::tcp_echo("b:").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
         tls = {{ cert = {cert:?}, key = {key:?} }}\nmatch = [\n\
         {{ sni = \"a.test\", forward = \"{a}\" }},\n\
         {{ forward = \"{b}\" }},\n]"
    ))[0];

    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(certificate.cert.der().to_vec()))
        .unwrap();
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));

    for (name, reply) in [("a.test", &b"a:ping"[..]), ("b.test", b"b:ping")] {
        let stream = TcpStream::connect(proxy).await.unwrap();
        let mut stream = connector
            .connect(ServerName::try_from(name).unwrap(), stream)
            .await
            .unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut received = vec![0; reply.len()];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut received))
            .await
            .expect("echo answers")
            .unwrap();
        assert_eq!(received, reply, "{name}");
    }
}

/// Backend that reads each connection to end of file, then sends everything
/// back and closes: it answers only to clients whose half-close gets through.
async fn tcp_echo_after_eof() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut received = Vec::new();
                stream.read_to_end(&mut received).await.unwrap();
                stream.write_all(&received).await.unwrap();
            });
        }
    });
    address
}

/// Megabytes through the relay in both directions, with the half-close of
/// the client reaching the backend. `routing` is the `forward` or `match`
/// line of the server, given the backend.
async fn large_payload_round_trip(routing: impl Fn(SocketAddr) -> String) {
    let routing = routing(tcp_echo_after_eof().await);
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n{routing}"
    ))[0];

    let payload: Vec<u8> = (0..4 * 1024 * 1024).map(|i: u32| (i % 251) as u8).collect();
    let stream = TcpStream::connect(proxy).await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let sent = payload.clone();
    let writing = tokio::spawn(async move {
        writer.write_all(&sent).await.unwrap();
        writer.shutdown().await.unwrap();
    });
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), reader.read_to_end(&mut received))
        .await
        .expect("the backend answers after the half-close")
        .unwrap();
    writing.await.unwrap();
    assert_eq!(received.len(), payload.len());
    assert!(received == payload, "the payload came back altered");
}

#[tokio::test]
async fn tcp_relays_large_payloads_and_half_close() {
    large_payload_round_trip(|backend| format!("forward = \"{backend}\"")).await;
}

#[tokio::test]
async fn tcp_relays_large_payloads_after_sniffing() {
    // A `match` list makes the proxy read ahead; those bytes must reach the
    // backend first, exactly once.
    large_payload_round_trip(|backend| {
        let dead = util::dead_address();
        format!(
            "match = [{{ protocol = \"ssh\", forward = \"{dead}\" }}, {{ forward = \"{backend}\" }}]"
        )
    })
    .await;
}

#[tokio::test]
async fn tcp_upstream_read_timeout_closes_the_connection() {
    // The backend accepts and stays silent.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            open.push(stream);
        }
    });
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
         forward = {{ backends = [\"{backend}\"], read_timeout = \"200ms\" }}"
    ))[0];

    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream.write_all(b"hello").await.unwrap();
    let mut buffer = [0; 16];
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buffer))
        .await
        .expect("the proxy gives up on the silent backend");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
}

#[tokio::test]
async fn udp_pools_refuse_encrypted_backends_added_live() {
    let echo = util::udp_echo("e:").await;
    let (_, registry) = util::spawn_with_registry(&format!(
        "[upstream.dns]\nbackends = [\"{echo}\"]\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\nforward = \"@dns\"\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\nforward = \"{echo}\"\n"
    ));
    for name in ["dns", "server[1]#0"] {
        let pool = &registry.get(name).expect("the pool").pool;
        let backend = rxh_server::config::Backend::new("https://127.0.0.1:1");
        let err = pool.add(backend).expect_err("refused").to_string();
        assert!(err.contains("used by udp servers"), "{name}: {err}");
    }
}
