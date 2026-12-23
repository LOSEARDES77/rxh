//! Admin API: JSON over HTTP on a loopback address (`127.0.0.1:2019` by
//! default, like Caddy), on a unix socket only its owner can open, or on any
//! address with a token. The CLI uses it to inspect and change a running
//! daemon.
//!
//! | Method   | Path                          | Action                              |
//! |----------|-------------------------------|-------------------------------------|
//! | `GET`    | `/status`                     | Version, listeners and pools        |
//! | `GET`    | `/config`                     | Running configuration (JSON)        |
//! | `GET`    | `/config/files`               | Files on disk as entities, masked   |
//! | `GET`    | `/schema`                     | JSON schema of the configuration    |
//! | `PUT`    | `/config/files/{index}`       | Save the text of one file           |
//! | `POST`   | `/config/entities/{kind}`     | Save a new pool, server or section  |
//! | `PUT`    | `/config/entities/{kind}/{key}` | Save one pool, server or section  |
//! | `DELETE` | `/config/entities/{kind}/{key}` | Delete it from its file           |
//! | `GET`    | `/pools`, `/pools/{name}`     | Pool members and health             |
//! | `GET`    | `/reverse_proxy/upstreams`    | Caddy compatible upstream list      |
//! | `POST`   | `/pools/{name}/upstreams`     | Add `{"address", "weight"}`         |
//! | `DELETE` | `/pools/{name}/upstreams`     | Remove `{"address"}`                |
//! | `GET`    | `/metrics`                    | Prometheus metrics                  |
//! | `GET`    | `/certificates`               | Certificates served, with expiry    |
//! | `GET`    | `/acme`                       | ACME names, their orders and errors |
//! | `POST`   | `/acme/{name}/renew`          | Order the certificate of a name now |
//! | `GET`    | `/dashboard`                  | Web UI over the routes              |
//! | `POST`   | `/certificates/reload`        | Read certificate files again        |
//! | `POST`   | `/reload`                     | Reload the configuration file       |
//! | `POST`   | `/load`                       | Run the configuration in the body   |
//! | `PATCH`  | `/config/upstream/{name}`     | Merge the body into one pool        |
//! | `PATCH`  | `/config/server/{name}`       | Merge the body into one server      |
//! | `POST`   | `/stop`                       | Graceful shutdown                   |
//! | `GET`    | `/healthz`                    | `ok`, or `503` while shutting down  |
//! | `GET`    | `/auth/session`               | Who the caller is                   |
//! | `POST`   | `/auth/login`, `/auth/logout` | Sign in and out with a session      |
//! | `POST`   | `/auth/setup`                 | Create the first user               |
//! | `PUT`    | `/auth/password`              | Change one's own password           |
//! | `GET`    | `/auth/oidc/login`, `/auth/oidc/callback` | Sign in through a provider |
//! | `GET`    | `/users`, `/roles`            | Users and roles of the users file   |
//! | `POST`   | `/users`, `/roles`            | Add a user or a role                |
//! | `PUT`    | `/users/{name}`, `/roles/{name}` | Change a user, replace a role    |
//! | `DELETE` | `/users/{name}`, `/roles/{name}` | Remove a user or a role          |
//!
//! `/load` takes a whole configuration and the `PATCH` routes a JSON merge
//! patch (RFC 7396), as JSON or TOML. Both validate and swap like a reload,
//! and neither writes the configuration file: the next reload or restart
//! goes back to it. The `/config/files` and `/config/entities` routes write
//! the file, then reload it; a change that is not valid or does not reload
//! leaves the file as it was. `/load` without a body reloads the file. A server is
//! addressed by `name`, else by its index.
//!
//! A signed-in user without the `admin` role is answered by the routes
//! that read and change hosts (`/status`, `/stats/history`, `/schema`,
//! `/config/files`, `/config/entities`), as far as its roles allow on each
//! host: see [`Scope::allowed`].
//!
//! Every request goes through one gate, which first works out who sends it
//! (see [`Caller`]): the holder of `[admin] token`, a signed-in user, a
//! local request when no token is set, or nobody. A request is local when
//! its connection comes from this machine (see [`connection_is_local`]) to
//! a listener on a unix socket or a loopback address (see
//! [`trusts_position`]: on any other listener nobody is trusted for where
//! it connects from), and neither `Host` nor `Origin` is a name other than
//! a loopback one, so web pages cannot reach the API through DNS
//! rebinding. The gate then lets the
//! request through only when [`ROUTES`] says the route is for that caller:
//! a route that is not listed there is for administrators.
//!
//! With `[admin] tls` the listener answers HTTPS, and plain HTTP to
//! connections from this machine, on the same port. Plain HTTP from another
//! machine, and a browser opening a page over plain HTTP where it could not
//! sign in (see [`Peer::may_hold_session`]), are sent to the same URL over
//! HTTPS, see [`Opening`].
//!
//! `/dashboard` is a static web UI (built from `ui/`, served with
//! `/dashboard/app.js` and `/dashboard/app.css`) that calls the routes from
//! the browser. It holds no data, so those three paths are served without
//! the token, which the page asks for and sends on its requests.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Method;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper::body::Incoming;
use hyper::header;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rxh_core::config::{AdminListen, Backend, Config, Server};
use rxh_core::pool::{BackendState, PoolError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::access::{Access, Host, Scope, Store};
use crate::acme;
use crate::admin_connections::{Connection, Connections, MAX_CONNECTIONS, Slot, Standing};
use crate::auth_api;
use crate::change::{self, Change, Section};
use crate::config_api;
use crate::files;
use crate::history::Sample;
use crate::master::ServerInfo;
use crate::oidc;
use crate::registry::Registry;
use crate::secret;
use crate::server::{ShutdownState, State};
use crate::session::{self, Session, Sessions};
use crate::systemd;
use crate::timeout::Timed;
use crate::tls::{self, AdminTls, CertificateInfo};

/// The web UI, built from `ui/` by `build.rs` when its sources change. The
/// build is committed, so building the crate without `bun` still works.
const UI_INDEX: &str = include_str!("../ui/dist/index.html");
const UI_SCRIPT: &str = include_str!("../ui/dist/app.js");
const UI_STYLE: &str = include_str!("../ui/dist/app.css");

/// Lets the web UI load its own script and style and call the API it came
/// from, and nothing else: no inline code, no other origin, no frames around it.
const DASHBOARD_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'";

const MAX_BODY: usize = 64 * 1024;

/// Limit for the bodies that carry configuration.
pub(crate) const MAX_CONFIG_BODY: usize = 4 * 1024 * 1024;

/// Who a route of the admin API answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    /// Everybody, signed in or not.
    Anyone,
    /// Whoever is signed in. The route itself checks what its caller may do.
    Caller,
    /// Administrators: the token, a local request without a token, and
    /// users with the `admin` role.
    Admin,
}

/// Every route of the admin API: method, path without its outer slashes
/// (`{}` is a segment that names something) and audience. The gate reads
/// the audience here, and what is not here is for administrators: a route
/// answers anybody else only because this table says so.
pub const ROUTES: &[(&str, &str, Audience)] = &[
    ("GET", "", Audience::Caller),
    ("GET", "status", Audience::Caller),
    ("GET", "metrics", Audience::Admin),
    ("GET", "stats/history", Audience::Caller),
    ("GET", "healthz", Audience::Anyone),
    ("GET", "dashboard", Audience::Anyone),
    ("GET", "dashboard/app.js", Audience::Anyone),
    ("GET", "dashboard/app.css", Audience::Anyone),
    ("GET", "auth/session", Audience::Anyone),
    ("POST", "auth/login", Audience::Anyone),
    ("POST", "auth/setup", Audience::Anyone),
    ("POST", "auth/logout", Audience::Anyone),
    ("PUT", "auth/password", Audience::Caller),
    ("GET", "auth/oidc/login", Audience::Anyone),
    ("GET", "auth/oidc/callback", Audience::Anyone),
    ("GET", "users", Audience::Admin),
    ("POST", "users", Audience::Admin),
    ("PUT", "users/{}", Audience::Admin),
    ("DELETE", "users/{}", Audience::Admin),
    ("GET", "roles", Audience::Admin),
    ("POST", "roles", Audience::Admin),
    ("PUT", "roles/{}", Audience::Admin),
    ("DELETE", "roles/{}", Audience::Admin),
    ("GET", "config", Audience::Admin),
    ("GET", "config/files", Audience::Caller),
    ("GET", "schema", Audience::Caller),
    ("PUT", "config/files/{}", Audience::Admin),
    ("POST", "config/edit", Audience::Admin),
    ("POST", "config/entities/{}", Audience::Caller),
    ("PUT", "config/entities/{}/{}", Audience::Caller),
    ("DELETE", "config/entities/{}/{}", Audience::Caller),
    ("GET", "pools", Audience::Admin),
    ("GET", "pools/{}", Audience::Admin),
    ("GET", "reverse_proxy/upstreams", Audience::Admin),
    ("POST", "pools/{}/upstreams", Audience::Admin),
    ("PUT", "pools/{}/upstreams", Audience::Admin),
    ("POST", "pools/{}/upstreams/state", Audience::Admin),
    ("PUT", "pools/{}/upstreams/state", Audience::Admin),
    ("DELETE", "pools/{}/upstreams", Audience::Admin),
    ("POST", "reload", Audience::Admin),
    ("POST", "load", Audience::Admin),
    ("PATCH", "config/{}/{}", Audience::Admin),
    ("GET", "certificates", Audience::Admin),
    ("GET", "acme", Audience::Admin),
    ("POST", "acme/{}/renew", Audience::Admin),
    ("POST", "certificates/reload", Audience::Admin),
    ("POST", "upgrade", Audience::Admin),
    ("POST", "stop", Audience::Admin),
];

/// Requests from the admin API to the daemon loop.
#[derive(Debug)]
pub(crate) enum Control {
    /// Reload the configuration file and report the outcome.
    Reload(oneshot::Sender<Result<(), String>>),

    /// Run a changed configuration and report the outcome.
    Apply(Change, oneshot::Sender<Result<(), String>>),

    /// Start the binary on disk, hand it the listening sockets and report
    /// whether it took over.
    Upgrade(oneshot::Sender<Result<(), String>>),

    /// Shut down gracefully.
    Stop,
}

/// What is running right now.
pub(crate) struct Current {
    pub(crate) config: Arc<Config>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) servers: Vec<ServerInfo>,
    /// The servers made by the providers (Docker, Consul...), which `config`
    /// does not have.
    pub(crate) provided: Arc<[Server]>,
    /// Orders the certificates of the `tls = "auto"` servers, if any.
    pub(crate) acme: Option<acme::Manager>,
}

impl Current {
    /// Running configuration with live pool membership.
    pub(crate) fn live_config(&self) -> Config {
        let mut config = Config::clone(&self.config);
        for (name, group) in &mut config.upstreams {
            if let Some(live) = self.registry.get(name) {
                *group = live.pool.to_group();
            }
        }
        config
    }
}

/// State shared by admin requests.
pub(crate) struct AdminState {
    pub(crate) started: Instant,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) listen: AdminListen,
    /// The unix socket of `[admin] socket`, served besides `listen`.
    pub(crate) socket: Option<PathBuf>,
    pub(crate) token: Option<String>,
    /// TLS of the listener, from `[admin] tls`.
    pub(crate) tls: Option<AdminTls>,
    pub(crate) current: RwLock<Current>,
    /// The configuration the daemon started with, for the parts a reload
    /// does not change, see [`pending_restart`].
    pub(crate) started_with: Arc<Config>,
    pub(crate) control: mpsc::Sender<Control>,
    /// Held while a configuration file is saved and reloaded, so two saves
    /// do not write over each other.
    pub(crate) saving: tokio::sync::Mutex<()>,
    /// One permit for each password that may be hashed or compared at a
    /// time, see [`hashing_permits`].
    pub(crate) hashing: Arc<Semaphore>,
    /// The users file, from `[admin] users`.
    pub(crate) access: Store,
    /// Who is signed in.
    pub(crate) sessions: Sessions,
    /// The provider users sign in through, from `[admin.oidc]`.
    pub(crate) oidc: Option<oidc::Client>,
}

/// Who is at the other end of a connection to the admin API.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Peer {
    /// The connection is trusted for where it comes from: a unix socket, or
    /// a TCP peer for which [`connection_is_local`] holds on a listener for
    /// which [`trusts_position`] does. Always false on a TCP listener that
    /// is not loopback, where a port forwarder can make every client look
    /// like this machine.
    pub(crate) local: bool,
    /// The connection is encrypted.
    pub(crate) tls: bool,
    /// Address of a TCP peer.
    pub(crate) address: Option<IpAddr>,
}

impl Peer {
    /// Whether a session may start or be used on this connection: over TLS
    /// or where [`Peer::local`] holds. A password and the cookie it buys do
    /// not travel in clear text over the network.
    pub(crate) fn may_hold_session(self) -> bool {
        self.tls || self.local
    }
}

/// Passwords hashed or compared at a time for the requests of the admin
/// API. bcrypt takes a quarter of a second of a processor, and anybody can
/// ask for it by signing in.
const MAX_HASHES: usize = 4;

/// The permits of [`AdminState::hashing`].
pub(crate) fn hashing_permits() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_HASHES))
}

/// First byte of a TLS connection: the record type of a handshake.
const TLS_HANDSHAKE: u8 = 0x16;

/// Time a connection to a TLS listener has to send its first byte and
/// finish the handshake, so a silent peer does not hold a task and a
/// descriptor.
const OPENING_TIMEOUT: Duration = Duration::from_secs(10);

/// Time a connection has to send the head of each request, so one that
/// sends nothing, or a byte now and then, does not hold a task and a
/// descriptor for ever.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Time a client has to send the body of a request, so one that announces a
/// body and does not send it does not hold a task and a descriptor for ever.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Time a client may take nothing of what is written to it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Pause after a connection could not be accepted: with no descriptor left
/// the next try fails at once as well.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// What a TLS listener does with a connection, from its first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opening {
    /// A handshake: served over TLS, wherever it comes from.
    Tls,
    /// Plain HTTP from this machine: served as it is, for the CLI, except
    /// that a browser opening a page where it could not sign in is sent to
    /// HTTPS, see [`sends_to_https`].
    Plain,
    /// Plain HTTP from another machine: every request is answered with a
    /// redirect to the same URL over HTTPS (see [`https_redirect`]) and
    /// nothing else, then the connection is closed. No route, no data and
    /// no gate: a token sent in clear text is never read.
    Redirect,
}

impl Opening {
    fn of(first: u8, local: bool) -> Self {
        match (first, local) {
            (TLS_HANDSHAKE, _) => Self::Tls,
            (_, true) => Self::Plain,
            (_, false) => Self::Redirect,
        }
    }
}

/// A connection to a TLS listener that is ready for HTTP.
enum Opened {
    Tls(Box<TlsStream<TcpStream>>),
    Plain(TcpStream),
    Redirect(TcpStream),
}

