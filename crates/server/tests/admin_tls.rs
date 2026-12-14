//! `[admin] tls`: the admin listener answers HTTPS, and plain HTTP to this
//! machine, on one port; a browser that could not sign in over plain HTTP is
//! sent to HTTPS.

mod util;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hyper::{Method, StatusCode, header};
use rxh_server::Daemon;
use rxh_test_util::free_address;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// Writes a new self-signed certificate for `localhost` and its key to
/// `admin.pem` and `admin.key` of `dir`, and returns the certificate.
fn write_certificate(dir: &Path) -> CertificateDer<'static> {
    let generated = rcgen::generate_simple_self_signed(vec![String::from("localhost")])
        .expect("self-signed certificate");
    fs::write(dir.join("admin.pem"), generated.cert.pem()).expect("write certificate");
    fs::write(dir.join("admin.key"), generated.signing_key.serialize_pem()).expect("write key");
    generated.cert.der().clone()
}

/// Writes a configuration whose admin API listens on a free address with the
/// certificate files of `dir`, which need not exist.
fn write_config(dir: &Path) -> (PathBuf, SocketAddr) {
    let admin = free_address();
    let (cert, key) = (dir.join("admin.pem"), dir.join("admin.key"));
    let path = dir.join("rxh.toml");
    fs::write(
        &path,
        format!("[admin]\nlisten = \"{admin}\"\ntls = {{ cert = {cert:?}, key = {key:?} }}\n"),
    )
    .expect("write config");
    (path, admin)
}

