//! HTTPS and unix socket backends.

#![allow(clippy::unwrap_used)]

mod util;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use rxh_server::config::{Backend, Config};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

async fn answer_with_host(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let host = request
        .headers()
        .get(header::HOST)
        .map_or("", |value| value.to_str().unwrap_or(""))
        .to_owned();
    Ok(Response::new(Full::from(host)))
}

/// HTTPS backend with a fresh certificate for `localhost`, written to `dir/ca.pem`.
/// It answers with the `Host` header it received.
async fn https_backend(dir: &Path) -> SocketAddr {
    let params = rcgen::CertificateParams::new(vec![String::from("localhost")]).unwrap();
    https_backend_with(dir, params).await
}

/// [`https_backend`] with a self-signed certificate made from `params`.
async fn https_backend_with(dir: &Path, params: rcgen::CertificateParams) -> SocketAddr {
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    std::fs::write(dir.join("ca.pem"), certificate.pem()).unwrap();

    let chain = vec![CertificateDer::from(certificate.der().to_vec())];
    let key = PrivateKeyDer::try_from(key.serialize_der()).unwrap();
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::task::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let acceptor = acceptor.clone();
            tokio::task::spawn(async move {
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service_fn(answer_with_host))
                    .await;
            });
        }
    });
    address
}

fn proxy_config(backend: &str, tls: &str) -> String {
    format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {{ backends = [\"{backend}\"], \
         tls = {{ {tls} }} }}"
    )
}

#[tokio::test]
async fn https_backend_trusted_through_ca() {
    let dir = tempfile::tempdir().unwrap();
    let backend = https_backend(dir.path()).await;
    let ca = dir.path().join("ca.pem");
    let proxy = util::spawn(&proxy_config(
        &format!("https://{backend}"),
        &format!(
            "ca = {:?}, server_name = \"localhost\"",
            ca.to_str().unwrap()
        ),
    ))[0];

    let (status, _, body) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::OK);
    // Like Caddy, the backend sees its own address as `Host`.
    assert_eq!(body, backend.to_string());
}

/// `openssl req -x509` makes such certificates: self-signed, and marked as
/// a CA.
#[tokio::test]
async fn a_self_signed_ca_certificate_is_trusted_for_itself_only() {
    let params = || {
        let mut params = rcgen::CertificateParams::new(vec![String::from("localhost")]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
    };
    let mut expired = params();
    expired.not_after = rcgen::date_time_ymd(2001, 1, 1);
    expired.not_before = rcgen::date_time_ymd(2000, 1, 1);
    let [own, other, old] = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let backend = https_backend_with(own.path(), params()).await;
    https_backend_with(other.path(), params()).await;
    let expired = https_backend_with(old.path(), expired).await;

    for (backend, ca, name, expected) in [
        (backend, &own, "localhost", StatusCode::OK),
        (backend, &own, "example.com", StatusCode::BAD_GATEWAY),
        (backend, &other, "localhost", StatusCode::BAD_GATEWAY),
        (expired, &old, "localhost", StatusCode::BAD_GATEWAY),
    ] {
        let ca = ca.path().join("ca.pem");
        let proxy = util::spawn(&proxy_config(
            &format!("https://{backend}"),
            &format!("ca = {ca:?}, server_name = {name:?}"),
        ))[0];
        assert_eq!(util::get(proxy, "/").await.0, expected, "{name}, {ca:?}");
    }
}

#[tokio::test]
async fn https_backend_with_insecure_skip_verify() {
    let dir = tempfile::tempdir().unwrap();
    let backend = https_backend(dir.path()).await;
    let proxy = util::spawn(&proxy_config(
        &format!("https://{backend}"),
        "insecure_skip_verify = true",
    ))[0];

    assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
}

/// First byte of a TLS handshake record. A plain text request starts with a
/// letter.
const TLS_HANDSHAKE: u8 = 0x16;

/// Backend that reports the first byte of every connection and closes it.
async fn first_bytes() -> (SocketAddr, mpsc::UnboundedReceiver<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if let Ok(byte) = stream.read_u8().await {
                let _ = sender.send(byte);
            }
        }
    });
    (address, receiver)
}

async fn next_byte(bytes: &mut mpsc::UnboundedReceiver<u8>) -> u8 {
    tokio::time::timeout(Duration::from_secs(5), bytes.recv())
        .await
        .expect("the backend gets a connection")
        .expect("the backend is running")
}

#[tokio::test]
async fn https_backend_untrusted_is_bad_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let trusted = https_backend(dir.path()).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"https://{trusted}\""
    ))[0];
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);

    // Because of the certificate, not because the backend was sent plain text.
    let (backend, mut bytes) = first_bytes().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"https://{backend}\""
    ))[0];
    assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(next_byte(&mut bytes).await, TLS_HANDSHAKE);
}

