//! One listening socket and the connections it accepts.
//!
//! A `[[server]]` with several `listen` addresses becomes several [`Server`]
//! values, and HTTP servers listing the same address share one [`Server`]
//! (see [`crate::Master`]). Each one accepts connections, limits them
//! to `max_connections`, and on shutdown stops accepting, lets open
//! connections finish (up to `grace_period`) and reports progress through
//! [`State`].

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use hyper::header::HeaderValue;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use rxh_core::config::{Action, Config, ConfigError, Pattern, Protocol, ProxyProtocol};
use rxh_core::net::{self, IpNet};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use crate::acme;
use crate::descriptors;
use crate::error::Error;
use crate::geoip::CountryLists;
use crate::http::headers;
use crate::http::sending::StreamExecutor;
use crate::http::service::{Activity, Route, Service, Site};
use crate::http3;
use crate::idle;
use crate::l4match::{self, Detected, L4Matcher, Rewind};
use crate::log::{ListenerLog, Logger};
use crate::master::Listeners;
use crate::metrics;
use crate::ocsp;
use crate::packet_info;
use crate::proxy_protocol;
use crate::registry::Registry;
use crate::stream;
use crate::systemd;
use crate::tcp;
use crate::timeout::{Stamp, Unsent, Watched};
use crate::tls::{self, CertResolver};
use crate::tracer::Tracer;
use crate::udp::{self, UdpSettings};
use crate::upgrade::{self, Lease};

/// Deadline for the TLS handshake when `read_header_timeout` is unset.
pub(crate) const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Deadline for the first request head of an HTTP connection when
/// `read_header_timeout` is unset. Hyper applies the same default to later
/// HTTP/1 request heads.
pub(crate) const DEFAULT_READ_HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest request header section accepted over HTTP/2 and HTTP/3, in bytes:
/// hyper's HTTP/2 default. HTTP/1 has hyper's own read buffer limit.
pub(crate) const MAX_HEADER_LIST_SIZE: u32 = 16 * 1024;

/// Most header lines of an HTTP/1 request, and of an HTTP/1 response of a
/// backend. hyper takes 100, which some sites with many cookies, security
/// policies and tracing fields go over.
pub(crate) const MAX_HEADERS: usize = 256;

/// UDP sessions of a server that does not set `max_connections`. Any datagram
/// can open one, from an address nobody checked.
const DEFAULT_MAX_SESSIONS: usize = 1024;

/// Wait before the next look for idle connections while a client waits for
/// room under `max_connections`.
const NEXT_LOOK: Duration = Duration::from_millis(100);

/// Shortest time between two log lines about a full listener.
const LIMIT_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Current state of a [`Server`].
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum State {
    /// Initialized but not accepting connections yet.
    Starting,

    /// Accepting connections.
    Listening,

    /// `max_connections` reached: new connections wait in the backlog until
    /// one ends, or until an idle one is closed for them on an HTTP server.
    MaxConnectionsReached(usize),

    /// Graceful shutdown in progress.
    ShuttingDown(ShutdownState),
}

/// Progress of a graceful shutdown.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum ShutdownState {
    /// No longer accepting, waiting for this many open connections.
    PendingConnections(usize),

    /// Shutdown complete.
    Done,
}

/// What accepted TCP connections are handed to.
#[derive(Clone)]
enum Handler {
    Http {
        routes: Arc<[Route]>,
        http2: bool,
        tracer: Option<Arc<Tracer>>,
    },
    Tcp {
        routes: Arc<[tcp::Route]>,
        /// Set if picking a route needs the client's first bytes: how many
        /// of them the `regexp` matchers look at.
        sniff: Option<usize>,
        proxy_protocol: Option<ProxyProtocol>,
        limits: tcp::Limits,
    },
}

enum Socket {
    Tcp(Arc<TcpListener>),
    Udp(Arc<UdpSocket>, UdpSettings),
}

/// Shared by every connection task of one server, and by its HTTP/3
/// listener.
pub(crate) struct ConnectionContext {
    handler: Handler,
    tls: Option<TlsAcceptor>,
    pub(crate) log: ListenerLog,
    pub(crate) read_header_timeout: Option<Duration>,
    pub(crate) idle_timeout: Option<Duration>,
    /// Longest time a client may take nothing of an HTTP response.
    pub(crate) send_timeout: Duration,
    /// Read a PROXY header first, from peers in `trusted_proxies` (any peer
    /// if empty).
    proxy_protocol_in: bool,
    trusted_proxies: Vec<IpNet>,
    /// `ip_allow` and `ip_deny` of a `tcp` server, checked on accept. HTTP
    /// servers check theirs per request, after `X-Forwarded-For`.
    ip_allow: Vec<IpNet>,
    ip_deny: Vec<IpNet>,
    /// `country_allow` and `country_deny` of a `tcp` server, checked on
    /// accept like the IP lists.
    countries: CountryLists,
    /// `max_connections_per_ip` and the open connections of each client.
    pub(crate) per_ip: Option<(usize, IpCounts)>,
    match_timeout: Duration,
    /// The open connections of an HTTP server. A `tcp` one lists none: only
    /// the ends of its connections know whether they are idle.
    pub(crate) connections: idle::Connections,
    /// When the log last told that the listener is full.
    limit_logged: Mutex<Option<Instant>>,
    /// The HTTP/3 listener of the same server, to ask for `Alt-Svc`.
    http3: OnceLock<Weak<http3::Listener>>,
    /// Every connection has the context, so the counters of a removed server
    /// last until its last connection ends.
    _counters: metrics::Held,
}

