//! `Expect: 100-continue`: the backend decides whether it wants the body,
//! not the proxy.
//!
//! hyper sends `100 Continue` to the client when the request body is first
//! read, so the body is held back until the backend asks for it.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Frame, SizeHint};
use hyper::header::{self, HeaderMap};
use hyper::{Request, StatusCode};
use tokio::time::{self, Sleep};

use crate::http::body::{Body, BodyError};

/// How long a backend has to answer the expectation. Servers that do not
/// know it say nothing, so the body is then sent, as RFC 9110 section
/// 10.1.1 asks. The same second curl and Go wait.
const PATIENCE: Duration = Duration::from_secs(1);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The backend said nothing yet.
    #[default]
    Waiting,
    /// The body is sent.
    Wanted,
    /// The backend gave its final response without asking for the body.
    Answered,
    /// That response ended.
    Over,
}

/// What the backend said about the body of a request.
#[derive(Debug, Default)]
pub(crate) struct Expectation {
    state: Mutex<(State, Option<Waker>)>,
}

impl Expectation {
    fn lock(&self) -> MutexGuard<'_, (State, Option<Waker>)> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Moves from `from` to `to`, unless the state is another one.
    fn advance(&self, from: State, to: State) {
        let waker = {
            let mut state = self.lock();
            if state.0 != from {
                return;
            }
            state.0 = to;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Holds the body of `request` back until the backend asks for it.
    pub(crate) fn hold(request: Request<Body>) -> (Request<Body>, Arc<Self>) {
        use http_body_util::BodyExt;

        let expectation = Arc::<Self>::default();
        let held = Arc::clone(&expectation);
        let mut request = request.map(|inner| {
            let held = Held {
                inner,
                timer: None,
                expectation: held,
            };
            held.boxed()
        });
        let informed = Arc::clone(&expectation);
        hyper::ext::on_informational(&mut request, move |response| {
            if response.status() == StatusCode::CONTINUE {
                informed.advance(State::Waiting, State::Wanted);
            }
        });
        (request, expectation)
    }

    /// Notes that the final response came. A body nobody asked for stays
    /// with the client, and once the response ended (the guard is dropped)
    /// the backend connection, which still owes it, is given up.
    pub(crate) fn answered(self: Arc<Self>) -> Answered {
        self.advance(State::Waiting, State::Answered);
        Answered(self)
    }
}

/// See [`Expectation::answered`].
pub(crate) struct Answered(Arc<Expectation>);

impl Drop for Answered {
    fn drop(&mut self) {
        self.0.advance(State::Answered, State::Over);
    }
}

/// Whether the client waits for a `100 Continue` before it sends the body.
pub(crate) fn expects_continue(headers: &HeaderMap) -> bool {
    headers
        .get(header::EXPECT)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"))
}

struct Held {
    inner: Body,
    /// Runs from the first time the body is asked for.
    timer: Option<Pin<Box<Sleep>>>,
    expectation: Arc<Expectation>,
}

impl hyper::body::Body for Held {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        {
            let mut state = this.expectation.lock();
            if state.0 == State::Waiting {
                let timer = this
                    .timer
                    .get_or_insert_with(|| Box::pin(time::sleep(PATIENCE)));
                if timer.as_mut().poll(context).is_ready() {
                    state.0 = State::Wanted;
                }
            }
            match state.0 {
                State::Wanted => {}
                State::Waiting | State::Answered => {
                    state.1 = Some(context.waker().clone());
                    return Poll::Pending;
                }
                State::Over => return Poll::Ready(Some(Err(BodyError::Unwanted))),
            }
        }
        Pin::new(&mut this.inner).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
