//! Layer 4 TCP proxy: picks a backend per connection and copies bytes both
//! ways. Optional TLS termination and the choice of the `match` entry happen
//! before this, in the listener.
//!
//! On Linux, when neither side is encrypted by rxh and the backend is a TCP
//! socket, the bytes move with `splice` and never leave the kernel. Every
//! other case (TLS on either side, unix socket backends, other systems)
//! copies through a user space buffer.
//!
//! Each direction ends on its own. When one side is gone (its connection
//! failed), what it sent before still reaches the other side, which then
//! gets the same ending: end of file, or a reset after a reset.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rxh_core::config::ProxyProtocol;
use rxh_core::pool::{SelectContext, Upstream};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_rustls::server::TlsStream;

use crate::l4match::{L4Matcher, Rewind};
use crate::log::{self, ListenerLog};
use crate::metrics;
use crate::proxy_protocol;
use crate::registry::{Group, Split};
#[cfg(target_os = "linux")]
use crate::splice;
use crate::stream::UpstreamStream;
use crate::timeout::{self, Stamp, Timed};
use crate::upstream::{self, DialError};

/// How long a side whose peer is gone may neither take what is left for it
/// nor close before it is cut off, like Nginx `lingering_timeout`.
const LINGER_IDLE: Duration = Duration::from_secs(10);

/// How long such a side may go on sending once it has taken everything, like
/// Nginx `lingering_time`.
const LINGER: Duration = Duration::from_secs(30);

/// Time limits of a proxied connection.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Limits {
    /// Close after this long without traffic in either direction.
    pub(crate) idle: Option<Duration>,

    /// Close after this long, whatever the traffic.
    pub(crate) stream: Option<Duration>,
}

/// One `match` entry of a `tcp` server.
#[derive(Debug)]
pub(crate) struct Route {
    /// Layer 4 matchers of the entry.
    pub(crate) matcher: L4Matcher,

    /// Backends of the entry's `forward`.
    pub(crate) split: Split,
}

/// A client connection, which says whether its bytes can stay in the kernel.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) trait Client: AsyncRead + AsyncWrite + Unpin {
    /// The TCP socket whose bytes are the bytes of this stream, or `None`
    /// when the stream transforms them (TLS).
    fn socket(&self) -> Option<&TcpStream>;

    /// True while reads return bytes read ahead instead of reading the
    /// socket.
    fn has_replay(&self) -> bool;

    /// The TCP socket at the bottom of this stream, under TLS too.
    fn transport(&self) -> Option<&TcpStream> {
        self.socket()
    }
}

impl Client for TcpStream {
    fn socket(&self) -> Option<&TcpStream> {
        Some(self)
    }

    fn has_replay(&self) -> bool {
        false
    }
}

impl<S: Client> Client for Rewind<S> {
    fn socket(&self) -> Option<&TcpStream> {
        self.get_ref().socket()
    }

    fn has_replay(&self) -> bool {
        self.has_prefix() || self.get_ref().has_replay()
    }

    fn transport(&self) -> Option<&TcpStream> {
        self.get_ref().transport()
    }
}

impl<S: Client> Client for TlsStream<S> {
    fn socket(&self) -> Option<&TcpStream> {
        None
    }

    fn has_replay(&self) -> bool {
        false
    }

    fn transport(&self) -> Option<&TcpStream> {
        self.get_ref().0.transport()
    }
}

/// Why a copy from one side to the other stopped before the end of file.
#[derive(Debug)]
pub(crate) enum CopyError {
    /// The side it reads failed.
    Read(io::Error),

    /// The side it writes to failed.
    Write(io::Error),
}

#[derive(Debug, Clone, Copy)]
enum Side {
    Client,
    Backend,
}

/// A connection that did not end with an end of file from both sides.
#[derive(Debug)]
struct Broken {
    error: io::Error,
    /// The side that still works, and whether the other one was reset.
    /// `None` cuts both.
    left: Option<(Side, bool)>,
}

impl Broken {
    fn new(error: io::Error, left: Side) -> Self {
        let reset = error.kind() == io::ErrorKind::ConnectionReset;
        // A time limit is there to free both connections.
        let left = (error.kind() != io::ErrorKind::TimedOut).then_some((left, reset));
        Self { error, left }
    }
}

