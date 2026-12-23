//! `tls = "auto"`: stored certificates, runtime swaps through the resolver
//! and, against a local Pebble CA, the whole ACME flow with HTTP-01,
//! TLS-ALPN-01 and DNS-01 (a wildcard, through RFC 2136).

mod util;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rxh_server::{Daemon, Master};
use rxh_test_util::free_address;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, ServerConfig,
    SignatureScheme,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::prelude::FromDer;

/// Accepts any server certificate; the tests compare it themselves.
#[derive(Debug)]
struct AnyCertificate;

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Handshakes with SNI `name`, trusting only `root` (any certificate if
/// `None`), then sends `GET /`. Returns the presented leaf certificate and
/// the response body.
async fn https_get(
    address: SocketAddr,
    name: &str,
    root: Option<CertificateDer<'static>>,
) -> Result<(CertificateDer<'static>, Bytes), String> {
    let client = match root {
        Some(root) => {
            let mut roots = RootCertStore::empty();
            roots.add(root).expect("valid root");
            ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth()
        }
        None => ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate))
            .with_no_client_auth(),
    };
    let stream = TcpStream::connect(address)
        .await
        .map_err(|err| err.to_string())?;
    let server_name = ServerName::try_from(name.to_owned()).expect("valid name");
    let tls = TlsConnector::from(Arc::new(client))
        .connect(server_name, stream)
        .await
        .map_err(|err| err.to_string())?;
    let presented = tls.get_ref().1.peer_certificates().expect("certificate")[0].clone();

    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .expect("HTTP handshake");
    tokio::task::spawn(connection);
    let request = Request::get("/")
        .header("host", name)
        .body(Empty::<Bytes>::new())
        .expect("valid request");
    let response = sender.send_request(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    Ok((presented, body))
}

fn self_signed(name: &str) -> rcgen::CertifiedKey<rcgen::KeyPair> {
    rcgen::generate_simple_self_signed(vec![name.to_owned()]).expect("certificate")
}

fn write_stored(storage: &Path, name: &str) -> rcgen::CertifiedKey<rcgen::KeyPair> {
    let certificate = self_signed(name);
    let dir = storage.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("cert.pem"), certificate.cert.pem()).expect("write cert");
    std::fs::write(dir.join("key.pem"), certificate.signing_key.serialize_pem())
        .expect("write key");
    certificate
}

#[tokio::test]
async fn certificates_set_at_runtime_are_served_without_restart() {
    let backend = util::backend("auto").await;
    let master = Master::from_config(&util::config(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nhost = \"a.test\"\ntls = \"auto\"\n\
         forward = \"{backend}\"\n"
    )))
    .unwrap();
    let address = master.sockets()[0];
    let resolvers = master.cert_resolvers(0);
    assert_eq!(resolvers.len(), 1, "one resolver per TLS listener");
    tokio::task::spawn(master.run());

    // No certificate yet: the handshake fails instead of using another one.
    assert!(https_get(address, "a.test", None).await.is_err());

    let certificate = self_signed("a.test");
    let key = resolvers[0]
        .certified_key(
            certificate.cert.pem().as_bytes(),
            certificate.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
    resolvers[0].set(&[String::from("a.test")], key).unwrap();

    let root = certificate.cert.der().clone();
    let (presented, body) = https_get(address, "a.test", Some(root.clone()))
        .await
        .unwrap();
    assert_eq!(presented, root);
    assert_eq!(body, "auto");
}

