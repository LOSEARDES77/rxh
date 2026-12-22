//! Stream wrappers behind the timeout options: per operation limits for
//! upstream sockets ([`Timed`]), the limit of what a client may leave unread
//! ([`Unsent`]) and shared activity tracking for idle client connections
//! ([`Watched`]).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Sleep, sleep};

use crate::tcp;

/// Fails an operation that stays pending longer than `limit` without progress.
#[derive(Debug, Default)]
struct Limit {
    limit: Option<Duration>,
    sleep: Option<Pin<Box<Sleep>>>,
}

impl Limit {
    /// Outcome of an operation that returned `result`. `progress` is the last
    /// time something else moved, which pushes the deadline back.
    fn poll<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
        progress: Option<Instant>,
    ) -> Poll<io::Result<T>> {
        let Some(limit) = self.limit else {
            return result;
        };
        if result.is_ready() {
            self.sleep = None;
            return result;
        }
        let timer = self.sleep.get_or_insert_with(|| Box::pin(sleep(limit)));
        while timer.as_mut().poll(cx).is_ready() {
            let left = progress.map_or(Duration::ZERO, |at| limit.saturating_sub(at.elapsed()));
            if left.is_zero() {
                self.sleep = None;
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "no progress")));
            }
            timer.as_mut().reset(tokio::time::Instant::now() + left);
        }
        Poll::Pending
    }
}

/// Stream whose reads and writes fail with `TimedOut` after making no
/// progress for the configured time. A peer that takes what is written to it
/// has nothing to answer yet, so writes count as progress of a read.
#[derive(Debug)]
pub(crate) struct Timed<S> {
    inner: S,
    read: Limit,
    write: Limit,
    /// Last write, kept while reads have a limit.
    written: Option<Instant>,
}

impl<S> Timed<S> {
    pub(crate) fn new(inner: S, read: Option<Duration>, write: Option<Duration>) -> Self {
        Self {
            inner,
            read: Limit {
                limit: read,
                sleep: None,
            },
            write: Limit {
                limit: write,
                sleep: None,
            },
            written: None,
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn get_ref(&self) -> &S {
        &self.inner
    }

    /// Read and write limits, in that order.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn limits(&self) -> (Option<Duration>, Option<Duration>) {
        (self.read.limit, self.write.limit)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Timed<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        this.read.poll(cx, result, this.written)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Timed<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        if this.read.limit.is_some() && matches!(result, Poll::Ready(Ok(1..))) {
            this.written = Some(Instant::now());
        }
        this.write.poll(cx, result, None)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_flush(cx);
        this.write.poll(cx, result, None)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Client socket whose writes fail with `TimedOut` once the peer took nothing
/// for `limit` while something waits to be written. It wraps the socket
/// itself, below TLS, to see every byte that moves.
#[derive(Debug)]
pub(crate) struct Unsent<S> {
    inner: S,
    limit: Option<Duration>,
    /// Cleared when the connection stops carrying HTTP responses.
    active: Arc<AtomicBool>,
    blocked: Option<Blocked>,
}

/// A write that waits for room in the socket.
#[derive(Debug)]
struct Blocked {
    /// Bytes the peer had not acknowledged at `since`.
    queued: Option<usize>,
    /// Last time the peer acknowledged something.
    since: Instant,
    check: Pin<Box<Sleep>>,
}

impl<S> Unsent<S> {
    /// No limit applies while `active` is false.
    pub(crate) fn new(inner: S, limit: Option<Duration>, active: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            limit,
            active,
            blocked: None,
        }
    }
}

impl<S: tcp::Client> tcp::Client for Unsent<S> {
    fn socket(&self) -> Option<&TcpStream> {
        self.inner.socket()
    }

    fn has_replay(&self) -> bool {
        self.inner.has_replay()
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Unsent<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: tcp::Client> AsyncWrite for Unsent<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        let limit = this
            .limit
            .filter(|_| result.is_pending() && this.active.load(Ordering::Relaxed));
        let Some(limit) = limit else {
            this.blocked = None;
            return result;
        };
        // The socket only reports room once a good part of its buffer is
        // free, which takes a slow client longer than `limit`: what it
        // acknowledged meanwhile is asked of the kernel.
        let queued = || this.inner.socket().and_then(unacknowledged);
        let interval = (limit / 4).min(Duration::from_secs(5));
        let blocked = this.blocked.get_or_insert_with(|| Blocked {
            queued: queued(),
            since: Instant::now(),
            check: Box::pin(sleep(interval)),
        });
        while blocked.check.as_mut().poll(cx).is_ready() {
            let now = queued();
            if now != blocked.queued {
                blocked.queued = now;
                blocked.since = Instant::now();
            }
            let left = limit.saturating_sub(blocked.since.elapsed());
            if left.is_zero() {
                this.blocked = None;
                let message = format!("the client took nothing of a response for {limit:?}");
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, message)));
            }
            let next = tokio::time::Instant::now() + left.min(interval);
            blocked.check.as_mut().reset(next);
        }
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Bytes written to `socket` that the peer has not acknowledged yet.
#[cfg(target_os = "linux")]
fn unacknowledged(socket: &TcpStream) -> Option<usize> {
    use std::os::fd::AsRawFd;

    let mut bytes: libc::c_int = 0;
    // SAFETY: the descriptor is open while `socket` is borrowed, and
    // `TIOCOUTQ` (`SIOCOUTQ` on sockets) writes one `c_int` to the pointer.
    let result = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &raw mut bytes) };
    (result == 0).then(|| usize::try_from(bytes).ok()).flatten()
}