/// Copies both ways until both sides reach end of file or one is gone, and
/// closes the side that is left. `stamp` counts the bytes read from `client`
/// and written to it.
async fn relay<S: Client>(
    client: &mut S,
    backend: &mut Timed<UpstreamStream>,
    stamp: &Stamp,
) -> io::Result<()> {
    let Err(Broken { error, left }) = copy_both(client, backend, stamp).await else {
        return Ok(());
    };
    match left {
        Some((Side::Client, reset)) => close(client, S::transport, reset).await,
        Some((Side::Backend, reset)) => {
            close(backend, |backend| backend.get_ref().transport(), reset).await;
        }
        None => {}
    }
    Err(error)
}

async fn copy_both<S: Client>(
    client: &mut S,
    backend: &mut Timed<UpstreamStream>,
    stamp: &Stamp,
) -> Result<(), Broken> {
    let (up_ended, up_end) = oneshot::channel();
    let (down_ended, down_end) = oneshot::channel();
    let sent = |bytes| stamp.record_read(bytes);
    let received = |bytes| stamp.record_written(bytes);

    #[cfg(target_os = "linux")]
    if client.socket().is_some() && matches!(backend.get_ref(), UpstreamStream::Tcp(_)) {
        // Bytes read while sniffing or parsing a PROXY header are in user
        // space already.
        let mut replay = Vec::new();
        while client.has_replay() {
            if let Err(error) = client.read_buf(&mut replay).await {
                return Err(Broken::new(error, Side::Backend));
            }
        }

        let (read_limit, write_limit) = backend.limits();
        let (Some(client), UpstreamStream::Tcp(backend)) = (client.socket(), backend.get_ref())
        else {
            unreachable!("both sides were plain TCP sockets before the replay");
        };
        let read_limit = read_limit.map(|limit| (limit, stamp));
        let up = async {
            let result = splice::copy(&replay, client, backend, None, write_limit, sent).await;
            if report(up_ended, result) {
                splice::discard(client).await;
            }
        };
        let down = async {
            let result = splice::copy(&[], backend, client, read_limit, None, received).await;
            if report(down_ended, result) {
                splice::discard(backend).await;
            }
        };
        return until_settled(up, down, up_end, down_end).await;
    }

    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut backend_read, mut backend_write) = tokio::io::split(backend);
    let up = async {
        let result = copy(&mut client_read, &mut backend_write, sent).await;
        if report(up_ended, result) {
            let _ = tokio::io::copy(&mut client_read, &mut tokio::io::sink()).await;
        }
    };
    let down = async {
        let result = copy(&mut backend_read, &mut client_write, received).await;
        if report(down_ended, result) {
            let _ = tokio::io::copy(&mut backend_read, &mut tokio::io::sink()).await;
        }
    };
    until_settled(up, down, up_end, down_end).await
}

/// How a copy ended.
type Copied = Result<(), CopyError>;

/// Tells `ended` how a copy ended. Returns whether its source has to be read
/// away: nobody takes its data any more, and a peer that is blocked sending
/// may not get to read what is on its way to it.
fn report(ended: oneshot::Sender<Copied>, result: Copied) -> bool {
    let discard = matches!(result, Err(CopyError::Write(_)));
    // The receiver is only gone when the relay is over.
    let _ = ended.send(result);
    discard
}

/// Copies `from` to `to` through a buffer until end of file, then shuts down
/// the write side of `to`. `moved` receives the bytes as they reach `to`.
async fn copy(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    moved: impl Fn(u64),
) -> Copied {
    let mut buffer = vec![0; 8 * 1024];
    loop {
        let read = from.read(&mut buffer).await.map_err(CopyError::Read)?;
        if read == 0 {
            return to.shutdown().await.map_err(CopyError::Write);
        }
        to.write_all(&buffer[..read])
            .await
            .map_err(CopyError::Write)?;
        to.flush().await.map_err(CopyError::Write)?;
        moved(read as u64);
    }
}