#[tokio::test]
async fn daemon_serves_stored_certificates_and_fails_missing_ones() {
    let backend = util::backend("stored").await;
    let dir = tempfile::tempdir().unwrap();
    // Relative storage: under the directory of the configuration file, one
    // directory per CA.
    let stored = write_stored(&dir.path().join("certs/127.0.0.1_1_directory"), "a.test");
    // A certificate of another CA (say staging) is not served.
    write_stored(&dir.path().join("certs/127.0.0.1_2_directory"), "b.test");
    let address = free_address();
    let http_port = free_address().port();
    let config = dir.path().join("rxh.toml");
    std::fs::write(
        &config,
        format!(
            "[admin]\nenabled = false\n\
             [acme]\nstorage = \"certs\"\nca = \"https://127.0.0.1:1/directory\"\n\
             http_port = {http_port}\n\
             [[server]]\nlisten = \"{address}\"\nhost = [\"a.test\", \"b.test\"]\n\
             tls = \"auto\"\nforward = \"{backend}\"\n"
        ),
    )
    .unwrap();
    let daemon = tokio::task::spawn(Daemon::new(&config).run());

    let root = stored.cert.der().clone();
    let mut served = None;
    for _ in 0..100 {
        if let Ok(result) = https_get(address, "a.test", Some(root.clone())).await {
            served = Some(result);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (presented, body) = served.expect("a.test is served from storage");
    assert_eq!(presented, root);
    assert_eq!(body, "stored");

    // b.test only has a certificate of another CA, and this CA is unreachable.
    assert!(https_get(address, "b.test", None).await.is_err());
    assert!(
        !daemon.is_finished(),
        "an ACME failure does not stop the daemon"
    );
    daemon.abort();
}

#[tokio::test]
async fn dns_01_serves_a_stored_wildcard_and_opens_no_challenge_listener() {
    let backend = util::backend("wildcard").await;
    let dns = rxh_test_util::DnsServer::spawn("127.0.0.1:0", "wild.test").await;
    let dir = tempfile::tempdir().unwrap();
    let ca_dir = dir.path().join("certs/127.0.0.1_1_directory");
    let stored = self_signed("*.wild.test");
    std::fs::create_dir_all(ca_dir.join("wildcard_.wild.test")).unwrap();
    std::fs::write(
        ca_dir.join("wildcard_.wild.test/cert.pem"),
        stored.cert.pem(),
    )
    .unwrap();
    std::fs::write(
        ca_dir.join("wildcard_.wild.test/key.pem"),
        stored.signing_key.serialize_pem(),
    )
    .unwrap();
    let address = free_address();
    let http_port = free_address().port();
    let config = dir.path().join("rxh.toml");
    std::fs::write(
        &config,
        format!(
            "[admin]\nenabled = false\n\
             [acme]\nstorage = \"certs\"\nca = \"https://127.0.0.1:1/directory\"\n\
             http_port = {http_port}\nchallenge = \"dns-01\"\n\
             [acme.dns]\nprovider = \"rfc2136\"\nserver = \"{}\"\npropagation_wait = \"0s\"\n\
             [[server]]\nlisten = \"{address}\"\nhost = [\"*.wild.test\", \"wild.test\"]\n\
             tls = \"auto\"\nhttps_redirect = false\nforward = \"{backend}\"\n",
            dns.address()
        ),
    )
    .unwrap();
    let daemon = tokio::task::spawn(Daemon::new(&config).run());

    // The stored wildcard certificate covers every subdomain.
    let root = stored.cert.der().clone();
    let mut served = None;
    for _ in 0..100 {
        if let Ok(result) = https_get(address, "any.wild.test", Some(root.clone())).await {
            served = Some(result);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (presented, body) = served.expect("any.wild.test is served from storage");
    assert_eq!(presented, root);
    assert_eq!(body, "wildcard");

    // The bare domain is another certificate, which this unreachable CA
    // never issues: nothing was published, and no port was opened for it.
    assert!(https_get(address, "wild.test", None).await.is_err());
    assert!(dns.updates().is_empty());
    assert!(
        std::net::TcpListener::bind(("0.0.0.0", http_port)).is_ok(),
        "DNS-01 opens no HTTP challenge listener"
    );
    assert!(!daemon.is_finished());
    daemon.abort();
}

/// What [`fake_ca`] was asked, and what it answers about renewals.
#[derive(Default)]
struct CaLog {
    /// Payloads of the signed requests, by path.
    signed: Mutex<Vec<(String, Value)>>,
    renewal_checks: AtomicUsize,
    /// Whether the suggested renewal window has started.
    window_started: AtomicBool,
    /// Accepts the orders and issues, instead of refusing them.
    issues: bool,
    /// Names whose validation does not end.
    stuck: Mutex<Vec<String>>,
    /// Certificates issued.
    issued: AtomicUsize,
}

impl CaLog {
    fn payloads(&self, path: &str) -> Vec<Value> {
        let signed = self.signed.lock().expect("lock");
        let of_path = signed.iter().filter(|(asked, _)| asked == path);
        of_path.map(|(_, payload)| payload.clone()).collect()
    }

    fn ordered(&self, name: &str) -> bool {
        let orders = self.payloads("/order");
        orders
            .iter()
            .any(|order| order["identifiers"][0]["value"] == name)
    }

    fn order_count(&self) -> usize {
        self.payloads("/order").len()
    }

    /// The order `id` as ACME describes it: ready as soon as its name is not
    /// stuck, valid once `/finalize` was asked.
    fn order_state(&self, id: usize, url: impl Fn(&str) -> String) -> Value {
        let name = self.payloads("/order")[id]["identifiers"][0]["value"].clone();
        let stuck = self.stuck.lock().expect("lock").iter().any(|s| *s == name);
        let finalized = !self.payloads(&format!("/finalize/{id}")).is_empty();
        let mut order = json!({
            "status": if stuck { "pending" } else if finalized { "valid" } else { "ready" },
            "identifiers": [{ "type": "dns", "value": name }],
            "authorizations": [url(&format!("/authz/{id}"))],
            "finalize": url(&format!("/finalize/{id}")),
        });
        if finalized {
            order["certificate"] = json!(url(&format!("/cert/{id}")));
        }
        order
    }

    /// A certificate for the signing request sent for the order `id`.
    fn certificate(&self, id: usize) -> String {
        let csr = self.payloads(&format!("/finalize/{id}"))[0]["csr"].clone();
        let csr = base64url(csr.as_str().expect("a CSR"));
        let (_, csr) = X509CertificationRequest::from_der(&csr).expect("valid CSR");
        let info = csr.certification_request_info;
        let key = RequestedKey(info.subject_pki.subject_public_key.data.to_vec());
        let name = self.payloads("/order")[id]["identifiers"][0]["value"].clone();
        let name = name.as_str().expect("a name").to_owned();
        let params = rcgen::CertificateParams::new(vec![name]).expect("params");
        let ca = rcgen::KeyPair::generate().expect("key");
        let ca = rcgen::Issuer::new(rcgen::CertificateParams::default(), ca);
        self.issued.fetch_add(1, Ordering::SeqCst);
        params.signed_by(&key, &ca).expect("certificate").pem()
    }
}

/// Public key of a signing request; `instant_acme` generates P-256 ones.
struct RequestedKey(Vec<u8>);

impl rcgen::PublicKeyData for RequestedKey {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

/// An ACME CA that registers any account, answers renewal information and
/// refuses every order, or validates nothing and issues with `log.issues`. Returns its address and the PEM root to trust.
async fn fake_ca(log: Arc<CaLog>) -> (SocketAddr, String) {
    let certificate = self_signed("127.0.0.1");
    let key = PrivateKeyDer::try_from(certificate.signing_key.serialize_der()).expect("key");
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.cert.der().clone()], key)
        .expect("TLS configuration");
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, log) = (acceptor.clone(), Arc::clone(&log));
            tokio::task::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(|request| ca_answer(address, &log, request));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });
    (address, certificate.cert.pem())
}

