//! Active health checks over HTTP: HTTP/2 backends, redirects, and backends
//! that hang.

#![allow(clippy::unwrap_used)]

mod util;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_server::Registry;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// Authority and path of every request a backend got.
type Seen = Arc<Mutex<Vec<String>>>;

/// Backend that only speaks HTTP/2, over TLS if `tls`.
async fn http2_backend(tls: bool) -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Seen::default();
    let requests = Arc::clone(&seen);
    let acceptor = tls.then(|| {
        let certificate = rcgen::generate_simple_self_signed(vec!["b.test".to_owned()]).unwrap();
        let der = CertificateDer::from(certificate.cert.der().to_vec());
        let key = PrivateKeyDer::try_from(certificate.signing_key.serialize_der()).unwrap();
        let mut config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        TlsAcceptor::from(Arc::new(config))
    });
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (seen, acceptor) = (Arc::clone(&requests), acceptor.clone());
            let service = service_fn(move |request: Request<Incoming>| {
                assert_eq!(request.version(), Version::HTTP_2);
                seen.lock().unwrap().push(request.uri().to_string());
                async { Ok::<_, Infallible>(Response::new(Full::new(Bytes::from("fine")))) }
            });
            tokio::spawn(async move {
                let server = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
                let _ = match acceptor {
                    Some(acceptor) => {
                        let stream = acceptor.accept(stream).await.unwrap();
                        server.serve_connection(TokioIo::new(stream), service).await
                    }
                    None => server.serve_connection(TokioIo::new(stream), service).await,
                };
            });
        }
    });
    (address, seen)
}

/// The pool `api` with its checks running, on `backends` with `options`.
fn checked(backends: &str, options: &str) -> Arc<Registry> {
    let config = util::config(&format!(
        "[upstream.api]\nbackends = [{backends}]\n{options}\n"
    ));
    Arc::new(Registry::build(&config).unwrap())
}

#[tokio::test]
async fn h2c_pools_are_checked_over_http2() {
    let (backend, seen) = http2_backend(false).await;
    let registry = checked(
        &format!("\"{backend}\""),
        "h2c = true\nhealth = { uri = \"/up?a=1\", interval = \"50ms\", timeout = \"5s\", \
         body = \"^fine$\", headers = { Host = \"api.test\" } }",
    );
    let _checks = registry.start_background_tasks();
    // The third check starts once two are over.
    util::eventually(async || seen.lock().unwrap().len() > 2).await;
    assert_eq!(seen.lock().unwrap()[0], "http://api.test/up?a=1");
    assert!(registry.get("api").unwrap().pool.upstreams()[0].is_healthy());
}

#[tokio::test]
async fn checks_on_another_port_of_h2c_pools_use_what_it_speaks() {
    let (h2c, _) = http2_backend(false).await;
    let tls = "h2c = true\ntls = { insecure_skip_verify = true }";

    // An HTTP/1.1 health port next to an HTTP/2 service.
    let (http1, counters) = util::counting_backend(Arc::new(200.into())).await;
    let registry = checked(
        &format!("\"{h2c}\""),
        &format!(
            "h2c = true\nhealth = {{ uri = \"/up\", port = {}, interval = \"50ms\" }}",
            http1.port()
        ),
    );
    let _checks = registry.start_background_tasks();
    util::eventually(async || counters.requests() > 2).await;
    assert!(registry.get("api").unwrap().pool.upstreams()[0].is_healthy());

    // With TLS both ends agree on the version.
    let (secure, seen) = http2_backend(true).await;
    let registry = checked(
        &format!("\"{h2c}\""),
        &format!(
            "{tls}\nhealth = {{ uri = \"/up\", port = {}, interval = \"50ms\" }}",
            secure.port()
        ),
    );
    let _checks = registry.start_background_tasks();
    util::eventually(async || seen.lock().unwrap().len() > 2).await;
    assert!(registry.get("api").unwrap().pool.upstreams()[0].is_healthy());
}

#[tokio::test]
async fn relative_redirects_are_followed() {
    let ready = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&ready);
    let backend = util::backend_with(move |request: Request<Incoming>| {
        let hits = Arc::clone(&hits);
        async move {
            let mut response = Response::new(Full::default());
            match request.uri().path() {
                "/a/health" => {
                    *response.status_mut() = StatusCode::FOUND;
                    let headers = response.headers_mut();
                    headers.insert("location", "ready".parse().unwrap());
                }
                "/a/ready" => {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
                _ => *response.status_mut() = StatusCode::NOT_FOUND,
            }
            response
        }
    })
    .await;
    let registry = checked(
        &format!("\"{backend}\""),
        "health = { uri = \"/a/health\", follow_redirects = true, interval = \"50ms\" }",
    );
    let _checks = registry.start_background_tasks();
    util::eventually(async || ready.load(Ordering::SeqCst) > 2).await;
    assert!(registry.get("api").unwrap().pool.upstreams()[0].is_healthy());
}

#[tokio::test]
async fn a_backend_that_hangs_does_not_delay_the_checks_of_the_others() {
    let hung = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_address = hung.local_addr().unwrap();
    let opened = Arc::new(AtomicUsize::new(0));
    let connections = Arc::clone(&opened);
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = hung.accept().await {
            connections.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    let (good, counters) = util::counting_backend(Arc::new(200.into())).await;
    let registry = checked(
        &format!("\"{good}\", \"{hung_address}\""),
        "health = { uri = \"/up\", interval = \"50ms\", timeout = \"1m\" }",
    );
    let _checks = registry.start_background_tasks();
    util::eventually(async || counters.requests() > 5).await;
    // Its own check is still running: no second one piles up on it.
    assert_eq!(opened.load(Ordering::SeqCst), 1);
}
