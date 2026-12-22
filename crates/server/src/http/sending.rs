//! `send_timeout` of single HTTP/2 streams. A client can keep the connection
//! moving and give one stream no window, which no write on the socket shows.

use std::future;
use std::net::SocketAddr;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Frame, SizeHint};
use hyper::rt::Executor;
use tokio::time::{self, Instant};

use crate::http::body::{Body, BodyError};
use crate::http::response::BoxResponse;

/// Most data handed to a stream at once. The client has to make room for the
/// whole piece within the limit, so this is what a slow one must take in it.
pub(crate) const PIECE: usize = 16 * 1024;

tokio::task_local! {
    /// State of the HTTP/2 stream the current task serves.
    static STREAM: Arc<Offer>;
}

/// Since when a stream has something for the client, `None` while the
/// client waits for more.
#[derive(Debug, Default)]
struct Offer(Mutex<Option<Instant>>);

impl Offer {
    fn since(&self) -> Option<Instant> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, since: Option<Instant>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = since;
    }
}

/// Runs the streams of an HTTP/2 connection, each in its own task. A stream
/// whose client takes nothing of the response for `limit` is reset, and the
/// other streams go on.
#[derive(Clone)]
pub(crate) struct StreamExecutor {
    pub(crate) limit: Duration,
    pub(crate) log_name: Arc<str>,
    pub(crate) peer: SocketAddr,
}

impl<F> Executor<F> for StreamExecutor
where
    F: Future + Send + 'static,
    F::Output: Send,
{
    fn execute(&self, stream: F) {
        let Self {
            limit,
            log_name,
            peer,
        } = self.clone();
        let offer = Arc::<Offer>::default();
        let state = Arc::clone(&offer);
        let limited = async move {
            let mut stream = pin!(stream);
            let mut timer = pin!(time::sleep(limit));
            let ended = future::poll_fn(|context| {
                if stream.as_mut().poll(context).is_ready() {
                    return Poll::Ready(true);
                }
                let Some(since) = offer.since() else {
                    return Poll::Pending;
                };
                if timer.deadline() != since + limit {
                    timer.as_mut().reset(since + limit);
                }
                timer.as_mut().poll(context).map(|()| false)
            })
            .await;
            // Dropping the stream resets it.
            if !ended {
                eprintln!(
                    "{log_name} => {peer}: the client took nothing of a response for {limit:?}, \
                     resetting its stream"
                );
            }
        };
        tokio::task::spawn(STREAM.scope(state, limited));
    }
}

/// `response`, seen by the [`StreamExecutor`] that runs this task, if any.
pub(crate) fn observed(response: BoxResponse) -> BoxResponse {
    let Ok(offer) = STREAM.try_with(Arc::clone) else {
        return response;
    };
    offer.set(Some(Instant::now()));
    response.map(|inner| {
        let body = Offered {
            inner,
            held: Bytes::new(),
            offer,
        };
        body.boxed()
    })
}

/// Response body that notes when its data waits for the client: hyper asks
/// for the next frame only once the stream has room for one.
struct Offered {
    inner: Body,
    /// Rest of a frame larger than [`PIECE`].
    held: Bytes,
    offer: Arc<Offer>,
}

impl hyper::body::Body for Offered {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let mut poll = if this.held.is_empty() {
            Pin::new(&mut this.inner).poll_frame(context)
        } else {
            Poll::Ready(Some(Ok(Frame::data(std::mem::take(&mut this.held)))))
        };
        if let Poll::Ready(Some(Ok(frame))) = &mut poll
            && let Some(data) = frame.data_mut()
            && data.len() > PIECE
        {
            this.held = data.split_off(PIECE);
        }
        this.offer.set(poll.is_ready().then(Instant::now));
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.held.is_empty() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let mut hint = self.inner.size_hint();
        let held = self.held.len() as u64;
        if let Some(upper) = hint.upper() {
            hint.set_upper(upper + held);
        }
        hint.set_lower(hint.lower() + held);
        hint
    }
}