async fn ca_answer(
    address: SocketAddr,
    log: &CaLog,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let path = request.uri().path().to_owned();
    let body = request.into_body().collect().await?.to_bytes();
    // With this request, whatever others ask at the same time.
    let mut orders = 0;
    if let Ok(jws) = serde_json::from_slice::<Value>(&body) {
        let payload = jws["payload"].as_str().expect("a JWS");
        let payload = serde_json::from_slice(&base64url(payload)).unwrap_or_default();
        let mut signed = log.signed.lock().expect("lock");
        signed.push((path.clone(), payload));
        orders = signed.iter().filter(|(asked, _)| asked == "/order").count();
    }
    let url = |path: &str| format!("https://{address}{path}");
    let id = path.rsplit('/').next().and_then(|id| id.parse().ok());
    let mut location = url("/account/1");
    let mut pem = None;
    let (status, json) = match path.as_str() {
        "/directory" => (
            200,
            json!({
                "newNonce": url("/nonce"),
                "newAccount": url("/account"),
                "newOrder": url("/order"),
                "revokeCert": url("/revoke"),
                "keyChange": url("/key"),
                "renewalInfo": url("/renewal"),
            }),
        ),
        "/account" => (201, json!({ "status": "valid" })),
        "/order" if log.issues => {
            let id = orders - 1;
            location = url(&format!("/order/{id}"));
            (201, log.order_state(id, url))
        }
        "/order" => (
            403,
            json!({
                "type": "urn:ietf:params:acme:error:unauthorized",
                "detail": "no orders today",
                "status": 403,
            }),
        ),
        path if path.starts_with("/renewal/") => {
            log.renewal_checks.fetch_add(1, Ordering::SeqCst);
            let year = if log.window_started.load(Ordering::SeqCst) {
                2020
            } else {
                2090
            };
            let window = json!({
                "start": format!("{year}-01-01T00:00:00Z"),
                "end": format!("{year}-01-02T00:00:00Z"),
            });
            (200, json!({ "suggestedWindow": window }))
        }
        path => match id {
            Some(id) if path.starts_with("/authz/") => {
                let order = log.order_state(id, url);
                let challenge = |kind: &str| {
                    let token = format!("token-{}-{id}", address.port());
                    json!({ "type": kind, "url": url(&format!("/challenge/{id}")),
                            "token": token, "status": "pending" })
                };
                let challenges = ["http-01", "tls-alpn-01", "dns-01"].map(challenge);
                let authorization = json!({ "identifier": order["identifiers"][0],
                                            "status": "pending", "challenges": challenges });
                (200, authorization)
            }
            Some(_) if path.starts_with("/challenge/") => {
                let kind = json!({ "type": "http-01", "url": url(path), "token": "t",
                                   "status": "processing" });
                (200, kind)
            }
            Some(id) if path.starts_with("/order/") || path.starts_with("/finalize/") => {
                location = url(&format!("/order/{id}"));
                (200, log.order_state(id, url))
            }
            Some(id) if path.starts_with("/cert/") => {
                pem = Some(log.certificate(id));
                (200, json!({}))
            }
            _ => (200, json!({})),
        },
    };
    let mut response = Response::builder()
        .status(status)
        .header("replay-nonce", "bm9uY2U")
        .header("location", location);
    if path.starts_with("/renewal/") {
        response = response.header("retry-after", "3600");
    }
    let response = response
        .body(Full::from(pem.unwrap_or_else(|| json.to_string())))
        .expect("valid response");
    Ok(response)
}

fn base64url(text: &str) -> Vec<u8> {
    let acme = rxh_core::config::Acme {
        eab_hmac_key: Some(text.to_owned()),
        ..Default::default()
    };
    acme.eab_hmac_key_bytes().ok().flatten().unwrap_or_default()
}

/// Stores a certificate for `name` that is valid for decades and names its
/// issuer key, which renewal information needs.
fn write_renewable(ca_dir: &Path, name: &str) {
    let mut params = rcgen::CertificateParams::new(vec![name.to_owned()]).expect("params");
    params.use_authority_key_identifier_extension = true;
    let key = rcgen::KeyPair::generate().expect("key");
    let certificate = params.self_signed(&key).expect("certificate");
    let dir = ca_dir.join(name);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("cert.pem"), certificate.pem()).expect("write cert");
    std::fs::write(dir.join("key.pem"), key.serialize_pem()).expect("write key");
}