/// Reads how a connection to a TLS listener opens and finishes its
/// handshake, within `limit`. `None` when the connection is to be closed:
/// a failed handshake, or a peer that is too slow.
async fn open(
    stream: TcpStream,
    acceptor: &TlsAcceptor,
    local: bool,
    limit: Duration,
) -> Option<Opened> {
    let opening = async {
        let mut first = [0_u8; 1];
        if stream.peek(&mut first).await.ok()? == 0 {
            return None;
        }
        match Opening::of(first[0], local) {
            Opening::Tls => {
                let stream = acceptor.accept(stream).await.ok()?;
                Some(Opened::Tls(Box::new(stream)))
            }
            Opening::Plain => Some(Opened::Plain(stream)),
            Opening::Redirect => Some(Opened::Redirect(stream)),
        }
    };
    tokio::time::timeout(limit, opening).await.ok().flatten()
}

#[derive(Deserialize)]
struct UpstreamBody {
    address: String,
    #[serde(default = "one")]
    weight: u32,
    #[serde(default)]
    backup: bool,
}

#[derive(Deserialize)]
struct StateBody {
    address: String,
    state: BackendState,
}

fn one() -> u32 {
    1
}

#[derive(Serialize)]
struct ServerStatus {
    listen: SocketAddr,
    protocol: String,
    name: Option<String>,
    state: String,
}

/// Bound admin endpoint. A unix socket file is removed on drop, unless it
/// came from systemd, which owns it.
pub(crate) enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(UnixListener, Option<PathBuf>),
}

impl Listener {
    /// Registers the socket for a hot binary upgrade.
    pub(crate) fn lease(&self) -> io::Result<crate::upgrade::Lease> {
        match self {
            Self::Tcp(listener) => crate::upgrade::lease(listener),
            #[cfg(unix)]
            Self::Unix(listener, _) => crate::upgrade::lease(listener),
        }
    }

    /// Binds `listen`, replacing the socket file a dead daemon left behind.
    pub(crate) async fn bind(listen: &AdminListen) -> io::Result<Self> {
        match listen {
            AdminListen::Tcp(address) => match systemd::tcp_listener(*address)? {
                Some(listener) => {
                    listener.set_nonblocking(true)?;
                    TcpListener::from_std(listener).map(Self::Tcp)
                }
                None => TcpListener::bind(address).await.map(Self::Tcp),
            },
            #[cfg(unix)]
            AdminListen::Unix(path) => bind_unix(path, 0o600).await,
            #[cfg(not(unix))]
            AdminListen::Unix(_) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unix sockets are not available on this system",
            )),
        }
    }

    /// Binds the unix socket of `[admin] socket` with mode `0660`: the group
    /// of the daemon may open it.
    pub(crate) async fn bind_socket(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        return bind_unix(path, 0o660).await;
        #[cfg(not(unix))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{}: unix sockets are not available on this system",
                path.display()
            ),
        ));
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        // After a hot binary upgrade the file belongs to the new process.
        if let Self::Unix(_, Some(path)) = self
            && !crate::upgrade::handed_over()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
async fn bind_unix(path: &Path, mode: u32) -> io::Result<Listener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    if let Some(listener) = systemd::unix_listener(path)? {
        listener.set_nonblocking(true)?;
        return Ok(Listener::Unix(UnixListener::from_std(listener)?, None));
    }

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_socket() => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the path exists and is not a socket",
            ));
        }
        Ok(_) if tokio::net::UnixStream::connect(path).await.is_ok() => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "a process is listening on the socket",
            ));
        }
        Ok(_) | Err(_) => {}
    }

    // Bound under another name and renamed once it has its mode, so the
    // socket never accepts a connection from another user, not even between
    // `bind` and `chmod`. The rename also replaces a stale socket.
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let _ = std::fs::remove_file(&temporary);
    let listener = UnixListener::bind(&temporary)?;
    let private = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode))
        .and_then(|()| std::fs::rename(&temporary, path));
    if let Err(err) = private {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(Listener::Unix(listener, Some(path.to_owned())))
}

/// Serves the admin API until the task is dropped.
pub(crate) async fn serve(listener: Listener, state: Arc<AdminState>) {
    crate::history::global().start(&state);
    let connections = Arc::new(Connections::default());
    // A connection that was closed for another one keeps its descriptor until
    // its task ends: the next is not accepted before that.
    let room = Arc::new(Semaphore::new(MAX_CONNECTIONS + 1));
    let mut is_failing = false;
    loop {
        let permit = Arc::clone(&room).acquire_owned().await;
        let permit = permit.expect("the semaphore is never closed");
        let accepted: io::Result<()> = match &listener {
            Listener::Tcp(listener) => listener.accept().await.map(|(stream, address)| {
                let address = address.ip();
                if let Some(connection) = connections.admit(Some(address)) {
                    let serve = serve_tcp(stream, address, Arc::clone(&state), connection);
                    tokio::task::spawn(async move {
                        serve.await;
                        drop(permit);
                    });
                }
            }),
            #[cfg(unix)]
            Listener::Unix(listener, _) => listener.accept().await.map(|(stream, _)| {
                let peer = Peer {
                    local: true,
                    tls: false,
                    address: None,
                };
                if let Some(connection) = connections.admit(None) {
                    let state = Arc::clone(&state);
                    let serve = connection.run(move |slot| {
                        serve_connection(stream, peer, state, HEADER_TIMEOUT, None, slot)
                    });
                    tokio::task::spawn(async move {
                        serve.await;
                        drop(permit);
                    });
                }
            }),
        };
        if let Err(err) = &accepted {
            // Once for each run of failures: they repeat with every try.
            if !is_failing {
                eprintln!("Admin => accept failed: {err}");
            }
            tokio::time::sleep(ACCEPT_PAUSE).await;
        }
        is_failing = accepted.is_err();
    }
}

/// True if a TCP connection from `peer`, accepted on the address `local` of
/// this machine, comes from this machine: the peer is a loopback address, or
/// the machine is talking to its own address. IPv4-mapped IPv6 addresses
/// count as the IPv4 address they hold.
fn connection_is_local(peer: IpAddr, local: IpAddr) -> bool {
    let peer = peer.to_canonical();
    // The unspecified address is nobody's: never equal to a local address.
    peer.is_loopback() || (peer == local.to_canonical() && !peer.is_unspecified())
}

/// True if a connection from this machine to the admin listener `listen` is
/// trusted for that alone: a unix socket, or a loopback TCP address. On any
/// other address, every address included, a port forwarder in front of a
/// container can connect from the container's own address or from loopback
/// for every remote client, so nobody is trusted by position there.
fn trusts_position(listen: &AdminListen) -> bool {
    match listen {
        AdminListen::Tcp(listen) => listen.ip().to_canonical().is_loopback(),
        AdminListen::Unix(_) => true,
    }
}

/// The peer of a plain TCP connection from `address` to the listener
/// `listen`, and whether the connection comes from this machine (`local` is
/// its own address, `None` when it cannot be read: not from this machine).
/// The second is about transport alone: it lets plain HTTP through on a TLS
/// listener, and gives no trust unless [`trusts_position`] holds.
fn tcp_peer(listen: &AdminListen, address: IpAddr, local: Option<IpAddr>) -> (Peer, bool) {
    let from_machine = local.is_some_and(|local| connection_is_local(address, local));
    let peer = Peer {
        local: from_machine && trusts_position(listen),
        tls: false,
        address: Some(address),
    };
    (peer, from_machine)
}

/// Serves one TCP connection. On a TLS listener a connection that opens
/// with a handshake is served over TLS, one from this machine that opens
/// with anything else as plain HTTP, and one from another machine that
/// opens with anything else gets redirects to HTTPS: see [`Opening`].
async fn serve_tcp(
    stream: TcpStream,
    address: IpAddr,
    state: Arc<AdminState>,
    connection: Connection,
) {
    connection
        .run(move |slot| serve_stream(stream, address, state, slot))
        .await;
}

/// [`serve_tcp`] for a connection that has the place `slot`.
async fn serve_stream(stream: TcpStream, address: IpAddr, state: Arc<AdminState>, slot: Arc<Slot>) {
    let local: Option<SocketAddr> = stream.local_addr().ok();
    let (peer, from_machine) = tcp_peer(&state.listen, address, local.map(|local| local.ip()));
    let Some(acceptor) = state.tls.as_ref().map(|tls| tls.acceptor.clone()) else {
        return serve_connection(stream, peer, state, HEADER_TIMEOUT, None, slot).await;
    };
    // `local` is the address the client connected to, for a redirect
    // without a usable `Host`. A plain connection without one is not from
    // this machine (see `tcp_peer`) and has nothing to be sent to: closed.
    match (
        open(stream, &acceptor, from_machine, OPENING_TIMEOUT).await,
        local,
    ) {
        (Some(Opened::Tls(stream)), _) => {
            let peer = Peer { tls: true, ..peer };
            serve_connection(stream, peer, state, HEADER_TIMEOUT, None, slot).await;
        }
        (Some(Opened::Plain(stream)), Some(local)) => {
            serve_connection(stream, peer, state, HEADER_TIMEOUT, Some(local), slot).await;
        }
        (Some(Opened::Redirect(stream)), Some(local)) => {
            serve_redirects(stream, local, HEADER_TIMEOUT).await;
        }
        (Some(Opened::Plain(_) | Opened::Redirect(_)), None) | (None, _) => {}
    }
}

/// Serves the requests of one connection, each of which has
/// `header_timeout` to send its head. `https` is the address a plain
/// connection to a TLS listener was accepted on: there a browser opening a
/// page where it could not sign in is sent to HTTPS, see [`sends_to_https`].
async fn serve_connection<S>(
    stream: S,
    peer: Peer,
    state: Arc<AdminState>,
    header_timeout: Duration,
    https: Option<SocketAddr>,
    slot: Arc<Slot>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |request| {
        let state = Arc::clone(&state);
        let slot = Arc::clone(&slot);
        async move {
            let hsts = peer.tls && sends_hsts(&request);
            let response = match https {
                Some(local) if sends_to_https(&request, peer) => https_redirect(&request, local),
                _ => handle(request, state, peer, &slot).await,
            };
            Ok::<_, Infallible>(finish(response, hsts))
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .serve_connection(
            TokioIo::new(Timed::new(stream, None, Some(WRITE_TIMEOUT))),
            service,
        )
        .await;
}

/// What `caller` counts for when connections have to be closed.
fn standing(caller: &Caller) -> Standing {
    match caller {
        Caller::Nobody => Standing::Unknown,
        caller if caller.is_admin() => Standing::Admin,
        _ => Standing::User,
    }
}

/// Answers plain HTTP from another machine to a TLS listener accepted on
/// `local`: the request gets [`https_redirect`] and nothing else, and the
/// connection is closed after it. The head still has `header_timeout` to
/// arrive.
async fn serve_redirects<S>(stream: S, local: SocketAddr, header_timeout: Duration)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |request: Request<Incoming>| async move {
        Ok::<_, Infallible>(https_redirect(&request, local))
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .keep_alive(false)
        .serve_connection(
            TokioIo::new(Timed::new(stream, None, Some(WRITE_TIMEOUT))),
            service,
        )
        .await;
}

/// True if a plain HTTP request from this machine to a TLS listener goes to
/// HTTPS instead of being served: a browser opening a page (`GET` or `HEAD`
/// that accepts HTML) where no session can be held over plain HTTP, see
/// [`Peer::may_hold_session`], so it could not sign in. The CLI and `curl`
/// are served as they are.
fn sends_to_https<B>(request: &Request<B>, peer: Peer) -> bool {
    let opens_page =
        matches!(*request.method(), Method::GET | Method::HEAD) && accepts_html(request);
    opens_page && !peer.may_hold_session()
}

/// A redirect to the URL of `request` over HTTPS, on the authority of its
/// `Host`, or on `local`, the address the connection came to, when `Host`
/// is missing or not a host name or address with an optional port.
fn https_redirect<B>(request: &Request<B>, local: SocketAddr) -> Response<Full<Bytes>> {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .filter(|host| is_authority(host));
    let authority = match host {
        Some(host) => host.to_owned(),
        None => SocketAddr::new(local.ip().to_canonical(), local.port()).to_string(),
    };
    let path = request
        .uri()
        .path_and_query()
        .map(|path| path.as_str())
        .filter(|path| path.starts_with('/'))
        .unwrap_or("/");
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
    if let Ok(location) = header::HeaderValue::try_from(format!("https://{authority}{path}")) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

/// True if `host` is a `Host` fit for a URL: a name of letters, digits,
/// `-`, `.` and `_`, or an IP address (IPv6 in brackets), and an optional
/// port of digits.
fn is_authority(host: &str) -> bool {
    let (name_is_valid, port) = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((address, port)) => (address.parse::<Ipv6Addr>().is_ok(), port),
            None => return false,
        },
        None => {
            let (name, port) = host.split_at(host.find(':').unwrap_or(host.len()));
            let allowed =
                |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_');
            (!name.is_empty() && name.bytes().all(allowed), port)
        }
    };
    let port_is_valid = match port.strip_prefix(':') {
        Some(digits) => {
            digits.bytes().all(|byte| byte.is_ascii_digit()) && digits.parse::<u16>().is_ok()
        }
        None => port.is_empty(),
    };
    name_is_valid && port_is_valid
}

/// HSTS of the responses over TLS: a year, this host only. Not on plain
/// HTTP, where an attacker could forge it.
const STRICT_TRANSPORT_SECURITY: &str = "max-age=31536000";

/// Whether a response over TLS to `request` gets HSTS: not when its `Host`
/// is an IP address, which browsers ignore it for (RFC 6797 8.1), nor
/// `localhost` or a name under it, where it would send every port of this
/// machine to HTTPS for a year.
fn sends_hsts<B>(request: &Request<B>) -> bool {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .or_else(|| request.uri().host());
    let Some(host) = host else {
        return true;
    };
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => host.split(':').next().unwrap_or(host),
    };
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    let local = name == "localhost" || name.ends_with(".localhost");
    !local && name.parse::<IpAddr>().is_err()
}

/// What every response of the admin API gets on its way out: not cached
/// unless it says otherwise (the dashboard), not sniffed, and HSTS when
/// `hsts` (over TLS, see [`sends_hsts`]).
fn finish(mut response: Response<Full<Bytes>>, hsts: bool) -> Response<Full<Bytes>> {
    let headers = response.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(header::HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    if hsts {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            header::HeaderValue::from_static(STRICT_TRANSPORT_SECURITY),
        );
    }
    response
}

