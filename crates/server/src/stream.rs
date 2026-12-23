//! Connections to backends: TCP, unix socket, or either wrapped in TLS, all
//! behind one [`UpstreamStream`] type produced by [`Dialer::dial`].

use std::fs;
use std::io;
#[cfg(unix)]
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use rxh_core::address::BackendAddress;
use rxh_core::config::{UpstreamGroup, UpstreamTls};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::client::{WebPkiServerVerifier, verify_server_name};
use tokio_rustls::rustls::crypto::{self, CryptoProvider};
use tokio_rustls::rustls::pki_types::pem::{self, PemObject};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore,
    SignatureScheme,
};

use crate::admin_guard::{self, AdminGuard};
use crate::timeout::Timed;

/// Has the kernel probe `stream` after a minute of silence, so that a peer
/// that vanished without closing (power loss, a NAT entry that expired) does
/// not hold the connection forever: it fails after about three minutes.
pub(crate) fn keep_alive(stream: &TcpStream) {
    let probes = TcpKeepalive::new().with_time(Duration::from_secs(60));
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_vendor = "apple",
        windows
    ))]
    let probes = probes.with_interval(Duration::from_secs(15));
    // The connection works without them.
    let _ = SockRef::from(stream).set_tcp_keepalive(&probes);
}

/// Transport under TLS, or used as is.
#[derive(Debug)]
pub(crate) enum Raw {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

/// An open connection to a backend.
#[derive(Debug)]
pub(crate) enum UpstreamStream {
    /// Plain TCP.
    Tcp(TcpStream),

    /// Plain unix domain socket.
    #[cfg(unix)]
    Unix(UnixStream),

    /// TLS over TCP or a unix socket.
    Tls(Box<TlsStream<Raw>>),
}

impl UpstreamStream {
    /// The TCP socket under this connection, unless it is a unix one.
    pub(crate) fn transport(&self) -> Option<&TcpStream> {
        match self {
            Self::Tcp(stream) => Some(stream),
            #[cfg(unix)]
            Self::Unix(_) => None,
            Self::Tls(stream) => match stream.get_ref().0 {
                Raw::Tcp(stream) => Some(stream),
                #[cfg(unix)]
                Raw::Unix(_) => None,
            },
        }
    }

    /// Whether both ends agreed on HTTP/2 in the TLS handshake.
    pub(crate) fn negotiated_http2(&self) -> bool {
        matches!(self, Self::Tls(stream) if stream.get_ref().1.alpn_protocol() == Some(b"h2"))
    }
}

macro_rules! delegate {
    ($self:ident, $stream:ident => $call:expr) => {
        match $self.get_mut() {
            Self::Tcp($stream) => $call,
            #[cfg(unix)]
            Self::Unix($stream) => $call,
        }
    };
}

impl AsyncRead for Raw {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        delegate!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl AsyncWrite for Raw {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        delegate!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

macro_rules! delegate_stream {
    ($self:ident, $stream:ident => $call:expr) => {
        match $self.get_mut() {
            Self::Tcp($stream) => $call,
            #[cfg(unix)]
            Self::Unix($stream) => $call,
            Self::Tls($stream) => $call,
        }
    };
}

impl AsyncRead for UpstreamStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        delegate_stream!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl AsyncWrite for UpstreamStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        delegate_stream!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate_stream!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate_stream!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

#[derive(Debug)]
struct Tls {
    config: Arc<ClientConfig>,
    server_name: Option<String>,
}

impl Tls {
    fn new(settings: &UpstreamTls, h2: bool) -> io::Result<Self> {
        Ok(Self {
            config: Arc::new(client_config(settings, h2)?),
            server_name: settings.server_name.clone(),
        })
    }
}

/// Opens connections to the backends of one pool.
#[derive(Debug)]
pub(crate) struct Dialer {
    timeout: Duration,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    /// TLS of every connection, from the `tls` table.
    tls: Option<Tls>,
    /// TLS of the `https://` addresses of a group without a `tls` table.
    /// Built when the first one is dialed: a pool can get it at any time.
    https: OnceLock<Tls>,
    h2c: bool,
    guard: AdminGuard,
}

impl Dialer {
    /// Dialer for `group`, loading its TLS files. It refuses the connections
    /// that lead to the admin API `guard` stands for.
    pub(crate) fn new(group: &UpstreamGroup, guard: AdminGuard) -> io::Result<Self> {
        let tls = group
            .tls
            .as_ref()
            .map(|settings| Tls::new(settings, group.h2c))
            .transpose()?;
        Ok(Self {
            timeout: group.dial_timeout,
            read_timeout: group.read_timeout,
            write_timeout: group.write_timeout,
            tls,
            https: OnceLock::new(),
            h2c: group.h2c,
            guard,
        })
    }

    /// What this dialer keeps away from, for the other dialers of its pool.
    pub(crate) fn guard(&self) -> &AdminGuard {
        &self.guard
    }

