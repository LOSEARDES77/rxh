//! Routes from the labels of Docker containers, against a stand-in Docker
//! API: HTTPS with `rxh.http.tls` and its redirect, active health checks
//! with `rxh.health.*`, and the network a container is reached on with
//! `rxh.network`.

mod util;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use rxh_server::Daemon;
use rxh_test_util::{DockerApi, free_address};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// One entry of the container list: `id` on `networks` (name and address,
/// all with the same port), with `rxh.enable=true` and `labels`.
fn container(
    id: &str,
    networks: &[(&str, SocketAddr)],
    labels: &[(&str, &str)],
) -> serde_json::Value {
    let mut all = serde_json::Map::new();
    all.insert("rxh.enable".into(), "true".into());
    for (key, value) in labels {
        all.insert((*key).into(), (*value).into());
    }
    let mut attached = serde_json::Map::new();
    for (name, address) in networks {
        attached.insert(
            (*name).into(),
            serde_json::json!({ "IPAddress": address.ip().to_string() }),
        );
    }
    serde_json::json!({
        "Id": id,
        "Names": [format!("/{id}")],
        "Labels": all,
        "Ports": [{ "PrivatePort": networks[0].1.port(), "Type": "tcp" }],
        "HostConfig": { "NetworkMode": "bridge" },
        "NetworkSettings": { "Networks": attached },
    })
}

/// Writes a self-signed certificate for `name` where `[acme]` looks for it.
fn write_stored(storage: &Path, name: &str) -> CertificateDer<'static> {
    let certificate = rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("cert");
    let dir = storage.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("cert.pem"), certificate.cert.pem()).expect("write cert");
    std::fs::write(dir.join("key.pem"), certificate.signing_key.serialize_pem())
        .expect("write key");
    certificate.cert.der().clone()
}

/// `GET /` over TLS with SNI `name`, trusting only `root`: the body.
async fn https_get(
    address: SocketAddr,
    name: &str,
    root: &CertificateDer<'static>,
) -> Option<Bytes> {
    let mut roots = RootCertStore::empty();
    roots.add(root.clone()).expect("valid root");
    let client = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect(address).await.ok()?;
    let server_name = ServerName::try_from(name.to_owned()).expect("valid name");
    let tls = TlsConnector::from(Arc::new(client))
        .connect(server_name, stream)
        .await
        .ok()?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .ok()?;
    tokio::task::spawn(connection);
    let request = Request::get("/")
        .header("host", name)
        .body(Empty::<Bytes>::new())
        .expect("valid request");
    let response = sender.send_request(request).await.ok()?;
    if response.status() != StatusCode::OK {
        return None;
    }
    Some(response.into_body().collect().await.ok()?.to_bytes())
}

/// `GET /` for `host` over plain HTTP: status, `Location` and body.
async fn get_host(address: SocketAddr, host: &str) -> (StatusCode, Option<String>, Bytes) {
    let request = Request::get("/")
        .header("host", host)
        .body(Empty::new())
        .expect("valid request");
    let (status, headers, body) = util::send(address, request).await;
    let location = headers
        .get("location")
        .map(|value| value.to_str().expect("ASCII").to_owned());
    (status, location, body)
}

#[tokio::test(flavor = "multi_thread")]
async fn labels_set_https_health_checks_and_the_network() {
    let docker = DockerApi::start().await;
    let secure = util::backend("secure").await;
    let live = util::backend("live").await;
    let dead = util::dead_address();
    let backend = util::backend("network").await;
    let (web, tls) = (free_address(), free_address());

    let dir = tempfile::tempdir().expect("temp dir");
    let root = write_stored(
        &dir.path().join("certs/127.0.0.1_1_directory"),
        "secure.test",
    );
    let config = dir.path().join("rxh.toml");
    std::fs::write(
        &config,
        format!(
            "[admin]\nenabled = false\n\
             [acme]\nstorage = \"certs\"\nca = \"https://127.0.0.1:1/directory\"\n\
             http_port = {}\n\
             [docker]\nendpoint = \"{}\"\nlisten = \"{web}\"\ntls_listen = \"{tls}\"\n",
            web.port(),
            docker.endpoint(),
        ),
    )
    .expect("write config");
    let daemon = tokio::task::spawn(Daemon::new(&config).run());

    let health = [
        ("rxh.http.host", "app.test"),
        ("rxh.pool", "app"),
        ("rxh.health.uri", "/"),
        ("rxh.health.interval", "100ms"),
    ];
    // The first network by name does not reach the backend.
    let unreachable = SocketAddr::new([127, 0, 0, 2].into(), backend.port());
    let containers = [
        container(
            "secure",
            &[("bridge", secure)],
            &[("rxh.http.host", "secure.test"), ("rxh.http.tls", "auto")],
        ),
        container("live", &[("bridge", live)], &health),
        container("dead", &[("bridge", dead)], &health),
        container(
            "networked",
            &[("a_front", unreachable), ("b_back", backend)],
            &[("rxh.http.host", "net.test"), ("rxh.network", "b_back")],
        ),
    ];
    let list = serde_json::to_string(&containers).expect("serializes");
    docker.publish(&list, "start", "networked");

    // HTTPS on `tls_listen` with the stored certificate.
    util::eventually(async || {
        https_get(tls, "secure.test", &root).await.as_deref() == Some(b"secure".as_slice())
    })
    .await;

    // Plain HTTP for that host redirects to HTTPS on the `tls_listen` port.
    let (status, location, _) = get_host(web, "secure.test").await;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        location.as_deref(),
        Some(format!("https://secure.test:{}/", tls.port()).as_str())
    );

    // The dead replica fails its health check and gets no requests.
    util::eventually(async || {
        for _ in 0..10 {
            if get_host(web, "app.test").await.2 != "live" {
                return false;
            }
        }
        true
    })
    .await;

    // Reached on the network the label names.
    let (status, _, body) = get_host(web, "net.test").await;
    assert_eq!(
        (status, body.as_ref()),
        (StatusCode::OK, b"network".as_slice())
    );

    assert!(!daemon.is_finished());
    daemon.abort();
}