async fn handle(
    request: Request<Incoming>,
    state: Arc<AdminState>,
    peer: Peer,
    slot: &Arc<Slot>,
) -> Response<Full<Bytes>> {
    // The page calls the API with relative URLs, which only resolve to the
    // API routes from this exact path.
    let is_dashboard_page = request.uri().path() == "/dashboard";
    // `HEAD` is `GET` without the body (RFC 9110 9.3.2), which hyper leaves
    // out of the answer.
    let head = request.method() == Method::HEAD;
    let method = match request.method() {
        &Method::HEAD => Method::GET,
        method => method.clone(),
    };
    let path = request.uri().path().trim_matches('/').to_owned();

    // A browser opening the address gets the page, not the JSON of `rxh
    // status`: nothing is said before the page signs in.
    if method == Method::GET && path.is_empty() && accepts_html(&request) {
        return dashboard_redirect(request.uri().path());
    }

    // A route that exists with other methods says which, to anybody: the
    // routes are no secret, and the gate would answer as for a route of
    // administrators.
    let allowed = allowed_methods(&path);
    if !allowed.is_empty() && !allowed.contains(&method.as_str()) {
        return method_not_allowed(&method, &path, &allowed);
    }

    // Asked once for each request: a session that is over ends here, and the
    // next answer would be about a request without one.
    let caller = caller(&request, &state, peer);
    let _busy = slot.request(standing(&caller));
    if let Some(refused) = gate(&request, &state, peer, &caller, audience(&method, &path)) {
        return refused;
    }

    let decoded: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(files::percent_decode)
        .collect();
    let segments: Vec<&str> = decoded.iter().map(String::as_str).collect();

    match (&method, segments.as_slice()) {
        (&Method::GET, [] | ["status"]) => {
            json_response(StatusCode::OK, &status(&state, &caller.scope()))
        }
        (&Method::GET, ["metrics"]) => {
            let mut response = Response::new(Full::new(Bytes::from(
                crate::metrics::global().render(&registry(&state)),
            )));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; version=0.0.4"),
            );
            response
        }
        (&Method::GET, ["healthz"]) => healthz(&state),
        (&Method::GET, ["stats", "history"]) => {
            // `since=<unix seconds>`: only the samples taken after it.
            let since: Option<Result<u64, _>> = request.uri().query().and_then(|query| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("since="))
                    .map(str::parse)
            });
            match since.transpose() {
                // Polled every few seconds by the page: no indentation.
                Ok(since) => json_bytes(
                    StatusCode::OK,
                    serde_json::to_vec(&json!({
                        "interval_seconds": crate::history::INTERVAL.as_secs(),
                        "buckets": crate::metrics::BUCKETS,
                        "samples": samples(&state, &caller.scope(), since),
                    })),
                ),
                Err(_) => error(
                    StatusCode::BAD_REQUEST,
                    "since must be a unix time in seconds",
                ),
            }
        }
        (&Method::GET, ["dashboard"]) if is_dashboard_page => {
            dashboard(UI_INDEX, "text/html; charset=utf-8")
        }
        (&Method::GET, ["dashboard"]) => dashboard_redirect(request.uri().path()),
        (&Method::GET, ["dashboard", "app.js"]) => {
            dashboard(UI_SCRIPT, "text/javascript; charset=utf-8")
        }
        (&Method::GET, ["dashboard", "app.css"]) => dashboard(UI_STYLE, "text/css; charset=utf-8"),
        (&Method::GET, ["config"]) => match live_config(&state) {
            Ok(config) => json_response(StatusCode::OK, &config),
            Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        },
        (&Method::GET, ["config", "files"]) => config_api::files(&state, &caller).await,
        (&Method::GET, ["schema"]) => config_api::schema(),
        (&Method::POST, ["config", "edit"]) => config_api::edit(&state, &caller, request).await,
        (&Method::PUT, ["config", "files", index]) => {
            config_api::put_file(&state, &caller, index, request).await
        }
        (&Method::POST, ["config", "entities", kind]) => {
            config_api::create(&state, &caller, kind, request).await
        }
        (&Method::PUT, ["config", "entities", kind, key]) => {
            config_api::replace(&state, &caller, kind, key, request).await
        }
        (&Method::DELETE, ["config", "entities", kind, key]) => {
            let query = request.uri().query();
            config_api::remove(&state, &caller, kind, key, query).await
        }
        (&Method::GET, ["pools"]) => {
            let registry = registry(&state);
            let pools: Vec<_> = registry.groups().map(|group| group.pool.status()).collect();
            json_response(StatusCode::OK, &pools)
        }
        (&Method::GET, ["pools", name]) => match registry(&state).get(name) {
            Some(group) => json_response(StatusCode::OK, &group.pool.status()),
            None => error(StatusCode::NOT_FOUND, &format!("no pool named {name}")),
        },
        (&Method::GET, ["reverse_proxy", "upstreams"]) => {
            let upstreams: Vec<_> = registry(&state)
                .groups()
                .flat_map(|group| group.pool.upstreams())
                .map(|upstream| {
                    let status = upstream.status();
                    json!({ "address": status.address, "num_requests": status.num_requests, "fails": status.fails })
                })
                .collect();
            json_response(StatusCode::OK, &upstreams)
        }
        (&Method::POST | &Method::PUT, ["pools", name, "upstreams"]) => {
            let name = (*name).to_owned();
            match read_json::<UpstreamBody>(request).await {
                Ok(body) => add_upstream(&state, &name, body),
                Err(response) => *response,
            }
        }
        (&Method::POST | &Method::PUT, ["pools", name, "upstreams", "state"]) => {
            let name = (*name).to_owned();
            match read_json::<StateBody>(request).await {
                Ok(body) => set_state(&state, &name, &body),
                Err(response) => *response,
            }
        }
        (&Method::DELETE, ["pools", name, "upstreams"]) => {
            let name = (*name).to_owned();
            let query_address = request.uri().query().and_then(|query| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("address=").map(files::percent_decode))
            });
            let address = match query_address {
                Some(address) => Ok(address),
                None => read_json::<UpstreamBody>(request)
                    .await
                    .map(|body| body.address),
            };
            match address {
                Ok(address) => remove_upstream(&state, &name, &address),
                Err(response) => *response,
            }
        }
        (&Method::POST, ["reload"]) => control(&state, Control::Reload, "reloaded").await,
        (&Method::POST, ["load"]) => match read_body(request, MAX_CONFIG_BODY).await {
            // Without a body `/load` is the `/reload` it was before uploads.
            Ok(body) if body.trim_ascii().is_empty() => {
                control(&state, Control::Reload, "reloaded").await
            }
            Ok(body) => match change::parse::<Config>(&body) {
                Ok(config) => {
                    let change = Change::Load(Box::new(config));
                    control(&state, |reply| Control::Apply(change, reply), "loaded").await
                }
                Err(message) => error(StatusCode::BAD_REQUEST, &message),
            },
            Err(response) => *response,
        },
        (&Method::PATCH, ["config", section, key]) if Section::from_segment(section).is_some() => {
            let section = Section::from_segment(section).expect("checked by the guard");
            let key = (*key).to_owned();
            patch(&state, section, key, request).await
        }
        (&Method::GET, ["certificates"]) => json_response(StatusCode::OK, &certificates(&state)),
        (&Method::GET, ["acme"]) => json_response(StatusCode::OK, &acme_names(&state)),
        (&Method::POST, ["acme", name, "renew"]) => renew_certificate(&state, name),
        (&Method::POST, ["certificates", "reload"]) => reload_certificates(&state),
        (&Method::POST, ["upgrade"]) => control(&state, Control::Upgrade, "upgraded").await,
        (&Method::GET, ["auth", "session"]) => auth_api::session(&state, &caller, peer),
        (&Method::POST, ["auth", "login"]) => auth_api::login(&state, peer, request).await,
        (&Method::POST, ["auth", "logout"]) => auth_api::logout(&state, &request, peer),
        (&Method::POST, ["auth", "setup"]) => auth_api::setup(&state, &caller, peer, request).await,
        (&Method::PUT, ["auth", "password"]) => {
            auth_api::password(&state, &caller, peer, request).await
        }
        // `HEAD` would start a flow, count an attempt or spend a code.
        (&Method::GET, ["auth", "oidc", "login"] | ["auth", "oidc", "callback"]) if head => {
            let mut response = error(
                StatusCode::METHOD_NOT_ALLOWED,
                &format!("HEAD is not allowed on /{path}, only GET"),
            );
            response
                .headers_mut()
                .insert(header::ALLOW, header::HeaderValue::from_static("GET"));
            response
        }
        (&Method::GET, ["auth", "oidc", "login"]) => oidc::login(&state, peer, &request).await,
        (&Method::GET, ["auth", "oidc", "callback"]) => {
            let query = request.uri().query().unwrap_or_default().to_owned();
            let binding = oidc::binding_of(&request).map(str::to_owned);
            oidc::callback(&state, peer, &query, binding.as_deref()).await
        }
        (&Method::GET, ["users"]) => auth_api::list_users(&state),
        (&Method::POST, ["users"]) => auth_api::create_user(&state, &caller, request).await,
        (&Method::PUT, ["users", name]) => {
            auth_api::change_user(&state, &caller, name, request).await
        }
        (&Method::DELETE, ["users", name]) => auth_api::remove_user(&state, &caller, name).await,
        (&Method::GET, ["roles"]) => auth_api::list_roles(&state),
        (&Method::POST, ["roles"]) => auth_api::create_role(&state, &caller, request).await,
        (&Method::PUT, ["roles", name]) => {
            auth_api::replace_role(&state, &caller, name, request).await
        }
        (&Method::DELETE, ["roles", name]) => auth_api::remove_role(&state, &caller, name).await,
        (&Method::POST, ["stop"]) => {
            let _ = state.control.send(Control::Stop).await;
            json_response(StatusCode::OK, &json!({ "stopping": true }))
        }
        _ => error(
            StatusCode::NOT_FOUND,
            &format!("no route for {method} /{path}"),
        ),
    }
}

/// Who sends a request.
pub(crate) enum Caller {
    /// The holder of `[admin] token`: an administrator.
    Token,
    /// A local request to a daemon without a token: an administrator.
    Local,
    /// A signed-in user.
    User {
        name: String,
        /// What the roles of the user allow, as of this request.
        scope: Scope,
        /// Id of the session.
        session: String,
        /// The user signed in through the provider: it is not the user of
        /// the users file with that name, if there is one.
        oidc: bool,
    },
    /// Anybody else.
    Nobody,
}

impl Caller {
    /// What the caller may do with hosts.
    pub(crate) fn scope(&self) -> Scope {
        match self {
            Self::Token | Self::Local => Scope::Admin,
            Self::User { scope, .. } => scope.clone(),
            Self::Nobody => Scope::Grants(Vec::new()),
        }
    }

    pub(crate) fn is_admin(&self) -> bool {
        match self {
            Self::Token | Self::Local => true,
            Self::User { scope, .. } => scope.is_admin(),
            Self::Nobody => false,
        }
    }

    /// The name that stands for the caller in the log.
    pub(crate) fn label(&self) -> Cow<'_, str> {
        match self {
            Self::Token => Cow::Borrowed("token"),
            Self::Local => Cow::Borrowed("local"),
            Self::User { name, oidc, .. } => user_label(name, *oidc),
            Self::Nobody => Cow::Borrowed("nobody"),
        }
    }
}

/// The name that stands in the log for the user `name`, who signed in
/// through the provider when `oidc`. A name of the users file is
/// `[a-z0-9._-]`; one of the provider is anything without control
/// characters, so it is written escaped, and marked: it is not the local
/// user of that name.
pub(crate) fn user_label(name: &str, oidc: bool) -> Cow<'_, str> {
    if oidc {
        Cow::Owned(format!("{name:?} (oidc)"))
    } else {
        Cow::Borrowed(name)
    }
}

/// Who sends `request`. The first that holds: the token, a session cookie,
/// a local request when no token is configured, nobody. A session comes
/// before the local rule, so a browser on the machine acts as its user; and
/// a session whose user is no longer in the users file, or has another
/// password there now, is nobody's and ends: a password changed with
/// `rxh user passwd` or by hand signs the user out too. A cookie counts only
/// where a session may be, see [`Peer::may_hold_session`].
fn caller<B>(request: &Request<B>, state: &AdminState, peer: Peer) -> Caller {
    if let Some(token) = &state.token
        && has_token(request, token)
    {
        return Caller::Token;
    }
    if peer.may_hold_session()
        && let Some(id) = session::cookie_of(request)
        && let Some(session) = state.sessions.get(id)
    {
        let access = state.access.read();
        return match roles(&access, &session) {
            Some(roles) => Caller::User {
                scope: access.scope(&roles),
                session: id.to_owned(),
                oidc: session.roles.is_some(),
                name: session.user,
            },
            None => {
                state.sessions.end(id);
                Caller::Nobody
            }
        };
    }
    if state.token.is_none()
        && trusts_as_administrator(state, peer)
        && is_local_request(request, &state.listen, peer)
    {
        return Caller::Local;
    }
    Caller::Nobody
}

/// The roles of a session: its own when it carries them (a user of the
/// provider, whatever the users file says about its name), else the ones
/// its user has in the users file now. `None` when that user is not there,
/// or has another password than at sign-in.
pub(crate) fn roles(access: &Access, session: &Session) -> Option<Vec<String>> {
    match &session.roles {
        Some(roles) => Some(roles.clone()),
        None => access
            .user
            .iter()
            .find(|user| {
                user.name == session.user && session.password.as_ref() == Some(&user.password)
            })
            .map(|user| user.roles.clone()),
    }
}

/// Who the route of `method` and `path` (without its outer slashes, not
/// decoded) answers. A route that [`ROUTES`] does not list is for
/// administrators, and so is a listed one spelled another way.
fn audience(method: &Method, path: &str) -> Audience {
    ROUTES
        .iter()
        .find(|(route_method, pattern, _)| {
            method.as_str() == *route_method && is_route(pattern, path)
        })
        .map_or(Audience::Admin, |(_, _, audience)| *audience)
}

/// True if `path` (without its outer slashes, not decoded) is one of the
/// paths of the [`ROUTES`] `pattern`.
fn is_route(pattern: &str, path: &str) -> bool {
    let mut segments = path.split('/');
    pattern.split('/').all(|expected| {
        segments
            .next()
            .is_some_and(|segment| expected == "{}" || expected == segment)
    }) && segments.next().is_none()
}

/// The methods [`ROUTES`] has for `path`, in their order, without `HEAD`;
/// empty when there is no such route. `PATCH config/{}/{}` counts only
/// where the router takes it: on a section, see [`Section::from_segment`].
fn allowed_methods(path: &str) -> Vec<&'static str> {
    let names_section = || {
        path.split('/')
            .nth(1)
            .is_some_and(|segment| Section::from_segment(&files::percent_decode(segment)).is_some())
    };
    let mut methods: Vec<&'static str> = Vec::new();
    for (method, pattern, _) in ROUTES {
        let routed = *pattern != "config/{}/{}" || names_section();
        if is_route(pattern, path) && routed && !methods.contains(method) {
            methods.push(method);
        }
    }
    methods
}

/// `405` to `method` on a route of `path` that has only the methods
/// `allowed`, which `Allow` names, with `HEAD` where `GET` is.
fn method_not_allowed(method: &Method, path: &str, allowed: &[&str]) -> Response<Full<Bytes>> {
    let mut methods: Vec<&str> = allowed.to_vec();
    if let Some(get) = methods.iter().position(|method| *method == "GET") {
        methods.insert(get + 1, "HEAD");
    }
    let methods: String = methods.join(", ");
    let mut response = error(
        StatusCode::METHOD_NOT_ALLOWED,
        &format!("{method} is not allowed on /{path}, only {methods}"),
    );
    if let Ok(allow) = header::HeaderValue::from_str(&methods) {
        response.headers_mut().insert(header::ALLOW, allow);
    }
    response
}

