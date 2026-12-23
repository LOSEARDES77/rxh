//! Layer 4 UDP proxy. Each client address gets a session bound to one
//! backend, with its own upstream socket, until it stays idle for
//! `udp_idle_timeout` or the backend is lost. On a wildcard listener a client
//! has one session per address of this machine it talks to, and each answers
//! from its address.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rxh_core::address::BackendAddress;
use rxh_core::net::{self, IpNet};
use rxh_core::pool::{RequestGuard, SelectContext, Upstream};
use tokio::net::UdpSocket;
use tokio::sync::Notify;
use tokio::task::{JoinError, JoinSet};

use crate::geoip::CountryLists;
use crate::log::{self, Logger};
use crate::metrics;
use crate::packet_info::{self, Local};
use crate::registry::Group;

const MAX_DATAGRAM: usize = 65_535;

/// Datagrams a session keeps while its backend address is resolved, of
/// [`MAX_DATAGRAM`] bytes in total. More are dropped.
const MAX_WAITING: usize = 16;

/// UDP listener settings.
#[derive(Debug, Clone)]
pub(crate) struct UdpSettings {
    pub(crate) group: Arc<Group>,
    pub(crate) idle_timeout: Duration,
    pub(crate) max_sessions: usize,
    pub(crate) ip_allow: Vec<IpNet>,
    pub(crate) ip_deny: Vec<IpNet>,
    pub(crate) countries: CountryLists,
    pub(crate) log_name: Arc<str>,

    /// Server name or listen address, for metrics and JSON lines.
    pub(crate) server: Arc<str>,
    pub(crate) logger: Arc<Logger>,

    /// Every session has the settings: see `ConnectionContext`.
    pub(crate) _counters: Arc<metrics::Held>,
}

/// A client and the address of this machine it sends to, known on wildcard
/// listeners.
type Key = (SocketAddr, Option<Local>);

#[derive(Debug)]
struct Session {
    upstream: Arc<Upstream>,
    /// Set once the address of the backend is resolved.
    socket: OnceLock<UdpSocket>,
    /// Datagrams that arrived before that.
    waiting: Mutex<Vec<Vec<u8>>>,
    /// Ends the session: its client was moved to another backend.
    moved: Notify,
    started: Instant,
    /// Milliseconds from `started` to the last datagram, either way.
    last_active: AtomicU64,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
}