impl ConnectionContext {
    /// Service of one client connection from `peer` to `local`, or `None`
    /// if the server is not an HTTP one. Its requests are counted in
    /// `activity`. `client_subject` is the subject of
    /// the certificate the client presented. `alt_svc` is set for TCP
    /// connections: see [`ConnectionContext::alt_svc`].
    pub(crate) fn http_service(
        &self,
        peer: SocketAddr,
        local: SocketAddr,
        client_subject: Option<HeaderValue>,
        alt_svc: Option<HeaderValue>,
        activity: Arc<Activity>,
    ) -> Option<Service> {
        let Handler::Http { routes, tracer, .. } = &self.handler else {
            return None;
        };
        Some(Service {
            routes: Arc::clone(routes),
            log_name: Arc::clone(&self.log.log_name),
            peer,
            peer_ip: headers::peer_ip_value(peer),
            client_subject,
            local,
            activity,
            logger: Arc::clone(&self.log.logger),
            tracer: tracer.clone(),
            alt_svc,
            places: None,
        })
    }

    /// The `Alt-Svc` value for a new HTTP/1.1 or HTTP/2 connection, if an
    /// HTTP/3 endpoint serves this server now.
    pub(crate) fn alt_svc(&self) -> Option<HeaderValue> {
        self.http3.get()?.upgrade()?.alt_svc()
    }

    /// Closes the HTTP connections idle for longest, if there are idle ones.
    /// Returns whether there were.
    pub(crate) fn close_idle(&self) -> bool {
        let closed = self.connections.close_oldest_idle();
        metrics::global().record_idle_closed(&self.log.server, closed);
        closed > 0
    }

    /// Counts that `max_connections` was reached, and logs it once a minute
    /// at most. Returns whether it did.
    fn note_limit(&self, max_connections: usize) -> bool {
        metrics::global().record_limit_reached(&self.log.server);
        let mut logged = self
            .limit_logged
            .lock()
            .expect("nothing panics while holding the time of the last line");
        if logged.is_some_and(|at| at.elapsed() < LIMIT_LOG_INTERVAL) {
            return false;
        }
        *logged = Some(Instant::now());
        drop(logged);
        let next = match self.handler {
            Handler::Http { .. } => "idle connections are closed for new clients",
            Handler::Tcp { .. } => "new clients wait until a connection ends",
        };
        info!(
            "{} => Reached max connections: {max_connections}, {next}",
            self.log.log_name
        );
        true
    }

    /// A place under `max_connections`. While there is none and a client is
    /// `waiting` for it, idle connections are closed.
    async fn free_place(
        &self,
        permits: &Arc<Semaphore>,
        waiting: impl Fn() -> bool,
    ) -> OwnedSemaphorePermit {
        if let Ok(permit) = Arc::clone(permits).try_acquire_owned() {
            return permit;
        }
        let mut place = std::pin::pin!(Arc::clone(permits).acquire_owned());
        loop {
            if waiting() {
                self.close_idle();
            }
            if let Ok(permit) = tokio::time::timeout(NEXT_LOOK, place.as_mut()).await {
                return permit.expect("the semaphore is never closed");
            }
        }
    }
}

/// Open connections of each client.
type IpCounts = Arc<Mutex<HashMap<IpAddr, usize>>>;

/// One connection counted against `max_connections_per_ip`, until dropped.
pub(crate) struct PerIpSlot {
    counts: IpCounts,
    ip: IpAddr,
}

impl PerIpSlot {
    /// Counts one more connection of `ip`, or `None` if it already has `max`.
    pub(crate) fn acquire(max: usize, counts: &IpCounts, ip: IpAddr) -> Option<Self> {
        let ip = ip.to_canonical();
        let mut map = counts
            .lock()
            .expect("nothing panics while holding the connection counts");
        let count = map.entry(ip).or_insert(0);
        if *count >= max {
            return None;
        }
        *count += 1;
        drop(map);
        Some(Self {
            counts: Arc::clone(counts),
            ip,
        })
    }
}