/// The check every request goes through before its route: the answer that
/// refuses `caller` on a route for `audience`, or `None` to let it through.
fn gate<B>(
    request: &Request<B>,
    state: &AdminState,
    peer: Peer,
    caller: &Caller,
    audience: Audience,
) -> Option<Response<Full<Bytes>>> {
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    // A browser sends the cookie by itself; `Origin` tells whose page
    // asked. `SameSite=Strict` already keeps other sites out.
    if matches!(caller, Caller::User { .. }) && !reads && !origin_is_host(request) {
        return Some(error(StatusCode::FORBIDDEN, COOKIE_NEEDS_ORIGIN));
    }
    // A sign-in sent by the page of another site would sign the browser in
    // as the account of that site's choice. `curl` sends no `Origin`.
    let foreign = request.headers().contains_key(header::ORIGIN) && !origin_is_host(request);
    if audience == Audience::Anyone && !reads && foreign {
        return Some(error(
            StatusCode::FORBIDDEN,
            "the Origin of this request is not its Host",
        ));
    }
    match caller {
        Caller::Token | Caller::Local => None,
        Caller::User { scope, .. } => {
            if audience == Audience::Admin && !scope.is_admin() {
                return Some(error(StatusCode::FORBIDDEN, NEEDS_ADMIN));
            }
            None
        }
        Caller::Nobody => {
            // What a page of another site sends from a browser of this
            // machine gets nothing, not even the dashboard.
            if state.token.is_none()
                && peer.local
                && !is_local_request(request, &state.listen, peer)
            {
                return Some(error(StatusCode::FORBIDDEN, NOT_LOCAL));
            }
            if audience == Audience::Anyone {
                return None;
            }
            if state.token.is_none() {
                let message = if trusts_position(&state.listen) {
                    "sign in to use the admin API"
                } else {
                    NEEDS_SIGN_IN_OR_TOKEN
                };
                return Some(error(StatusCode::UNAUTHORIZED, message));
            }
            let mut response = error(
                StatusCode::UNAUTHORIZED,
                "admin API requires Authorization: Bearer <token>",
            );
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
            Some(response)
        }
    }
}

/// Answer to a caller without a session on a listener that is not loopback
/// and has no token: what the `rxh` commands get there.
const NEEDS_SIGN_IN_OR_TOKEN: &str = "sign in to use the admin API; on a listen address that is \
     not loopback nobody is an administrator for where it connects from, and the rxh commands \
     need [admin] token";

/// Answer to a signed-in user who asks for what only administrators get.
pub(crate) const NEEDS_ADMIN: &str = "this needs the admin role";

/// Answer to a request that changes something with a session cookie and
/// without the `Origin` of a page of this API.
pub(crate) const COOKIE_NEEDS_ORIGIN: &str =
    "a request with a session cookie needs an Origin equal to its Host";

/// True if the request has an `Origin` and it is the `Host` the request was
/// sent to, port included: the page that sent it came from this API.
pub(crate) fn origin_is_host<B>(request: &Request<B>) -> bool {
    let text = |name: header::HeaderName| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    let authority = text(header::ORIGIN).and_then(|origin| origin.split_once("://"));
    authority
        .zip(text(header::HOST))
        .is_some_and(|((_, authority), host)| authority.eq_ignore_ascii_case(host))
}

/// Whether a connection for which [`Peer::local`] holds is an administrator
/// for that alone. With `[admin] socket`, only a unix socket is: who may open
/// one is decided by its mode, while any user of this machine reaches a TCP
/// port.
fn trusts_as_administrator(state: &AdminState, peer: Peer) -> bool {
    peer.local && (state.socket.is_none() || peer.address.is_none())
}

/// Whether the setup code may create the first user on this connection:
/// over TLS, since the code and the new password travel with it, or over a
/// TCP connection from this machine that `[admin] socket` keeps from being
/// an administrator; and only without a token, whose holder is the one to
/// create the user.
pub(crate) fn code_opens_setup(peer: Peer, has_token: bool, has_socket: bool) -> bool {
    let local_tcp = peer.local && peer.address.is_some();
    (peer.tls || (has_socket && local_tcp)) && !has_token
}

/// Whether the daemon writes the setup code to its log when it starts: on
/// a listener where the code can be used, see [`code_opens_setup`], and
/// while there is no user.
pub(crate) fn announces_setup_code(
    has_tls: bool,
    has_token: bool,
    has_socket: bool,
    has_user: bool,
) -> bool {
    (has_tls || has_socket) && !has_token && !has_user
}

/// Sends a request to the daemon loop and answers with its outcome:
/// `{"<done>": true}`, or `400` with the reason it was rejected.
async fn control(
    state: &AdminState,
    request: impl FnOnce(oneshot::Sender<Result<(), String>>) -> Control,
    done: &str,
) -> Response<Full<Bytes>> {
    match self::request(state, request).await {
        Ok(()) => {
            let mut answer = json!({ done: true });
            if let Some(message) = pending_restart(state) {
                answer["restart"] = message.into();
            }
            json_response(StatusCode::OK, &answer)
        }
        Err((status, message)) => error(status, &message),
    }
}

/// Says which parts of the running configuration wait for a restart: the
/// tables that are read only when the daemon starts and are not what they
/// were then. `None` when everything is in force.
pub(crate) fn pending_restart(state: &AdminState) -> Option<String> {
    let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
    let (now, then) = (&current.config, &state.started_with);
    let mut tables: Vec<&str> = Vec::new();
    if crate::daemon::admin_differs(&now.admin, &then.admin) {
        tables.push("[admin]");
    }
    if now.cluster != then.cluster {
        tables.push("[cluster]");
    }
    (!tables.is_empty()).then(|| {
        format!(
            "{} changes take effect after a restart",
            tables.join(" and ")
        )
    })
}

/// Sends a request to the daemon loop and waits for its outcome: `400` with
/// the reason it was rejected, `503` when the daemon is stopping.
pub(crate) async fn request(
    state: &AdminState,
    request: impl FnOnce(oneshot::Sender<Result<(), String>>) -> Control,
) -> Result<(), (StatusCode, String)> {
    let stopping = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            String::from("daemon is shutting down"),
        )
    };
    let (reply, outcome) = oneshot::channel();
    if state.control.send(request(reply)).await.is_err() {
        return Err(stopping());
    }
    match outcome.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(message)) => Err((StatusCode::BAD_REQUEST, message)),
        Err(_) => Err(stopping()),
    }
}

async fn patch(
    state: &AdminState,
    section: Section,
    key: String,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let known = {
        let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
        change::exists(&current.config, section, &key)
    };
    if !known {
        return error(StatusCode::NOT_FOUND, &change::missing(section, &key));
    }
    let body = match read_body(request, MAX_CONFIG_BODY).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let patch = match change::parse::<serde_json::Value>(&body) {
        Ok(patch) if patch.is_object() => patch,
        Ok(_) => return error(StatusCode::BAD_REQUEST, "the patch must be an object"),
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let change = Change::Patch {
        section,
        key,
        patch,
    };
    control(state, |reply| Control::Apply(change, reply), "patched").await
}

/// The registry running now.
pub(crate) fn registry(state: &AdminState) -> Arc<Registry> {
    Arc::clone(
        &state
            .current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .registry,
    )
}

#[derive(Serialize)]
struct ListenerCertificate {
    listen: SocketAddr,
    #[serde(flatten)]
    certificate: CertificateInfo,
}

/// Certificates of every TLS listener, soonest expiry first.
fn certificates(state: &AdminState) -> Vec<ListenerCertificate> {
    let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
    let mut certificates: Vec<ListenerCertificate> = Vec::new();
    for server in &current.servers {
        let Some(resolver) = &server.cert_resolver else {
            continue;
        };
        for certificate in resolver.certificates() {
            certificates.push(ListenerCertificate {
                listen: server.address,
                certificate,
            });
        }
    }
    certificates.sort_by(|a, b| a.certificate.not_after.cmp(&b.certificate.not_after));
    certificates
}

/// Where the certificate of every `tls = "auto"` name stands.
fn acme_names(state: &AdminState) -> Vec<acme::NameStatus> {
    let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
    let resolvers = current.servers.iter();
    acme::statuses(resolvers.filter_map(|server| server.cert_resolver.as_ref()))
}

/// Orders the certificate of `name` once. The order goes on after the
/// answer, `GET /acme` follows it.
fn renew_certificate(state: &AdminState, name: &str) -> Response<Full<Bytes>> {
    let manager = {
        let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
        current.acme.clone()
    };
    let renewed = manager.map_or(Err(acme::RenewError::UnknownName), |manager| {
        manager.renew(name)
    });
    match renewed {
        Ok(()) => json_response(
            StatusCode::ACCEPTED,
            &json!({ "name": name, "state": "ordering" }),
        ),
        Err(acme::RenewError::UnknownName) => error(
            StatusCode::NOT_FOUND,
            &format!(
                "no server with tls = \"auto\" has the host {name}: rxh only renews the \
                 certificates it obtains"
            ),
        ),
        Err(acme::RenewError::InFlight) => error(
            StatusCode::CONFLICT,
            &format!("an order for {name} is running already"),
        ),
    }
}

/// Reads every certificate file again, changed or not, the one of the admin
/// listener included. Files that fail
/// keep their previous certificate, and make the answer an error.
fn reload_certificates(state: &AdminState) -> Response<Full<Bytes>> {
    let mut resolvers: Vec<_> = state
        .current
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .servers
        .iter()
        .filter_map(|server| server.cert_resolver.clone())
        .collect();
    resolvers.extend(state.tls.as_ref().map(|tls| Arc::clone(&tls.resolver)));
    let mut reloaded = Vec::new();
    let mut errors = Vec::new();
    for resolver in resolvers {
        let outcomes = resolver.reload_files(/* force= */ true);
        tls::log_reloads(&outcomes);
        for (cert, outcome) in outcomes {
            match outcome {
                Ok(()) => reloaded.push(cert),
                Err(err) => errors.push(err),
            }
        }
    }
    if errors.is_empty() {
        json_response(StatusCode::OK, &json!({ "reloaded": reloaded }))
    } else {
        error(StatusCode::BAD_REQUEST, &errors.join("; "))
    }
}

fn add_upstream(state: &AdminState, name: &str, body: UpstreamBody) -> Response<Full<Bytes>> {
    let Some(group) = registry(state).get(name) else {
        return error(StatusCode::NOT_FOUND, &format!("no pool named {name}"));
    };
    match group.pool.add(Backend {
        address: body.address.clone(),
        weight: body.weight,
        backup: body.backup,
    }) {
        Ok(()) => {
            println!("Admin => added {} to {name}", body.address);
            json_response(StatusCode::CREATED, &group.pool.status())
        }
        Err(err @ PoolError::InvalidAddress(_)) => error(StatusCode::BAD_REQUEST, &err.to_string()),
        Err(err) => error(StatusCode::CONFLICT, &err.to_string()),
    }
}

fn set_state(state: &AdminState, name: &str, body: &StateBody) -> Response<Full<Bytes>> {
    let Some(group) = registry(state).get(name) else {
        return error(StatusCode::NOT_FOUND, &format!("no pool named {name}"));
    };
    if group.pool.set_state(&body.address, body.state) {
        println!("Admin => {} of {name} is now {}", body.address, body.state);
        json_response(StatusCode::OK, &group.pool.status())
    } else {
        error(
            StatusCode::NOT_FOUND,
            &format!("{} is not in pool {name}", body.address),
        )
    }
}

fn remove_upstream(state: &AdminState, name: &str, address: &str) -> Response<Full<Bytes>> {
    let Some(group) = registry(state).get(name) else {
        return error(StatusCode::NOT_FOUND, &format!("no pool named {name}"));
    };
    if group.pool.remove(address) {
        println!("Admin => removed {address} from {name}");
        json_response(StatusCode::OK, &group.pool.status())
    } else {
        error(
            StatusCode::NOT_FOUND,
            &format!("{address} is not in pool {name}"),
        )
    }
}

/// `GET /status`. A caller without the `admin` role gets the listeners of
/// the servers it views, under the names of those servers only, and nothing
/// about the pools, the process or its files.
/// `GET /healthz`: `200 ok` while the daemon serves, `503` once its
/// listeners shut down. Nothing else, to anybody.
fn healthz(state: &AdminState) -> Response<Full<Bytes>> {
    let stopping = state
        .current
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .servers
        .iter()
        .any(|server| matches!(*server.state.borrow(), State::ShuttingDown(_)));
    let (status, body) = if stopping {
        (StatusCode::SERVICE_UNAVAILABLE, "shutting down")
    } else {
        (StatusCode::OK, "ok")
    };
    let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn status(state: &AdminState, scope: &Scope) -> serde_json::Value {
    let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
    let mut servers: Vec<ServerStatus> = Vec::new();
    for server in &current.servers {
        let name = if scope.is_admin() {
            server.name.clone()
        } else {
            let viewed: Vec<&Host> = server
                .hosts
                .iter()
                .filter(|host| scope.views(host))
                .collect();
            if viewed.is_empty() {
                continue;
            }
            let names: Vec<&str> = viewed
                .iter()
                .filter_map(|host| host.name.as_deref())
                .collect();
            (!names.is_empty()).then(|| names.join(", "))
        };
        servers.push(ServerStatus {
            listen: server.address,
            protocol: server.protocol.to_string(),
            name,
            state: state_name(*server.state.borrow()),
        });
    }
    if !scope.is_admin() {
        return json!({
            "version": crate::VERSION,
            "uptime_seconds": state.started.elapsed().as_secs(),
            "servers": servers,
            "pools": [],
        });
    }
    let pools: Vec<_> = current
        .registry
        .groups()
        .map(|group| group.pool.status())
        .collect();

    json!({
        "version": crate::VERSION,
        "pid": std::process::id(),
        "uptime_seconds": state.started.elapsed().as_secs(),
        "config_path": state.config_path,
        "admin": state.listen.to_string(),
        "dashboard": dashboard_url(state),
        "servers": servers,
        "pools": pools,
    })
}

/// Where a browser opens the dashboard, `None` on a unix socket.
fn dashboard_url(state: &AdminState) -> Option<String> {
    let AdminListen::Tcp(address) = &state.listen else {
        return None;
    };
    let scheme = if state.tls.is_some() { "https" } else { "http" };
    Some(format!("{scheme}://{address}/dashboard"))
}

/// The samples of `GET /stats/history`. A caller without the `admin` role
/// gets the series of the servers it views and no pool.
fn samples(state: &AdminState, scope: &Scope, since: Option<u64>) -> Vec<Sample> {
    let mut samples = crate::history::global().samples(since);
    if !scope.is_admin() {
        let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
        let viewed = viewed_series(&current.servers, scope);
        for sample in &mut samples {
            sample.keep_servers(&viewed);
        }
    }
    samples
}

/// The series of the history that count only servers `scope` views. A
/// series is named after what the metrics count under: the `name` of a
/// server, the address of the listener for a server without a name, and the
/// log name of the listener (`address (names)`) for the requests that match
/// none of its servers. A name or a listener shared with a server that is
/// not viewed is left out, and so is a series of no running server.
fn viewed_series(servers: &[ServerInfo], scope: &Scope) -> BTreeSet<String> {
    let mut series: BTreeMap<String, bool> = BTreeMap::new();
    let mut count = |key: String, viewed: bool| *series.entry(key).or_insert(true) &= viewed;
    for server in servers {
        let address = server.address.to_string();
        let mut all = !server.hosts.is_empty();
        for host in &server.hosts {
            let viewed = scope.views(host);
            all &= viewed;
            count(host.name.clone().unwrap_or_else(|| address.clone()), viewed);
        }
        let listener = match &server.name {
            Some(names) => format!("{address} ({names})"),
            None => address,
        };
        count(listener, all);
    }
    series
        .into_iter()
        .filter_map(|(key, viewed)| viewed.then_some(key))
        .collect()
}

/// Running configuration with live pool membership, every secret of
/// [`secret::PATHS`] masked.
fn live_config(state: &AdminState) -> serde_json::Result<serde_json::Value> {
    let config = state
        .current
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .live_config();
    secret::masked_config(&config)
}

fn state_name(state: State) -> String {
    match state {
        State::Starting => String::from("starting"),
        State::Listening => String::from("listening"),
        State::MaxConnectionsReached(max) => format!("max_connections_reached ({max})"),
        State::ShuttingDown(ShutdownState::PendingConnections(pending)) => {
            format!("shutting_down ({pending} pending)")
        }
        State::ShuttingDown(ShutdownState::Done) => String::from("stopped"),
    }
}

/// True if the request carries `Authorization: Bearer <token>`. The
/// comparison takes the same time wherever the first difference is.
fn has_token<B>(request: &Request<B>, token: &str) -> bool {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .is_some_and(|(scheme, given)| {
            scheme.eq_ignore_ascii_case("bearer")
                && aws_lc_rs::constant_time::verify_slices_are_equal(
                    given.trim().as_bytes(),
                    token.as_bytes(),
                )
                .is_ok()
        })
}

/// True if a request without a token comes from this machine and is not one
/// a web page of another origin can send. The connection must be local, see
/// [`Peer::local`]: headers say whatever the sender likes. `Host` must name
/// a loopback host, or the address of a TCP listener: a page that reaches
/// the API through DNS rebinding sends its own name. `Origin`, which browsers add to every request that can change
/// something, must be that same `Host`: the port counts, so the page of
/// another web server on this machine is refused. The comparison is with
/// `Host` and not with the listen address because a tunnel to the API, or to
/// its unix socket, can be on any local port. A request without `Host` and
/// `Origin` passes: browsers always send `Host`.
fn is_local_request<B>(request: &Request<B>, listen: &AdminListen, peer: Peer) -> bool {
    if !peer.local {
        return false;
    }
    // `None` for a header that is not text: refused.
    let text = |name: header::HeaderName| -> Option<Option<&str>> {
        match request.headers().get(name) {
            Some(value) => value.to_str().ok().map(Some),
            None => Some(None),
        }
    };
    let (Some(host), Some(origin)) = (text(header::HOST), text(header::ORIGIN)) else {
        return false;
    };

    let is_loopback = |authority: &str| {
        let name = match authority.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or_default(),
            None => authority.split(':').next().unwrap_or_default(),
        };
        name.eq_ignore_ascii_case("localhost")
            || matches!(name, "127.0.0.1" | "::1")
            || matches!(listen, AdminListen::Tcp(listen) if name == listen.ip().to_string())
    };
    let is_same_origin = |origin: &str| {
        // `null`, the origin of sandboxed pages and files, has no scheme.
        origin
            .split_once("://")
            .zip(host)
            .is_some_and(|((_, authority), host)| authority.eq_ignore_ascii_case(host))
    };

    host.is_none_or(is_loopback) && origin.is_none_or(is_same_origin)
}

/// Answer to a request from this machine that fails [`is_local_request`].
const NOT_LOCAL: &str = "admin API only accepts a loopback Host and its own Origin";

pub(crate) async fn read_json<T: for<'de> Deserialize<'de>>(
    request: Request<Incoming>,
) -> Result<T, Box<Response<Full<Bytes>>>> {
    let body = read_body(request, MAX_BODY).await?;
    serde_json::from_slice(&body).map_err(|err| {
        Box::new(error(
            StatusCode::BAD_REQUEST,
            &format!("invalid JSON body: {err}"),
        ))
    })
}

/// The body of `request`, up to `limit` bytes. `413` for a longer one: once
/// the limit is passed, or at once when the client waits for `100 Continue`
/// and its `Content-Length` says so, before it gets that and sends the body.
/// A client that sends the body without waiting is read up to the limit
/// first: one that is still writing when the connection closes may never
/// read the answer. `408` when it is not there within [`BODY_TIMEOUT`].
pub(crate) async fn read_body(
    request: Request<Incoming>,
    limit: usize,
) -> Result<Bytes, Box<Response<Full<Bytes>>>> {
    tokio::time::timeout(BODY_TIMEOUT, collect_body(request, limit))
        .await
        .unwrap_or_else(|_| {
            Err(Box::new(error(
                StatusCode::REQUEST_TIMEOUT,
                &format!(
                    "the body did not arrive within {} seconds",
                    BODY_TIMEOUT.as_secs()
                ),
            )))
        })
}

/// [`read_body`] without a time limit.
async fn collect_body(
    request: Request<Incoming>,
    limit: usize,
) -> Result<Bytes, Box<Response<Full<Bytes>>>> {
    use http_body_util::LengthLimitError;
    use hyper::body::Body;

    let too_large = || {
        Box::new(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("the body is larger than {limit} bytes"),
        ))
    };
    let waits = request
        .headers()
        .get(header::EXPECT)
        .is_some_and(|expect| expect.as_bytes().eq_ignore_ascii_case(b"100-continue"));
    let body = request.into_body();
    if waits && body.size_hint().lower() > u64::try_from(limit).unwrap_or(u64::MAX) {
        return Err(too_large());
    }
    let body = Limited::new(body, limit).collect().await.map_err(|err| {
        if err.is::<LengthLimitError>() {
            return too_large();
        }
        Box::new(error(
            StatusCode::BAD_REQUEST,
            &format!("could not read body: {err}"),
        ))
    })?;
    Ok(body.to_bytes())
}