#[tokio::test]
async fn https_backend_of_a_named_pool_gets_tls() {
    let (backend, mut bytes) = first_bytes().await;
    let proxy = util::spawn(&format!(
        "[upstream.secure]\nbackends = [\"https://{backend}\"]\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@secure\""
    ))[0];
    util::get(proxy, "/").await;
    assert_eq!(next_byte(&mut bytes).await, TLS_HANDSHAKE);
}

#[tokio::test]
async fn https_backend_of_a_tcp_server_gets_tls() {
    let (backend, mut bytes) = first_bytes().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"https://{backend}\""
    ))[0];
    let mut client = tokio::net::TcpStream::connect(proxy).await.unwrap();
    client.write_all(b"secret").await.unwrap();
    assert_eq!(next_byte(&mut bytes).await, TLS_HANDSHAKE);
}

#[tokio::test]
async fn mirrored_requests_to_https_backends_get_tls() {
    let main = util::backend("main").await;
    let (backend, mut bytes) = first_bytes().await;
    let proxy = util::spawn(&format!(
        "[upstream.copy]\nbackends = [\"https://{backend}\"]\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{main}\"\nmirror = {{ pool = \"copy\" }}"
    ))[0];
    assert_eq!(util::get(proxy, "/").await.2, "main");
    assert_eq!(next_byte(&mut bytes).await, TLS_HANDSHAKE);
}

#[tokio::test]
async fn health_checks_of_https_backends_get_tls() {
    // The check goes to the backend itself, to another port of its host, or
    // to another address: the last two are written without a scheme.
    for (uri, elsewhere) in [
        ("uri = \"/\", ", ""),
        ("", ""),
        ("uri = \"/\", ", "port"),
        ("uri = \"/\", ", "upstream"),
    ] {
        let (checked, mut bytes) = first_bytes().await;
        let (backend, target) = match elsewhere {
            "port" => (
                String::from("127.0.0.1:9"),
                format!("port = {}, ", checked.port()),
            ),
            "upstream" => (
                String::from("127.0.0.1:9"),
                format!("upstream = \"{checked}\", "),
            ),
            _ => (checked.to_string(), String::new()),
        };
        let registry = util::spawn_with_registry(&format!(
            "[upstream.secure]\nbackends = [\"https://{backend}\"]\n\
             health = {{ {uri}{target}interval = \"1h\", timeout = \"1s\" }}\n\
             [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@secure\""
        ))
        .1;
        let _checks = registry.start_background_tasks();
        assert_eq!(
            next_byte(&mut bytes).await,
            TLS_HANDSHAKE,
            "{uri}{elsewhere}"
        );
    }
}

#[tokio::test]
async fn https_backend_added_live_gets_tls() {
    let (backend, mut bytes) = first_bytes().await;
    let (sockets, registry) = util::spawn_with_registry(
        "[upstream.empty]\nbackends = []\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@empty\"",
    );
    let pool = &registry.get("empty").unwrap().pool;
    pool.add(Backend::new(format!("https://{backend}")))
        .unwrap();
    util::get(sockets[0], "/").await;
    assert_eq!(next_byte(&mut bytes).await, TLS_HANDSHAKE);
    // What is saved is what the user wrote.
    assert!(pool.to_group().tls.is_none());

    // The same pool can go back to plain backends.
    assert!(pool.remove(&format!("https://{backend}")));
    pool.add(Backend::new(backend.to_string())).unwrap();
    util::get(sockets[0], "/").await;
    assert_eq!(next_byte(&mut bytes).await, b'G');
}

#[tokio::test]
async fn dns_members_of_an_https_pool_get_tls() {
    let (backend, mut bytes) = first_bytes().await;
    let (sockets, registry) = util::spawn_with_registry(
        "[upstream.srv]\nbackends = [\"https://127.0.0.1:9\"]\n\
         dynamic = { srv = \"_http._tcp.x.test\" }\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@srv\"",
    );
    let pool = &registry.get("srv").unwrap().pool;
    pool.sync_dynamic(vec![Backend::new(backend.to_string())]);
    assert!(pool.remove("https://127.0.0.1:9"));
    util::get(sockets[0], "/").await;
    assert_eq!(next_byte(&mut bytes).await, TLS_HANDSHAKE);
}

