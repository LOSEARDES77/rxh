//! `[geoip]` with `country_allow` and `country_deny` on servers and match
//! entries.

#![allow(clippy::unwrap_used)]

mod util;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Empty;
use hyper::{Request, StatusCode};
use rxh_core::config::Config;
use rxh_server::Master;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

/// A database where loopback clients are in Spain, `81.0.0.0/8` too,
/// `82.0.0.0/8` in France and `2a00::/16` in Germany. The directory holds it
/// while the test runs.
fn database() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("countries.mmdb");
    let file = rxh_test_util::country_database(&[
        ("127.0.0.0/8", "ES"),
        ("81.0.0.0/8", "ES"),
        ("82.0.0.0/8", "FR"),
        ("2a00::/16", "DE"),
    ]);
    std::fs::write(&path, file).unwrap();
    (dir, path)
}

/// `GET uri` with `X-Forwarded-For: client`, or none.
async fn status(proxy: SocketAddr, uri: &str, client: Option<&str>) -> StatusCode {
    let mut request = Request::get(uri);
    if let Some(client) = client {
        request = request.header("x-forwarded-for", client);
    }
    util::send(proxy, request.body(Empty::<Bytes>::new()).unwrap())
        .await
        .0
}

#[tokio::test]
async fn http_lists_use_the_country_of_the_client_behind_trusted_proxies() {
    let (_dir, path) = database();
    let backend = util::backend("ok").await;
    let proxy = util::spawn(&format!(
        "[geoip]\ndatabase = {path:?}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\ntrusted_proxies = [\"127.0.0.1\"]\n\
         country_allow = [\"ES\", \"FR\", \"DE\"]\nmatch = [\n\
         {{ uri = \"/es\", country_allow = [\"es\"], forward = \"{backend}\" }},\n\
         {{ uri = \"/not-fr\", country_deny = [\"FR\"], forward = \"{backend}\" }},\n\
         {{ forward = \"{backend}\" }},\n]"
    ))[0];

    assert_eq!(status(proxy, "/", Some("81.1.2.3")).await, StatusCode::OK);
    assert_eq!(status(proxy, "/", Some("82.1.2.3")).await, StatusCode::OK);
    assert_eq!(status(proxy, "/", Some("2a00::1")).await, StatusCode::OK);
    assert_eq!(
        status(proxy, "/", Some("8.8.8.8")).await,
        StatusCode::FORBIDDEN,
        "a country outside country_allow"
    );
    assert_eq!(
        status(proxy, "/", Some("10.0.0.1")).await,
        StatusCode::FORBIDDEN,
        "an address without a country fails country_allow"
    );

    assert_eq!(status(proxy, "/es", Some("81.1.2.3")).await, StatusCode::OK);
    assert_eq!(
        status(proxy, "/es", Some("82.1.2.3")).await,
        StatusCode::FORBIDDEN,
        "the entry list applies on top of the server's"
    );
    assert_eq!(
        status(proxy, "/not-fr", Some("82.1.2.3")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(proxy, "/not-fr", Some("2a00::1")).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn http_lists_ignore_forwarded_for_from_untrusted_peers() {
    let (_dir, path) = database();
    let backend = util::backend("ok").await;
    let proxy = util::spawn(&format!(
        "[geoip]\ndatabase = {path:?}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\ncountry_deny = [\"ES\"]\n\
         forward = \"{backend}\""
    ))[0];

    assert_eq!(
        status(proxy, "/", Some("82.1.2.3")).await,
        StatusCode::FORBIDDEN,
        "the client is the peer, 127.0.0.1, in Spain"
    );
}

/// Sends `message` over TCP and returns what comes back before the
/// connection closes or a short wait ends.
async fn tcp_reply(proxy: SocketAddr, message: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    // The proxy may already have closed a rejected connection.
    let _ = stream.write_all(message).await;
    let mut buffer = vec![0; 64];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
        .await
        .expect("the proxy answers or closes")
        .unwrap_or(0);
    buffer.truncate(read);
    buffer
}

#[tokio::test]
async fn tcp_lists_close_connections_from_rejected_countries() {
    let (_dir, path) = database();
    let echo = util::tcp_echo("echo:").await;
    let geoip = format!("[geoip]\ndatabase = {path:?}\n");
    let allowed = util::spawn(&format!(
        "{geoip}[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
         country_allow = [\"ES\"]\nforward = \"{echo}\""
    ))[0];
    let denied = util::spawn(&format!(
        "{geoip}[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
         country_deny = [\"ES\"]\nforward = \"{echo}\""
    ))[0];

    assert_eq!(tcp_reply(allowed, b"ping").await, b"echo:ping");
    assert_eq!(tcp_reply(denied, b"ping").await, b"");
}

/// Sends `message` over UDP and returns the reply, `None` after 500ms.
async fn udp_reply(proxy: SocketAddr, message: &[u8]) -> Option<Vec<u8>> {
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    client.send_to(message, proxy).await.unwrap();
    let mut buffer = [0; 64];
    let (read, _) = tokio::time::timeout(Duration::from_millis(500), client.recv_from(&mut buffer))
        .await
        .ok()?
        .unwrap();
    Some(buffer[..read].to_vec())
}

#[tokio::test]
async fn udp_lists_drop_datagrams_from_rejected_countries() {
    let (_dir, path) = database();
    let echo = util::udp_echo("echo:").await;
    let geoip = format!("[geoip]\ndatabase = {path:?}\n");
    let allowed = util::spawn(&format!(
        "{geoip}[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\n\
         country_allow = [\"ES\"]\nforward = \"{echo}\""
    ))[0];
    let denied = util::spawn(&format!(
        "{geoip}[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\n\
         country_allow = [\"FR\"]\nforward = \"{echo}\""
    ))[0];

    assert_eq!(
        udp_reply(allowed, b"ping").await.as_deref(),
        Some(&b"echo:ping"[..])
    );
    assert_eq!(udp_reply(denied, b"ping").await, None);
}

#[tokio::test]
async fn a_missing_or_corrupt_database_stops_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let corrupt = dir.path().join("corrupt.mmdb");
    std::fs::write(&corrupt, b"not a database").unwrap();
    for path in [dir.path().join("missing.mmdb"), corrupt] {
        let config = Config::from_toml(&format!(
            "[geoip]\ndatabase = {path:?}\n\
             [[server]]\nlisten = \"127.0.0.1:0\"\ncountry_deny = [\"ES\"]\n\
             forward = \"127.0.0.1:1\""
        ))
        .unwrap();
        let err = Master::from_config(&config).err().expect("the start fails");
        assert!(err.to_string().contains("geoip: cannot read"), "{err}");
    }
}