impl Drop for PerIpSlot {
    fn drop(&mut self) {
        // Dropped during a panic of the connection task too, where a second
        // panic would abort: a poisoned lock is left alone.
        let Ok(mut map) = self.counts.lock() else {
            return;
        };
        if let Some(count) = map.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

/// Places of one TCP connection in `max_connections` and
/// `max_connections_per_ip`, free again once dropped.
pub(crate) struct Places {
    _permit: OwnedSemaphorePermit,
    _slot: Option<PerIpSlot>,
}

/// What the listeners of the other runtimes share with the [`Server`] they
/// replicate: its address, its routes with their state, and its limits.
#[derive(Clone)]
pub struct Replica {
    pub(crate) address: SocketAddr,
    protocol: Protocol,
    name: Option<String>,
    log_name: Arc<str>,
    max_connections: usize,
    grace_period: Option<Duration>,
    context: Arc<ConnectionContext>,
    permits: Arc<Semaphore>,
    closing: watch::Sender<bool>,
}

/// One listener. See the module documentation.
pub struct Server {
    state: watch::Sender<State>,
    socket: Socket,
    /// Hands `socket` to the next process of a hot binary upgrade.
    lease: Lease,
    address: SocketAddr,
    protocol: Protocol,
    name: Option<String>,
    log_name: Arc<str>,
    max_connections: usize,
    /// One permit per open connection, shared with the replicas.
    permits: Arc<Semaphore>,
    grace_period: Option<Duration>,
    context: Option<Arc<ConnectionContext>>,
    cert_resolver: Option<Arc<CertResolver>>,
    /// Keeps OCSP responses stapled to the certificates of `cert_resolver`.
    ocsp_stapling: bool,
    /// False for replicas, which do not repeat the messages of the first
    /// listener.
    announce: bool,
    /// Raised on shutdown, for `stream_close_delay`.
    closing: watch::Sender<bool>,
    /// What this listener serves over HTTP/3, for the daemon's QUIC
    /// endpoints.
    http3: Option<Arc<http3::Listener>>,
    shutdown: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Server {
    /// Binds `requested` for the servers `config.servers[index]` of every
    /// index in `members` without accepting connections yet. Only HTTP
    /// servers can share a listener: their routes are tried in the order of
    /// `members`, and the first member decides the protocol, `http2` and
    /// `max_connections`. Port 0 picks a free port, see
    /// [`Server::socket_address`].
    ///
    /// # Panics
    ///
    /// Panics if `members` is empty or has an index out of bounds.
    pub fn init(
        config: &Config,
        registry: &Registry,
        requested: SocketAddr,
        members: &[usize],
    ) -> Result<Self, Error> {
        Self::init_with_previous(config, registry, requested, members, None)
    }

    /// [`Server::init`], taking over the socket on `requested` that
    /// `previous`, the running generation, has open.
    pub(crate) fn init_with_previous(
        config: &Config,
        registry: &Registry,
        requested: SocketAddr,
        members: &[usize],
        previous: Option<&Listeners>,
    ) -> Result<Self, Error> {
        let server_index = members[0];
        let server = &config.servers[server_index];
        let servers: Vec<_> = members
            .iter()
            .map(|&index| &config.servers[index])
            .collect();

        let (socket, lease, address) = match server.protocol {
            Protocol::Udp => {
                let socket = bind_udp_or_reuse(requested, previous)?;
                let address = socket.local_addr()?;
                let lease = upgrade::lease(&socket)?;
                (SocketKind::Udp(Arc::new(socket)), lease, address)
            }
            Protocol::Http | Protocol::Tcp => {
                let previous = previous.and_then(|listeners| listeners.tcp.get(&requested));
                let listener = bind_tcp_or_reuse(requested, previous)?;
                let address = listener.local_addr()?;
                let lease = upgrade::lease(&listener)?;
                (SocketKind::Tcp(listener), lease, address)
            }
        };

        let site_log_name = |name: Option<&str>| match name {
            Some(name) => format!("{address} ({name})"),
            None => address.to_string(),
        };
        let names: Vec<&str> = servers
            .iter()
            .filter_map(|server| server.name.as_deref())
            .collect();
        let name = (!names.is_empty()).then(|| names.join(", "));
        let log_name: Arc<str> = site_log_name(name.as_deref()).into();
        let label: Arc<str> = name.clone().unwrap_or_else(|| address.to_string()).into();
        let logger = Arc::new(Logger::new(&config.log)?);
        // The names requests and connections are counted under: that of their
        // server, or of the listener for those of no route.
        let mut counted: BTreeSet<String> = servers
            .iter()
            .map(|server| server.name.clone().unwrap_or_else(|| address.to_string()))
            .collect();
        counted.extend([log_name.to_string(), label.to_string()]);
        let counters = metrics::global().hold(counted);

        let max_connections = server
            .max_connections
            .unwrap_or_else(descriptors::default_max_connections)
            .clamp(1, Semaphore::MAX_PERMITS);
        let permits = Arc::new(Semaphore::new(max_connections));
        let mut cert_resolver = None;
        let closing = watch::Sender::new(false);
        let (socket, context, http3) = match socket {
            SocketKind::Udp(socket) => {
                let settings = UdpSettings {
                    group: {
                        let Action::Forward(forward) = &server.patterns[0].action else {
                            unreachable!("validation guarantees udp servers forward")
                        };
                        // Validation rejects splits on UDP servers: one group.
                        Arc::clone(registry.resolve(forward, server_index, server, 0)?.pick())
                    },
                    idle_timeout: server.udp_idle_timeout,
                    max_sessions: server.max_connections.unwrap_or(DEFAULT_MAX_SESSIONS),
                    ip_allow: server.ip_allow.clone(),
                    ip_deny: server.ip_deny.clone(),
                    countries: CountryLists::new(
                        &server.country_allow,
                        &server.country_deny,
                        registry.geoip(),
                    ),
                    log_name: Arc::clone(&log_name),
                    server: Arc::clone(&label),
                    logger: Arc::clone(&logger),
                    _counters: Arc::new(counters),
                };
                (Socket::Udp(socket, settings), None, None)
            }
            SocketKind::Tcp(listener) => {
                let handler = match server.protocol {
                    Protocol::Tcp => {
                        let mut routes = Vec::new();
                        let entries = server.entries();
                        for (index, (position, pattern)) in entries.iter().enumerate() {
                            let Action::Forward(forward) = &pattern.action else {
                                continue;
                            };
                            // The entries this one is nested in: `1` and `1.0`
                            // for `1.0.2`.
                            let mut chain: Vec<&Pattern> = Vec::new();
                            for (outer, pattern) in entries.iter().take(index) {
                                if position.starts_with(&format!("{outer}.")) {
                                    chain.push(pattern);
                                }
                            }
                            chain.push(pattern);
                            let matcher = L4Matcher::new(&chain).map_err(|err| {
                                Error::Config(ConfigError::Invalid(format!(
                                    "match[{position}]: {err}"
                                )))
                            })?;
                            let split =
                                registry.resolve(forward, server_index, server, position)?;
                            routes.push(tcp::Route { matcher, split });
                        }
                        // Entries after the first one without matchers never match.
                        let terminated = server.tls.is_some();
                        let reachable = routes
                            .iter()
                            .take_while(|route| !route.matcher.is_default());
                        let mut sniff = None;
                        for route in reachable {
                            if route.matcher.needs_bytes(terminated) {
                                sniff = sniff.max(Some(route.matcher.regexp_count()));
                            }
                        }
                        Handler::Tcp {
                            routes: routes.into(),
                            sniff,
                            proxy_protocol: server.proxy_protocol,
                            limits: tcp::Limits {
                                idle: server.idle_timeout,
                                stream: server.stream_timeout,
                            },
                        }
                    }
                    _ => {
                        let mut routes = Vec::new();
                        for (&index, member) in members.iter().zip(&servers) {
                            Site::build_routes(
                                index,
                                member,
                                registry,
                                site_log_name(member.name.as_deref()),
                                address,
                                &closing.subscribe(),
                                &mut routes,
                            )?;
                        }
                        Handler::Http {
                            routes: routes.into(),
                            http2: server.http2,
                            tracer: config.tracing.as_ref().map(|tracing| {
                                Arc::new(Tracer::new(tracing, registry.guard().clone()))
                            }),
                        }
                    }
                };
                let tls = tls::acceptor(&servers)?.map(|(acceptor, resolver)| {
                    cert_resolver = Some(resolver);
                    acceptor
                });
                let (ip_allow, ip_deny, countries) = match server.protocol {
                    Protocol::Tcp => (
                        server.ip_allow.clone(),
                        server.ip_deny.clone(),
                        CountryLists::new(
                            &server.country_allow,
                            &server.country_deny,
                            registry.geoip(),
                        ),
                    ),
                    Protocol::Http | Protocol::Udp => {
                        (Vec::new(), Vec::new(), CountryLists::default())
                    }
                };
                let context = ConnectionContext {
                    tls,
                    handler,
                    log: ListenerLog {
                        log_name: Arc::clone(&log_name),
                        server: Arc::clone(&label),
                        logger: Arc::clone(&logger),
                    },
                    read_header_timeout: server.read_header_timeout,
                    idle_timeout: Some(server.http_idle_timeout()),
                    send_timeout: server.response_send_timeout(),
                    proxy_protocol_in: server.proxy_protocol_in,
                    trusted_proxies: server.trusted_proxies.clone(),
                    ip_allow,
                    ip_deny,
                    countries,
                    per_ip: server
                        .max_connections_per_ip
                        .map(|max| (max, IpCounts::default())),
                    match_timeout: server.match_timeout,
                    connections: idle::Connections::default(),
                    limit_logged: Mutex::new(None),
                    http3: OnceLock::new(),
                    _counters: counters,
                };
                let context = Arc::new(context);
                // A `udp` server on the same port turns HTTP/3 off there.
                let http3 = match &context.tls {
                    Some(acceptor)
                        if server.serves_http3() && !config.udp_listens_on(requested) =>
                    {
                        let listener = Arc::new(http3::Listener::new(
                            address,
                            acceptor,
                            Arc::clone(&context),
                            Arc::clone(&permits),
                            max_connections,
                            server.requires_http3(),
                        )?);
                        context
                            .http3
                            .set(Arc::downgrade(&listener))
                            .expect("the context is new");
                        Some(listener)
                    }
                    _ => None,
                };
                (Socket::Tcp(Arc::new(listener)), Some(context), http3)
            }
        };

        Ok(Self {
            state: watch::channel(State::Starting).0,
            socket,
            lease,
            address,
            protocol: server.protocol,
            name,
            log_name,
            max_connections,
            permits,
            grace_period: config.grace_period,
            context,
            cert_resolver,
            ocsp_stapling: server
                .tls_options
                .as_ref()
                .is_none_or(|options| options.ocsp_stapling),
            announce: true,
            closing,
            http3,
            shutdown: Box::pin(std::future::pending()),
        })
    }

    /// What another runtime needs to listen on the same address, or `None`
    /// for UDP, which keeps a single socket.
    #[must_use]
    pub fn replica(&self) -> Option<Replica> {
        Some(Replica {
            address: self.address,
            protocol: self.protocol,
            name: self.name.clone(),
            log_name: Arc::clone(&self.log_name),
            max_connections: self.max_connections,
            grace_period: self.grace_period,
            context: Arc::clone(self.context.as_ref()?),
            permits: Arc::clone(&self.permits),
            closing: self.closing.clone(),
        })
    }

    /// Binds one more `SO_REUSEPORT` listener on the address of the server
    /// `replica` comes from, in the current runtime. Both serve the same
    /// routes and count their connections against the same
    /// `max_connections`.
    pub fn from_replica(replica: &Replica) -> Result<Self, Error> {
        Self::from_replica_with_tcp(replica, None)
    }

    pub(crate) fn from_replica_with_tcp(
        replica: &Replica,
        previous: Option<&Weak<TcpListener>>,
    ) -> Result<Self, Error> {
        let replica = replica.clone();
        let listener = bind_tcp_or_reuse(replica.address, previous)?;
        Ok(Self {
            state: watch::channel(State::Starting).0,
            lease: upgrade::lease(&listener)?,
            socket: Socket::Tcp(Arc::new(listener)),
            address: replica.address,
            protocol: replica.protocol,
            name: replica.name,
            log_name: replica.log_name,
            max_connections: replica.max_connections,
            permits: replica.permits,
            grace_period: replica.grace_period,
            context: Some(replica.context),
            cert_resolver: None,
            ocsp_stapling: false,
            announce: false,
            closing: replica.closing,
            http3: None,
            shutdown: Box::pin(std::future::pending()),
        })
    }

    pub(crate) fn tcp_listener(&self) -> Option<Weak<TcpListener>> {
        match &self.socket {
            Socket::Tcp(listener) => Some(Arc::downgrade(listener)),
            Socket::Udp(..) => None,
        }
    }

    pub(crate) fn udp_socket(&self) -> Option<Weak<UdpSocket>> {
        match &self.socket {
            Socket::Tcp(_) => None,
            Socket::Udp(socket, _) => Some(Arc::downgrade(socket)),
        }
    }

    /// Starts the graceful shutdown when `future` completes.
    #[must_use]
    pub fn shutdown_on(mut self, future: impl Future + Send + 'static) -> Self {
        self.shutdown = Box::pin(async move {
            future.await;
        });
        self
    }

    /// Bound address, useful when listening on port 0.
    #[must_use]
    pub fn socket_address(&self) -> SocketAddr {
        self.address
    }

    /// Protocol of this listener.
    #[must_use]
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Server name from the configuration; the names of the servers sharing
    /// this listener, joined by `, `.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Certificate resolver of a listener that terminates TLS. Certificates
    /// set on it apply to new handshakes right away.
    #[must_use]
    pub fn cert_resolver(&self) -> Option<&Arc<CertResolver>> {
        self.cert_resolver.as_ref()
    }

    /// What this listener serves over HTTP/3, if it does. Replicas have
    /// none: the daemon keeps one QUIC endpoint per address.
    pub(crate) fn http3(&self) -> Option<&Arc<http3::Listener>> {
        self.http3.as_ref()
    }

    /// Receives [`State`] updates.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<State> {
        self.state.subscribe()
    }

    /// Accepts connections until the shutdown future completes, then shuts
    /// down gracefully.
    pub async fn run(self) -> Result<(), Error> {
        let Self {
            state,
            socket,
            lease,
            log_name,
            max_connections,
            permits,
            grace_period,
            context,
            cert_resolver,
            ocsp_stapling,
            announce,
            closing,
            http3,
            shutdown,
            ..
        } = self;

        // Dropped, and so aborted, when the listener stops.
        let mut background = JoinSet::new();
        if let Some(resolver) = cert_resolver {
            background.spawn(tls::watch_files(Arc::clone(&resolver)));
            if ocsp_stapling {
                background.spawn(ocsp::run(resolver));
            }
        }

        state.send_replace(State::Listening);
        if announce {
            info!("{log_name} => Listening ({})", self.protocol);
        }

        let (socket, settings) = match socket {
            Socket::Udp(socket, settings) => (socket, settings),
            Socket::Tcp(listener) => {
                let context = context.expect("TCP servers always have a connection context");
                let mut connections = JoinSet::new();
                let (stop, stop_receiver) = watch::channel(false);

                tokio::select! {
                    () = accept_loop(&listener, &state, &permits, max_connections, &mut connections, &context, &stop_receiver) => {}
                    () = shutdown => {
                        if announce {
                            info!("{log_name} => Received shutdown signal");
                        }
                    }
                }

                // Stop accepting: new clients get "connection refused".
                drop(listener);
                drop(lease);
                closing.send_replace(true);
                while connections.try_join_next().is_some() {}

                let quic_pending = http3.as_ref().map_or(0, |http3| http3.open_connections());
                let pending = connections.len() + quic_pending;
                if pending > 0 {
                    info!("{log_name} => Can't shutdown yet, {pending} pending connections");
                    state.send_replace(State::ShuttingDown(ShutdownState::PendingConnections(
                        pending,
                    )));
                }
                stop.send_replace(true);

                let tcp = async {
                    let drained = match grace_period {
                        Some(grace) => tokio::time::timeout(grace, drain(&mut connections))
                            .await
                            .is_ok(),
                        None => {
                            drain(&mut connections).await;
                            true
                        }
                    };
                    if !drained {
                        warn!(
                            "{log_name} => Grace period over, closing {} connections",
                            connections.len()
                        );
                        connections.abort_all();
                        drain(&mut connections).await;
                    }
                };
                let quic = async {
                    if let Some(http3) = &http3 {
                        http3.drain(grace_period).await;
                    }
                };
                tokio::join!(tcp, quic);

                state.send_replace(State::ShuttingDown(ShutdownState::Done));
                if announce {
                    info!("{log_name} => Shutdown complete");
                }
                return Ok(());
            }
        };

        let shutdown_log_name = Arc::clone(&log_name);
        let shutdown = async move {
            shutdown.await;
            info!("{shutdown_log_name} => Received shutdown signal");
            // Before the socket: the duplicate it stands for keeps the port
            // open.
            drop(lease);
        };
        if let Err(err) = udp::serve(socket, settings, shutdown).await {
            error!("{log_name} => UDP socket failed: {err}");
        }

        state.send_replace(State::ShuttingDown(ShutdownState::Done));
        info!("{log_name} => Shutdown complete");
        Ok(())
    }
}

enum SocketKind {
    Tcp(TcpListener),
    Udp(Arc<UdpSocket>),
}

/// Duplicate the live socket, including its accept queue, and register the
/// new descriptor with the current runtime. The previous runtime can drain
/// and exit independently.
fn bind_tcp_or_reuse(
    address: SocketAddr,
    previous: Option<&Weak<TcpListener>>,
) -> io::Result<TcpListener> {
    match previous.and_then(Weak::upgrade) {
        Some(listener) => {
            let socket = socket2::SockRef::from(listener.as_ref()).try_clone()?;
            TcpListener::from_std(socket.into())
        }
        None => bind_tcp(address),
    }
}

/// The UDP counterpart of [`bind_tcp_or_reuse`]: both sockets read the same
/// queue, so no datagram is lost while the generations change.
fn bind_udp_or_reuse(address: SocketAddr, previous: Option<&Listeners>) -> io::Result<UdpSocket> {
    let live = previous
        .and_then(|listeners| listeners.udp.get(&address))
        .and_then(Weak::upgrade);
    let socket: std::net::UdpSocket = if let Some(live) = live {
        socket2::SockRef::from(live.as_ref()).try_clone()?.into()
    } else if let Some(socket) = systemd::udp_socket(address)? {
        socket
    } else if previous.is_some_and(|listeners| listeners.shared_udp_ports.contains(&address.port()))
    {
        bind_udp_shared(address).map_err(|err| listen_error(address, err))?
    } else {
        std::net::UdpSocket::bind(address).map_err(|err| listen_error(address, err))?
    };
    packet_info::enable(&socket)?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

/// Binds next to a socket of the running generation that has
/// `SO_REUSEPORT`. The option is on for the bind only, so that no other
/// process can take part of the datagrams later.
fn bind_udp_shared(address: SocketAddr) -> io::Result<std::net::UdpSocket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::DGRAM,
        None,
    )?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&address.into())?;
    #[cfg(unix)]
    socket.set_reuse_port(false)?;
    Ok(socket.into())
}

