//! Upstream HTTP connections with keep-alive pooling.
//!
//! HTTP/1.1 connections are reused once the previous response body has been
//! fully read. With `h2c = true` up to `http2_conns_per_host` multiplexed
//! HTTP/2 connections are shared per backend, used in turn.
//!
//! Connections opened with a PROXY protocol header belong to the client
//! connection the header describes, and are only reused for its requests.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use hyper::Request;
use hyper::Response;
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_core::config::UpstreamGroup;
use rxh_core::pool::Upstream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::http::body::{Body, BodyError};
use crate::per_core;
use crate::server::MAX_HEADERS;
use crate::stream::Dialer;

/// Idle connections by backend address, then by the preface they were
/// opened with. Two levels, so that a lookup borrows both keys instead of
/// building one.
#[derive(Debug)]
struct IdlePool {
    lists: HashMap<String, HashMap<Vec<u8>, Vec<Idle>>>,
    /// Last time expired connections of every key were dropped.
    swept: Instant,
}

impl IdlePool {
    /// List of the connections to `address` opened with `preface`. The keys
    /// are only copied the first time they are seen.
    fn list_mut(&mut self, address: &str, preface: &[u8]) -> &mut Vec<Idle> {
        if !self.lists.contains_key(address) {
            self.lists.insert(address.to_owned(), HashMap::new());
        }
        let prefaces = self.lists.get_mut(address).expect("inserted above");
        if !prefaces.contains_key(preface) {
            prefaces.insert(preface.to_owned(), Vec::new());
        }
        prefaces.get_mut(preface).expect("inserted above")
    }
}

#[derive(Debug)]
struct Idle {
    sender: http1::SendRequest<Body>,
    since: Instant,
}

/// HTTP/2 connections to one backend.
#[derive(Debug, Default)]
struct Http2Pool {
    senders: Vec<Http2Sender>,
    /// Connections being opened, which already count toward the limit.
    dialing: usize,
    /// Position of the connection used last.
    next: usize,
}

/// A shared HTTP/2 connection.
#[derive(Debug, Clone)]
pub(crate) struct Http2Sender {
    sender: http2::SendRequest<Body>,
    /// Requests it answered or failed so far.
    outcomes: Arc<AtomicUsize>,
}

/// A request waiting for its response on a shared connection. Given up on
/// (a timeout, a client that left) without the connection giving an answer
/// to any request meanwhile, it takes the connection out of the pool: a hung
/// one looks open, and every later request would wait on it too. The streams
/// already on it go on, and it closes after the last one.
struct Waiting<'a> {
    transport: &'a Transport,
    address: &'a str,
    outcomes: Arc<AtomicUsize>,
    /// `outcomes` when the request was sent.
    before: usize,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.outcomes.load(Ordering::Relaxed) != self.before {
            return;
        }
        let mut pools = self
            .transport
            .shard()
            .http2
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pool) = pools.get_mut(self.address) {
            pool.senders
                .retain(|kept| !Arc::ptr_eq(&kept.outcomes, &self.outcomes));
        }
    }
}

/// Connections kept by one runtime. A connection is driven by a task of the
/// runtime that opened it, so reusing it from another one would move every
/// request between threads.
#[derive(Debug)]
struct Shard {
    idle: Arc<Mutex<IdlePool>>,
    http2: Mutex<HashMap<String, Http2Pool>>,
}

/// One of the `http2_conns_per_host` slots of `address`, held while its
/// connection is being opened. Dropping it frees the slot, also when the
/// dial fails or the request is cancelled.
struct Http2Dial<'a> {
    pools: &'a Mutex<HashMap<String, Http2Pool>>,
    address: &'a str,
}

impl Drop for Http2Dial<'_> {
    fn drop(&mut self) {
        let mut pools = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pool) = pools.get_mut(self.address) {
            pool.dialing -= 1;
        }
    }
}

/// Slot of `max_conns_per_host`, free again once every clone is dropped.
pub(crate) type Permit = Option<Arc<OwnedSemaphorePermit>>;

/// Connection ready to carry one request.
#[derive(Debug)]
pub(crate) enum Connection {
    /// HTTP/1.1, possibly taken from the idle pool.
    Http1 {
        sender: http1::SendRequest<Body>,
        reused: bool,
        permit: Permit,
    },

