//! Body types shared by requests and responses.

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use http::HeaderMap;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Frame, SizeHint};
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};
use tokio::time::Sleep;

use crate::timeout::Stamp;

/// Error of a [`Body`].
// Not a `Box<dyn Error>`: rustc then rejects the service future as not `Send`.
#[derive(Debug)]
pub(crate) enum BodyError {
    /// The connection the body comes from failed.
    Hyper(hyper::Error),

    /// Reading a file or compressing failed.
    Io(std::io::Error),

    /// The request body is larger than `request.max_body_size`.
    TooLarge,

    /// The client sent nothing more of the request body for
    /// `read_body_timeout`.
    Stalled,

    /// The backend answered without asking for the body, see
    /// [`crate::http::expect`].
    Unwanted,
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hyper(err) => err.fmt(f),
            Self::Io(err) => err.fmt(f),
            Self::TooLarge => f.write_str("request body over max_body_size"),
            Self::Unwanted => f.write_str("the backend did not ask for the request body"),
            Self::Stalled => {
                f.write_str("the client sent nothing more of it within read_body_timeout")
            }
        }
    }
}

impl std::error::Error for BodyError {}

/// Boxed body used for every request sent upstream and every response.
pub(crate) type Body = BoxBody<Bytes, BodyError>;

/// Boxes a body received by hyper.
pub(crate) fn incoming(body: hyper::body::Incoming) -> Body {
    body.map_err(BodyError::Hyper).boxed()
}

/// Reads `body` until it ends or `limit` bytes are held, and returns a body
/// that yields the bytes read followed by the rest. A body that fits has an
/// exact size, so it is sent with a `Content-Length`.
pub(crate) async fn buffer(mut body: Body, limit: usize) -> Result<Body, BodyError> {
    let mut data = BytesMut::new();
    let mut trailers = None;
    while data.len() < limit && !hyper::body::Body::is_end_stream(&body) {
        match body.frame().await.transpose()?.map(Frame::into_data) {
            Some(Ok(chunk)) => data.extend_from_slice(&chunk),
            Some(Err(frame)) => {
                // Trailers are the last frame.
                trailers = frame.into_trailers().ok();
                body = empty();
            }
            None => body = empty(),
        }
    }
    let buffered = Buffered {
        data: data.freeze(),
        trailers,
        rest: body,
    };
    Ok(buffered.boxed())
}

/// Body made by [`buffer`]: the buffered part, then the rest of the source.
struct Buffered {
    data: Bytes,
    trailers: Option<HeaderMap>,
    rest: Body,
}

impl hyper::body::Body for Buffered {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if !self.data.is_empty() {
            return Poll::Ready(Some(Ok(Frame::data(std::mem::take(&mut self.data)))));
        }
        if let Some(trailers) = self.trailers.take() {
            return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
        }
        Pin::new(&mut self.rest).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_empty() && self.trailers.is_none() && self.rest.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let mut hint = self.rest.size_hint();
        let buffered = self.data.len() as u64;
        // The upper bound first: `set_lower` asserts it stays below it.
        if let Some(upper) = hint.upper() {
            hint.set_upper(upper + buffered);
        }
        hint.set_lower(hint.lower() + buffered);
        hint
    }
}

/// Body that holds the data of `inner` back and yields it in batches: when
/// `interval` has passed since the first byte of the batch, when [`CHUNK`]
/// bytes are held, or when another frame or the end comes (Caddy
/// `flush_interval`).
pub(crate) struct Batched {
    inner: Body,
    interval: Duration,
    held: BytesMut,
    /// Trailers that arrived while data was held.
    trailers: Option<Frame<Bytes>>,
    deadline: Option<Pin<Box<Sleep>>>,
    done: bool,
}

impl Batched {
    pub(crate) fn new(inner: Body, interval: Duration) -> Self {
        Self {
            inner,
            interval,
            held: BytesMut::new(),
            trailers: None,
            deadline: None,
            done: false,
        }
    }