fn bind_tcp(address: SocketAddr) -> io::Result<TcpListener> {
    if let Some(listener) = systemd::tcp_listener(address)? {
        listener.set_nonblocking(true)?;
        return TcpListener::from_std(listener);
    }

    bound_tcp_socket(address)?.listen(1024)
}

/// Whether a new listener could be bound to `address` now. Nothing listens on
/// it meanwhile, so no connection is lost to the check.
pub(crate) fn can_listen(address: SocketAddr) -> io::Result<()> {
    if systemd::has_tcp_listener(address) {
        return Ok(());
    }
    bound_tcp_socket(address).map(drop)
}

/// A socket bound to `address` that does not listen yet.
fn bound_tcp_socket(address: SocketAddr) -> io::Result<TcpSocket> {
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };

    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;

    // Distributes connections across the per-core listeners on this port.
    #[cfg(unix)]
    socket.set_reuseport(true)?;

    socket
        .bind(address)
        .map_err(|err| listen_error(address, err))?;
    Ok(socket)
}

/// `err` of binding `address`, naming the address, with the usual cause of
/// a taken port or a refused privileged one.
pub(crate) fn listen_error(address: SocketAddr, err: io::Error) -> io::Error {
    let text = match listen_hint(err.kind(), address.port()) {
        Some(hint) => format!("cannot listen on {address}: {err} ({hint})"),
        None => format!("cannot listen on {address}: {err}"),
    };
    io::Error::new(err.kind(), text)
}

