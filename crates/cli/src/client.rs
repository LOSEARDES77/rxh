//! Minimal client for the daemon's admin API.

use std::fmt;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Method;
use hyper::Request;
use hyper::StatusCode;
use hyper::Uri;
use hyper::header;
use hyper_util::rt::TokioIo;
use rxh_core::config::AdminListen;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Where the CLI finds the admin API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdminAddress {
    /// Plain HTTP, for a daemon on this machine.
    Local(AdminListen),

    /// `https://host[:port]`, for a daemon anywhere.
    Https {
        /// Host name or IP address the certificate must be for.
        host: String,
        port: u16,
    },
}

impl FromStr for AdminAddress {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.starts_with("http://") {
            return Err(String::from(
                "plain HTTP is only for this machine: use ip:port or unix//path, or \
                 https://host:port for another one",
            ));
        }
        if !text.starts_with("https://") {
            let local: Result<AdminListen, String> = text.parse();
            return local
                .map(Self::Local)
                .map_err(|err| format!("{err}, or https://host:port for another machine"));
        }
        let invalid = || format!("invalid admin address {text:?}, expected https://host:port");
        let uri: Uri = text.parse().map_err(|_| invalid())?;
        let authority = uri.authority().ok_or_else(invalid)?;
        let is_bare = uri.path() == "/" && uri.query().is_none();
        // Nothing in the URL is dropped: neither a path nor a user name.
        if !is_bare || authority.as_str().contains('@') {
            return Err(invalid());
        }
        let port = match authority.as_str().strip_prefix(authority.host()) {
            Some("") => 443,
            _ => authority.port_u16().ok_or_else(invalid)?,
        };
        Ok(Self::Https {
            host: authority.host().trim_matches(['[', ']']).to_owned(),
            port,
        })
    }
}

impl fmt::Display for AdminAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(listen) => write!(f, "{listen}"),
            Self::Https { host, port } if host.contains(':') => {
                write!(f, "https://[{host}]:{port}")
            }
            Self::Https { host, port } => write!(f, "https://{host}:{port}"),
        }
    }
}

/// Why an admin request failed.
#[derive(Debug)]
pub(crate) enum ClientError {
    /// No daemon answered on the admin address, which the error names.
    Unreachable(io::Error),

    /// The admin socket exists but this user may not open it.
    Denied(io::Error),

    /// The connection is not safe to send anything on: it is not encrypted,
    /// or the certificate is not trusted. Nothing was sent.
    Insecure(String),

    /// The daemon answered with an error status.
    Api { status: StatusCode, message: String },

    /// The daemon did not answer in [`TIMEOUT`]. It may still do what it was
    /// asked.
    Timeout,

    /// The answer was not valid JSON or HTTP.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Unreachable(err) => write!(f, "daemon is not reachable on {err}"),
            ClientError::Denied(err) => write!(
                f,
                "cannot open the admin socket: {err}; add your user to its group (`sudo \
                 usermod -aG rxh $USER`, then log in again) or use sudo"
            ),
            ClientError::Insecure(message) => f.write_str(message),
            ClientError::Api { status, message } => write!(f, "{message} ({status})"),
            ClientError::Timeout => write!(f, "no answer from the daemon in {TIMEOUT:?}"),
            ClientError::Protocol(message) => write!(f, "bad answer from daemon: {message}"),
        }
    }
}

/// Admin API client.
#[derive(Debug, Clone)]
pub(crate) struct AdminClient {
    address: AdminAddress,
    /// Where `address` comes from, for messages.
    origin: Option<String>,
    token: Option<String>,
    /// PEM file with the only certificate authorities to trust, instead of
    /// the public ones.
    ca: Option<PathBuf>,
}

impl AdminClient {
    /// Client of the daemon on `address`, sending `token` as a bearer token.
    /// `ca` is the PEM file of the authorities to trust over HTTPS, the
    /// public ones without it.
    pub(crate) fn new(address: AdminAddress, token: Option<String>, ca: Option<PathBuf>) -> Self {
        Self {
            address,
            origin: None,
            token,
            ca,
        }
    }

    /// Says where the address comes from when no daemon answers there.
    pub(crate) fn with_origin(mut self, origin: String) -> Self {
        self.origin = Some(origin);
        self
    }