    /// True when connections to `address` are wrapped in TLS: always with a
    /// `tls` table, else when it is an `https://` address.
    pub(crate) fn is_tls(&self, address: &str) -> bool {
        self.tls.is_some() || address.starts_with("https://")
    }

    /// Connects to `target`, where the health of the backend at `address` is
    /// checked, like [`Dialer::dial`]. The connection uses TLS when those to
    /// the backend do, also if `target` has no scheme.
    pub(crate) async fn dial_check(
        &self,
        target: &str,
        address: &str,
    ) -> io::Result<Timed<UpstreamStream>> {
        let tls = self.is_tls(target) || self.is_tls(address);
        self.dial_within_timeout(target, &[], tls).await
    }

    /// Connects to `address` (any backend address form) within `dial_timeout`,
    /// including the TLS handshake when it uses TLS. The stream fails
    /// reads and writes that make no progress for `read_timeout` and
    /// `write_timeout`.
    pub(crate) async fn dial(&self, address: &str) -> io::Result<Timed<UpstreamStream>> {
        self.dial_with_preface(address, &[]).await
    }

    /// Same as [`Dialer::dial`], sending `preface` (a PROXY protocol header)
    /// as the first bytes of the connection, before the TLS handshake.
    pub(crate) async fn dial_with_preface(
        &self,
        address: &str,
        preface: &[u8],
    ) -> io::Result<Timed<UpstreamStream>> {
        self.dial_within_timeout(address, preface, self.is_tls(address))
            .await
    }

    async fn dial_within_timeout(
        &self,
        address: &str,
        preface: &[u8],
        tls: bool,
    ) -> io::Result<Timed<UpstreamStream>> {
        let stream = tokio::time::timeout(self.timeout, self.connect(address, preface, tls))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dial timeout"))??;
        Ok(Timed::new(stream, self.read_timeout, self.write_timeout))
    }

    async fn connect(
        &self,
        address: &str,
        preface: &[u8],
        tls: bool,
    ) -> io::Result<UpstreamStream> {
        let parsed = BackendAddress::parse(address)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;

        let (mut raw, host) = match parsed {
            BackendAddress::Tcp { host, port, .. } => {
                let stream = self
                    .connect_tcp(host.trim_matches(['[', ']']), port)
                    .await?;
                stream.set_nodelay(true)?;
                keep_alive(&stream);
                (Raw::Tcp(stream), host)
            }
            #[cfg(unix)]
            BackendAddress::Unix(path) => {
                if self.guard.is_socket(Path::new(path)) {
                    return Err(admin_guard::refused());
                }
                (Raw::Unix(UnixStream::connect(path).await?), "localhost")
            }
            #[cfg(not(unix))]
            BackendAddress::Unix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unix sockets are not supported on this platform",
                ));
            }
        };

        if !preface.is_empty() {
            raw.write_all(preface).await?;
        }

        if !tls {
            return Ok(match raw {
                Raw::Tcp(stream) => UpstreamStream::Tcp(stream),
                #[cfg(unix)]
                Raw::Unix(stream) => UpstreamStream::Unix(stream),
            });
        }
        let tls = self.tls.as_ref().unwrap_or_else(|| {
            self.https.get_or_init(|| {
                Tls::new(&UpstreamTls::default(), self.h2c)
                    .expect("default TLS settings read no files")
            })
        });

        let name = tls
            .server_name
            .as_deref()
            .unwrap_or(host.trim_matches(['[', ']']));
        let name = ServerName::try_from(name.to_owned())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let stream = TlsConnector::from(Arc::clone(&tls.config))
            .connect(name, raw)
            .await?;
        Ok(UpstreamStream::Tls(Box::new(stream)))
    }

    /// Connects to the first address of `host` that accepts, like
    /// [`TcpStream::connect`], skipping those that are the guarded admin
    /// API. Nothing is sent on a connection before it is known not to be.
    async fn connect_tcp(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        // Any other port, so nearly every connection, costs this comparison.
        let Some(admin) = self.guard.tcp_on(port) else {
            return TcpStream::connect((host, port)).await;
        };
        let mut last = None;
        for address in tokio::net::lookup_host((host, port)).await? {
            if admin_guard::targets_admin(address, None, admin) {
                last = Some(admin_guard::refused());
                continue;
            }
            match TcpStream::connect(address).await {
                // Only a listener on every address is reached through an
                // address not refused above.
                Ok(stream) if !admin.ip().is_unspecified() => return Ok(stream),
                // Whether an address belongs to this machine shows in the
                // source the kernel picked.
                Ok(stream) => match stream.local_addr() {
                    Ok(local) if !admin_guard::targets_admin(address, Some(local.ip()), admin) => {
                        return Ok(stream);
                    }
                    Ok(_) | Err(_) => last = Some(admin_guard::refused()),
                },
                Err(err) => last = Some(err),
            }
        }
        Err(last.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not resolve to any address",
            )
        }))
    }
}