/// What to check when binding `port` fails with `kind`, like the hint of
/// the admin API listener.
fn listen_hint(kind: io::ErrorKind, port: u16) -> Option<&'static str> {
    match kind {
        io::ErrorKind::AddrInUse => Some("is another rxh or another server using this port?"),
        io::ErrorKind::PermissionDenied if (1..1024).contains(&port) => Some(
            "ports below 1024 need root, the capability CAP_NET_BIND_SERVICE or a lower \
             net.ipv4.ip_unprivileged_port_start",
        ),
        _ => None,
    }
}

async fn drain(connections: &mut JoinSet<()>) {
    while connections.join_next().await.is_some() {}
}

async fn accept_loop(
    listener: &TcpListener,
    state: &watch::Sender<State>,
    permits: &Arc<Semaphore>,
    max_connections: usize,
    connections: &mut JoinSet<()>,
    context: &Arc<ConnectionContext>,
    stop: &watch::Receiver<bool>,
) {
    loop {
        while connections.try_join_next().is_some() {}

        if permits.available_permits() == 0 {
            let logged = context.note_limit(max_connections);
            state.send_replace(State::MaxConnectionsReached(max_connections));
            // Wait for a free slot without keeping it: holding one while
            // idle in `accept` would starve the replicas of this listener.
            let waiting = || descriptors::has_waiting_client(listener);
            drop(context.free_place(permits, waiting).await);
            if logged {
                info!("{} => Accepting connections again", context.log.log_name);
            }
            state.send_replace(State::Listening);
        }

        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                // Usually EMFILE or ECONNABORTED: back off instead of dying.
                error!("{} => accept failed: {err}", context.log.log_name);
                if descriptors::ran_out(&err) {
                    context.close_idle();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };

        // Immediate, unless a replica took the last slot in the meantime.
        let permit = context.free_place(permits, || true).await;

        let _ = stream.set_nodelay(true);
        stream::keep_alive(&stream);
        let local = stream.local_addr().unwrap_or(peer);
        connections.spawn(handle_connection(
            stream,
            peer,
            local,
            Arc::clone(context),
            stop.clone(),
            permit,
        ));
    }
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    local: SocketAddr,
    context: Arc<ConnectionContext>,
    stop: watch::Receiver<bool>,
    permit: OwnedSemaphorePermit,
) {
    let activity = Arc::new(Activity::new());
    let _listed = matches!(context.handler, Handler::Http { .. })
        .then(|| context.connections.list(&activity));
    // Closed for another client before its first request, wherever it is:
    // the PROXY header, the TLS handshake or the request head. After that
    // `drive_http` closes it in order.
    let unused = async {
        activity.closes_for_others().await;
        if activity.requests.load(Ordering::Acquire) > 0 {
            std::future::pending::<()>().await;
        }
    };
    let connection = serve_client(
        stream,
        peer,
        local,
        &context,
        stop,
        permit,
        Arc::clone(&activity),
    );
    tokio::select! {
        // First, so that a request that has arrived counts.
        biased;
        () = connection => {}
        () = unused => {}
    }
}