    fn flush(&mut self) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        self.deadline = None;
        Poll::Ready(Some(Ok(Frame::data(self.held.split().freeze()))))
    }
}

impl hyper::body::Body for Batched {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if let Some(trailers) = this.trailers.take() {
            return Poll::Ready(Some(Ok(trailers)));
        }
        while !this.done {
            match Pin::new(&mut this.inner).poll_frame(context) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => {
                        this.held.extend_from_slice(&data);
                        if this.held.len() >= CHUNK {
                            return this.flush();
                        }
                        if this.deadline.is_none() {
                            this.deadline = Some(Box::pin(tokio::time::sleep(this.interval)));
                        }
                    }
                    Err(frame) if this.held.is_empty() => return Poll::Ready(Some(Ok(frame))),
                    Err(frame) => {
                        this.trailers = Some(frame);
                        return this.flush();
                    }
                },
                // The held data is lost, but so is the response.
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
                Poll::Ready(None) => this.done = true,
                Poll::Pending => {
                    let due = this
                        .deadline
                        .as_mut()
                        .is_some_and(|deadline| deadline.as_mut().poll(context).is_ready());
                    return if due { this.flush() } else { Poll::Pending };
                }
            }
        }
        if this.held.is_empty() {
            Poll::Ready(None)
        } else {
            this.flush()
        }
    }

    fn is_end_stream(&self) -> bool {
        self.held.is_empty() && self.trailers.is_none() && (self.done || self.inner.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        if self.done {
            return SizeHint::with_exact(self.held.len() as u64);
        }
        let mut hint = self.inner.size_hint();
        let held = self.held.len() as u64;
        if let Some(upper) = hint.upper() {
            hint.set_upper(upper + held);
        }
        hint.set_lower(hint.lower() + held);
        hint
    }
}

/// Single chunk body.
pub(crate) fn full(chunk: impl Into<Bytes>) -> Body {
    Full::new(chunk.into())
        .map_err(|never| match never {})
        .boxed()
}