/// External account binding, renewal information and `GET /acme` against a
/// fake CA.
#[tokio::test(flavor = "multi_thread")]
async fn accounts_are_bound_and_certificates_renewed_when_the_ca_says() {
    let log = Arc::new(CaLog::default());
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("root.pem"), root).unwrap();
    let ca_dir = format!("certs/127.0.0.1_{}_directory", ca.port());
    write_renewable(&dir.path().join(ca_dir), "stored.ari.test");
    let config = dir.path().join("rxh.toml");
    let start = |ari: bool| {
        let (admin, web) = (free_address(), free_address());
        std::fs::write(
            &config,
            format!(
                "[admin]\nlisten = \"{admin}\"\n\
                 [acme]\nstorage = \"certs\"\nca = \"https://{ca}/directory\"\n\
                 ca_root = \"root.pem\"\nchallenge = \"tls-alpn-01\"\nari = {ari}\n\
                 eab_kid = \"kid-1\"\neab_hmac_key = \"c2VjcmV0LWtleQ\"\n\
                 [[server]]\nlisten = \"{web}\"\ntls = \"auto\"\nhttps_redirect = false\n\
                 host = [\"stored.ari.test\", \"missing.ari.test\"]\nforward = \"127.0.0.1:1\"\n"
            ),
        )
        .unwrap();
        (admin, tokio::task::spawn(Daemon::new(&config).run()))
    };

    // The missing certificate registers an account, bound to the external one.
    let (admin, daemon) = start(true);
    let state = async |name: &str| {
        let (_, names) = util::admin::get(admin, "/acme").await;
        let names = names.as_array().cloned().unwrap_or_default();
        names.into_iter().find(|entry| entry["name"] == name)
    };
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;
    util::eventually(async || {
        state("missing.ari.test")
            .await
            .is_some_and(|entry| entry["state"] == "failed")
    })
    .await;
    let binding = &log.payloads("/account")[0]["externalAccountBinding"];
    let protected = base64url(binding["protected"].as_str().expect("bound account"));
    let protected: Value = serde_json::from_slice(&protected).unwrap();
    assert_eq!(protected["kid"], "kid-1");
    assert_eq!(protected["alg"], "HS256");

    // The refused order is explained, the stored certificate is served.
    let missing = state("missing.ari.test").await.unwrap();
    assert_eq!(missing["served"], false);
    let error = missing["error"].as_str().unwrap();
    assert!(error.contains("no orders today"), "{error}");
    assert!(missing["retry_in_seconds"].as_u64().unwrap() > 3500);
    let stored = state("stored.ari.test").await.unwrap();
    assert_eq!(
        (&stored["state"], &stored["served"]),
        (&json!("valid"), &json!(true))
    );

    // The binding key does not leave the daemon.
    let (_, shown) = util::admin::get(admin, "/config").await;
    assert_eq!(shown["acme"]["eab_kid"], "kid-1");
    assert_eq!(shown["acme"]["eab_hmac_key"], "***");
    daemon.abort();

    // With an account, the CA is asked about the stored one: not yet.
    let (_, daemon) = start(true);
    util::eventually(async || log.renewal_checks.load(Ordering::SeqCst) == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !log.ordered("stored.ari.test"),
        "the window is in the future"
    );
    daemon.abort();

    // `ari = false` does not ask, even when the window has started.
    log.window_started.store(true, Ordering::SeqCst);
    let (admin, daemon) = start(false);
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(log.renewal_checks.load(Ordering::SeqCst), 1);
    assert!(!log.ordered("stored.ari.test"));
    daemon.abort();

    let (_, daemon) = start(true);
    util::eventually(async || log.ordered("stored.ari.test")).await;
    assert_eq!(log.payloads("/account").len(), 1, "the account is reused");
    daemon.abort();
}

/// A daemon that orders at a [`fake_ca`], and its files.
struct Site {
    dir: tempfile::TempDir,
    admin: SocketAddr,
    web: SocketAddr,
    config: String,
}

impl Site {
    /// `acme` is added to `[acme]`, TLS-ALPN-01 unless it says otherwise.
    fn new(ca: SocketAddr, root: &str, names: &[&str], acme: &str) -> Self {
        let (admin, web) = (free_address(), free_address());
        let challenge = if acme.contains("challenge") {
            ""
        } else {
            "challenge = \"tls-alpn-01\"\n"
        };
        let config = format!(
            "[admin]\nlisten = \"{admin}\"\n\
             [acme]\nstorage = \"certs\"\nca = \"https://{ca}/directory\"\n\
             ca_root = \"root.pem\"\n{challenge}{acme}\n\
             [[server]]\nlisten = \"{web}\"\ntls = \"auto\"\nhttps_redirect = false\n\
             host = {names:?}\nforward = \"127.0.0.1:1\"\n"
        );
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::write(dir.path().join("root.pem"), root).expect("write root");
        std::fs::write(dir.path().join("rxh.toml"), &config).expect("write config");
        Self {
            dir,
            admin,
            web,
            config,
        }
    }

    fn ca_dir(&self, ca: SocketAddr) -> PathBuf {
        let name = format!("certs/127.0.0.1_{}_directory", ca.port());
        self.dir.path().join(name)
    }

    async fn start(&self) -> tokio::task::JoinHandle<Result<(), rxh_server::Error>> {
        util::admin::start(&self.dir.path().join("rxh.toml"), self.admin).await
    }

    async fn reload(&self) -> StatusCode {
        util::admin::send(self.admin, hyper::Method::POST, "/reload", "")
            .await
            .0
    }

    async fn state(&self, name: &str) -> Value {
        let (_, names) = util::admin::get(self.admin, "/acme").await;
        let names = names.as_array().cloned().unwrap_or_default();
        let found = names.into_iter().find(|entry| entry["name"] == name);
        found.unwrap_or_default()
    }