async fn serve_client(
    mut stream: TcpStream,
    mut peer: SocketAddr,
    mut local: SocketAddr,
    context: &ConnectionContext,
    stop: watch::Receiver<bool>,
    permit: OwnedSemaphorePermit,
    activity: Arc<Activity>,
) {
    let log_name = &context.log.log_name;
    let mut buffer = Vec::new();
    if context.proxy_protocol_in {
        let trusted = &context.trusted_proxies;
        if !trusted.is_empty() && !trusted.iter().any(|range| range.contains(peer.ip())) {
            warn!("{log_name} => {peer}: PROXY header from an untrusted peer, closing");
            return;
        }
        match proxy_protocol::read(&mut stream, &mut buffer, context.match_timeout).await {
            // The announced destination stands for the listener address,
            // in the PROXY header sent on and the `Host` of HTTP/1.0.
            Ok(header) => {
                peer = header.source.unwrap_or(peer);
                local = header.destination.unwrap_or(local);
            }
            Err(err) => {
                warn!("{log_name} => {peer}: invalid PROXY header: {err}");
                return;
            }
        }
    }
    if !net::permitted(peer.ip(), &context.ip_allow, &context.ip_deny) {
        warn!("{log_name} => {peer}: rejected by ip_allow or ip_deny, closing");
        return;
    }
    if !context.countries.permits(peer.ip()) {
        warn!("{log_name} => {peer}: rejected by country_allow or country_deny, closing");
        return;
    }
    // Closed without a log line: a client over its limit could flood it.
    let slot = match &context.per_ip {
        Some((max, counts)) => match PerIpSlot::acquire(*max, counts, peer.ip()) {
            Some(slot) => Some(slot),
            None => return,
        },
        None => None,
    };
    let places = Arc::new(Places {
        _permit: permit,
        _slot: slot,
    });
    // The first byte read and the handshake share one deadline.
    let handshake_deadline = tokio::time::Instant::now()
        + context
            .read_header_timeout
            .unwrap_or(DEFAULT_HANDSHAKE_TIMEOUT);
    if context.tls.is_some() && matches!(context.handler, Handler::Http { .. }) {
        let first = match buffer.first() {
            Some(&first) => first,
            None => {
                let mut first = [0_u8; 1];
                match tokio::time::timeout_at(handshake_deadline, stream.peek(&mut first)).await {
                    Err(_) => {
                        warn!("{log_name} => TLS handshake with {peer} timed out");
                        return;
                    }
                    Ok(Ok(1)) => first[0],
                    Ok(_) => return,
                }
            }
        };
        // A TLS record starts with a byte below 0x20, an HTTP method with a
        // letter.
        if first.is_ascii_uppercase() {
            warn!("{log_name} => {peer}: plain HTTP on a TLS listener, answering 400");
            reject_plain_http(stream).await;
            return;
        }
    }
    // An upgraded connection outlives `serve` and is no response.
    let http = Arc::new(AtomicBool::new(true));
    let send_timeout =
        matches!(context.handler, Handler::Http { .. }).then_some(context.send_timeout);
    let stream = Unsent::new(Rewind::new(buffer, stream), send_timeout, Arc::clone(&http));

    match &context.tls {
        Some(acceptor) => {
            match tokio::time::timeout_at(handshake_deadline, acceptor.accept(stream)).await {
                Err(_) => warn!("{log_name} => TLS handshake with {peer} timed out"),
                Ok(Ok(stream)) => {
                    let (_, connection) = stream.get_ref();
                    // A TLS-ALPN-01 validation ends with the handshake.
                    if connection.alpn_protocol() == Some(acme::TLS_ALPN_PROTOCOL) {
                        return;
                    }
                    let client_subject =
                        connection.peer_certificates().and_then(tls::client_subject);
                    let handshake = Detected {
                        tls: true,
                        sni: connection.server_name().map(str::to_owned),
                        alpn: connection
                            .alpn_protocol()
                            .map(<[u8]>::to_vec)
                            .into_iter()
                            .collect(),
                        ..Detected::default()
                    };
                    serve(
                        stream,
                        peer,
                        local,
                        context,
                        stop,
                        Some(handshake),
                        client_subject,
                        places,
                        activity,
                    )
                    .await;
                }
                Ok(Err(err)) => warn!("{log_name} => TLS handshake with {peer} failed: {err}"),
            }
        }
        None => {
            serve(
                stream, peer, local, context, stop, None, None, places, activity,
            )
            .await;
        }
    }
    http.store(false, Ordering::Relaxed);
}