/// Runs both directions until nothing more has to be copied.
async fn until_settled(
    up: impl Future<Output = ()>,
    down: impl Future<Output = ()>,
    mut up_end: oneshot::Receiver<Copied>,
    mut down_end: oneshot::Receiver<Copied>,
) -> Result<(), Broken> {
    let settled = async {
        tokio::select! {
            biased;
            first = &mut up_end => settle(first, Side::Client, down_end).await,
            first = &mut down_end => settle(first, Side::Backend, up_end).await,
        }
    };
    let copies = async {
        tokio::join!(up, down);
        std::future::pending().await
    };
    tokio::select! {
        result = settled => result,
        never = copies => never,
    }
}

/// Decides what is left to do after `first`, the end of the copy that reads
/// `source`, waiting for `second`, the end of the other one, if that can
/// still deliver something.
async fn settle(
    first: Result<Copied, oneshot::error::RecvError>,
    source: Side,
    second: oneshot::Receiver<Copied>,
) -> Result<(), Broken> {
    const REPORTS: &str = "a copy reports its end before it is dropped";
    let target = match source {
        Side::Client => Side::Backend,
        Side::Backend => Side::Client,
    };
    match first.expect(REPORTS) {
        Ok(()) => match second.await.expect(REPORTS) {
            Ok(()) => Ok(()),
            // `source` closed, and refuses what is still sent to it.
            Err(CopyError::Write(error)) => Err(Broken::new(error, target)),
            Err(CopyError::Read(error)) => Err(Broken::new(error, source)),
        },
        Err(CopyError::Read(error)) => Err(Broken::new(error, target)),
        Err(CopyError::Write(error)) => {
            let mut broken = Broken::new(error, source);
            if let Some((_, reset)) = &mut broken.left {
                // `target` is gone, but it may have answered before.
                match second.await.expect(REPORTS) {
                    Ok(()) => {}
                    // The kernel reports a reset once, to either copy.
                    Err(CopyError::Read(error)) => {
                        *reset |= error.kind() == io::ErrorKind::ConnectionReset;
                    }
                    Err(CopyError::Write(_)) => broken.left = None,
                }
            }
            Err(broken)
        }
    }
}

/// Ends the connection to the side that is left once the other one is gone:
/// with a reset if that one was `reset`, so that a truncated stream does not
/// look complete, else with an end of file.
///
/// Closing a socket with unread data resets it, and a reset throws away what
/// the peer has not received yet. So the peer gets time to take it, and what
/// it still sends is read away.
async fn close<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    transport: impl Fn(&S) -> Option<&TcpStream>,
    reset: bool,
) {
    let queued = |stream: &S| transport(stream).and_then(timeout::unacknowledged);
    let mut left = queued(stream);
    // Where the system does not tell what the peer has received, delivering
    // it matters more than the reset.
    let reset = reset && left.is_some();
    if !reset {
        match tokio::time::timeout(LINGER_IDLE, stream.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return,
        }
    }

    let tick = Duration::from_millis(if reset { 10 } else { 250 });
    let mut buffer = vec![0; 8 * 1024];
    let mut open = true;
    let started = Instant::now();
    let mut progress = started;
    while progress.elapsed() < LINGER_IDLE {
        let delivered = left.unwrap_or(0) == 0;
        if delivered && (reset || started.elapsed() >= LINGER) {
            break;
        }
        if open {
            match tokio::time::timeout(tick, stream.read(&mut buffer)).await {
                Ok(Ok(0)) if reset => open = false,
                Ok(Ok(0) | Err(_)) => return,
                Ok(Ok(_)) if delivered => progress = Instant::now(),
                Ok(Ok(_)) | Err(_) => {}
            }
        } else {
            tokio::time::sleep(tick).await;
        }
        let now = queued(stream);
        if now != left {
            left = now;
            progress = Instant::now();
        }
    }
    if reset && let Some(socket) = transport(stream) {
        let _ = socket.set_zero_linger();
    }
}