    /// `err` of a connection, with the address and where it comes from.
    fn unreachable(&self, err: &io::Error) -> ClientError {
        let origin = match &self.origin {
            Some(origin) => format!(" ({origin})"),
            None => String::new(),
        };
        let message = format!("{}{origin}: {err}", self.address);
        ClientError::Unreachable(io::Error::new(err.kind(), message))
    }

    pub(crate) fn address(&self) -> &AdminAddress {
        &self.address
    }

    pub(crate) async fn get(&self, path: &str) -> Result<Value, ClientError> {
        self.request(Method::GET, path, None).await
    }

    pub(crate) async fn post(&self, path: &str, body: Option<Value>) -> Result<Value, ClientError> {
        self.request(Method::POST, path, body).await
    }

    pub(crate) async fn put(&self, path: &str, body: Value) -> Result<Value, ClientError> {
        self.request(Method::PUT, path, Some(body)).await
    }

    pub(crate) async fn delete(&self, path: &str, body: Value) -> Result<Value, ClientError> {
        self.request(Method::DELETE, path, Some(body)).await
    }

    /// Body of a `GET` answered with text, like `/metrics`.
    pub(crate) async fn get_text(&self, path: &str) -> Result<String, ClientError> {
        let (status, bytes) = self.timed(Method::GET, path, None).await?;
        if status.is_success() {
            String::from_utf8(bytes.to_vec())
                .map_err(|err| ClientError::Protocol(format!("invalid UTF-8: {err}")))
        } else {
            Err(api_error(status, &bytes))
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, ClientError> {
        let (status, bytes) = self.timed(method, path, body).await?;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        // `204 No Content` and the like.
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| ClientError::Protocol(format!("invalid JSON: {err}")))
    }

    async fn timed(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Bytes), ClientError> {
        tokio::time::timeout(TIMEOUT, self.send(method, path, body))
            .await
            .map_err(|_| ClientError::Timeout)?
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Bytes), ClientError> {
        match &self.address {
            AdminAddress::Https { host, port } => {
                let tls = self.tls()?;
                let name = ServerName::try_from(host.clone())
                    .map_err(|err| ClientError::Insecure(format!("{}: {err}", self.address)))?;
                let stream = TcpStream::connect((host.as_str(), *port))
                    .await
                    .map_err(|err| self.unreachable(&err))?;
                let stream = tls.connect(name, stream).await.map_err(|err| {
                    ClientError::Insecure(format!(
                        "no trusted connection to {}: {err}; --admin-ca FILE trusts the \
                         certificate authority of FILE",
                        self.address
                    ))
                })?;
                let authority = self.address.to_string();
                let authority = authority.trim_start_matches("https://");
                self.exchange(stream, authority, method, path, body).await
            }
            AdminAddress::Local(AdminListen::Tcp(address)) => {
                let stream = TcpStream::connect(address)
                    .await
                    .map_err(|err| self.unreachable(&err))?;
                if self.token.is_some() && !is_this_machine(&stream) {
                    return Err(ClientError::Insecure(format!(
                        "{address} is another machine and the connection is not encrypted, so \
                         the token was not sent: use --admin https://HOST:{}, or an SSH tunnel \
                         to a port of this machine",
                        address.port()
                    )));
                }
                let host = format!("localhost:{}", address.port());
                self.exchange(stream, &host, method, path, body).await
            }
            #[cfg(unix)]
            AdminAddress::Local(AdminListen::Unix(socket)) => {
                let stream =
                    tokio::net::UnixStream::connect(socket)
                        .await
                        .map_err(|err| match err.kind() {
                            io::ErrorKind::PermissionDenied => ClientError::Denied(err),
                            _ => self.unreachable(&err),
                        })?;
                self.exchange(stream, "localhost", method, path, body).await
            }
            #[cfg(not(unix))]
            AdminAddress::Local(AdminListen::Unix(_)) => {
                Err(ClientError::Unreachable(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unix sockets are not available on this system",
                )))
            }
        }
    }