/// Answers plain HTTP sent to the TLS listener of an `http` server with `400`
/// and the text of Go and Caddy, then closes the connection.
async fn reject_plain_http(mut stream: TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BODY: &str = "Client sent an HTTP request to an HTTPS server.\n";
    let response = format!(
        "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
        BODY.len()
    );
    // The request was only peeked: closing with it unread would reset the
    // connection, and the client could lose the response. Read it away for
    // a moment after the response.
    let answer = async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await?;
        let mut sink = [0_u8; 4096];
        let mut budget: usize = 64 * 1024;
        while budget > 0 {
            match stream.read(&mut sink).await? {
                0 => break,
                read => budget = budget.saturating_sub(read),
            }
        }
        io::Result::Ok(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(1), answer).await;
}

/// Runs the handler of `context` on an accepted (and maybe decrypted)
/// connection. `handshake` holds what the TLS handshake revealed, and
/// `client_subject` the subject of the client certificate. The connection
/// keeps `places` until it ends, and counts its HTTP requests in `activity`.
#[allow(clippy::too_many_arguments)]
async fn serve<S>(
    mut stream: S,
    peer: SocketAddr,
    local: SocketAddr,
    context: &ConnectionContext,
    stop: watch::Receiver<bool>,
    handshake: Option<Detected>,
    client_subject: Option<HeaderValue>,
    places: Arc<Places>,
    activity: Arc<Activity>,
) where
    S: tcp::Client + Send + 'static,
{
    match &context.handler {
        Handler::Tcp {
            routes,
            sniff,
            proxy_protocol,
            limits,
        } => {
            let log_name = &context.log.log_name;
            let mut buffer = Vec::new();
            let mut detected = if let Some(want) = *sniff {
                match l4match::sniff(&mut stream, &mut buffer, context.match_timeout, want).await {
                    Ok(detected) => detected,
                    Err(err) => {
                        warn!("{log_name} => {peer}: reading the first bytes failed: {err}");
                        return;
                    }
                }
            } else {
                Detected::default()
            };
            if let Some(handshake) = handshake {
                detected.tls = true;
                detected.sni = handshake.sni;
                detected.alpn = handshake.alpn;
            }
            let accepts =
                |route: &&tcp::Route| route.matcher.matches(&detected, peer.ip(), &buffer);
            let Some(route) = routes.iter().find(accepts) else {
                warn!("{log_name} => {peer}: no match entry accepts the connection, closing");
                return;
            };
            tcp::proxy(
                Rewind::new(buffer, stream),
                peer,
                local,
                route.split.pick(),
                *proxy_protocol,
                *limits,
                &context.log,
            )
            .await;
        }
        Handler::Http { http2, .. } => {
            let mut service = context
                .http_service(
                    peer,
                    local,
                    client_subject,
                    context.alt_svc(),
                    Arc::clone(&activity),
                )
                .expect("an HTTP handler has a service");
            service.places = Some(Arc::clone(&places));
            let stamp = Stamp::new();
            let io = TokioIo::new(Watched::new(stream, Arc::clone(&stamp)));
            let idle = context.idle_timeout.map(|idle| (idle, stamp));
            let first_request = context
                .read_header_timeout
                .unwrap_or(DEFAULT_READ_HEADER_TIMEOUT);

            let result = if *http2 {
                let executor = StreamExecutor {
                    limit: context.send_timeout,
                    log_name: Arc::clone(&context.log.log_name),
                    peer,
                };
                let mut builder = auto::Builder::new(executor);
                let mut http1 = builder.http1();
                http1
                    .preserve_header_case(true)
                    .max_headers(MAX_HEADERS)
                    .timer(TokioTimer::new());
                if let Some(timeout) = context.read_header_timeout {
                    http1.header_read_timeout(timeout);
                }
                builder.http2().max_header_list_size(MAX_HEADER_LIST_SIZE);
                drive_http(
                    builder.serve_connection_with_upgrades(io, service),
                    stop,
                    &activity,
                    first_request,
                    idle,
                    context.send_timeout,
                )
                .await
            } else {
                let mut builder = hyper::server::conn::http1::Builder::new();
                builder
                    .preserve_header_case(true)
                    .max_headers(MAX_HEADERS)
                    .timer(TokioTimer::new());
                if let Some(timeout) = context.read_header_timeout {
                    builder.header_read_timeout(timeout);
                }
                let connection = builder.serve_connection(io, service).with_upgrades();
                drive_http(
                    connection,
                    stop,
                    &activity,
                    first_request,
                    idle,
                    context.send_timeout,
                )
                .await
            };

            if let Err(err) = result {
                warn!("{} => connection from {peer}: {err}", context.log.log_name);
            }
        }
    }
}