impl Session {
    fn new(upstream: Arc<Upstream>) -> Self {
        Self {
            upstream,
            socket: OnceLock::new(),
            waiting: Mutex::default(),
            moved: Notify::new(),
            started: Instant::now(),
            last_active: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let millis = self.started.elapsed().as_millis() as u64;
        self.last_active.store(millis, Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        let last = Duration::from_millis(self.last_active.load(Ordering::Relaxed));
        self.started.elapsed().saturating_sub(last)
    }

    fn sent(&self, bytes: usize) {
        self.bytes_sent.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// The backend socket, or `None` after keeping a copy of `datagram` for
    /// when there is one.
    fn socket_or_wait(&self, datagram: &[u8]) -> Option<&UdpSocket> {
        if let Some(socket) = self.socket.get() {
            return Some(socket);
        }
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        // Set under the lock, after sending what waited.
        if let Some(socket) = self.socket.get() {
            return Some(socket);
        }
        let bytes: usize = waiting.iter().map(Vec::len).sum();
        if waiting.len() < MAX_WAITING && bytes + datagram.len() <= MAX_DATAGRAM {
            waiting.push(datagram.to_vec());
        }
        None
    }

    /// Resolves and connects the backend, then sends it what waited.
    async fn connect(&self) -> io::Result<&UdpSocket> {
        let name = self.upstream.address();
        let address = BackendAddress::parse(name)
            .ok()
            .and_then(|address| address.host_port())
            .ok_or_else(|| io::Error::other(format!("{name} is not a udp address")))?;
        let target = tokio::net::lookup_host(address)
            .await?
            .next()
            .ok_or_else(|| io::Error::other(format!("{name} did not resolve")))?;
        let bind: SocketAddr = if target.is_ipv4() {
            SocketAddr::from(([0, 0, 0, 0], 0))
        } else {
            SocketAddr::from(([0_u16; 8], 0))
        };
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(target).await?;
        // A new socket has room, but `try_send` only knows after this.
        socket.writable().await?;

        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        for datagram in waiting.drain(..) {
            self.sent(socket.try_send(&datagram)?);
        }
        Ok(self.socket.get_or_init(|| socket))
    }
}

/// The task of a session returns what it was, to drop it from the table.
type Tasks = JoinSet<(Key, Arc<Session>)>;

/// Serves datagrams until `shutdown` completes or the socket fails.
///
/// The listening socket is closed when this returns: the sessions, which
/// share it to answer their clients, are ended and awaited first. Dropping
/// their tasks without waiting would leave the port bound for a moment, and a
/// second reload that binds it again right away would fail with "Address
/// already in use". Sessions do not outlive the generation: after a reload
/// the next datagram of a client opens one with the new configuration.
pub(crate) async fn serve(
    socket: Arc<UdpSocket>,
    settings: UdpSettings,
    shutdown: impl Future<Output = ()>,
) -> io::Result<()> {
    let mut replies = Tasks::new();
    let result = tokio::select! {
        result = receive_loop(&socket, &settings, &mut replies) => result,
        () = shutdown => Ok(()),
    };
    replies.shutdown().await;
    result
}

async fn receive_loop(
    socket: &Arc<UdpSocket>,
    settings: &UdpSettings,
    tasks: &mut Tasks,
) -> io::Result<()> {
    let mut sessions: HashMap<Key, Arc<Session>> = HashMap::new();
    let mut buffer = vec![0; MAX_DATAGRAM];
    let pool = &settings.group.pool;

    loop {
        let received = tokio::select! {
            biased;
            received = packet_info::receive(socket, &mut buffer) => Some(received?),
            // Closes the sockets of ended sessions while no datagram comes.
            Some(ended) = tasks.join_next() => {
                forget(&mut sessions, ended);
                None
            }
        };
        let Some((len, client, local)) = received else {
            continue;
        };
        let datagram = &buffer[..len];
        while let Some(ended) = tasks.try_join_next() {
            forget(&mut sessions, ended);
        }
        // Dropped without a log line: a rejected client could flood it.
        if !net::permitted(client.ip(), &settings.ip_allow, &settings.ip_deny)
            || !settings.countries.permits(client.ip())
        {
            continue;
        }

        let key = (client, local);
        if let Some(session) = sessions.get(&key)
            && !pool.keeps_sessions(&session.upstream)
        {
            session.moved.notify_one();
            sessions.remove(&key);
        }
        let session = match sessions.get(&key) {
            Some(session) => session,
            None => {
                if sessions.len() >= settings.max_sessions {
                    warn!(
                        "{} => max UDP sessions reached, dropping datagram from {client}",
                        settings.log_name
                    );
                    continue;
                }
                let Some((selection, guard)) = pool.try_acquire(&SelectContext::l4(client.ip()))
                else {
                    error!("{} => {client}: no upstreams available", settings.log_name);
                    continue;
                };
                let session = Arc::new(Session::new(selection.upstream));
                tasks.spawn(run_session(
                    Arc::clone(socket),
                    Arc::clone(&session),
                    key,
                    settings.clone(),
                    guard,
                ));
                sessions.entry(key).or_insert(session)
            }
        };

        session.touch();
        let Some(backend) = session.socket_or_wait(datagram) else {
            continue;
        };
        match backend.send(datagram).await {
            Ok(sent) => session.sent(sent),
            Err(err) => error!(
                "{} => {client}: send to backend failed: {err}",
                settings.log_name
            ),
        }
    }
}

/// Drops the session of a finished task, unless its client has a newer one.
fn forget(
    sessions: &mut HashMap<Key, Arc<Session>>,
    ended: Result<(Key, Arc<Session>), JoinError>,
) {
    if let Ok((key, session)) = ended
        && sessions
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &session))
    {
        sessions.remove(&key);
    }
}

/// Connects `session` to its backend and passes the answers on until it ends.
/// Resolving a name can take seconds, which only this client waits for.
async fn run_session(
    listener: Arc<UdpSocket>,
    session: Arc<Session>,
    key: Key,
    settings: UdpSettings,
    guard: RequestGuard,
) -> (Key, Arc<Session>) {
    let (client, _) = key;
    let limit = settings.group.pool.settings().dial_timeout;
    let connected = tokio::select! {
        connected = tokio::time::timeout(limit, session.connect()) => connected,
        () = session.moved.notified() => return (key, session),
    };
    let connected = connected.unwrap_or_else(|_| {
        let address = session.upstream.address();
        Err(io::Error::other(format!(
            "{address} did not resolve in {limit:?}"
        )))
    });
    match connected {
        Ok(backend) => {
            metrics::global().record_l4(&settings.server, "udp");
            // The session has not lasted yet: only the sampling applies.
            if settings.logger.keeps(None, Duration::ZERO) {
                settings.logger.access_text(|line| {
                    log::push(
                        line,
                        format_args!(
                            "{client} -> {} UDP session to {}",
                            settings.log_name,
                            session.upstream.address()
                        ),
                    );
                });
            }
            tokio::select! {
                () = reply_loop(&listener, &session, backend, key, settings.idle_timeout) => {}
                () = session.moved.notified() => {}
            }
        }
        Err(err) => {
            error!("{} => {client}: {err}", settings.log_name);
            return (key, session);
        }
    }

    if settings.logger.keeps(None, session.started.elapsed()) {
        settings.logger.access_json(|| {
            serde_json::json!({
                "ts": log::now(),
                "server": &*settings.server,
                "protocol": "udp",
                "remote": client.to_string(),
                "upstream": session.upstream.address(),
                "bytes_sent": session.bytes_sent.load(Ordering::Relaxed),
                "bytes_received": session.bytes_received.load(Ordering::Relaxed),
                "duration_ms": log::millis(session.started.elapsed()),
            })
        });
    }
    drop(guard);
    (key, session)
}

/// Sends the answers of the backend to the client until the session is idle
/// for `idle_timeout` or the backend fails.
async fn reply_loop(
    listener: &UdpSocket,
    session: &Session,
    backend: &UdpSocket,
    (client, local): Key,
    idle_timeout: Duration,
) {
    let mut buffer = vec![0; MAX_DATAGRAM];
    while let Some(remaining) = idle_timeout
        .checked_sub(session.idle())
        .filter(|left| !left.is_zero())
    {
        match tokio::time::timeout(remaining, backend.recv(&mut buffer)).await {
            Err(_) => continue,
            Ok(Ok(len)) => {
                session.touch();
                session.upstream.clear_dial_error();
                session
                    .bytes_received
                    .fetch_add(len as u64, Ordering::Relaxed);
                if let Err(err) = packet_info::send(listener, &buffer[..len], client, local).await {
                    warn!("UDP reply to {client} failed: {err}");
                }
            }
            Ok(Err(err)) => {
                // Usually ICMP port unreachable surfacing as ECONNREFUSED.
                session.upstream.record_failure();
                session.upstream.record_dial_error(&err);
                error!(
                    "UDP backend {} for {client} failed: {err}",
                    session.upstream.address()
                );
                break;
            }
        }
    }
}
