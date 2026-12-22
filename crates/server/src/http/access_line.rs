//! The access line of a request, written once its response ended.

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Frame, SizeHint};
use hyper::{Method, StatusCode, Uri, Version};
use rxh_core::pool::Upstream;
use tokio::time::Instant;

use crate::http::body::{Body, BodyError};
use crate::http::service::{InFlight, Site};
use crate::log::{self, Logger};

/// Logged as the status of a request whose client left before the response,
/// like Nginx does.
const CLIENT_CLOSED_REQUEST: u16 = 499;

/// What the access line of a request says. The line is written when this is
/// dropped, so every request that has one gets exactly one line, also when
/// the client leaves and its request is cancelled.
pub(crate) struct AccessLine {
    pub(crate) logger: Arc<Logger>,
    pub(crate) started: Instant,
    /// Name of the listener, for requests that match no route.
    pub(crate) log_name: Arc<str>,
    pub(crate) site: Option<Arc<Site>>,
    pub(crate) peer: SocketAddr,
    pub(crate) client_ip: IpAddr,
    pub(crate) method: Method,
    pub(crate) uri: Uri,
    pub(crate) version: Version,
    /// Set for JSON lines.
    pub(crate) request_id: Option<String>,
    pub(crate) trace_id: Option<String>,
    /// `None` until there is a response.
    pub(crate) answer: Option<Answer>,
}

/// The response of an [`AccessLine`].
pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) upstream: Option<Arc<Upstream>>,
    pub(crate) upstream_latency: Option<Duration>,
    /// Size of its body, `None` when it is streamed without a declared one.
    pub(crate) length: Option<u64>,
    /// Bytes of the body handed to the client connection.
    pub(crate) sent: u64,
    /// The body was read to its end.
    pub(crate) ended: bool,
}

impl Drop for AccessLine {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let answer = self.answer.as_ref();
        let status = answer.map_or(CLIENT_CLOSED_REQUEST, |answer| answer.status.as_u16());
        if !self.logger.keeps(Some(status), elapsed) {
            return;
        }
        let sent = answer.map_or(0, |answer| answer.sent);
        // hyper stops reading a body once it has its declared length.
        let cut = !answer.is_some_and(|answer| {
            answer.ended || answer.length.is_some_and(|length| answer.sent >= length)
        });
        let Self {
            peer, method, uri, ..
        } = &*self;
        let site = self.site.as_deref();
        self.logger.access(
            |line| {
                let log_name = site.map_or(&*self.log_name, |site| &site.log_name);
                log::push(line, format_args!("{peer} -> {log_name} {method} {uri} "));
                match answer {
                    Some(answer) => log::push(line, format_args!("HTTP {}", answer.status)),
                    None => log::push(line, format_args!("HTTP {status} Client Closed Request")),
                }
                log::push(line, format_args!(" {elapsed:?}"));
                if cut && answer.is_some() {
                    log::push(line, format_args!(" (cut after {sent} bytes)"));
                }
            },
            || {
                let upstream = answer.and_then(|answer| answer.upstream.as_deref());
                let latency = answer.and_then(|answer| answer.upstream_latency);
                serde_json::json!({
                    "ts": log::now(),
                    "server": site.map_or(&*self.log_name, |site| &site.by),
                    "remote": peer.to_string(),
                    "client_ip": self.client_ip.to_string(),
                    "method": method.as_str(),
                    "uri": uri.to_string(),
                    "proto": format!("{:?}", self.version),
                    "status": status,
                    "duration_ms": log::millis(elapsed),
                    "upstream": upstream.map(Upstream::address),
                    "upstream_latency_ms": latency.map(log::millis),
                    "bytes_sent": sent,
                    "cut": cut,
                    "trace_id": self.trace_id,
                    "request_id": self.request_id,
                })
            },
        );
    }
}

/// Response body that counts what the client connection takes of it. When it
/// ends or is dropped its line is written, then the request stops counting
/// as in flight.
pub(crate) struct Sent {
    inner: Body,
    /// Dropped in this order.
    held: Option<(Option<AccessLine>, InFlight)>,
}

impl Sent {
    pub(crate) fn new(inner: Body, line: Option<AccessLine>, in_flight: InFlight) -> Self {
        Self {
            inner,
            held: Some((line, in_flight)),
        }
    }

    fn answer(&mut self) -> Option<&mut Answer> {
        self.held.as_mut()?.0.as_mut()?.answer.as_mut()
    }
}

impl hyper::body::Body for Sent {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_frame(context);
        match &poll {
            Poll::Pending => {}
            Poll::Ready(Some(Ok(frame))) => {
                let ended = frame.is_trailers() || this.inner.is_end_stream();
                let len = frame.data_ref().map_or(0, Bytes::len);
                if let Some(answer) = this.answer() {
                    answer.sent += len as u64;
                    answer.ended = ended;
                }
            }
            Poll::Ready(None) => {
                if let Some(answer) = this.answer() {
                    answer.ended = true;
                }
                this.held = None;
            }
            Poll::Ready(Some(Err(_))) => this.held = None,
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