    /// Shared HTTP/2 connection. `reused` if it was open already.
    Http2 { sender: Http2Sender, reused: bool },
}

/// Why [`Transport::send`] failed.
#[derive(Debug)]
pub(crate) enum SendError {
    /// A pooled connection was closed before the request was written. The
    /// request is returned untouched and can go to any backend.
    Stale(Box<Request<Body>>),

    /// The backend answered that it did not process the request (RFC 9113,
    /// section 8.7), so it can be sent again whatever its method. That is no
    /// failure: restarting servers do it routinely.
    Refused(io::Error),

    /// The request failed after it may have reached the backend.
    Failed(io::Error),
}

/// Connection pool for one load balancing group.
#[derive(Debug)]
pub(crate) struct Transport {
    dialer: Arc<Dialer>,
    keepalive: Duration,
    max_idle: usize,
    h2c: bool,
    max_conns: usize,
    /// One semaphore of `max_conns` permits per backend address.
    limits: Mutex<HashMap<String, Arc<Semaphore>>>,
    http2_conns: usize,
    /// One per runtime, see [`per_core::index`].
    shards: Box<[Shard]>,
}

impl Transport {
    /// Pool with separate connections for each of `runtimes` runtimes.
    pub(crate) fn new(settings: &UpstreamGroup, dialer: Arc<Dialer>, runtimes: usize) -> Self {
        let shards = (0..runtimes.max(1)).map(|_| Shard {
            idle: Arc::new(Mutex::new(IdlePool {
                lists: HashMap::new(),
                swept: Instant::now(),
            })),
            http2: Mutex::default(),
        });
        Self {
            dialer,
            keepalive: settings.keepalive,
            max_idle: settings.keepalive_idle_conns_per_host,
            h2c: settings.h2c,
            max_conns: settings.max_conns_per_host,
            limits: Mutex::default(),
            http2_conns: settings.http2_conns_per_host,
            shards: shards.collect(),
        }
    }

    /// Connections of the calling runtime.
    fn shard(&self) -> &Shard {
        &self.shards[per_core::index() % self.shards.len()]
    }

    /// Returns a connection to `address`, reusing an idle one if possible.
    /// With `max_conns_per_host`, waits until the backend has a free slot.
    /// Errors here happen before the request is consumed, so they can be
    /// retried on another backend.
    ///
    /// A non-empty `preface` (a PROXY protocol header) starts every new
    /// connection, and only connections opened with the same one are reused.
    /// It is not sent on `h2c` connections, which all clients share; the
    /// configuration rejects that combination.
    pub(crate) async fn connect(&self, address: &str, preface: &[u8]) -> io::Result<Connection> {
        if self.h2c {
            let dial: Option<Http2Dial<'_>> = match self.pick_http2(address) {
                Ok(sender) => {
                    return Ok(Connection::Http2 {
                        sender,
                        reused: true,
                    });
                }
                Err(dial) => dial,
            };

            let stream = self.dialer.dial(address).await?;
            let (sender, connection) = http2::Builder::new(TokioExecutor::new())
                .handshake(TokioIo::new(stream))
                .await
                .map_err(io::Error::other)?;
            tokio::task::spawn(async move {
                if let Err(err) = connection.await
                    && !is_idle_timeout(&err)
                {
                    eprintln!("upstream h2c connection error: {err}");
                }
            });
            let sender = Http2Sender {
                sender,
                outcomes: Arc::default(),
            };
            // Without a slot the connection only carries this request.
            if dial.is_some() {
                let mut pools = self
                    .shard()
                    .http2
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(pool) = pools.get_mut(address) {
                    pool.senders.push(sender.clone());
                }
            }
            return Ok(Connection::Http2 {
                sender,
                reused: false,
            });
        }

        let permit = self.acquire(address).await;
        if let Some(sender) = self.take_idle(address, preface) {
            return Ok(Connection::Http1 {
                sender,
                reused: true,
                permit,
            });
        }