/// Empty body.
pub(crate) fn empty() -> Body {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

/// Body that keeps `guard` alive until the body is fully sent or dropped.
/// Used to count a request as in flight while its response streams.
pub(crate) struct Guarded<G> {
    inner: Body,
    guard: Option<G>,
}

impl<G> Guarded<G> {
    pub(crate) fn new(inner: Body, guard: G) -> Self {
        Self {
            inner,
            guard: Some(guard),
        }
    }
}

impl<G: Unpin> hyper::body::Body for Guarded<G> {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(context);
        if let Poll::Ready(None | Some(Err(_))) = poll {
            self.guard = None;
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Request body that fails once its reader waited for the client for
/// `limit` without getting anything. Time in which nobody reads it, because
/// the backend is slow, does not count.
pub(crate) struct Paced {
    inner: Body,
    limit: Duration,
    /// Runs while the reader waits.
    timer: Option<Pin<Box<Sleep>>>,
    pace: Arc<Pace>,
}

/// State of a [`Paced`] body.
#[derive(Debug, Default)]
pub(crate) struct Pace {
    stalled: AtomicBool,
    /// Set while a response is on its way to the client.
    answering: AtomicBool,
}

impl Pace {
    /// True once the body failed because the client stopped sending it.
    pub(crate) fn stalled(&self) -> bool {
        self.stalled.load(Ordering::Acquire)
    }

    /// Suspends the limit until the returned guard is dropped, with the
    /// response: both directions of a stream can be open, and the client may
    /// wait for the backend before it sends more.
    pub(crate) fn suspend(self: Arc<Self>) -> Suspended {
        self.answering.store(true, Ordering::Release);
        Suspended(self)
    }
}

/// Keeps the limit of a [`Paced`] body suspended.
pub(crate) struct Suspended(Arc<Pace>);

impl Drop for Suspended {
    fn drop(&mut self) {
        self.0.answering.store(false, Ordering::Release);
    }
}

impl Paced {
    pub(crate) fn new(inner: Body, limit: Duration) -> (Self, Arc<Pace>) {
        let pace = Arc::<Pace>::default();
        let body = Self {
            inner,
            limit,
            timer: None,
            pace: Arc::clone(&pace),
        };
        (body, pace)
    }
}

impl hyper::body::Body for Paced {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_frame(context);
        if poll.is_ready() {
            this.timer = None;
            return poll;
        }
        let limit = this.limit;
        let timer = this
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        while timer.as_mut().poll(context).is_ready() {
            if !this.pace.answering.load(Ordering::Acquire) {
                this.timer = None;
                this.pace.stalled.store(true, Ordering::Release);
                return Poll::Ready(Some(Err(BodyError::Stalled)));
            }
            timer.as_mut().reset(tokio::time::Instant::now() + limit);
        }
        Poll::Pending
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Most bytes of a request body an [`Upload`] keeps to send them again.
const REPLAY_LIMIT: usize = 64 * 1024;

/// Progress of a request body on its way to a backend: whose turn it is, and
/// whether the client broke it.
pub(crate) struct Upload {
    source: Mutex<Source>,
    /// Last time the body yielded something.
    progress: Arc<Stamp>,
    waiting: AtomicBool,
    failed: AtomicBool,
}

struct Source {
    body: Body,
    /// What the body yielded so far, `None` if it is not kept.
    sent: Option<Sent>,
}

#[derive(Default)]
struct Sent {
    data: BytesMut,
    trailers: Option<HeaderMap>,
}

impl Upload {
    /// Returns `body` wrapped to be sent, and its progress. With
    /// `replayable`, [`Upload::rewind`] can take the body back while it has
    /// yielded [`REPLAY_LIMIT`] bytes at most.
    pub(crate) fn track(body: Body, replayable: bool) -> (Body, Arc<Self>) {
        let upload = Arc::new(Self {
            source: Mutex::new(Source {
                body,
                sent: replayable.then(Sent::default),
            }),
            progress: Stamp::new(),
            waiting: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        (Tracked(Arc::clone(&upload)).boxed(), upload)
    }

    /// True once reading the body failed: the client is to blame for what
    /// happens to the request.
    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// True while the client owes the next part of the body.
    pub(crate) fn is_waiting(&self) -> bool {
        self.waiting.load(Ordering::Acquire)
    }

    /// Completes once the backend had the turn for `limit`: the body was
    /// sent, or the backend takes no more of it.
    pub(crate) async fn unanswered_for(&self, limit: Duration) {
        self.progress.idle_for(limit, || self.is_waiting()).await;
    }

    /// Takes the whole body back, including what was already sent, or
    /// `None` if it failed or is not kept.
    pub(crate) fn rewind(&self) -> Option<Body> {
        if self.failed() {
            return None;
        }
        let mut source = self.source.lock().unwrap_or_else(PoisonError::into_inner);
        let Sent { data, trailers } = source.sent.take()?;
        let buffered = Buffered {
            data: data.freeze(),
            trailers,
            rest: std::mem::replace(&mut source.body, empty()),
        };
        Some(buffered.boxed())
    }
}

/// Body of an [`Upload`].
struct Tracked(Arc<Upload>);

impl Tracked {
    fn source(&self) -> std::sync::MutexGuard<'_, Source> {
        self.0.source.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl hyper::body::Body for Tracked {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut source = self.source();
        let poll = Pin::new(&mut source.body).poll_frame(context);
        match &poll {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(sent) = &mut source.sent {
                    if let Some(trailers) = frame.trailers_ref() {
                        sent.trailers = Some(trailers.clone());
                    }
                    let data = frame.data_ref().map_or(&[][..], |data| data);
                    if sent.data.len() + data.len() > REPLAY_LIMIT {
                        source.sent = None;
                    } else {
                        sent.data.extend_from_slice(data);
                    }
                }
            }
            Poll::Ready(Some(Err(_))) => self.0.failed.store(true, Ordering::Release),
            Poll::Ready(None) | Poll::Pending => {}
        }
        if poll.is_ready() {
            self.0.progress.touch();
        }
        self.0.waiting.store(poll.is_pending(), Ordering::Release);
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.source().body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.source().body.size_hint()
    }
}

/// Size of the chunks [`ReaderBody`] reads.
const CHUNK: usize = 64 * 1024;

/// Body that streams everything an [`AsyncRead`] yields, in chunks.
pub(crate) struct ReaderBody<R> {
    reader: R,
    buf: Vec<u8>,
    source_error: Option<ErrorSlot>,
    label: String,
}

/// Where a [`BodyReader`] leaves the original error of the body it wraps.
pub(crate) type ErrorSlot = Arc<Mutex<Option<BodyError>>>;

impl<R> ReaderBody<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0; CHUNK],
            source_error: None,
            label: String::new(),
        }
    }

    /// Returns the error found in `slot` when a read fails, instead of the
    /// read error.
    pub(crate) fn with_source_error(mut self, slot: ErrorSlot) -> Self {
        self.source_error = Some(slot);
        self
    }

    /// Names the source in the message logged when a read fails.
    pub(crate) fn labeled(mut self, label: String) -> Self {
        self.label = label;
        self
    }
}

impl<R: AsyncRead + Unpin> hyper::body::Body for ReaderBody<R> {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let mut buf = ReadBuf::new(&mut this.buf);
        match Pin::new(&mut this.reader).poll_read(context, &mut buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(())) if !buf.filled().is_empty() => {
                Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(buf.filled())))))
            }
            Poll::Ready(Ok(())) => Poll::Ready(None),
            Poll::Ready(Err(err)) => {
                let source = this
                    .source_error
                    .as_ref()
                    .and_then(|slot| slot.lock().ok()?.take());
                Poll::Ready(Some(Err(source.unwrap_or_else(|| {
                    eprintln!("read error on {}: {err}", this.label);
                    BodyError::Io(err)
                }))))
            }
        }
    }
}

