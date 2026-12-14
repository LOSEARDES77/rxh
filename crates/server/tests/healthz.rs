//! `GET /healthz` of the admin API: `ok` for anybody while the daemon
//! serves, `503` once it shuts down.

mod util;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http_body_util::Full;
use hyper::{Method, Response, StatusCode, header};
use rxh_test_util::free_address;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use util::admin::{call, call_on, start};

const TOKEN: &str = "0123456789abcdef";

#[tokio::test(flavor = "multi_thread")]
async fn healthz_needs_no_token_and_says_nothing_else() {
    let admin = free_address();
    let directory = tempfile::tempdir().expect("temp dir");
    let config_path = directory.path().join("rxh.toml");
    fs::write(
        &config_path,
        format!("[admin]\nlisten = \"{admin}\"\ntoken = \"{TOKEN}\"\n"),
    )
    .expect("write");
    let _daemon = start(&config_path, admin).await;

    for method in [Method::GET, Method::HEAD] {
        let (status, headers, _) = call(admin, method.clone(), "/healthz", "", &[]).await;
        assert_eq!(status, StatusCode::OK, "{method}");
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
        assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
    }
    let (_, _, body) = util::get(admin, "/healthz").await;
    assert_eq!(&body[..], b"ok");
    // The rest still needs the token.
    let (status, _, _) = call(admin, Method::GET, "/status", "", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, headers, _) = call(admin, Method::POST, "/healthz", "", &[]).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers[header::ALLOW], "GET, HEAD");
}

#[tokio::test(flavor = "multi_thread")]
async fn healthz_answers_over_tls_and_plain_http_on_any_address() {
    let directory = tempfile::tempdir().expect("temp dir");
    let generated = rcgen::generate_simple_self_signed(vec![String::from("localhost")])
        .expect("self-signed certificate");
    let (cert, key) = (
        directory.path().join("admin.pem"),
        directory.path().join("admin.key"),
    );
    fs::write(&cert, generated.cert.pem()).expect("write certificate");
    fs::write(&key, generated.signing_key.serialize_pem()).expect("write key");
    let admin = free_address();
    let port = admin.port();
    let config_path = directory.path().join("rxh.toml");
    fs::write(
        &config_path,
        format!(
            "[admin]\nlisten = \"0.0.0.0:{port}\"\ntls = {{ cert = {cert:?}, key = {key:?} }}\n"
        ),
    )
    .expect("write config");
    let _daemon = start(&config_path, admin).await;

    // Plain HTTP from this machine, as a container health check sends it.
    let (status, _, body) = util::get(admin, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"ok");

    let mut roots = RootCertStore::empty();
    roots
        .add(generated.cert.der().clone())
        .expect("valid certificate");
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect(admin).await.expect("admin accepts");
    let name = ServerName::try_from("localhost").expect("valid name");
    let stream = TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .expect("TLS handshake");
    let (status, _, json) = call_on(stream, "rxh.example", Method::GET, "/healthz", "", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json, Value::Null, "not JSON, nothing about the daemon");
}

#[tokio::test(flavor = "multi_thread")]
async fn healthz_is_503_while_the_daemon_shuts_down() {
    // A backend that holds its answer until told, so the stop has a
    // connection to wait for.
    let release = Arc::new(AtomicBool::new(false));
    let held = Arc::clone(&release);
    let backend = util::backend_with(move |_| {
        let held = Arc::clone(&held);
        async move {
            while !held.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Response::new(Full::from("late"))
        }
    })
    .await;
    let (admin, web) = (free_address(), free_address());
    let directory = tempfile::tempdir().expect("temp dir");
    let config_path = directory.path().join("rxh.toml");
    fs::write(
        &config_path,
        format!(
            "[admin]\nlisten = \"{admin}\"\n\
             [[server]]\nlisten = \"{web}\"\nforward = \"{backend}\"\n"
        ),
    )
    .expect("write");
    let daemon = start(&config_path, admin).await;
    let (status, _, _) = call(admin, Method::GET, "/healthz", "", &[]).await;
    assert_eq!(status, StatusCode::OK);

    let pending = tokio::task::spawn(util::get(web, "/"));
    util::eventually(async || pending_has_started(admin).await).await;
    let (status, _) = util::admin::send(admin, Method::POST, "/stop", "").await;
    assert_eq!(status, StatusCode::OK);
    util::eventually(async || {
        let (status, _, _) = call(admin, Method::GET, "/healthz", "", &[]).await;
        status == StatusCode::SERVICE_UNAVAILABLE
    })
    .await;

    release.store(true, Ordering::Relaxed);
    let (status, _, body) = pending.await.expect("no panic");
    assert_eq!((status, &body[..]), (StatusCode::OK, &b"late"[..]));
    tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .expect("daemon stops")
        .expect("no panic")
        .expect("clean stop");
}

/// Whether the pool of the daemon at `admin` has a request in flight.
async fn pending_has_started(admin: std::net::SocketAddr) -> bool {
    let (_, pools) = util::admin::get(admin, "/reverse_proxy/upstreams").await;
    pools[0]["num_requests"]
        .as_u64()
        .is_some_and(|count| count > 0)
}
