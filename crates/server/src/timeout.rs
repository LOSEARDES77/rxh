//! Stream wrappers behind the timeout options: per operation limits for
//! upstream sockets ([`Timed`]) and shared activity tracking for idle
//! client connections ([`Watched`]).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Sleep, sleep};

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
