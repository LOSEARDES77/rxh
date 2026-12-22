//! Layer 4 UDP proxy. Each client address gets a session bound to one
//! backend, with its own upstream socket, until it stays idle for
//! `udp_idle_timeout`.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rxh_core::address::BackendAddress;
use rxh_core::net::{self, IpNet};
use rxh_core::pool::{RequestGuard, SelectContext};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;

use crate::geoip::CountryLists;
use crate::log::{self, Logger};
use crate::metrics;
use crate::registry::Group;

const MAX_DATAGRAM: usize = 65_535;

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
}

#[derive(Debug, Clone)]
struct Session {
    backend: Arc<UdpSocket>,
    last_active: Arc<AtomicU64>,
    started: Instant,
    bytes_sent: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
}

type Sessions = Arc<Mutex<HashMap<SocketAddr, Session>>>;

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
    let mut replies = JoinSet::new();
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
    replies: &mut JoinSet<()>,
) -> io::Result<()> {
    let sessions: Sessions = Arc::default();
    let epoch = Instant::now();
    let mut buffer = vec![0; MAX_DATAGRAM];

    loop {
        let (len, client) = socket.recv_from(&mut buffer).await?;
        while replies.try_join_next().is_some() {}
        // Dropped without a log line: a rejected client could flood it.
        if !net::permitted(client.ip(), &settings.ip_allow, &settings.ip_deny)
            || !settings.countries.permits(client.ip())
        {
            continue;
        }

        let existing = sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&client)
            .cloned();
        let session = match existing {
            Some(session) => session,
            None => {
                if sessions
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len()
                    >= settings.max_sessions
                {
                    eprintln!(
                        "{} => max UDP sessions reached, dropping datagram from {client}",
                        settings.log_name
                    );
                    continue;
                }
                // ponytail: session setup (DNS + bind) runs inline in the
                // receive loop; move it to a task if setup latency matters.
                match open_session(settings, client).await {
                    Ok((session, guard)) => {
                        replies.spawn(reply_loop(
                            Arc::clone(socket),
                            session.clone(),
                            client,
                            epoch,
                            settings.clone(),
                            guard,
                            Arc::clone(&sessions),
                        ));
                        sessions
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(client, session.clone());
                        session
                    }
                    Err(err) => {
                        eprintln!("{} => {client}: {err}", settings.log_name);
                        continue;
                    }
                }
            }
        };

        session
            .last_active
            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
        match session.backend.send(&buffer[..len]).await {
            Ok(sent) => {
                session.bytes_sent.fetch_add(sent as u64, Ordering::Relaxed);
            }
            Err(err) => eprintln!(
                "{} => {client}: send to backend failed: {err}",
                settings.log_name
            ),
        }
    }
}

async fn open_session(
    settings: &UdpSettings,
    client: SocketAddr,
) -> io::Result<(Session, RequestGuard)> {
    let (selection, guard) = settings
        .group
        .pool
        .try_acquire(&SelectContext::l4(client.ip()))
        .ok_or_else(|| io::Error::other("no upstreams available"))?;
    let upstream = &selection.upstream;

    let address = BackendAddress::parse(upstream.address())
        .ok()
        .and_then(|address| address.host_port())
        .ok_or_else(|| io::Error::other(format!("{} is not a udp address", upstream.address())))?;
    let target = tokio::net::lookup_host(address)
        .await?
        .next()
        .ok_or_else(|| io::Error::other(format!("{} did not resolve", upstream.address())))?;
    let bind: SocketAddr = if target.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0_u16; 8], 0))
    };

    let backend = UdpSocket::bind(bind).await?;
    backend.connect(target).await?;
    metrics::global().record_l4(&settings.server, "udp");
    // The session has not lasted yet: only the sampling applies.
    if settings.logger.keeps(None, Duration::ZERO) {
        settings.logger.access_text(|line| {
            log::push(
                line,
                format_args!(
                    "{client} -> {} UDP session to {}",
                    settings.log_name,
                    upstream.address()
                ),
            );
        });
    }

    let session = Session {
        backend: Arc::new(backend),
        last_active: Arc::default(),
        started: Instant::now(),
        bytes_sent: Arc::default(),
        bytes_received: Arc::default(),
    };
    Ok((session, guard))
}

async fn reply_loop(
    listener: Arc<UdpSocket>,
    session: Session,
    client: SocketAddr,
    epoch: Instant,
    settings: UdpSettings,
    guard: RequestGuard,
    sessions: Sessions,
) {
    let mut buffer = vec![0; MAX_DATAGRAM];
    let idle_timeout = settings.idle_timeout;

    loop {
        let last = Duration::from_millis(session.last_active.load(Ordering::Relaxed));
        let idle = epoch.elapsed().saturating_sub(last);
        let Some(remaining) = idle_timeout
            .checked_sub(idle)
            .filter(|left| !left.is_zero())
        else {
            break;
        };

        match tokio::time::timeout(remaining, session.backend.recv(&mut buffer)).await {
            Err(_) => continue,
            Ok(Ok(len)) => {
                session
                    .last_active
                    .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                session
                    .bytes_received
                    .fetch_add(len as u64, Ordering::Relaxed);
                if let Err(err) = listener.send_to(&buffer[..len], client).await {
                    eprintln!("UDP reply to {client} failed: {err}");
                }
            }
            Ok(Err(err)) => {
                // Usually ICMP port unreachable surfacing as ECONNREFUSED.
                guard.upstream().record_failure();
                eprintln!(
                    "UDP backend {} for {client} failed: {err}",
                    guard.upstream().address()
                );
                break;
            }
        }
    }

    if settings.logger.keeps(None, session.started.elapsed()) {
        settings.logger.access_json(|| {
            serde_json::json!({
                "ts": log::now(),
                "server": &*settings.server,
                "protocol": "udp",
                "remote": client.to_string(),
                "upstream": guard.upstream().address(),
                "bytes_sent": session.bytes_sent.load(Ordering::Relaxed),
                "bytes_received": session.bytes_received.load(Ordering::Relaxed),
                "duration_ms": log::millis(session.started.elapsed()),
            })
        });
    }

    sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&client);
}