/// Reads the data frames of a body as bytes. Trailers are dropped.
pub(crate) struct BodyReader {
    body: Body,
    chunk: Bytes,
    error: ErrorSlot,
}

impl BodyReader {
    pub(crate) fn new(body: Body) -> Self {
        Self {
            body,
            chunk: Bytes::new(),
            error: ErrorSlot::default(),
        }
    }

    /// Slot that receives the error of the wrapped body.
    pub(crate) fn error_slot(&self) -> ErrorSlot {
        Arc::clone(&self.error)
    }
}

impl AsyncRead for BodyReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let chunk = match self.as_mut().poll_fill_buf(context) {
            Poll::Ready(Ok(chunk)) => chunk,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Pending => return Poll::Pending,
        };
        let amount = chunk.len().min(buf.remaining());
        buf.put_slice(&chunk[..amount]);
        self.consume(amount);
        Poll::Ready(Ok(()))
    }
}

impl AsyncBufRead for BodyReader {
    fn poll_fill_buf(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<&[u8]>> {
        let this = self.get_mut();
        while this.chunk.is_empty() {
            match hyper::body::Body::poll_frame(Pin::new(&mut this.body), context) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => break,
                Poll::Ready(Some(Err(err))) => {
                    let failure = std::io::Error::other(err.to_string());
                    if let Ok(mut slot) = this.error.lock() {
                        *slot = Some(err);
                    }
                    return Poll::Ready(Err(failure));
                }
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        this.chunk = data;
                    }
                }
            }
        }
        Poll::Ready(Ok(&this.chunk))
    }

    fn consume(self: Pin<&mut Self>, amount: usize) {
        self.get_mut().chunk.advance(amount);
    }
}