pub(crate) fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<Full<Bytes>> {
    json_bytes(status, serde_json::to_vec_pretty(value))
}

fn json_bytes(status: StatusCode, body: serde_json::Result<Vec<u8>>) -> Response<Full<Bytes>> {
    let body = body.unwrap_or_else(|err| {
        format!("{{\"error\":\"serialization failed: {err}\"}}").into_bytes()
    });
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

/// One file of the web UI.
fn dashboard(body: &'static str, content_type: &'static str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, content_type),
        (header::CONTENT_SECURITY_POLICY, DASHBOARD_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, header::HeaderValue::from_static(value));
    }
    response
}

/// True if `request` comes from a browser opening a page: its `Accept`
/// names HTML. The CLI and `curl` do not.
fn accepts_html<B>(request: &Request<B>) -> bool {
    request
        .headers()
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|accept| accept.contains("text/html"))
}

/// Sends `/`, `/dashboard/` and the like (`path`, slashes kept) to the one
/// path the page works from, with a relative `Location`: behind a proxy that
/// serves the API under a path prefix it stays under that prefix.
fn dashboard_redirect(path: &str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
    if let Ok(location) = header::HeaderValue::try_from(dashboard_location(path)) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

/// The relative reference from `path`, made of `dashboard` segments and
/// slashes, to `dashboard` in the directory of the root: one `../` for each
/// directory below it.
fn dashboard_location(path: &str) -> String {
    let depth: usize = path.matches('/').count().saturating_sub(1);
    format!("{}dashboard", "../".repeat(depth))
}

pub(crate) fn error(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
    json_response(status, &json!({ "error": message }))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn request(host: &str, origin: Option<&str>) -> Request<()> {
        let mut builder = Request::builder().header(header::HOST, host);
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        builder.body(()).unwrap()
    }

    fn listener(address: &str, hosts: &[(Option<&str>, &str)]) -> ServerInfo {
        let names: Vec<&str> = hosts.iter().filter_map(|(name, _)| *name).collect();
        ServerInfo {
            address: address.parse().unwrap(),
            protocol: rxh_core::config::Protocol::Http,
            name: (!names.is_empty()).then(|| names.join(", ")),
            state: tokio::sync::watch::channel(State::Listening).1,
            cert_resolver: None,
            http3: None,
            hosts: hosts
                .iter()
                .map(|(name, group)| Host {
                    name: name.map(str::to_owned),
                    groups: vec![(*group).to_owned()],
                })
                .collect(),
        }
    }

    #[test]
    fn a_series_is_viewed_only_when_every_server_under_it_is() {
        use crate::access::{Grant, Permission, Target};

        let scope = Scope::Grants(vec![Grant {
            target: Target::Group("web".to_owned()),
            allow: vec![Permission::View],
        }]);
        let servers = [
            // Shared with a server that is not viewed.
            listener(
                "127.0.0.1:80",
                &[(Some("shop"), "web"), (Some("intra"), "internal")],
            ),
            listener("127.0.0.1:81", &[(None, "web")]),
            listener("127.0.0.1:82", &[(None, "web"), (None, "internal")]),
            // A name two servers have.
            listener("127.0.0.1:83", &[(Some("blog"), "web")]),
            listener("127.0.0.1:84", &[(Some("blog"), "internal")]),
            listener("127.0.0.1:85", &[(Some("news"), "web")]),
            // A replica says nothing of its servers.
            listener("127.0.0.1:86", &[]),
        ];
        let viewed: Vec<String> = viewed_series(&servers, &scope).into_iter().collect();
        assert_eq!(
            viewed,
            [
                "127.0.0.1:81",
                "127.0.0.1:83 (blog)",
                "127.0.0.1:85 (news)",
                "news",
                "shop"
            ]
        );
        assert!(viewed_series(&servers, &Scope::Grants(Vec::new())).is_empty());
    }

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(files::percent_decode("server%5B0%5D%231"), "server[0]#1");
        assert_eq!(files::percent_decode("100%"), "100%");
    }

    #[test]
    fn the_front_end_builds_no_markup_from_strings() {
        let mut directories = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/src")];
        let mut files = 0;
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(&directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    directories.push(path);
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                // Markup from strings can run injected script, and `style=`
                // is refused by the `style-src 'self'` policy.
                // An absolute API path breaks the page behind a path prefix.
                for banned in [
                    "innerHTML",
                    "{@html",
                    "style=",
                    "api(\"/",
                    "api(`/",
                    "api('/",
                ] {
                    assert!(!text.contains(banned), "{} holds {banned}", path.display());
                }
                // Every call goes through `api`, which keeps paths relative
                // and sends the token.
                let name = path.to_string_lossy();
                if !name.ends_with("lib/api.ts") && !name.contains(".test.") {
                    assert!(!text.contains("fetch("), "{} calls fetch", path.display());
                }
                files += 1;
            }
        }
        assert!(files > 0, "the walk must reach the sources to check them");
    }

    #[test]
    fn the_built_page_runs_no_inline_script() {
        // The policy only lets scripts and styles of the same origin run.
        assert_eq!(UI_INDEX.matches("<script").count(), 1);
        assert!(
            UI_INDEX.contains("<script type=\"module\" crossorigin src=\"./dashboard/app.js\">")
        );
        assert!(!UI_INDEX.contains("<style"));
        assert!(!UI_INDEX.contains("style="));
    }

    #[test]
    fn bearer_token_must_match_exactly() {
        let with = |value: &str| {
            Request::builder()
                .header(header::AUTHORIZATION, value)
                .body(())
                .unwrap()
        };
        let token = "0123456789abcdef";
        assert!(has_token(&with("Bearer 0123456789abcdef"), token));
        assert!(has_token(&with("bearer 0123456789abcdef"), token));
        assert!(!has_token(&with("Bearer 0123456789abcdeX"), token));
        assert!(!has_token(&with("Bearer 0123456789abcde"), token));
        assert!(!has_token(&with("Bearer 0123456789abcdef0"), token));
        assert!(!has_token(&with("Bearer"), token));
        assert!(!has_token(&with("Basic 0123456789abcdef"), token));
        assert!(!has_token(&with("0123456789abcdef"), token));
        assert!(!has_token(&request("localhost", None), token));
    }

    /// A connection from this machine.
    pub(crate) const LOCAL: Peer = Peer {
        local: true,
        tls: false,
        address: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    };

    #[test]
    fn a_loopback_or_own_address_peer_is_local() {
        let local = |peer: &str, local: &str| {
            connection_is_local(peer.parse().unwrap(), local.parse().unwrap())
        };
        assert!(local("127.0.0.1", "127.0.0.1"));
        assert!(local("127.0.0.1", "192.0.2.7"));
        assert!(local("::1", "::1"));
        assert!(local("192.0.2.7", "192.0.2.7"));
        assert!(local("::ffff:127.0.0.1", "::"));
        // A dual stack socket reports IPv4 peers as mapped addresses.
        assert!(local("::ffff:192.0.2.7", "192.0.2.7"));
        assert!(local("192.0.2.7", "::ffff:192.0.2.7"));
    }

    #[test]
    fn another_address_is_not_local() {
        let local = |peer: &str, local: &str| {
            connection_is_local(peer.parse().unwrap(), local.parse().unwrap())
        };
        assert!(!local("192.0.2.8", "192.0.2.7"));
        assert!(!local("::ffff:192.0.2.8", "192.0.2.7"));
        assert!(!local("2001:db8::8", "2001:db8::7"));
        // The peer of a listener on every address is not that address.
        assert!(!local("192.0.2.8", "0.0.0.0"));
        assert!(!local("0.0.0.0", "192.0.2.7"));
    }

    #[test]
    fn a_forged_loopback_host_from_a_remote_peer_is_not_a_local_request() {
        let remote = Peer {
            local: false,
            tls: true,
            address: Some("192.0.2.8".parse().unwrap()),
        };
        let wide = AdminListen::Tcp("0.0.0.0:2019".parse().unwrap());
        for host in [
            "localhost:2019",
            "127.0.0.1:2019",
            "[::1]:2019",
            "0.0.0.0:2019",
        ] {
            assert!(
                is_local_request(&request(host, None), &wide, LOCAL),
                "{host}"
            );
            assert!(
                !is_local_request(&request(host, None), &wide, remote),
                "{host}"
            );
        }
        let same_origin = request("localhost:2019", Some("http://localhost:2019"));
        assert!(!is_local_request(&same_origin, &wide, remote));
        assert!(
            !is_local_request(&Request::new(()), &wide, remote),
            "no Host"
        );
    }

    /// What every client is behind some port forwarders: plain HTTP to a
    /// listener on every address, from the address it was accepted on.
    pub(crate) fn forwarded() -> Peer {
        let listen = AdminListen::Tcp("0.0.0.0:2019".parse().unwrap());
        let own: IpAddr = "10.88.0.5".parse().unwrap();
        tcp_peer(&listen, own, Some(own)).0
    }

    #[tokio::test]
    async fn nobody_is_trusted_by_position_on_a_listener_that_is_not_loopback() {
        let directory = tempfile::tempdir().unwrap();
        let mut open = state(None, directory.path().join("users.toml"));
        open.access
            .change(|access| access.add_user("ana", "password-ana", &[]))
            .unwrap();
        let hash = open.access.read().user[0].password.clone();
        let id = open.sessions.create("ana", None, Some(&hash));
        // The listener, the peer and the address the connection came to.
        for (listen, address, local) in [
            ("0.0.0.0:2019", "127.0.0.1", "127.0.0.1"),
            ("0.0.0.0:2019", "10.88.0.5", "10.88.0.5"),
            ("[::]:2019", "::1", "::1"),
            ("[::]:2019", "::ffff:10.88.0.5", "::ffff:10.88.0.5"),
            ("192.0.2.7:2019", "192.0.2.7", "192.0.2.7"),
            ("192.0.2.7:2019", "127.0.0.1", "192.0.2.7"),
        ] {
            let case = format!("{address} to {local} on {listen}");
            let listen = AdminListen::Tcp(listen.parse().unwrap());
            let local: IpAddr = local.parse().unwrap();
            let (peer, from_machine) = tcp_peer(&listen, address.parse().unwrap(), Some(local));
            // Plain HTTP is still served, which is all the position gives.
            assert!(from_machine, "{case}");
            assert_eq!(Opening::of(b'G', from_machine), Opening::Plain, "{case}");
            assert!(!peer.local, "{case}");
            assert!(!peer.may_hold_session(), "{case}");

            open.listen = listen;
            for host in ["localhost:2019", "127.0.0.1:2019", "192.0.2.7:2019"] {
                let sent = request(host, None);
                assert!(!is_local_request(&sent, &open.listen, peer), "{case}");
                let nobody = caller(&sent, &open, peer);
                assert!(matches!(nobody, Caller::Nobody), "{case}");
                let refused = gate(&sent, &open, peer, &nobody, Audience::Admin).unwrap();
                assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{case}");
                assert!(gate(&sent, &open, peer, &nobody, Audience::Anyone).is_none());
            }
            // A cookie counts over TLS only.
            let signed_in = Request::builder()
                .header(header::HOST, "localhost:2019")
                .header(header::COOKIE, format!("rxh_session={id}"))
                .body(())
                .unwrap();
            assert!(
                matches!(caller(&signed_in, &open, peer), Caller::Nobody),
                "{case}"
            );
            let over_tls = Peer { tls: true, ..peer };
            assert!(
                matches!(caller(&signed_in, &open, over_tls), Caller::User { .. }),
                "{case}"
            );
            assert!(matches!(
                caller(&request("localhost:2019", None), &open, over_tls),
                Caller::Nobody
            ));
            assert!(code_opens_setup(
                over_tls, /* has_token= */ false, /* has_socket= */ false
            ));
        }
    }

    #[tokio::test]
    async fn a_loopback_or_unix_listener_trusts_this_machine() {
        let mut open = state(None, PathBuf::new());
        for (listen, address, local) in [
            ("127.0.0.1:2019", "127.0.0.1", "127.0.0.1"),
            ("127.0.0.2:2019", "127.0.0.1", "127.0.0.2"),
            ("[::1]:2019", "::1", "::1"),
            (
                "[::ffff:127.0.0.1]:2019",
                "::ffff:127.0.0.1",
                "::ffff:127.0.0.1",
            ),
        ] {
            let listen = AdminListen::Tcp(listen.parse().unwrap());
            let local: IpAddr = local.parse().unwrap();
            let (peer, from_machine) = tcp_peer(&listen, address.parse().unwrap(), Some(local));
            assert!(from_machine && peer.local, "{address} on {listen}");
            assert!(peer.may_hold_session());
            open.listen = listen;
            let sent = request("localhost:2019", None);
            assert!(matches!(caller(&sent, &open, peer), Caller::Local));
        }
        assert!(trusts_position(&AdminListen::Unix(PathBuf::from(
            "/run/rxh.sock"
        ))));

        // A connection whose own address cannot be read is not local, and
        // neither is one from another machine: its plain HTTP is redirected.
        let loopback = AdminListen::Tcp("127.0.0.1:2019".parse().unwrap());
        let (peer, from_machine) = tcp_peer(&loopback, "127.0.0.9".parse().unwrap(), None);
        assert!(!from_machine && !peer.local);
        let wide = AdminListen::Tcp("0.0.0.0:2019".parse().unwrap());
        let own: IpAddr = "192.0.2.7".parse().unwrap();
        let (peer, from_machine) = tcp_peer(&wide, "192.0.2.8".parse().unwrap(), Some(own));
        assert!(!from_machine && !peer.local);
        assert_eq!(Opening::of(b'G', from_machine), Opening::Redirect);
        assert_eq!(Opening::of(TLS_HANDSHAKE, from_machine), Opening::Tls);
    }

    /// A place in a table of its own.
    fn slot() -> Arc<Slot> {
        let connection = Arc::new(Connections::default()).admit(None);
        connection.expect("the table is empty").into_slot()
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_does_not_arrive_is_408() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state = Arc::new(state(None, PathBuf::new()));
        for uri in ["/auth/login", "/load", "/config/edit"] {
            for body in ["", "{"] {
                let (mut client, server) = tokio::io::duplex(4096);
                let peer = LOCAL;
                let state = Arc::clone(&state);
                let serve = serve_connection(server, peer, state, HEADER_TIMEOUT, None, slot());
                tokio::task::spawn(serve);
                let request = format!(
                    "POST {uri} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n{body}"
                );
                client.write_all(request.as_bytes()).await.unwrap();
                // Closed after the answer, though the client keeps it open.
                let mut answer = String::new();
                let start = tokio::time::Instant::now();
                client.read_to_string(&mut answer).await.unwrap();
                assert!(answer.starts_with("HTTP/1.1 408"), "{uri}: {answer}");
                assert!(answer.contains("did not arrive"), "{uri}: {answer}");
                assert!(start.elapsed() >= BODY_TIMEOUT);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_does_not_read_its_answer_is_cut() {
        use tokio::io::AsyncWriteExt;

        let state = Arc::new(state(None, PathBuf::new()));
        // Smaller than the answer.
        let (mut client, server) = tokio::io::duplex(1024);
        let serve = serve_connection(server, LOCAL, state, HEADER_TIMEOUT, None, slot());
        let serve = tokio::task::spawn(serve);
        client
            .write_all(b"GET /dashboard/app.js HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let ended = tokio::time::timeout(3 * WRITE_TIMEOUT, serve).await;
        ended.expect("cut in time").unwrap();
    }

    #[tokio::test]
    async fn a_connection_that_does_not_send_its_request_head_is_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let state = Arc::new(state(None, PathBuf::new()));
        let serve = |timeout: Duration| {
            let (client, server) = tokio::io::duplex(4096);
            let serve = serve_connection(server, LOCAL, Arc::clone(&state), timeout, None, slot());
            tokio::task::spawn(serve);
            client
        };
        let mut answer = Vec::new();

        // Half a request head, then nothing.
        let mut slow = serve(Duration::from_millis(100));
        slow.write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(10), slow.read_to_end(&mut answer));
        closed.await.expect("closed in time").unwrap();
        assert!(!answer.starts_with(b"HTTP/1.1 200"), "no request was sent");

        // A whole one in time is answered.
        let mut prompt = serve(Duration::from_secs(30));
        prompt
            .write_all(b"GET /status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        answer.clear();
        prompt.read_to_end(&mut answer).await.unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 200"));
    }

    /// Sends `raw`, a whole request that closes the connection, on a
    /// connection from `peer` and returns the answer as text. A write the
    /// server no longer reads does not fail the test.
    async fn exchange(state: &Arc<AdminState>, peer: Peer, raw: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, server) = tokio::io::duplex(4096);
        let serve = serve_connection(
            server,
            peer,
            Arc::clone(state),
            HEADER_TIMEOUT,
            None,
            slot(),
        );
        tokio::task::spawn(serve);
        let (mut reader, mut writer) = tokio::io::split(client);
        tokio::task::spawn(async move { writer.write_all(&raw).await });
        let mut answer = Vec::new();
        reader.read_to_end(&mut answer).await.unwrap();
        String::from_utf8_lossy(&answer).into_owned()
    }

    /// A request of `method` for `uri` from this machine with `headers`
    /// (`Name: value` lines) that closes the connection.
    fn raw(method: &str, uri: &str, headers: &str) -> Vec<u8> {
        format!("{method} {uri} HTTP/1.1\r\nHost: localhost\r\n{headers}Connection: close\r\n\r\n")
            .into_bytes()
    }

    /// The value of the header `name` (lowercase) of a raw answer.
    fn header_of<'a>(answer: &'a str, name: &str) -> Option<&'a str> {
        let head = answer.split("\r\n\r\n").next()?;
        head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    #[test]
    fn every_answer_is_neither_stored_nor_sniffed_and_has_hsts_when_asked() {
        for hsts in [false, true] {
            for answer in [
                json_response(StatusCode::OK, &json!({})),
                error(StatusCode::NOT_FOUND, "no"),
                dashboard_redirect("/"),
            ] {
                let answer = finish(answer, hsts);
                let headers = answer.headers();
                assert_eq!(headers[header::CACHE_CONTROL], "no-store");
                assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
                assert_eq!(
                    headers.get(header::STRICT_TRANSPORT_SECURITY).is_some(),
                    hsts
                );
            }
        }
        // The dashboard keeps its own caching.
        let page = finish(dashboard(UI_INDEX, "text/html"), true);
        assert_eq!(page.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(
            page.headers()[header::STRICT_TRANSPORT_SECURITY],
            "max-age=31536000"
        );
    }

    #[test]
    fn hsts_is_not_sent_to_localhost_or_an_address() {
        let to = |host: &str| {
            let request = Request::builder().header(header::HOST, host);
            sends_hsts(&request.body(()).unwrap())
        };
        for host in [
            "localhost",
            "localhost:81",
            "LocalHost.",
            "admin.localhost:81",
            "127.0.0.1:81",
            "10.0.0.5",
            "[::1]:81",
            "[2001:db8::1]",
        ] {
            assert!(!to(host), "{host}");
        }
        for host in [
            "rxh.example",
            "rxh.example:81",
            "localhost.example",
            "mylocalhost",
        ] {
            assert!(to(host), "{host}");
        }
    }

    #[tokio::test]
    async fn hsts_over_tls_depends_on_the_host() {
        let state = Arc::new(state(None, PathBuf::new()));
        let tls = Peer { tls: true, ..LOCAL };
        let with_host = |host: &str| {
            format!("GET /healthz HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .into_bytes()
        };
        let answer = exchange(&state, tls, with_host("rxh.example")).await;
        assert_eq!(
            header_of(&answer, "strict-transport-security"),
            Some("max-age=31536000")
        );
        for host in ["localhost:81", "127.0.0.1:81"] {
            let answer = exchange(&state, tls, with_host(host)).await;
            assert_eq!(
                header_of(&answer, "strict-transport-security"),
                None,
                "{host}"
            );
        }
        // Never over plain HTTP.
        let answer = exchange(&state, LOCAL, with_host("rxh.example")).await;
        assert_eq!(header_of(&answer, "strict-transport-security"), None);
    }

    #[tokio::test]
    async fn healthz_answers_anybody_ok_until_the_listeners_shut_down() {
        let state = Arc::new(state(Some("0123456789abcdef"), PathBuf::new()));
        let (shutdown, receiver) = tokio::sync::watch::channel(State::Listening);
        let mut server = listener("127.0.0.1:8080", &[]);
        server.state = receiver;
        state.current.write().unwrap().servers.push(server);
        // No token, another machine, a `Host` that is not this one: `ok`.
        for (peer, request) in [
            (REMOTE, raw("GET", "/healthz", "")),
            (LOCAL, raw("GET", "/healthz/", "")),
            (
                REMOTE,
                b"GET /healthz HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"
                    .to_vec(),
            ),
        ] {
            let answer = exchange(&state, peer, request).await;
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert_eq!(
                header_of(&answer, "content-type"),
                Some("text/plain; charset=utf-8")
            );
            assert!(answer.ends_with("\r\n\r\nok"), "{answer}");
        }
        let head = exchange(&state, REMOTE, raw("HEAD", "/healthz", "")).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let post = exchange(&state, REMOTE, raw("POST", "/healthz", "")).await;
        assert!(post.starts_with("HTTP/1.1 405"), "{post}");

        shutdown.send_replace(State::ShuttingDown(ShutdownState::PendingConnections(1)));
        let answer = exchange(&state, REMOTE, raw("GET", "/healthz", "")).await;
        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
        shutdown.send_replace(State::ShuttingDown(ShutdownState::Done));
        let answer = exchange(&state, REMOTE, raw("GET", "/healthz", "")).await;
        assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    }

    #[tokio::test]
    async fn head_on_the_provider_routes_starts_nothing() {
        let state = Arc::new(state(None, PathBuf::new()));
        for uri in [
            "/auth/oidc/login",
            "/auth/oidc/callback?code=c&state=s",
            "/auth/oidc/log%69n",
        ] {
            let head = exchange(&state, LOCAL, raw("HEAD", uri, "")).await;
            assert!(head.starts_with("HTTP/1.1 405"), "{uri}: {head}");
            assert_eq!(header_of(&head, "allow"), Some("GET"), "{uri}");
        }
        // `GET` still reaches the route, which has no provider here.
        let get = exchange(&state, LOCAL, raw("GET", "/auth/oidc/login", "")).await;
        assert!(!get.starts_with("HTTP/1.1 405"), "{get}");
    }

    #[tokio::test]
    async fn head_is_answered_as_get_without_the_body() {
        let state = Arc::new(state(None, PathBuf::new()));
        for uri in ["/status", "/dashboard", "/dashboard/app.css"] {
            let get = exchange(&state, LOCAL, raw("GET", uri, "")).await;
            let head = exchange(&state, LOCAL, raw("HEAD", uri, "")).await;
            assert!(head.starts_with("HTTP/1.1 200"), "{uri}: {head}");
            assert!(head.ends_with("\r\n\r\n"), "no body: {head}");
            for name in ["content-type", "content-length"] {
                assert_eq!(
                    header_of(&head, name),
                    header_of(&get, name),
                    "{uri} {name}"
                );
            }
        }
        // Nobody gets what `GET` gives anybody: the page, not a `401`.
        let head = exchange(&state, REMOTE, raw("HEAD", "/dashboard", "")).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let head = exchange(&state, REMOTE, raw("HEAD", "/status", "")).await;
        assert!(head.starts_with("HTTP/1.1 401"), "{head}");
        // A browser opening the address with `HEAD` is sent to the page too.
        let accept = "Accept: text/html\r\n";
        let head = exchange(&state, LOCAL, raw("HEAD", "/", accept)).await;
        assert_eq!(header_of(&head, "location"), Some("dashboard"), "{head}");
    }

    #[test]
    fn a_route_lists_its_methods_and_head_with_get() {
        assert_eq!(allowed_methods("status"), ["GET"]);
        assert_eq!(
            allowed_methods("pools/api/upstreams"),
            ["POST", "PUT", "DELETE"]
        );
        // `PATCH config/{}/{}` is only on a section, as the router has it.
        assert_eq!(allowed_methods("config/files/0"), ["PUT"]);
        assert_eq!(allowed_methods("config/entities/server"), ["POST"]);
        assert_eq!(
            allowed_methods("config/entities/server/web"),
            ["PUT", "DELETE"]
        );
        assert_eq!(allowed_methods("config/upstream/api"), ["PATCH"]);
        assert_eq!(allowed_methods("config/upstre%61m/api"), ["PATCH"]);
        assert!(allowed_methods("config/nope/api").is_empty());
        assert!(allowed_methods("nope").is_empty());
        assert!(allowed_methods("status/more").is_empty());
        let answer = method_not_allowed(&Method::POST, "status", &allowed_methods("status"));
        assert_eq!(answer.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(answer.headers()[header::ALLOW], "GET, HEAD");
    }

    #[tokio::test]
    async fn a_method_a_route_does_not_have_is_405_for_anybody() {
        let state = Arc::new(state(None, PathBuf::new()));
        for peer in [LOCAL, REMOTE] {
            let answer = exchange(&state, peer, raw("DELETE", "/status", "")).await;
            assert!(answer.starts_with("HTTP/1.1 405"), "{answer}");
            assert_eq!(header_of(&answer, "allow"), Some("GET, HEAD"));
            let answer = exchange(&state, peer, raw("GET", "/auth/login", "")).await;
            assert_eq!(header_of(&answer, "allow"), Some("POST"), "{answer}");
        }
        // No route at all is still for administrators.
        let answer = exchange(&state, REMOTE, raw("GET", "/nope", "")).await;
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
        let answer = exchange(&state, LOCAL, raw("GET", "/nope", "")).await;
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_413_before_100_continue() {
        let state = Arc::new(state(None, PathBuf::new()));
        // Declared too long: refused before the client sends it.
        let declared = format!(
            "Content-Length: {}\r\nExpect: 100-continue\r\n",
            MAX_BODY + 1
        );
        let answer = exchange(
            &state,
            LOCAL,
            raw("POST", "/pools/api/upstreams", &declared),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
        assert!(!answer.contains("100 Continue"), "{answer}");

        // Chunked: refused once the limit is passed.
        let mut chunked = raw("POST", "/load", "Transfer-Encoding: chunked\r\n");
        let chunk = vec![b'#'; MAX_CONFIG_BODY + 1];
        chunked.extend(format!("{:x}\r\n", chunk.len()).into_bytes());
        chunked.extend(chunk);
        chunked.extend(b"\r\n0\r\n\r\n");
        let answer = exchange(&state, LOCAL, chunked).await;
        assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
        assert!(answer.contains("the body is larger than"), "{answer}");
    }

    #[test]
    fn the_redirect_to_the_page_is_relative_to_the_path_it_comes_from() {
        for (path, location) in [
            ("/", "dashboard"),
            ("//", "../dashboard"),
            ("/dashboard/", "../dashboard"),
            ("//dashboard", "../dashboard"),
            ("/dashboard//", "../../dashboard"),
        ] {
            let answer = dashboard_redirect(path);
            assert_eq!(answer.status(), StatusCode::PERMANENT_REDIRECT);
            assert_eq!(answer.headers()[header::LOCATION], location, "{path}");
        }
    }

    #[test]
    fn the_dashboard_sends_no_referrer() {
        for (body, content_type) in [
            (UI_INDEX, "text/html; charset=utf-8"),
            (UI_SCRIPT, "text/javascript; charset=utf-8"),
        ] {
            let page = dashboard(body, content_type);
            assert_eq!(page.headers()[header::REFERRER_POLICY], "no-referrer");
        }
    }

    /// A TLS connection from another machine.
    pub(crate) const REMOTE: Peer = Peer {
        local: false,
        tls: true,
        address: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 8))),
    };

    /// The state of a daemon that listens on every address, with the users
    /// file `users`.
    pub(crate) fn state(token: Option<&str>, users: PathBuf) -> AdminState {
        let config = Config::default();
        let registry = Registry::build(&config).unwrap();
        let (control, _) = mpsc::channel(1);
        AdminState {
            started: Instant::now(),
            config_path: None,
            listen: AdminListen::Tcp("0.0.0.0:2019".parse().unwrap()),
            socket: None,
            token: token.map(str::to_owned),
            tls: None,
            current: RwLock::new(Current {
                config: Arc::new(config),
                registry: Arc::new(registry),
                servers: Vec::new(),
                provided: Arc::new([]),
                acme: None,
            }),
            started_with: Arc::new(Config::default()),
            control,
            saving: tokio::sync::Mutex::new(()),
            hashing: hashing_permits(),
            access: Store::open(users),
            sessions: Sessions::new(),
            oidc: None,
        }
    }

    #[tokio::test]
    async fn a_remote_peer_with_a_loopback_host_is_nobody() {
        let open = state(None, PathBuf::new());
        for host in ["localhost:2019", "127.0.0.1:2019", "0.0.0.0:2019"] {
            let forged = request(host, None);
            assert!(matches!(caller(&forged, &open, LOCAL), Caller::Local));
            let nobody = caller(&forged, &open, REMOTE);
            assert!(matches!(nobody, Caller::Nobody), "{host}");
            assert!(!nobody.is_admin());
            assert_eq!(nobody.scope(), Scope::Grants(Vec::new()));
            // Refused on a route for administrators, served the sign-in.
            let refused = gate(&forged, &open, REMOTE, &nobody, Audience::Admin).unwrap();
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
            assert!(!refused.headers().contains_key(header::WWW_AUTHENTICATE));
            let refused = gate(&forged, &open, REMOTE, &nobody, Audience::Caller).unwrap();
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
            assert!(gate(&forged, &open, REMOTE, &nobody, Audience::Anyone).is_none());
        }
        let same_origin = request("localhost:2019", Some("http://localhost:2019"));
        assert!(matches!(
            caller(&same_origin, &open, REMOTE),
            Caller::Nobody
        ));
    }

    #[tokio::test]
    async fn the_token_comes_first_and_a_local_request_last() {
        let directory = tempfile::tempdir().unwrap();
        let users = directory.path().join("users.toml");
        let with = |authorization: Option<&str>, cookie: Option<&str>| {
            let mut builder = Request::builder().header(header::HOST, "localhost:2019");
            if let Some(authorization) = authorization {
                builder = builder.header(header::AUTHORIZATION, authorization);
            }
            if let Some(cookie) = cookie {
                builder = builder.header(header::COOKIE, format!("rxh_session={cookie}"));
            }
            builder.body(()).unwrap()
        };

        let closed = state(Some("0123456789abcdef"), users.clone());
        closed
            .access
            .change(|access| access.add_user("luis", "password-luis", &[]))
            .unwrap();
        let hash = closed.access.read().user[0].password.clone();
        let id = closed.sessions.create("luis", None, Some(&hash));
        let bearer = Some("Bearer 0123456789abcdef");
        assert!(matches!(
            caller(&with(bearer, Some(&id)), &closed, REMOTE),
            Caller::Token
        ));
        // With a token configured, being local is nothing.
        assert!(matches!(
            caller(&with(None, None), &closed, LOCAL),
            Caller::Nobody
        ));
        assert!(matches!(
            caller(&with(Some("Bearer wrong"), None), &closed, LOCAL),
            Caller::Nobody
        ));
        let user = caller(&with(Some("Bearer wrong"), Some(&id)), &closed, REMOTE);
        assert!(
            matches!(&user, Caller::User { name, scope, session, oidc: false }
                if name == "luis" && !scope.is_admin() && *session == id)
        );
        assert_eq!(user.label(), "luis");
        assert!(!user.is_admin());

        // Without a token a session still comes before the local rule.
        let open = state(None, users);
        let id = open.sessions.create("luis", None, Some(&hash));
        assert!(matches!(
            caller(&with(None, Some(&id)), &open, LOCAL),
            Caller::User { .. }
        ));
        assert!(matches!(
            caller(&with(None, Some("no-such-session")), &open, LOCAL),
            Caller::Local
        ));
        // A session of a user that is not in the file is nobody's, also on
        // the machine.
        let gone = open.sessions.create("eva", None, None);
        assert!(matches!(
            caller(&with(None, Some(&gone)), &open, LOCAL),
            Caller::Nobody
        ));
        // Roles a session carries need no user in the file.
        let carried = open
            .sessions
            .create("eva", Some(vec![String::from("admin")]), None);
        assert!(caller(&with(None, Some(&carried)), &open, REMOTE).is_admin());

        // A user of the provider named like a user of the file is not that
        // user: it has the roles its session carries, and its own label.
        open.access
            .change(|access| access.set_roles("luis", &[String::from("admin")]))
            .unwrap();
        let provided = open
            .sessions
            .create("luis", Some(vec![String::from("viewer")]), None);
        let user = caller(&with(None, Some(&provided)), &open, REMOTE);
        assert!(matches!(&user, Caller::User { name, oidc: true, .. } if name == "luis"));
        assert!(!user.is_admin());
        assert_eq!(user.label(), "\"luis\" (oidc)");
        // A name of the provider may hold what a log line should not.
        assert_eq!(
            user_label("eve\u{2028}\u{202e}\"", /* oidc= */ true),
            "\"eve\\u{2028}\\u{202e}\\\"\" (oidc)"
        );
    }

    #[tokio::test]
    async fn a_password_changed_outside_the_daemon_ends_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let users = directory.path().join("users.toml");
        let closed = state(Some("0123456789abcdef"), users.clone());
        closed
            .access
            .change(|access| access.add_user("luis", "password-luis", &[]))
            .unwrap();
        let hash = closed.access.read().user[0].password.clone();
        let id = closed.sessions.create("luis", None, Some(&hash));
        let sent = Request::builder()
            .header(header::HOST, "localhost:2019")
            .header(header::COOKIE, format!("rxh_session={id}"))
            .body(())
            .unwrap();
        assert!(matches!(
            caller(&sent, &closed, REMOTE),
            Caller::User { .. }
        ));

        // Another process, `rxh user passwd` say, writes the file.
        Store::open(users)
            .change(|access| access.set_password("luis", "another-password"))
            .unwrap();
        assert!(matches!(caller(&sent, &closed, REMOTE), Caller::Nobody));
        assert!(closed.sessions.get(&id).is_none(), "the session ended");
    }

    #[tokio::test]
    async fn a_sign_in_from_the_page_of_another_site_is_refused() {
        let closed = state(Some("0123456789abcdef"), PathBuf::new());
        let post = |origin: Option<&str>| {
            let mut sent = request("rxh.example:2019", origin);
            *sent.method_mut() = Method::POST;
            sent
        };
        let answer = |sent: &Request<()>, caller: &Caller| {
            gate(sent, &closed, REMOTE, caller, Audience::Anyone).map(|refused| refused.status())
        };
        for caller in [Caller::Nobody, Caller::Token] {
            // `curl` sends no `Origin`, the page sends its own.
            assert_eq!(answer(&post(None), &caller), None);
            assert_eq!(
                answer(&post(Some("https://rxh.example:2019")), &caller),
                None
            );
            for origin in ["https://evil.example", "null", "https://rxh.example"] {
                assert_eq!(
                    answer(&post(Some(origin)), &caller),
                    Some(StatusCode::FORBIDDEN),
                    "{origin}"
                );
            }
        }
        // Reading the page and the session from anywhere changes nothing.
        let read = request("rxh.example:2019", Some("https://evil.example"));
        assert_eq!(answer(&read, &Caller::Nobody), None);
    }

    #[tokio::test]
    async fn a_cookie_counts_only_over_tls_or_from_this_machine() {
        let directory = tempfile::tempdir().unwrap();
        let closed = state(
            Some("0123456789abcdef"),
            directory.path().join("users.toml"),
        );
        closed
            .access
            .change(|access| access.add_user("ana", "password-ana", &[String::from("admin")]))
            .unwrap();
        let hash = closed.access.read().user[0].password.clone();
        let id = closed.sessions.create("ana", None, Some(&hash));
        let sent = Request::builder()
            .header(header::HOST, "rxh.example:2019")
            .header(header::COOKIE, format!("rxh_session={id}"))
            .body(())
            .unwrap();
        let plain = Peer {
            tls: false,
            ..REMOTE
        };
        assert!(!plain.may_hold_session());
        assert!(matches!(caller(&sent, &closed, plain), Caller::Nobody));
        assert!(matches!(
            caller(&sent, &closed, REMOTE),
            Caller::User { .. }
        ));
        assert!(matches!(caller(&sent, &closed, LOCAL), Caller::User { .. }));
    }

    #[test]
    fn the_setup_code_is_logged_only_where_it_works_and_while_no_user_exists() {
        // TLS, a token, a socket, a user: is the code written to the log?
        for (has_tls, has_token, has_socket, has_user, logged) in [
            (true, false, false, false, true),
            (true, false, false, true, false),
            (true, true, false, false, false),
            (true, true, false, true, false),
            (false, false, false, false, false),
            (false, false, false, true, false),
            (false, true, false, false, false),
            (false, true, false, true, false),
            (false, false, true, false, true),
            (false, false, true, true, false),
            (false, true, true, false, false),
        ] {
            assert_eq!(
                announces_setup_code(has_tls, has_token, has_socket, has_user),
                logged,
                "tls {has_tls}, token {has_token}, socket {has_socket}, user {has_user}"
            );
        }
    }

    #[test]
    fn setup_with_code_needs_tls_or_a_socket_and_no_token() {
        let plain = Peer {
            tls: false,
            ..REMOTE
        };
        let open = |peer, has_token, has_socket| code_opens_setup(peer, has_token, has_socket);
        assert!(open(REMOTE, false, false));
        assert!(!open(REMOTE, true, false));
        assert!(!open(plain, false, false));
        // Plain HTTP on the machine: a local request needs no code, and one
        // that is not local (a page of another site) must not use it.
        assert!(!open(LOCAL, false, false));
        assert!(!open(LOCAL, true, false));
        // With `[admin] socket` a local TCP request is no administrator: the
        // code opens setup there, never from another machine over plain HTTP.
        assert!(open(LOCAL, false, true));
        assert!(!open(LOCAL, true, true));
        assert!(!open(plain, false, true));
    }

    #[test]
    fn a_route_outside_the_table_is_for_administrators() {
        let of = |method: Method, path: &str| audience(&method, path);
        assert_eq!(of(Method::GET, "dashboard"), Audience::Anyone);
        assert_eq!(of(Method::GET, "auth/session"), Audience::Anyone);
        assert_eq!(of(Method::POST, "auth/login"), Audience::Anyone);
        assert_eq!(of(Method::POST, "auth/logout"), Audience::Anyone);
        assert_eq!(of(Method::PUT, "auth/password"), Audience::Caller);
        assert_eq!(of(Method::GET, "pools/api"), Audience::Admin);
        // Another method, a longer or shorter path, another spelling.
        for (method, path) in [
            (Method::POST, "dashboard"),
            (Method::GET, "auth/login"),
            (Method::DELETE, "auth/session"),
            (Method::GET, "auth/session/x"),
            (Method::GET, "auth"),
            (Method::GET, "dashboard//app.css"),
            (Method::GET, "auth/%73ession"),
            (Method::GET, "AUTH/SESSION"),
            (Method::GET, "nope"),
        ] {
            assert_eq!(of(method.clone(), path), Audience::Admin, "{method} {path}");
        }
    }

    #[test]
    fn every_route_of_the_router_is_in_the_table() {
        // The arms of the router, read from this file: `(&Method::GET, [] |
        // ["pools", name]) =>` is `GET ""` and `GET "pools/{}"`.
        let source = include_str!("admin.rs");
        let router = source.split("#[cfg(test)]").next().unwrap();
        let mut routed: Vec<(String, String)> = Vec::new();
        for line in router.lines() {
            let Some(arm) = line.trim().strip_prefix("(&Method::") else {
                continue;
            };
            let (methods, patterns) = arm.split_once(", ").unwrap();
            let patterns = patterns.split(") ").next().unwrap();
            for method in methods.split(" | ") {
                let method = method.trim_start_matches("&Method::");
                for pattern in patterns.split(" | ") {
                    let inner = pattern.trim_matches(['[', ']']);
                    let segments: Vec<&str> = inner
                        .split(", ")
                        .map(|segment| match segment.strip_prefix('"') {
                            Some(literal) => literal.trim_end_matches('"'),
                            None if segment.is_empty() => "",
                            None => "{}",
                        })
                        .collect();
                    routed.push((method.to_owned(), segments.join("/")));
                }
            }
        }
        assert!(routed.len() > 30, "the scan must find the arms: {routed:?}");
        for (method, path) in &routed {
            assert!(
                ROUTES
                    .iter()
                    .any(|(listed, pattern, _)| listed == method && pattern == path),
                "{method} /{path} is routed and missing from ROUTES"
            );
        }
        // And the table lists nothing the router does not have, which would
        // also mean that the scan missed an arm.
        for (index, (method, path, _)) in ROUTES.iter().enumerate() {
            assert!(
                routed
                    .iter()
                    .any(|(routed_method, routed_path)| routed_method == method
                        && routed_path == path),
                "{method} /{path} is in ROUTES and not routed"
            );
            assert!(
                !ROUTES[..index]
                    .iter()
                    .any(|(other, pattern, _)| other == method && pattern == path),
                "{method} /{path} is in ROUTES twice"
            );
        }
    }

    #[test]
    fn a_cookie_request_that_changes_something_needs_its_own_origin() {
        let own = |host: &str, origin: &str| origin_is_host(&request(host, Some(origin)));
        assert!(own("rxh.example:2019", "https://rxh.example:2019"));
        assert!(own("localhost:2019", "http://LOCALHOST:2019"));
        assert!(!own("rxh.example:2019", "https://evil.example"));
        assert!(!own("rxh.example:2019", "https://rxh.example"));
        assert!(!own("rxh.example:2019", "https://rxh.example:2019/"));
        assert!(!own("rxh.example:2019", "null"));
        assert!(!own("rxh.example:2019", "rxh.example:2019"));
        assert!(!origin_is_host(&request("rxh.example:2019", None)));
        assert!(!origin_is_host(&Request::new(())));
    }

    #[test]
    fn plain_http_from_another_machine_is_redirected_on_a_tls_listener() {
        for local in [true, false] {
            assert_eq!(Opening::of(0x16, local), Opening::Tls);
        }
        // `G` of `GET`, and a byte that starts neither protocol.
        for first in [b'G', 0x00, 0x15, 0x17, 0x80] {
            assert_eq!(Opening::of(first, /* local= */ true), Opening::Plain);
            assert_eq!(Opening::of(first, /* local= */ false), Opening::Redirect);
        }
    }

    /// A plain HTTP request with `Host` (when given) and `Accept`.
    fn opening(method: Method, uri: &str, host: Option<&str>, accept: &str) -> Request<()> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(host) = host {
            builder = builder.header(header::HOST, host);
        }
        builder.header(header::ACCEPT, accept).body(()).unwrap()
    }

    const PAGE: &str = "text/html,application/xhtml+xml,*/*;q=0.8";

    #[test]
    fn a_browser_goes_to_https_where_plain_http_cannot_hold_a_session() {
        // Plain HTTP from this machine to a listener on every address: no
        // session there, so a browser could not sign in.
        let forwarded = forwarded();
        assert!(!forwarded.may_hold_session());
        for method in [Method::GET, Method::HEAD] {
            let page = opening(method, "/dashboard", Some("rxh.example:81"), PAGE);
            assert!(sends_to_https(&page, forwarded));
            // On a loopback listener the browser signs in over plain HTTP.
            assert!(!sends_to_https(&page, LOCAL));
        }
        // The CLI and `curl`, and requests that are not a page, are served.
        for accept in ["application/json", "*/*", ""] {
            let api = opening(Method::GET, "/status", Some("rxh.example:81"), accept);
            assert!(!sends_to_https(&api, forwarded), "{accept}");
        }
        let post = opening(Method::POST, "/auth/login", Some("rxh.example:81"), PAGE);
        assert!(!sends_to_https(&post, forwarded));
    }

    #[test]
    fn the_redirect_to_https_keeps_host_path_and_query() {
        let local: SocketAddr = "10.88.0.5:81".parse().unwrap();
        let location = |uri: &str, host: Option<&str>| {
            let response = https_redirect(&opening(Method::GET, uri, host, PAGE), local);
            assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
            response.headers()[header::LOCATION]
                .to_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            location("/dashboard?tab=hosts", Some("rxh.example:8081")),
            "https://rxh.example:8081/dashboard?tab=hosts"
        );
        assert_eq!(location("/", Some("rxh.example")), "https://rxh.example/");
        assert_eq!(
            location("/status", Some("192.0.2.7:81")),
            "https://192.0.2.7:81/status"
        );
        assert_eq!(
            location("/status", Some("[2001:db8::7]:81")),
            "https://[2001:db8::7]:81/status"
        );
        assert_eq!(
            location("/status", Some("my_host.lan:81")),
            "https://my_host.lan:81/status"
        );
        // An absolute URI keeps only its path.
        assert_eq!(
            location("http://other.example:81/dashboard", Some("rxh.example:81")),
            "https://rxh.example:81/dashboard"
        );
        assert_eq!(
            location("*", Some("rxh.example:81")),
            "https://rxh.example:81/"
        );

        // No `Host`, or one that is not a host and a port: the address the
        // connection came to, never the header.
        assert_eq!(
            location("/dashboard", None),
            "https://10.88.0.5:81/dashboard"
        );
        for host in [
            "",
            ":81",
            "evil.example/path",
            "evil.example?x",
            "evil.example#x",
            "user@evil.example",
            "evil.example:81:82",
            "evil.example:",
            "evil.example:+81",
            "evil.example:65536",
            "evil.example:http",
            "evil example",
            "evil.example\\x",
            "[evil.example]:81",
            "[2001:db8::7",
            "[2001:db8::7]x",
            "%65vil.example",
        ] {
            assert_eq!(
                location("/dashboard", Some(host)),
                "https://10.88.0.5:81/dashboard",
                "{host:?}"
            );
        }
        let mapped: SocketAddr = "[::ffff:10.88.0.5]:81".parse().unwrap();
        let response = https_redirect(&opening(Method::GET, "/", None, PAGE), mapped);
        assert_eq!(
            response.headers()[header::LOCATION],
            "https://10.88.0.5:81/"
        );
    }

    #[tokio::test]
    async fn plain_http_from_another_machine_gets_only_a_redirect_and_is_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let local: SocketAddr = "192.0.2.7:81".parse().unwrap();
        let (mut client, server) = tokio::io::duplex(4096);
        tokio::task::spawn(serve_redirects(server, local, HEADER_TIMEOUT));
        // A token and a second request on the same connection.
        client
            .write_all(
                b"GET /config?x=1 HTTP/1.1\r\nHost: rxh.example:81\r\n\
                  Authorization: Bearer secret\r\n\r\n\
                  GET /status HTTP/1.1\r\nHost: rxh.example:81\r\n\r\n",
            )
            .await
            .unwrap();
        let mut answer = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut answer));
        read.await.expect("closed after the answer").unwrap();
        let answer = String::from_utf8(answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 308"), "{answer}");
        assert!(
            answer.contains("location: https://rxh.example:81/config?x=1\r\n"),
            "{answer}"
        );
        assert!(answer.contains("connection: close"), "{answer}");
        assert_eq!(answer.matches("HTTP/1.1").count(), 1, "{answer}");
        assert!(answer.ends_with("\r\n\r\n"), "no body: {answer}");

        // A head that does not arrive in time gets nothing.
        let (mut slow, server) = tokio::io::duplex(4096);
        let limit = Duration::from_millis(100);
        tokio::task::spawn(serve_redirects(server, local, limit));
        slow.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        let mut answer = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(10), slow.read_to_end(&mut answer));
        read.await.expect("closed in time").unwrap();
        assert!(!answer.starts_with(b"HTTP/1.1 308"), "no request was sent");
    }

    /// The acceptor of a new certificate, and an accepted connection to it
    /// with its client end.
    async fn tls_listener() -> (TlsAcceptor, TcpStream, TcpStream) {
        let generated =
            rcgen::generate_simple_self_signed(vec![String::from("localhost")]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = (dir.path().join("admin.pem"), dir.path().join("admin.key"));
        std::fs::write(&cert, generated.cert.pem()).unwrap();
        std::fs::write(&key, generated.signing_key.serialize_pem()).unwrap();
        let tls = AdminTls::from_files(cert.to_str().unwrap(), key.to_str().unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        (tls.acceptor, accepted, client)
    }

    #[tokio::test]
    async fn a_silent_connection_to_a_tls_listener_is_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let limit = Duration::from_millis(100);
        // Nothing sent, then a handshake that stops after its first byte.
        for sent in [&b""[..], &[0x16][..]] {
            let (acceptor, accepted, mut client) = tls_listener().await;
            client.write_all(sent).await.unwrap();
            let started = Instant::now();
            let opened = open(accepted, &acceptor, /* local= */ true, limit).await;
            assert!(opened.is_none(), "{sent:?}");
            assert!(
                started.elapsed() >= limit,
                "{sent:?}: closed before the limit"
            );
            let mut rest = Vec::new();
            let read = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut rest))
                .await
                .expect("the daemon closes the connection");
            assert!(matches!(read, Ok(0) | Err(_)), "{sent:?}: {read:?}");
        }

        // A client that speaks in time is served.
        let (acceptor, accepted, mut client) = tls_listener().await;
        client
            .write_all(b"GET /status HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let opened = open(accepted, &acceptor, /* local= */ true, limit).await;
        assert!(matches!(opened, Some(Opened::Plain(_))));
        let (acceptor, accepted, mut client) = tls_listener().await;
        client
            .write_all(b"GET /status HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let opened = open(accepted, &acceptor, /* local= */ false, limit).await;
        assert!(
            matches!(opened, Some(Opened::Redirect(_))),
            "plain HTTP from another machine"
        );
    }

    #[test]
    fn only_loopback_hosts_are_allowed() {
        let tcp = AdminListen::Tcp("127.0.0.1:2019".parse().unwrap());
        let unix = AdminListen::Unix(PathBuf::from("/run/rxh/admin.sock"));
        for listen in [&tcp, &unix] {
            let local = |host: &str, origin: Option<&str>| {
                is_local_request(&request(host, origin), listen, LOCAL)
            };
            for host in [
                "localhost",
                "localhost:2019",
                "LocalHost:2019",
                "127.0.0.1:2019",
                "[::1]:2019",
            ] {
                assert!(local(host, None), "{host}");
            }
            for host in [
                "evil.example",
                "evil.example:2019",
                "127.0.0.1.evil.example",
                "localhost.evil.example:2019",
                "",
            ] {
                assert!(!local(host, None), "{host}");
            }
            assert!(
                is_local_request(&Request::new(()), listen, LOCAL),
                "no Host"
            );
        }

        // The address of a TCP listener is a name of the API, on TCP only.
        let wide = AdminListen::Tcp("10.0.0.5:2019".parse().unwrap());
        assert!(is_local_request(
            &request("10.0.0.5:2019", None),
            &wide,
            LOCAL
        ));
        assert!(!is_local_request(
            &request("10.0.0.5:2019", None),
            &tcp,
            LOCAL
        ));
        assert!(!is_local_request(
            &request("10.0.0.5:2019", None),
            &unix,
            LOCAL
        ));
    }

    #[test]
    fn an_origin_must_be_the_host_of_the_request() {
        let tcp = AdminListen::Tcp("127.0.0.1:2019".parse().unwrap());
        let unix = AdminListen::Unix(PathBuf::from("/run/rxh/admin.sock"));
        for listen in [&tcp, &unix] {
            let local = |host: &str, origin: &str| {
                is_local_request(&request(host, Some(origin)), listen, LOCAL)
            };
            assert!(local("localhost:2019", "http://localhost:2019"));
            assert!(local("127.0.0.1:2019", "http://127.0.0.1:2019"));
            assert!(local("[::1]:2019", "http://[::1]:2019"));
            assert!(local("localhost", "http://localhost"));
            assert!(local("localhost:2019", "HTTP://LOCALHOST:2019"));
            // A tunnel on a port that is not the one the daemon listens on.
            assert!(local("localhost:8080", "http://localhost:8080"));

            // Another site, and another web server of this machine.
            assert!(!local("localhost:2019", "https://evil.example"));
            assert!(!local("localhost:2019", "http://localhost:3000"));
            assert!(!local("localhost:2019", "http://localhost"));
            assert!(!local("localhost", "http://localhost:2019"));
            assert!(!local("localhost:2019", "http://127.0.0.1:2019"));
            // The same origin, but not of this machine.
            assert!(!local("evil.example", "http://evil.example"));
            // Not an origin.
            assert!(!local("localhost:2019", "null"));
            assert!(!local("localhost:2019", ""));
            assert!(!local("localhost:2019", "localhost:2019"));
            assert!(!local("localhost:2019", "http://localhost:2019/"));
            assert!(!local("localhost:2019", "http://user@localhost:2019"));

            // Nothing to compare the origin with.
            let mut no_host = Request::new(());
            no_host.headers_mut().insert(
                header::ORIGIN,
                header::HeaderValue::from_static("http://localhost:2019"),
            );
            assert!(!is_local_request(&no_host, listen, LOCAL));
        }
    }
}