        Ok(Connection::Http1 {
            sender: self.dial_http1(address, preface).await?,
            reused: false,
            permit,
        })
    }

    /// Returns the next open HTTP/2 connection to `address` once the backend
    /// has `http2_conns_per_host` of them, open or being opened. Otherwise
    /// the caller dials one: with the returned slot it joins the pool,
    /// without one (every slot is still dialing) it is not kept.
    fn pick_http2<'a>(&'a self, address: &'a str) -> Result<Http2Sender, Option<Http2Dial<'a>>> {
        let shard = self.shard();
        let mut pools = shard.http2.lock().unwrap_or_else(PoisonError::into_inner);
        // The address is only copied for the first request to a backend.
        if !pools.contains_key(address) {
            pools.insert(address.to_owned(), Http2Pool::default());
        }
        let pool = pools.get_mut(address).expect("inserted above");
        pool.senders.retain(|kept| !kept.sender.is_closed());

        if pool.senders.len() + pool.dialing < self.http2_conns {
            pool.dialing += 1;
            return Err(Some(Http2Dial {
                pools: &shard.http2,
                address,
            }));
        }
        if pool.senders.is_empty() {
            return Err(None);
        }
        pool.next = (pool.next + 1) % pool.senders.len();
        Ok(pool.senders[pool.next].clone())
    }

    /// Waits for one of the `max_conns_per_host` slots of `address`.
    async fn acquire(&self, address: &str) -> Permit {
        if self.max_conns == 0 {
            return None;
        }
        let semaphore = {
            let mut limits = self.limits.lock().unwrap_or_else(PoisonError::into_inner);
            // The address is only copied for the first request to a backend.
            match limits.get(address) {
                Some(semaphore) => Arc::clone(semaphore),
                None => {
                    let semaphore = Arc::new(Semaphore::new(self.max_conns));
                    limits.insert(address.to_owned(), Arc::clone(&semaphore));
                    semaphore
                }
            }
        };
        let permit = semaphore
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        Some(Arc::new(permit))
    }

    async fn dial_http1(
        &self,
        address: &str,
        preface: &[u8],
    ) -> io::Result<http1::SendRequest<Body>> {
        let stream = self.dialer.dial_with_preface(address, preface).await?;
        let (sender, connection) = http1::Builder::new()
            .preserve_header_case(true)
            .max_headers(MAX_HEADERS)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(io::Error::other)?;
        tokio::task::spawn(async move {
            if let Err(err) = connection.with_upgrades().await
                && !is_idle_timeout(&err)
                && !is_unwanted_body(&err)
            {
                eprintln!("upstream connection error: {err}");
            }
        });
        Ok(sender)
    }

    fn take_idle(&self, address: &str, preface: &[u8]) -> Option<http1::SendRequest<Body>> {
        let mut idle = self
            .shard()
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let list = idle.lists.get_mut(address)?.get_mut(preface)?;
        while let Some(entry) = list.pop() {
            if entry.since.elapsed() < self.keepalive && entry.sender.is_ready() {
                return Some(entry.sender);
            }
        }
        None
    }

    /// Puts the connection back in the idle pool once the response body has
    /// been read completely. `permit` is held until then, or until the
    /// connection closes.
    fn recycle(
        &self,
        upstream: &Arc<Upstream>,
        preface: &[u8],
        mut sender: http1::SendRequest<Body>,
        permit: Permit,
    ) {
        let pooled = !self.keepalive.is_zero() && self.max_idle > 0;
        if !pooled && permit.is_none() {
            return;
        }

        let idle = Arc::clone(&self.shard().idle);
        let (keepalive, max_idle) = (self.keepalive, self.max_idle);
        // The task shares the backend instead of copying its address. An
        // empty preface, the usual one, is not allocated.
        let upstream = Arc::clone(upstream);
        let preface = preface.to_vec();

        tokio::task::spawn(async move {
            // Dropped last, after the connection is idle or closed.
            let _permit = permit;
            if sender.ready().await.is_err() || !pooled {
                return;
            }
            let mut idle = idle.lock().unwrap_or_else(PoisonError::into_inner);
            let fresh =
                |entry: &Idle| entry.since.elapsed() < keepalive && !entry.sender.is_closed();
            // With a PROXY header every client connection has its own key, which is
            // never asked for again once the client is gone.
            if idle.swept.elapsed() >= keepalive {
                idle.lists.retain(|_, prefaces| {
                    prefaces.retain(|_, list| {
                        list.retain(fresh);
                        !list.is_empty()
                    });
                    !prefaces.is_empty()
                });
                idle.swept = Instant::now();
            }
            let list = idle.list_mut(upstream.address(), &preface);
            list.retain(fresh);
            if list.len() < max_idle {
                list.push(Idle {
                    sender,
                    since: Instant::now(),
                });
            }
        });
    }

    /// Sends `request` over `connection`. The caller keeps the returned
    /// permit until it is done with the response body or the upgraded tunnel.
    pub(crate) async fn send(
        &self,
        upstream: &Arc<Upstream>,
        preface: &[u8],
        connection: Connection,
        request: Request<Body>,
    ) -> Result<(Response<Incoming>, Permit), SendError> {
        match connection {
            Connection::Http2 {
                sender:
                    Http2Sender {
                        mut sender,
                        outcomes,
                    },
                reused,
            } => {
                let waiting = Waiting {
                    transport: self,
                    address: upstream.address(),
                    before: outcomes.load(Ordering::Relaxed),
                    outcomes,
                };
                let sent = sender.try_send_request(request).await;
                waiting.outcomes.fetch_add(1, Ordering::Relaxed);
                match sent {
                    Ok(response) => Ok((response, None)),
                    Err(mut err) => match err.take_message() {
                        Some(request) if reused => Err(SendError::Stale(Box::new(request))),
                        message => {
                            let err = err.into_error();
                            // Canceled: the connection ended while the
                            // request waited for its stream.
                            let unsent = message.is_none() && reused && err.is_canceled();
                            let refused = unsent || is_refusal(&err);
                            let err = io::Error::other(err);
                            Err(if refused {
                                SendError::Refused(err)
                            } else {
                                SendError::Failed(err)
                            })
                        }
                    },
                }
            }
            Connection::Http1 {
                mut sender,
                reused,
                permit,
            } => match sender.try_send_request(request).await {
                Ok(response) => {
                    self.recycle(upstream, preface, sender, permit.clone());
                    Ok((response, permit))
                }
                Err(mut err) => match err.take_message() {
                    Some(request) if reused => Err(SendError::Stale(Box::new(request))),
                    _ => Err(SendError::Failed(io::Error::other(err.into_error()))),
                },
            },
        }
    }

    /// Drops the idle connections to `address` opened with `preface`, after
    /// one of them was found dead.
    pub(crate) fn forget(&self, address: &str, preface: &[u8]) {
        let mut idle = self
            .shard()
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(prefaces) = idle.lists.get_mut(address) {
            prefaces.remove(preface);
        }
    }

    /// True when requests must be HTTP/2 with an absolute URI.
    pub(crate) fn is_h2c(&self) -> bool {
        self.h2c
    }
}

/// True when the backend says with `GOAWAY` or `REFUSED_STREAM` that it did
/// not process the request. The h2 crate gives the `GOAWAY` error only to
/// the streams above the last one the backend names as processed.
fn is_refusal(err: &hyper::Error) -> bool {
    std::error::Error::source(err)
        .and_then(|source| source.downcast_ref::<h2::Error>())
        .is_some_and(|err| {
            err.is_remote()
                && (err.is_go_away() || err.reason() == Some(h2::Reason::REFUSED_STREAM))
        })
}

/// True when the connection was given up because its backend answered
/// without asking for the request body.
fn is_unwanted_body(err: &hyper::Error) -> bool {
    std::error::Error::source(err)
        .and_then(|source| source.downcast_ref::<BodyError>())
        .is_some_and(|err| matches!(err, BodyError::Unwanted))
}

/// True when `err` was caused by the upstream `read_timeout` firing, which
/// is how idle pooled connections end.
pub(crate) fn is_idle_timeout(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = err.source();
    while let Some(inner) = source {
        if let Some(io) = inner.downcast_ref::<io::Error>()
            && io.kind() == io::ErrorKind::TimedOut
        {
            return true;
        }
        source = inner.source();
    }
    false
}