/// Proxies one client connection to a backend of `group`.
pub(crate) async fn proxy<S>(
    client: S,
    peer: SocketAddr,
    local: SocketAddr,
    group: &Group,
    proxy_protocol: Option<ProxyProtocol>,
    limits: Limits,
    log: &ListenerLog,
) where
    S: Client,
{
    let log_name = &*log.log_name;
    let started = Instant::now();
    metrics::global().record_l4(&log.server, "tcp");
    let context = SelectContext::l4(peer.ip());
    let dialer = &group.dialer;
    let preface: Vec<u8> = proxy_protocol
        .map(|version| proxy_protocol::header(version, peer, local))
        .unwrap_or_default();
    let preface = &preface;

    // Kept until the connection ends.
    let mut retry_permit = None;
    let dialed = upstream::connect_with_retries(
        &group.pool,
        &context,
        &mut retry_permit,
        |upstream: Arc<Upstream>| async move {
            dialer.dial_with_preface(upstream.address(), preface).await
        },
    )
    .await;

    // Every way a connection can end writes one access record in JSON mode;
    // text mode keeps the operational messages.
    let json = |upstream: Option<&str>, sent: u64, received: u64| {
        if !log.logger.keeps(None, started.elapsed()) {
            return;
        }
        log.logger.access_json(|| {
            serde_json::json!({
                "ts": log::now(),
                "server": &*log.server,
                "protocol": "tcp",
                "remote": peer.to_string(),
                "upstream": upstream,
                "bytes_sent": sent,
                "bytes_received": received,
                "duration_ms": log::millis(started.elapsed()),
            })
        });
    };
    let text = log.logger.is_text();

    let (selection, _guard, mut backend) = match dialed {
        Ok(dialed) => dialed,
        Err(DialError::NoUpstream) => {
            json(None, 0, 0);
            if text {
                eprintln!("{log_name} => {peer}: no upstreams available");
            }
            return;
        }
        Err(DialError::Connect(err)) => {
            json(None, 0, 0);
            if text {
                eprintln!("{log_name} => {peer}: all dial attempts failed: {err}");
            }
            return;
        }
    };

    selection.upstream.record_success();
    let address = selection.upstream.address();

    // Traffic from the client is a read of `client`, traffic from the backend
    // a write to it.
    let stamp = Stamp::new();
    let mut client = client;
    let copy = relay(&mut client, &mut backend, &stamp);
    let idle = async {
        match limits.idle {
            Some(idle) => stamp.idle_for(idle, || false).await,
            None => std::future::pending().await,
        }
    };
    let lifetime = async {
        match limits.stream {
            Some(stream) => tokio::time::sleep(stream).await,
            None => std::future::pending().await,
        }
    };

    // Reads of `client` were sent upstream, writes to it were received; the
    // stamp keeps the counts when a timeout or an error drops the copy.
    let moved = || (stamp.read(), stamp.written());
    tokio::select! {
        result = copy => match result {
            Ok(()) => {
                let (sent, received) = moved();
                json(Some(address), sent, received);
                if log.logger.keeps(None, started.elapsed()) {
                    log.logger.access_text(|line| {
                        log::push(
                            line,
                            format_args!(
                                "{peer} -> {log_name} TCP {address} sent {sent}B received \
                                 {received}B"
                            ),
                        );
                    });
                }
            }
            Err(err) => {
                let (sent, received) = moved();
                json(Some(address), sent, received);
                if text {
                    eprintln!("{peer} -> {log_name} TCP {address} closed: {err}");
                }
            }
        },
        () = idle => {
            let (sent, received) = moved();
            json(Some(address), sent, received);
            if text {
                println!("{peer} -> {log_name} TCP {address} closed: idle timeout");
            }
        }
        () = lifetime => {
            let (sent, received) = moved();
            json(Some(address), sent, received);
            if text {
                println!("{peer} -> {log_name} TCP {address} closed: stream timeout");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn rewound_socket_is_spliceable_once_replayed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let mut client = Rewind::new(b"ab".to_vec(), Rewind::new(b"c".to_vec(), socket));

        assert!(client.socket().is_some());
        let mut replayed = [0; 3];
        for expected in [b"ab".as_slice(), b"c"] {
            assert!(client.has_replay());
            let read = client.read(&mut replayed).await.unwrap();
            assert_eq!(&replayed[..read], expected);
        }
        assert!(!client.has_replay());
    }
}