    /// The certificate handshakes for `name` get.
    async fn served(&self, name: &str) -> Option<Vec<u8>> {
        let client = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate))
            .with_no_client_auth();
        let stream = TcpStream::connect(self.web).await.ok()?;
        let server_name = ServerName::try_from(name.to_owned()).expect("valid name");
        let connector = TlsConnector::from(Arc::new(client));
        let tls = connector.connect(server_name, stream).await.ok()?;
        Some(tls.get_ref().1.peer_certificates()?[0].to_vec())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_ordered_before_a_reload_is_served_after_it() {
    let log = Arc::new(CaLog {
        issues: true,
        stuck: Mutex::new(vec![String::from("renewed.test")]),
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let site = Site::new(ca, &root, &["renewed.test"], "");
    // Expires tomorrow, so it is renewed and served in the meantime.
    let mut params = rcgen::CertificateParams::new(vec![String::from("renewed.test")]).unwrap();
    let tomorrow = std::time::SystemTime::now() + Duration::from_secs(24 * 60 * 60);
    params.not_after = tomorrow.into();
    let key = rcgen::KeyPair::generate().unwrap();
    let old = params.self_signed(&key).unwrap();
    let stored = site.ca_dir(ca).join("renewed.test");
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::write(stored.join("cert.pem"), old.pem()).unwrap();
    std::fs::write(stored.join("key.pem"), key.serialize_pem()).unwrap();

    let daemon = site.start().await;
    util::eventually(async || log.ordered("renewed.test")).await;
    assert_eq!(site.reload().await, StatusCode::OK);
    assert_eq!(site.served("renewed.test").await.unwrap(), **old.der());
    // The new configuration has looked at the certificate by now.
    tokio::time::sleep(Duration::from_millis(500)).await;
    log.stuck.lock().unwrap().clear();

    let new = async || {
        let served = site.served("renewed.test").await;
        served.is_some_and(|served| served != **old.der())
    };
    // It looks again every 10 seconds while the order runs.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !new().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the old certificate is still served"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(log.order_count(), 1);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_orders_of_an_earlier_process_are_waited_for() {
    let log = Arc::new(CaLog::default());
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let names = ["waits.test", "moved.test", "corrupt.test", "over.test"];
    let site = Site::new(ca, &root, &names, "");
    let in_seconds = |seconds: u64| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.unwrap().as_secs() + seconds
    };
    let write = |name: &str, contents: String| {
        let dir = site.ca_dir(ca).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("failed.json"), contents).unwrap();
    };
    let failure = |ca: String, retry_at: u64| {
        json!({ "ca": ca, "count": 2, "retry_at": retry_at, "error": "refused before" }).to_string()
    };
    let this_ca = format!("https://{ca}/directory");
    write("waits.test", failure(this_ca.clone(), in_seconds(3000)));
    write("over.test", failure(this_ca, 1_700_000_000));
    // The directory name of a CA is not unique, its URL is.
    let other_ca = format!("https://{ca}_directory");
    write("moved.test", failure(other_ca, in_seconds(3000)));
    write("corrupt.test", String::from("{\"ca\": 7"));

    let daemon = site.start().await;
    for name in ["moved.test", "corrupt.test", "over.test"] {
        util::eventually(async || site.state(name).await["error"] != "refused before").await;
        util::eventually(async || site.state(name).await["state"] == "failed").await;
        assert!(log.ordered(name), "{name}");
    }
    assert!(!log.ordered("waits.test"));
    let waits = site.state("waits.test").await;
    assert_eq!(waits["state"], "failed");
    assert_eq!(waits["error"], "refused before");
    let left = waits["retry_in_seconds"].as_u64().unwrap();
    assert!((2900..=3000).contains(&left), "{left}");

    // The failures of this process are there for the next one.
    let saved = |name: &str| {
        let json = std::fs::read(site.ca_dir(ca).join(name).join("failed.json")).unwrap();
        serde_json::from_slice::<Value>(&json).unwrap_or_default()
    };
    util::eventually(async || saved("over.test")["count"] == 3).await;
    util::eventually(async || saved("corrupt.test")["count"] == 1).await;
    let corrupt = saved("corrupt.test");
    assert!(corrupt["retry_at"].as_u64().unwrap() > in_seconds(3500));
    assert!(
        corrupt["error"]
            .as_str()
            .unwrap()
            .contains("no orders today")
    );
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_asked_for_is_one_order_that_does_not_wait() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let names = ["asked.test", "fresh.test"];
    let site = Site::new(ca, &root, &names, "");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let failure = json!({
        "ca": format!("https://{ca}/directory"),
        "count": 2,
        "retry_at": now.unwrap().as_secs() + 3000,
        "error": "refused before",
    });
    let stored = site.ca_dir(ca).join("asked.test");
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::write(stored.join("failed.json"), failure.to_string()).unwrap();
    let daemon = site.start().await;
    let renew = async |name: &str| {
        let path = format!("/acme/{name}/renew");
        util::admin::send(site.admin, hyper::Method::POST, &path, "").await
    };
    util::eventually(async || site.state("fresh.test").await["state"] == "valid").await;
    assert!(!log.ordered("asked.test"), "it waits by itself");

    let (status, json) = renew("asked.test").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{json}");
    util::eventually(async || site.state("asked.test").await["state"] == "valid").await;
    assert!(site.served("asked.test").await.is_some());
    assert!(!stored.join("failed.json").exists());
    assert_eq!(log.order_count(), 2);

    // Not due at all: ordered all the same, once at a time.
    let old = site.served("fresh.test").await.unwrap();
    log.stuck.lock().unwrap().push(String::from("fresh.test"));
    assert_eq!(renew("FRESH.test").await.0, StatusCode::ACCEPTED);
    let (status, json) = renew("fresh.test").await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_eq!(site.served("fresh.test").await.unwrap(), old);
    log.stuck.lock().unwrap().clear();
    util::eventually(async || site.state("fresh.test").await["state"] == "valid").await;
    assert_ne!(site.served("fresh.test").await.unwrap(), old);
    assert_eq!(log.order_count(), 3);

    let (status, json) = renew("unknown.test").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{json}");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_that_fails_waits_longer_than_the_failure_before() {
    let log = Arc::new(CaLog::default());
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let site = Site::new(ca, &root, &["again.test"], "");
    let daemon = site.start().await;
    let failed = site.ca_dir(ca).join("again.test/failed.json");
    let count = || {
        let json = std::fs::read(&failed).unwrap_or_default();
        serde_json::from_slice::<Value>(&json).unwrap_or_default()["count"].clone()
    };
    util::eventually(async || count() == 1).await;
    let renewed = util::admin::send(
        site.admin,
        hyper::Method::POST,
        "/acme/again.test/renew",
        "",
    );
    assert_eq!(renewed.await.0, StatusCode::ACCEPTED);
    util::eventually(async || count() == 2).await;
    let state = site.state("again.test").await;
    assert_eq!(state["state"], "failed");
    // Two hours, not the first hour again: one attempt, then the wait.
    assert!(
        state["retry_in_seconds"].as_u64().unwrap() > 7000,
        "{state}"
    );
    assert_eq!(log.order_count(), 2);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_ca_is_tried_again_within_seconds() {
    let ca = util::dead_address();
    let root = self_signed("127.0.0.1").cert.pem();
    let site = Site::new(ca, &root, &["early.test"], "");
    let daemon = site.start().await;
    util::eventually(async || site.state("early.test").await["state"] == "failed").await;
    let early = site.state("early.test").await;
    let left = early["retry_in_seconds"].as_u64().unwrap();
    assert!(left <= 30, "{early}");
    let error = early["error"].as_str().unwrap();
    assert!(error.contains("refused"), "names the cause: {error}");
    let saved = site.ca_dir(ca).join("early.test/failed.json");
    assert!(!saved.exists(), "a restart tries at once");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_ordered_while_the_storage_cannot_be_written() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let site = Site::new(ca, &root, &["unstorable.test"], "");
    // A file where the directory of the CA goes, which stops root too.
    std::fs::create_dir(site.dir.path().join("certs")).unwrap();
    std::fs::write(site.ca_dir(ca), "").unwrap();
    let daemon = site.start().await;
    util::eventually(async || site.state("unstorable.test").await["state"] == "failed").await;
    let state = site.state("unstorable.test").await;
    let error = state["error"].as_str().unwrap();
    assert!(error.contains("Cannot store a certificate"), "{error}");
    assert_eq!(log.order_count(), 0);

    // Fixed: a reload orders at once.
    std::fs::remove_file(site.ca_dir(ca)).unwrap();
    assert_eq!(site.reload().await, StatusCode::OK);
    util::eventually(async || site.served("unstorable.test").await.is_some()).await;
    assert_eq!(log.order_count(), 1);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_that_cannot_be_stored_is_served_and_stored_later() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let site = Site::new(ca, &root, &["unsaved.test"], "");
    // The directory can be written, but not this file.
    let file = site.ca_dir(ca).join("unsaved.test/cert.pem");
    std::fs::create_dir_all(&file).unwrap();
    let daemon = site.start().await;
    util::eventually(async || site.served("unsaved.test").await.is_some()).await;
    let certificate = site.served("unsaved.test").await.unwrap();
    util::eventually(async || site.state("unsaved.test").await["state"] == "failed").await;
    let state = site.state("unsaved.test").await;
    assert_eq!(state["served"], true);
    assert!(state["error"].as_str().unwrap().contains("not stored"));

    // It outlives the configuration that ordered it.
    assert_eq!(site.reload().await, StatusCode::OK);
    assert_eq!(site.served("unsaved.test").await.unwrap(), certificate);

    std::fs::remove_dir(&file).unwrap();
    assert_eq!(site.reload().await, StatusCode::OK);
    util::eventually(async || site.state("unsaved.test").await["state"] == "valid").await;
    let stored = std::fs::read(&file).unwrap();
    let stored = CertificateDer::from_pem_slice(&stored).unwrap();
    assert_eq!(*stored, *certificate);
    assert_eq!(site.served("unsaved.test").await.unwrap(), certificate);
    assert_eq!(log.issued.load(Ordering::SeqCst), 1);
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn stuck_orders_do_not_hold_up_the_others() {
    let stuck = ["s1.test", "s2.test", "s3.test", "s4.test", "s5.test"];
    let log = Arc::new(CaLog {
        issues: true,
        stuck: Mutex::new(stuck.map(String::from).to_vec()),
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let names = [
        "s1.test",
        "s2.test",
        "s3.test",
        "good.test",
        "s4.test",
        "s5.test",
    ];
    let site = Site::new(ca, &root, &names, "");
    let daemon = site.start().await;
    util::eventually(async || site.served("good.test").await.is_some()).await;
    assert_eq!(site.state("s1.test").await["state"], "ordering");

    // Four at a time: the last one waits for one of the others.
    util::eventually(async || log.ordered("s4.test")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(log.order_count(), 5);
    assert!(!log.ordered("s5.test"));
    log.stuck.lock().unwrap().retain(|name| name != "s2.test");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !log.ordered("s5.test") {
        assert!(tokio::time::Instant::now() < deadline, "s5.test is ordered");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    util::eventually(async || site.served("s2.test").await.is_some()).await;
    assert_eq!(log.order_count(), 6, "no name is ordered twice");
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn dns_01_orders_run_one_at_a_time() {
    let log = Arc::new(CaLog {
        issues: true,
        stuck: Mutex::new(vec![String::from("one.dns.test")]),
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let dns = rxh_test_util::DnsServer::spawn("127.0.0.1:0", "dns.test").await;
    let acme = format!(
        "challenge = \"dns-01\"\n[acme.dns]\nprovider = \"rfc2136\"\nserver = \"{}\"\n\
         propagation_wait = \"0s\"\n",
        dns.address()
    );
    let site = Site::new(ca, &root, &["one.dns.test", "two.dns.test"], &acme);
    let daemon = site.start().await;
    util::eventually(async || log.ordered("one.dns.test")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!log.ordered("two.dns.test"));
    log.stuck.lock().unwrap().clear();
    util::eventually(async || site.served("two.dns.test").await.is_some()).await;
    assert!(site.served("one.dns.test").await.is_some());
    assert_eq!(log.order_count(), 2);
    assert!(dns.txt("_acme-challenge.two.dns.test").is_empty());
    daemon.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_reload_keeps_answering_the_pending_challenges() {
    let log = Arc::new(CaLog {
        issues: true,
        stuck: Mutex::new(vec![String::from("pending.test")]),
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let port = free_address().port();
    let acme = format!("challenge = \"http-01\"\nhttp_port = {port}\n");
    let site = Site::new(ca, &root, &["pending.test"], &acme);
    let daemon = site.start().await;
    let answered = async || {
        let Ok(stream) = TcpStream::connect(("127.0.0.1", port)).await else {
            return false;
        };
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .expect("HTTP handshake");
        tokio::task::spawn(connection);
        let token = format!("/.well-known/acme-challenge/token-{}-0", ca.port());
        let request = Request::get(token).header("host", "pending.test");
        let request = request.body(Empty::<Bytes>::new()).expect("valid request");
        let response = sender.send_request(request).await;
        response.is_ok_and(|response| response.status() == StatusCode::OK)
    };
    util::eventually(answered).await;

    // The new configuration wants the port, and another one that is taken.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = taken.local_addr().map(|address| (taken, address)).unwrap();
    let server =
        |listen: String| format!("[[server]]\nlisten = \"{listen}\"\nforward = \"127.0.0.1:1\"\n");
    let config = site.dir.path().join("rxh.toml");
    let wanted = server(format!("127.0.0.1:{port}"));
    let failing = format!("{}{wanted}{}", site.config, server(taken.1.to_string()));
    std::fs::write(&config, failing).unwrap();
    assert_ne!(site.reload().await, StatusCode::OK);
    assert!(answered().await, "the running order is still validated");

    // One that starts still gets the port, and answers there itself.
    std::fs::write(&config, format!("{}{wanted}", site.config)).unwrap();
    assert_eq!(site.reload().await, StatusCode::OK);
    assert!(answered().await);
    daemon.abort();
}

/// Full issuance against [Pebble](https://github.com/letsencrypt/pebble).
///
/// ```sh
/// curl -o /tmp/pebble.minica.pem \
///   https://raw.githubusercontent.com/letsencrypt/pebble/main/test/certs/pebble.minica.pem
/// docker run --rm --network host --add-host acme.rxh.test:127.0.0.1 \
///   -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_WFE_NONCEREJECT=0 ghcr.io/letsencrypt/pebble
/// RXH_PEBBLE_ROOT=/tmp/pebble.minica.pem \
///   cargo test -p rxh-server --test acme -- --ignored
/// ```
///
/// Pebble listens on `https://localhost:14000/dir` and validates HTTP-01 on
/// port 5002, where nothing else listens, so RXH opens its challenge-only
/// listener there. `--add-host` makes `acme.rxh.test` resolve to this host
/// inside the container. Set `RXH_PEBBLE_DIRECTORY` for another directory URL.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Pebble ACME server, see the doc comment"]
async fn pebble_issues_and_installs_a_certificate() {
    pebble_issues("http-01", free_address()).await;
}

/// Same as [`pebble_issues_and_installs_a_certificate`] with TLS-ALPN-01,
/// which Pebble validates on port 5001: the TLS server itself listens there
/// and, with `https_redirect = false`, nothing listens on `http_port`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Pebble ACME server, see the doc comment"]
async fn pebble_issues_a_certificate_with_tls_alpn_01() {
    pebble_issues("tls-alpn-01", "127.0.0.1:5001".parse().unwrap()).await;
}

/// A wildcard certificate with DNS-01 through RFC 2136. Pebble must look the
/// TXT record up at the DNS server this test starts on port 8053, which takes
/// the dynamic updates of RXH:
///
/// ```sh
/// docker run --rm --network host -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_WFE_NONCEREJECT=0 \
///   ghcr.io/letsencrypt/pebble -dnsserver 127.0.0.1:8053
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a Pebble ACME server, see the doc comment"]
async fn pebble_issues_a_wildcard_certificate_with_dns_01() {
    let dns = rxh_test_util::DnsServer::spawn("127.0.0.1:8053", "rxh.test").await;
    pebble_issues("dns-01", free_address()).await;
    let updates = dns.updates();
    assert_eq!(updates.len(), 2, "the record is added, then deleted");
    assert!(dns.txt("_acme-challenge.rxh.test").is_empty());
}

async fn pebble_issues(challenge: &str, address: SocketAddr) {
    let root = std::env::var("RXH_PEBBLE_ROOT").expect("RXH_PEBBLE_ROOT: pebble.minica.pem path");
    let directory = std::env::var("RXH_PEBBLE_DIRECTORY")
        .unwrap_or_else(|_| String::from("https://localhost:14000/dir"));
    let backend = util::backend("pebble").await;
    let (host, stored, dns) = match challenge {
        "dns-01" => (
            "*.rxh.test",
            "wildcard_.rxh.test",
            "[acme.dns]\nprovider = \"rfc2136\"\nserver = \"127.0.0.1:8053\"\n\
             propagation_wait = \"0s\"\n",
        ),
        _ => ("acme.rxh.test", "acme.rxh.test", ""),
    };
    // The redirect of `tls = "auto"` would listen on `http_port` too: HTTP-01
    // is answered there, the others must work with nothing on that port.
    let redirect = if challenge != "http-01" {
        "https_redirect = false\n"
    } else {
        ""
    };
    let dir = tempfile::tempdir().expect("temporary directory");
    let config = dir.path().join("rxh.toml");
    std::fs::write(
        &config,
        format!(
            "[admin]\nenabled = false\n\
             [acme]\nca = {directory:?}\nca_root = {root:?}\nhttp_port = 5002\n\
             email = \"test@rxh.test\"\nchallenge = {challenge:?}\n{dns}\
             [[server]]\nlisten = \"{address}\"\nhost = \"{host}\"\n\
             tls = \"auto\"\n{redirect}forward = \"{backend}\"\n"
        ),
    )
    .expect("write the configuration");
    let daemon = tokio::task::spawn(Daemon::new(&config).run());

    let storage = dir.path().join("rxh-data/certificates");
    let ca_dir = directory.trim_start_matches("https://").replace(
        |c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'),
        "_",
    );
    let cert = storage.join(&ca_dir).join(stored).join("cert.pem");
    for _ in 0..600 {
        if cert.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        cert.exists(),
        "no certificate after 60 seconds, see the daemon log"
    );
    assert!(storage.join(&ca_dir).join(stored).join("key.pem").exists());
    let accounts = std::fs::read_dir(storage.join("accounts"))
        .expect("accounts directory")
        .count();
    assert_eq!(accounts, 1, "the account is stored");

    // The new certificate is served without a restart.
    let pem = std::fs::read(&cert).expect("read the certificate");
    let leaf = CertificateDer::pem_slice_iter(&pem)
        .next()
        .expect("a certificate")
        .expect("valid PEM");
    let mut served = None;
    for _ in 0..50 {
        if let Ok(result) = https_get(address, &host.replace('*', "any"), None).await {
            served = Some(result);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (presented, body) = served.expect("handshake with the issued certificate");
    assert_eq!(presented, leaf);
    assert_eq!(body, "pebble");
    if challenge != "http-01" {
        // Checked while the daemon still runs, after the whole issuance.
        assert!(
            std::net::TcpListener::bind("0.0.0.0:5002").is_ok(),
            "only HTTP-01 opens an HTTP challenge listener"
        );
    }
    daemon.abort();
}

/// Stops `daemon` through the admin API and waits until it has ended.
async fn stop(site: &Site, daemon: tokio::task::JoinHandle<Result<(), rxh_server::Error>>) {
    util::admin::send(site.admin, hyper::Method::POST, "/stop", "").await;
    let ended = tokio::time::timeout(Duration::from_secs(20), daemon).await;
    let outcome = ended.expect("the daemon stops").expect("no panic");
    outcome.expect("a clean stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dns_01_record_is_deleted_before_the_daemon_ends_and_outlives_a_reload() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let dns = rxh_test_util::DnsServer::spawn("127.0.0.1:0", "stop.test").await;
    let acme = format!(
        "challenge = \"dns-01\"\n[acme.dns]\nprovider = \"rfc2136\"\nserver = \"{}\"\n\
         propagation_wait = \"5m\"\n",
        dns.address()
    );
    let site = Site::new(ca, &root, &["a.stop.test", "b.stop.test"], &acme);
    let daemon = site.start().await;
    let record = "_acme-challenge.a.stop.test";
    util::eventually(async || !dns.txt(record).is_empty()).await;

    // The order goes on after a reload, so its record stays.
    assert_eq!(site.reload().await, StatusCode::OK);
    assert_eq!(dns.txt(record).len(), 1);

    stop(&site, daemon).await;
    assert!(dns.txt(record).is_empty(), "deleted before the end");
    assert_eq!(log.order_count(), 1, "the next name is not ordered");
    // It did not fail: the next process orders again at once.
    let failure = site.ca_dir(ca).join("a.stop.test/failed.json");
    assert!(!failure.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dns_01_record_of_a_renewal_asked_for_is_deleted_on_stop_too() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(log).await;
    let dns = rxh_test_util::DnsServer::spawn("127.0.0.1:0", "stop.test").await;
    let acme = format!(
        "challenge = \"dns-01\"\n[acme.dns]\nprovider = \"rfc2136\"\nserver = \"{}\"\n\
         propagation_wait = \"5m\"\n",
        dns.address()
    );
    let site = Site::new(ca, &root, &["c.stop.test"], &acme);
    // A failure to wait for, so that only the renewal orders.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let failure = json!({
        "ca": format!("https://{ca}/directory"),
        "count": 1,
        "retry_at": now.unwrap().as_secs() + 3000,
        "error": "refused before",
    });
    let stored = site.ca_dir(ca).join("c.stop.test");
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::write(stored.join("failed.json"), failure.to_string()).unwrap();
    let daemon = site.start().await;

    let path = "/acme/c.stop.test/renew";
    let (status, json) = util::admin::send(site.admin, hyper::Method::POST, path, "").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{json}");
    let record = "_acme-challenge.c.stop.test";
    util::eventually(async || !dns.txt(record).is_empty()).await;
    stop(&site, daemon).await;
    assert!(dns.txt(record).is_empty(), "deleted before the end");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dns_01_record_being_created_when_the_daemon_stops_is_deleted() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    // A Cloudflare API that takes a second to create a record.
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&calls);
    let api = util::backend_with(move |request| {
        let call = format!("{} {}", request.method(), request.uri().path());
        let seen = Arc::clone(&seen);
        async move {
            seen.lock().unwrap().push(call.clone());
            if call.starts_with("POST") {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let answer = "{\"success\":true,\"result\":{\"id\":\"r1\"}}";
            hyper::Response::new(http_body_util::Full::new(bytes::Bytes::from(answer)))
        }
    })
    .await;
    let acme = format!(
        "challenge = \"dns-01\"\n[acme.dns]\nprovider = \"cloudflare\"\napi_token = \"t\"\n\
         zone_id = \"z1\"\napi_url = \"http://{api}\"\n"
    );
    let site = Site::new(ca, &root, &["slow.test"], &acme);
    let daemon = site.start().await;
    util::eventually(async || !calls.lock().unwrap().is_empty()).await;

    stop(&site, daemon).await;
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "POST /zones/z1/dns_records",
            "DELETE /zones/z1/dns_records/r1"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dns_provider_that_hangs_does_not_hold_the_stop_past_grace_period() {
    let log = Arc::new(CaLog {
        issues: true,
        ..CaLog::default()
    });
    let (ca, root) = fake_ca(Arc::clone(&log)).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let api = util::backend_with(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        std::future::pending()
    })
    .await;
    let acme = format!(
        "challenge = \"dns-01\"\n[acme.dns]\nprovider = \"cloudflare\"\napi_token = \"t\"\n\
         zone_id = \"z1\"\napi_url = \"http://{api}\"\n"
    );
    let site = Site::new(ca, &root, &["hangs.test"], &acme);
    let config = format!("grace_period = \"1s\"\n{}", site.config);
    std::fs::write(site.dir.path().join("rxh.toml"), config).unwrap();
    let daemon = site.start().await;
    util::eventually(async || calls.load(Ordering::SeqCst) == 1).await;
    // The requests of the provider have a limit of a minute.
    stop(&site, daemon).await;
}