fn client_config(settings: &UpstreamTls, h2: bool) -> io::Result<ClientConfig> {
    let builder = ClientConfig::builder();
    let provider = Arc::clone(builder.crypto_provider());

    // The key, not the certificate, is the file to look at.
    let key_error = |key: &str, err: pem::Error| match err {
        pem::Error::NoItemsFound => io::Error::other(format!("{key}: no private key found")),
        err => io::Error::other(format!("{key}: {err}")),
    };

    let builder = if settings.insecure_skip_verify {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SkipVerify(provider)))
    } else {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let own = match &settings.ca {
            Some(path) => read_certs(path)?,
            None => Vec::new(),
        };
        for cert in &own {
            roots.add(cert.clone()).map_err(io::Error::other)?;
        }
        if own.is_empty() {
            builder.with_root_certificates(roots)
        } else {
            let chains = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .map_err(io::Error::other)?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(OwnRoots { chains, own }))
        }
    };

    let mut config = match (&settings.client_cert, &settings.client_key) {
        (Some(cert), Some(key)) => {
            let pem =
                fs::read(key).map_err(|err| io::Error::new(err.kind(), format!("{key}: {err}")))?;
            let key = PrivateKeyDer::from_pem_slice(&pem).map_err(|err| key_error(key, err))?;
            builder
                .with_client_auth_cert(read_certs(cert)?, key)
                .map_err(io::Error::other)?
        }
        _ => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![if h2 { &b"h2"[..] } else { &b"http/1.1"[..] }.to_vec()];
    Ok(config)
}

pub(crate) fn read_certs(path: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let pem = fs::read(path).map_err(|err| io::Error::new(err.kind(), format!("{path}: {err}")))?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    if certs.is_empty() {
        return Err(io::Error::other(format!("{path}: no certificate found")));
    }
    Ok(certs)
}

/// Verifies chains up to a root, and also takes a certificate of `tls.ca`
/// from the backend itself.
///
/// `openssl req -x509` marks the self-signed certificates it makes as a CA,
/// and webpki refuses those for a server (`CaUsedAsEndEntity`), even when
/// they are the trusted one.
#[derive(Debug)]
struct OwnRoots {
    chains: Arc<WebPkiServerVerifier>,

    /// The certificates of `tls.ca`.
    own: Vec<CertificateDer<'static>>,
}

impl ServerCertVerifier for OwnRoots {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let verified = self.chains.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );
        match verified {
            // `Other` is what has no variant, this error among them. An
            // expired certificate has one: the dates are checked first.
            Err(TlsError::InvalidCertificate(CertificateError::Other(_)))
                if self.own.iter().any(|own| own == end_entity) =>
            {
                verify_server_name(&ParsedCertificate::try_from(end_entity)?, server_name)?;
                Ok(ServerCertVerified::assertion())
            }
            verified => verified,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.chains.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.chains.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.chains.supported_verify_schemes()
    }
}

/// Accepts every certificate (`insecure_skip_verify`).
#[derive(Debug)]
struct SkipVerify(Arc<CryptoProvider>);

impl ServerCertVerifier for SkipVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr, UdpSocket};

    use rxh_core::config::{Admin, AdminListen};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn a_wrong_client_key_is_the_file_named() {
        let directory = tempfile::tempdir().unwrap();
        let certificate = rcgen::generate_simple_self_signed(vec!["a.test".to_owned()]).unwrap();
        let path = directory.path().join("cert.pem");
        fs::write(&path, certificate.cert.pem()).unwrap();
        let bad = directory.path().join("key.pem");
        let settings = UpstreamTls {
            client_cert: Some(path.to_str().unwrap().to_owned()),
            client_key: Some(bad.to_str().unwrap().to_owned()),
            ..UpstreamTls::default()
        };
        for content in [
            "",
            "-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----\n",
        ] {
            fs::write(&bad, content).unwrap();
            let err = client_config(&settings, false).unwrap_err().to_string();
            assert!(err.starts_with(bad.to_str().unwrap()), "{err}");
        }
    }

    /// An address of this machine other than loopback, if it has one: the
    /// source it would use for a public address. Sends nothing.
    fn own_address() -> Option<IpAddr> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?;
        let address = socket.local_addr().ok()?.ip();
        (!address.is_loopback() && !address.is_unspecified()).then_some(address)
    }

    fn dialer(admin: SocketAddr) -> Dialer {
        let guard = AdminGuard::new(&Admin {
            listen: AdminListen::Tcp(admin),
            ..Admin::default()
        });
        Dialer::new(&UpstreamGroup::default(), guard).unwrap()
    }

    #[tokio::test]
    async fn an_address_of_this_machine_is_refused_for_an_admin_on_every_address() {
        let Some(own) = own_address() else {
            eprintln!("skipped: this machine has no address other than loopback");
            return;
        };
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let target = SocketAddr::new(own, port).to_string();

        let everywhere = dialer(SocketAddr::from(([0, 0, 0, 0], port)));
        let error = everywhere.dial(&target).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);

        // An admin API on loopback alone is not behind that address.
        let loopback = dialer(SocketAddr::from(([127, 0, 0, 1], port)));
        loopback.dial(&target).await.unwrap();
    }
}