/// A TLS connection to the admin API that trusts only `trusted`.
async fn connect(admin: SocketAddr, trusted: &[&CertificateDer<'static>]) -> TlsStream<TcpStream> {
    let mut roots = RootCertStore::empty();
    for certificate in trusted {
        roots
            .add((*certificate).clone())
            .expect("valid certificate");
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect(admin).await.expect("admin accepts");
    let name = ServerName::try_from("localhost").expect("valid name");
    TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .expect("TLS handshake")
}

/// The certificate the admin API presents.
async fn served(
    admin: SocketAddr,
    trusted: &[&CertificateDer<'static>],
) -> CertificateDer<'static> {
    let stream = connect(admin, trusted).await;
    let (_, connection) = stream.get_ref();
    connection.peer_certificates().expect("certificates")[0].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn status_answers_over_tls() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let certificate = write_certificate(dir.path());
    let (config_path, admin) = write_config(dir.path());
    let _daemon = util::admin::start(&config_path, admin).await;

    let stream = connect(admin, &[&certificate]).await;
    let (status, headers, json) =
        util::admin::call_on(stream, &admin.to_string(), Method::GET, "/status", "", &[]).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["admin"], admin.to_string());
    // Not to an address: browsers ignore it there (RFC 6797 8.1).
    assert!(headers.get(header::STRICT_TRANSPORT_SECURITY).is_none());

    // Every answer over TLS to a host name has it: errors and the dashboard too.
    for (method, uri) in [
        (Method::GET, "/healthz"),
        (Method::GET, "/dashboard"),
        (Method::POST, "/status"),
    ] {
        let stream = connect(admin, &[&certificate]).await;
        let (_, headers, _) =
            util::admin::call_on(stream, "rxh.example", method, uri, "", &[]).await;
        assert_eq!(
            headers[header::STRICT_TRANSPORT_SECURITY],
            "max-age=31536000",
            "{uri}"
        );
    }
    // Not to `localhost`, where it would hold for every port of the machine.
    for host in ["localhost", "localhost:81", "admin.localhost", "[::1]:81"] {
        let stream = connect(admin, &[&certificate]).await;
        let (_, headers, _) =
            util::admin::call_on(stream, host, Method::GET, "/healthz", "", &[]).await;
        assert!(
            headers.get(header::STRICT_TRANSPORT_SECURITY).is_none(),
            "{host}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_setup_code_is_called_wrong() {
    // On every address nobody is an administrator for where it connects
    // from: the code is the way to the first user.
    let dir = tempfile::tempdir().expect("temporary directory");
    let certificate = write_certificate(dir.path());
    let admin = free_address();
    let (cert, key) = (dir.path().join("admin.pem"), dir.path().join("admin.key"));
    let config_path = dir.path().join("rxh.toml");
    let port = admin.port();
    fs::write(
        &config_path,
        format!(
            "[admin]\nlisten = \"0.0.0.0:{port}\"\ntls = {{ cert = {cert:?}, key = {key:?} }}\n"
        ),
    )
    .expect("write config");
    let _daemon = util::admin::start(&config_path, admin).await;

    let setup = async |body: &str| {
        let stream = connect(admin, &[&certificate]).await;
        util::admin::call_on(stream, "localhost", Method::POST, "/auth/setup", body, &[]).await
    };
    let (status, _, json) =
        setup(r#"{"name": "ana", "password": "password-ana", "code": "abcdefghjk"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    assert_eq!(json["error"], "wrong setup code");
    // Without a code the answer says what is needed.
    let (status, _, json) = setup(r#"{"name": "ana", "password": "password-ana"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    assert_eq!(
        json["error"],
        "creating the first user needs an administrator or the setup code"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_http_from_this_machine_still_answers_on_a_tls_listener() {
    let dir = tempfile::tempdir().expect("temporary directory");
    write_certificate(dir.path());
    let (config_path, admin) = write_config(dir.path());
    let _daemon = util::admin::start(&config_path, admin).await;

    let (status, headers, json) = util::admin::call(admin, Method::GET, "/status", "", &[]).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["admin"], admin.to_string());
    // Plain HTTP says nothing about HTTPS: anybody on the way could forge it.
    assert!(headers.get(header::STRICT_TRANSPORT_SECURITY).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_on_plain_http_goes_to_https_where_it_could_not_sign_in() {
    let page = || (header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8");

    // On every address, plain HTTP holds no session, even from this machine.
    let dir = tempfile::tempdir().expect("temporary directory");
    write_certificate(dir.path());
    let admin = free_address();
    let (cert, key) = (dir.path().join("admin.pem"), dir.path().join("admin.key"));
    let config_path = dir.path().join("rxh.toml");
    let port = admin.port();
    fs::write(
        &config_path,
        format!(
            "[admin]\nlisten = \"0.0.0.0:{port}\"\ntls = {{ cert = {cert:?}, key = {key:?} }}\n"
        ),
    )
    .expect("write config");
    let _daemon = util::admin::start(&config_path, admin).await;

    let host = || (header::HOST, "rxh.example:8081");
    for method in [Method::GET, Method::HEAD] {
        let (status, headers, _) =
            util::admin::call(admin, method, "/dashboard?tab=hosts", "", &[page(), host()]).await;
        assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            headers[header::LOCATION],
            "https://rxh.example:8081/dashboard?tab=hosts"
        );
    }
    // A `Host` that is not a host and a port is not echoed: the address the
    // connection came to is.
    let forged = || (header::HOST, "evil.example/phish");
    let (status, headers, _) =
        util::admin::call(admin, Method::GET, "/dashboard", "", &[page(), forged()]).await;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        headers[header::LOCATION],
        format!("https://{admin}/dashboard").as_str()
    );
    // The CLI is still answered over plain HTTP.
    let (status, json) = util::admin::get(admin, "/dashboard").await;
    assert_eq!(status, StatusCode::OK, "{json}");

    // On loopback a session works over plain HTTP: the page is served.
    let dir = tempfile::tempdir().expect("temporary directory");
    write_certificate(dir.path());
    let (config_path, admin) = write_config(dir.path());
    let _daemon = util::admin::start(&config_path, admin).await;
    let (status, headers, _) =
        util::admin::call(admin, Method::GET, "/dashboard", "", &[page()]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::LOCATION).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn certificate_reload_serves_the_new_admin_certificate() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let first = write_certificate(dir.path());
    let (config_path, admin) = write_config(dir.path());
    let _daemon = util::admin::start(&config_path, admin).await;
    assert_eq!(served(admin, &[&first]).await, first);

    let second = write_certificate(dir.path());
    assert_ne!(first, second);
    let both = [&first, &second];
    let (status, json) = util::admin::send(admin, Method::POST, "/certificates/reload", "").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let cert_file = dir.path().join("admin.pem");
    assert_eq!(
        json["reloaded"],
        serde_json::json!([cert_file.to_str().expect("UTF-8 path")])
    );
    assert_eq!(served(admin, &both).await, second);

    // A broken file is refused and the previous certificate stays.
    fs::write(&cert_file, "not a certificate").expect("break the certificate");
    let (status, json) = util::admin::send(admin, Method::POST, "/certificates/reload", "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert!(
        json["error"].as_str().expect("error").contains("admin.pem"),
        "{json}"
    );
    assert_eq!(served(admin, &both).await, second);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_admin_certificate_stops_the_start_with_the_file_name() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let (config_path, admin) = write_config(dir.path());

    let outcome = tokio::time::timeout(Duration::from_secs(10), Daemon::new(&config_path).run())
        .await
        .expect("the daemon must not start without its admin certificate");
    let err = outcome.expect_err("no certificate file").to_string();
    assert!(err.contains("admin.pem"), "{err}");
    assert!(
        TcpStream::connect(admin).await.is_err(),
        "nothing listens after a failed start"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_admin_certificate_is_served_without_a_reload() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let first = write_certificate(dir.path());
    let (config_path, admin) = write_config(dir.path());
    let _daemon = util::admin::start(&config_path, admin).await;
    assert_eq!(served(admin, &[&first]).await, first);

    let second = write_certificate(dir.path());
    let both = [&first, &second];
    // The files are checked every 5 seconds.
    for _ in 0..150 {
        if served(admin, &both).await == second {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the new admin certificate was not served within 15 seconds");
}