#[tokio::test]
async fn https_backend_keeps_user_host_header() {
    let dir = tempfile::tempdir().unwrap();
    let backend = https_backend(dir.path()).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nrequest = {{ headers = {{ set = {{ Host = \"example.test\" }} }} }}\n\
         forward = {{ backends = [\"https://{backend}\"], tls = {{ insecure_skip_verify = true }} }}"
    ))[0];

    assert_eq!(util::get(proxy, "/").await.2, "example.test");
}

#[tokio::test]
async fn https_active_health_check_uses_tls() {
    let dir = tempfile::tempdir().unwrap();
    let backend = https_backend(dir.path()).await;
    let (sockets, registry) = util::spawn_with_registry(&format!(
        "[upstream.secure]\nbackends = [\"https://{backend}\"]\n\
         tls = {{ insecure_skip_verify = true }}\n\
         health = {{ uri = \"/\", interval = \"50ms\", timeout = \"1s\" }}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@secure\""
    ));
    let _checks = registry.start_background_tasks();

    let group = registry.get("secure").unwrap();
    util::eventually(async || {
        group
            .pool
            .upstreams()
            .iter()
            .all(|upstream| upstream.is_healthy())
    })
    .await;
    assert_eq!(util::get(sockets[0], "/").await.0, StatusCode::OK);
}

#[cfg(unix)]
mod unix {
    use tokio::net::UnixListener;

    use super::*;

    #[tokio::test]
    async fn http_backend_on_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.sock");
        let listener = UnixListener::bind(&path).unwrap();
        tokio::task::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                tokio::task::spawn(async move {
                    let service = service_fn(|_| async {
                        Ok::<_, Infallible>(Response::new(Full::<Bytes>::from("over-unix")))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"unix/{}\"",
            path.to_str().unwrap()
        ))[0];

        let (status, _, body) = util::get(proxy, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "over-unix");
    }

    #[tokio::test]
    async fn tcp_echo_backend_on_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("echo.sock");
        let listener = UnixListener::bind(&path).unwrap();
        tokio::task::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::task::spawn(async move {
                    let mut buffer = [0; 64];
                    while let Ok(read @ 1..) = stream.read(&mut buffer).await {
                        if stream.write_all(&buffer[..read]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\nforward = \"unix/{}\"",
            path.to_str().unwrap()
        ))[0];

        let mut stream = tokio::net::TcpStream::connect(proxy).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
    }
}

#[test]
fn validation_errors() {
    let error = |text: &str| Config::from_toml(text).unwrap_err().to_string();
    let server =
        |forward: &str| format!("[[server]]\nlisten = \"127.0.0.1:0\"\nforward = {forward}\n");

    assert!(
        error(&server("{ backends = [\"https://a\", \"b:80\"] }"))
            .contains("schemes can't be mixed")
    );
    assert!(
        error(&server(
            "{ backends = [\"https://a\", \"unix//run/a.sock\"] }"
        ))
        .contains("schemes can't be mixed")
    );
    assert!(error(&server("\"unix/relative\"")).contains("invalid backend address"));
    assert!(error(&server("\"a\"")).contains("invalid backend address"));
    assert!(
        error(&server(
            "{ backends = [\"a:1\"], tls = { client_cert = \"c.pem\" } }"
        ))
        .contains("client_cert and tls.client_key")
    );
    assert!(
        error(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\nforward = \"unix//run/a.sock\"\n"
        )
        .contains("not supported for udp")
    );
    assert!(
        Config::from_toml(&server(
            "{ backends = [\"https://a:8001-8002\", \"https://b\"] }"
        ))
        .is_ok()
    );
}

#[tokio::test]
async fn runtime_add_enforces_the_same_rules() {
    use rxh_server::pool::PoolError;

    let registry = util::spawn_with_registry(
        "[upstream.plain]\nbackends = [\"a:1\"]\n\
         [upstream.secure]\nbackends = [\"https://b\"]\n\
         [upstream.forced]\nbackends = [\"c:1\"]\ntls = { insecure_skip_verify = true }\n\
         [upstream.dgram]\nbackends = [\"d:1\"]\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@plain\"\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@secure\"\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"@forced\"\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"udp\"\nforward = \"@dgram\"\n",
    )
    .1;
    let add =
        |pool: &str, address: &str| registry.get(pool).unwrap().pool.add(Backend::new(address));

    let Err(PoolError::InvalidAddress(message)) = add("plain", "https://x") else {
        panic!("https into a plain pool must fail");
    };
    assert!(message.contains("schemes can't be mixed"), "{message}");
    assert!(add("secure", "x:1").is_err());
    assert!(add("plain", "unix//run/x.sock").is_ok());
    assert!(add("plain", "y:2").is_ok());
    assert!(add("secure", "https://z").is_ok());
    assert!(add("forced", "https://z").is_ok());

    let Err(PoolError::InvalidAddress(message)) = add("dgram", "unix//run/x.sock") else {
        panic!("unix into a udp pool must fail");
    };
    assert!(message.contains("udp"), "{message}");
    assert!(add("dgram", "e:1").is_ok());
}