/// Graceful shutdown hook shared by the HTTP/1 and auto connection types.
trait GracefulConnection: Future {
    fn begin_graceful_shutdown(self: Pin<&mut Self>);
}

impl<I, S> GracefulConnection for hyper::server::conn::http1::UpgradeableConnection<I, S>
where
    Self: Future,
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: hyper::service::HttpService<hyper::body::Incoming>,
    S::ResBody: hyper::body::Body + 'static,
    <S::ResBody as hyper::body::Body>::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    fn begin_graceful_shutdown(self: Pin<&mut Self>) {
        self.graceful_shutdown();
    }
}

impl<I, S, E> GracefulConnection for auto::UpgradeableConnection<'_, I, S, E>
where
    Self: Future,
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    S: hyper::service::HttpService<hyper::body::Incoming>,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    S::ResBody: hyper::body::Body + Send + 'static,
    <S::ResBody as hyper::body::Body>::Data: Send,
    <S::ResBody as hyper::body::Body>::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    E: hyper::rt::bounds::Http2ServerConnExec<S::Future, S::ResBody>,
{
    fn begin_graceful_shutdown(self: Pin<&mut Self>) {
        self.graceful_shutdown();
    }
}

/// Runs an HTTP connection. A connection that sends no complete request head
/// within `first_request` is dropped: hyper's own header timer does not run
/// while the HTTP/2 capable builder waits for the first bytes, nor before the
/// first byte of an HTTP/1 request. A connection without traffic and without
/// requests in flight for `idle` is dropped. Once shutdown starts, the
/// connection is closed after its current request; connections that never
/// sent a request are left open until they send one (within `first_request`),
/// so clients that connected right before the shutdown still get an answer.
/// An idle connection asked to close for another client ends the same way.
/// After that, a connection that only waits for the client to take the end of
/// a response is dropped once nothing moved for `send_timeout`.
async fn drive_http<C, E>(
    connection: C,
    mut stop: watch::Receiver<bool>,
    activity: &Activity,
    first_request: Duration,
    idle: Option<(Duration, Arc<Stamp>)>,
    send_timeout: Duration,
) -> Result<(), String>
where
    C: GracefulConnection<Output = Result<(), E>>,
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut connection = std::pin::pin!(connection);

    let quiet = async |limit: Option<Duration>| match &idle {
        Some((idle, stamp)) => {
            let limit = limit.unwrap_or(*idle);
            stamp.idle_for(limit, || activity.in_flight() > 0).await;
        }
        None => std::future::pending().await,
    };

    tokio::select! {
        // The connection first, so that a request that has arrived is
        // counted before the others look for one.
        biased;
        result = connection.as_mut() => return result.map_err(describe),
        () = quiet(None) => return Ok(()),
        () = async {
            if tokio::time::timeout(first_request, activity.first_request()).await.is_ok() {
                std::future::pending::<()>().await;
            }
        } => return Err(format!("no request head within {first_request:?}")),
        () = async {
            let _ = stop.wait_for(|stopping| *stopping).await;
            activity.first_request().await;
        } => {}
        () = activity.closes_for_others() => {
            if activity.requests.load(Ordering::Acquire) == 0 {
                return Ok(());
            }
        }
    }

    connection.as_mut().begin_graceful_shutdown();
    tokio::select! {
        result = connection => result.map_err(describe),
        () = quiet(Some(send_timeout)) => Ok(()),
    }
}

/// `err` with its cause, which hyper leaves out of its own message.
fn describe(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> String {
    let err = err.into();
    match err.source() {
        Some(cause) => format!("{err}: {cause}"),
        None => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listen_error_names_the_address_and_why_a_low_port_is_refused() {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let err = listen_error("127.0.0.1:80".parse().unwrap(), denied());
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let text = err.to_string();
        assert!(
            text.starts_with("cannot listen on 127.0.0.1:80: "),
            "{text}"
        );
        assert!(
            text.contains(
                "need root, the capability CAP_NET_BIND_SERVICE or a lower \
                 net.ipv4.ip_unprivileged_port_start"
            ),
            "{text}"
        );

        // A high port refused for another reason gets no hint about ports.
        let text = listen_error("127.0.0.1:8080".parse().unwrap(), denied()).to_string();
        assert_eq!(text, "cannot listen on 127.0.0.1:8080: permission denied");
        // A taken port hints at another process, whatever the port.
        let in_use = io::Error::from(io::ErrorKind::AddrInUse);
        let text = listen_error("[::1]:443".parse().unwrap(), in_use).to_string();
        assert!(text.starts_with("cannot listen on [::1]:443: "), "{text}");
        assert!(!text.contains("CAP_NET_BIND_SERVICE"), "{text}");
        assert!(
            text.ends_with("(is another rxh or another server using this port?)"),
            "{text}"
        );
    }

    #[test]
    fn a_taken_port_is_named_in_the_error() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = taken.local_addr().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Without SO_REUSEPORT on the first socket, the second bind fails.
        let err = runtime
            .block_on(async { bind_tcp(address) })
            .expect_err("the port is taken");
        assert!(
            err.to_string()
                .starts_with(&format!("cannot listen on {address}: ")),
            "{err}"
        );
    }
}