/// Unknown: only room in the socket counts as progress.
#[cfg(not(target_os = "linux"))]
fn unacknowledged(_socket: &TcpStream) -> Option<usize> {
    None
}

/// Time of the last byte moved in either direction, and the bytes moved.
#[derive(Debug)]
pub(crate) struct Stamp {
    start: Instant,
    last_millis: AtomicU64,
    read: AtomicU64,
    written: AtomicU64,
}

impl Stamp {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            last_millis: AtomicU64::new(0),
            read: AtomicU64::new(0),
            written: AtomicU64::new(0),
        })
    }

    /// Bytes read from the watched stream so far.
    pub(crate) fn read(&self) -> u64 {
        self.read.load(Ordering::Relaxed)
    }

    /// Bytes written to the watched stream so far.
    pub(crate) fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// Counts `bytes` read from the watched stream, as traffic.
    pub(crate) fn record_read(&self, bytes: u64) {
        self.touch();
        self.read.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Counts `bytes` written to the watched stream, as traffic.
    pub(crate) fn record_written(&self, bytes: u64) {
        self.touch();
        self.written.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Records traffic now.
    pub(crate) fn touch(&self) {
        let millis = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_millis.store(millis, Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        let now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        Duration::from_millis(now.saturating_sub(self.last_millis.load(Ordering::Relaxed)))
    }

    /// Completes once nothing moved for `limit` while `busy` is false.
    pub(crate) async fn idle_for(&self, limit: Duration, busy: impl Fn() -> bool) {
        loop {
            let idle = self.idle();
            let busy = busy();
            if !busy && idle >= limit {
                return;
            }
            let wait = if busy {
                limit
            } else {
                limit.saturating_sub(idle)
            };
            sleep(wait.max(Duration::from_millis(5))).await;
        }
    }
}

/// Stream that records its traffic in a [`Stamp`].
#[derive(Debug)]
pub(crate) struct Watched<S> {
    inner: S,
    stamp: Arc<Stamp>,
}

impl<S> Watched<S> {
    pub(crate) fn new(inner: S, stamp: Arc<Stamp>) -> Self {
        Self { inner, stamp }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn get_ref(&self) -> &S {
        &self.inner
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if result.is_ready() {
            let read = buf.filled().len().saturating_sub(before);
            this.stamp.record_read(read as u64);
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        match &result {
            Poll::Ready(Ok(written)) => this.stamp.record_written(*written as u64),
            Poll::Ready(Err(_)) => this.stamp.touch(),
            Poll::Pending => {}
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_for_survives_busy_flipping() {
        let stamp = Stamp::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        // Busy on odd calls: the connection is already past the limit.
        tokio::time::sleep(Duration::from_millis(30)).await;
        stamp
            .idle_for(Duration::from_millis(10), || {
                calls.fetch_add(1, Ordering::SeqCst).is_multiple_of(2)
            })
            .await;
    }
}