    fn tls(&self) -> Result<TlsConnector, ClientError> {
        let mut roots = RootCertStore::empty();
        match &self.ca {
            Some(path) => {
                let failed = |err: &dyn fmt::Display| {
                    ClientError::Insecure(format!("--admin-ca {}: {err}", path.display()))
                };
                let certificates =
                    CertificateDer::pem_file_iter(path).map_err(|err| failed(&err))?;
                for certificate in certificates {
                    let certificate = certificate.map_err(|err| failed(&err))?;
                    roots.add(certificate).map_err(|err| failed(&err))?;
                }
                if roots.is_empty() {
                    return Err(failed(&"no certificate in the file"));
                }
            }
            None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        }
        let config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(config)))
    }

    async fn exchange<S>(
        &self,
        stream: S,
        host: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Bytes), ClientError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|err| ClientError::Protocol(err.to_string()))?;
        tokio::task::spawn(connection);

        let body = body.map(|value| value.to_string()).unwrap_or_default();
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = &self.token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|err| ClientError::Protocol(err.to_string()))?;

        let response = sender
            .send_request(request)
            .await
            .map_err(|err| ClientError::Protocol(err.to_string()))?;
        let status = response.status();
        // Never followed: the token is for the address the user gave.
        if status.is_redirection() {
            return Err(ClientError::Api {
                status,
                message: String::from(
                    "the admin API answers over HTTPS there, use --admin https://HOST:PORT",
                ),
            });
        }
        let bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|err| ClientError::Protocol(err.to_string()))?
            .to_bytes();
        Ok((status, bytes))
    }
}

impl ClientError {
    /// The message for a change the daemon was asked for: `rejected` and the
    /// reason if it refused, else that nobody knows what came of it.
    pub(crate) fn of_change(&self, rejected: &str) -> String {
        match self {
            Self::Timeout | Self::Protocol(_) => {
                format!("{self}: the result is unknown, see `rxh status` and the log of the daemon")
            }
            Self::Api { .. } | Self::Unreachable(_) | Self::Denied(_) | Self::Insecure(_) => {
                format!("{rejected}: {self}")
            }
        }
    }
}

/// Whether the other end of `stream` is on this machine.
fn is_this_machine(stream: &TcpStream) -> bool {
    match (stream.peer_addr(), stream.local_addr()) {
        (Ok(peer), Ok(local)) => is_same_machine(peer.ip(), local.ip()),
        _ => false,
    }
}

/// Whether a connection from `local` to `peer` stays on this machine: to a
/// loopback address, or to one of its own, which it is reached from too.
fn is_same_machine(peer: IpAddr, local: IpAddr) -> bool {
    peer.to_canonical().is_loopback() || peer == local
}

/// The error of a failed answer: the `error` field of its JSON body.
fn api_error(status: StatusCode, body: &[u8]) -> ClientError {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| String::from("unknown error"));
    ClientError::Api { status, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_addresses() {
        for (text, shown) in [
            ("127.0.0.1:2019", "127.0.0.1:2019"),
            ("unix//run/rxh.sock", "unix//run/rxh.sock"),
            ("https://rxh.test:2019", "https://rxh.test:2019"),
            ("https://rxh.test:2019/", "https://rxh.test:2019"),
            ("https://rxh.test", "https://rxh.test:443"),
            ("https://[::1]:2019", "https://[::1]:2019"),
            ("https://[::1]", "https://[::1]:443"),
        ] {
            let address: AdminAddress = text.parse().expect(text);
            assert_eq!(address.to_string(), shown);
        }
        for text in [
            "http://10.0.0.5:2019",
            "https://",
            "https://rxh.test:2019/admin",
            "https://rxh.test:2019?a=b",
            "https://user:password@rxh.test:2019",
            "https://rxh.test:99999",
            "https://rxh.test:",
            "rxh.test:2019",
        ] {
            assert!(text.parse::<AdminAddress>().is_err(), "{text}");
        }
    }

    #[test]
    fn another_machine_is_told_by_its_address() {
        for (peer, local, is_same) in [
            ("127.0.0.1", "127.0.0.1", true),
            ("::1", "::1", true),
            ("::ffff:127.0.0.1", "::ffff:127.0.0.1", true),
            // The address of this machine on its network.
            ("10.0.0.5", "10.0.0.5", true),
            ("10.0.0.5", "10.0.0.6", false),
            ("2001:db8::1", "2001:db8::2", false),
        ] {
            let ip = |text: &str| -> IpAddr { text.parse().expect("address") };
            assert_eq!(is_same_machine(ip(peer), ip(local)), is_same, "{peer}");
        }
    }
}
