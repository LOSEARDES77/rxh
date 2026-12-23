//! Reverse proxy handler: picks a backend, rewrites the request, streams the
//! response back and feeds passive health checks.

use std::mem;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::Method;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper::Uri;
use hyper::Version;
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::request::Parts;
use hyper::http::uri::PathAndQuery;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use rxh_core::address::BackendAddress;
use rxh_core::config::RetryMatch;
use rxh_core::pool::{RequestGuard, RetryPermit, SelectContext, Selection, Upstream};
use rxh_core::template::HeaderValues;
use tokio::sync::watch;

use crate::http::body::BodyError;
use crate::http::body::{self, Body, Guarded, Pace, Paced, Upload};
use crate::http::cache::{self, Found, Lookup};
use crate::http::expect::{self, Expectation};
use crate::http::grpc_web;
use crate::http::headers::{self, Forwarding};
use crate::http::mirror::{self, Mirror};
use crate::http::response::{self, BoxResponse, Generated};
use crate::http::service::{Route, Service, Site, UpstreamAddress, UpstreamLatency};
use crate::http::transport::{self, Connection, Permit, SendError};
use crate::proxy_protocol;
use crate::registry::Group;
use crate::tunnels::Tunnel;
use crate::upstream::{self, DialError};

/// Pooled connections found closed before a request is written are
/// replaced this many times per request.
const MAX_STALE_RETRIES: usize = 3;

/// Proxies `request` to a backend of `group`. `values` fills the header rules
/// of a route that has placeholders in them.
pub(crate) async fn forward(
    mut request: Request<Body>,
    route: &Route,
    group: &Group,
    connection: &Service,
    values: Option<&HeaderValues>,
) -> BoxResponse {
    let site = &route.site;
    let (client_ip, trusted) = headers::client_ip(
        connection.peer.ip(),
        request.headers(),
        &site.trusted_proxies,
    );
    let h2c = group.transport.is_h2c();
    let upgrade = !h2c
        && !matches!(request.version(), Version::HTTP_2 | Version::HTTP_3)
        && headers::requested_upgrade(request.headers()).is_some();
    // The backend reads a body before it switches protocols, and the proxy
    // only tunnels what comes after the head: refused rather than sent with
    // a length its bytes would not match.
    if upgrade && !hyper::body::Body::is_end_stream(request.body()) {
        return response::bad_request();
    }

    let cache_key = route
        .cache
        .as_ref()
        .filter(|_| request.method() == Method::GET && !upgrade)
        .map(|_| cache::key(group.pool.name(), &host(&request), request.uri()));
    // Before the header rules, which can remove the credentials or add those
    // of the proxy. A certificate counts once the backend is told of it.
    let authenticated = route.authenticates()
        || request.headers().contains_key(header::AUTHORIZATION)
        || (site.client_subject_header.is_some() && connection.client_subject.is_some());

    // What `handle_response` entries need from the request once it is gone.
    let handled = (!route.handle_response.is_empty()).then(|| (head(&request), host(&request)));

    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut request));

    let (mut parts, mut incoming) = request.into_parts();
    let trailers = headers::accepts_trailers(parts.version, &parts.headers);
    // Only an HTTP/1.1 client gets the `100 Continue` it waits for.
    let http11 = parts.version == Version::HTTP_11;
    // A gRPC client may keep its stream open without sending anything for as
    // long as it likes, before any answer. Only a backend that speaks HTTP/2
    // can take such a call, so elsewhere the content type changes nothing.
    let endless = h2c
        && matches!(parts.version, Version::HTTP_2 | Version::HTTP_3)
        && grpc_web::is_grpc(&parts.headers);
    let mut pace = None;
    if !endless && !hyper::body::Body::is_end_stream(&incoming) {
        let (paced, state) = Paced::new(incoming, site.read_body_timeout);
        incoming = paced.boxed();
        pace = Some(state);
    }
    // An upgrade the proxy will not carry out (HTTP/2, HTTP/3) must not be
    // asked of the backend.
    if upgrade {
        // Sent without a body: no length that would make the backend wait
        // for bytes (a `Content-Length: 0` says nothing more).
        parts.headers.remove(header::CONTENT_LENGTH);
    } else {
        parts.headers.remove(header::UPGRADE);
    }
    let forwarding = Forwarding {
        peer: connection.peer,
        peer_ip: &connection.peer_ip,
        local: connection.local,
        trusted,
        tls: site.tls,
        by: &site.by,
        via: &site.via,
        forwarded: &route.request.forwarded,
    };
    headers::prepare_request(
        &mut parts.headers,
        parts.version,
        &parts.uri,
        client_ip,
        &forwarding,
        &route.request_rules,
    );
    if let Some(values) = values {
        route
            .request_rules
            .apply_per_request(&mut parts.headers, values);
    }
    // Not stored with a cached response: they are of one request.
    let finish = |response: &mut BoxResponse| {
        if let Some(values) = values {
            route
                .response_rules
                .apply_per_request(response.headers_mut(), values);
        }
    };
    // Last, so neither the client nor a header rule can forge the subject.
    if let Some(name) = &site.client_subject_header {
        parts.headers.remove(name);
        if let Some(subject) = &connection.client_subject {
            parts.headers.insert(name.clone(), subject.clone());
        }
    }

    let lookup = cache_key.map(|key| Lookup {
        key,
        headers: parts.headers.clone(),
        authenticated,
    });
    // Dropped with this future when the client leaves: another takes over.
    let mut leader = None;
    if let (Some(cache), Some(lookup)) = (&route.cache, &lookup) {
        match cache.find(lookup).await {
            Found::Hit(mut cached) => {
                note_cache(&mut cached, route, "rxh; hit");
                finish(&mut cached);
                return cached;
            }
            Found::Miss(found) => leader = found,
        }
    }

    let settings = group.pool.settings();
    // Set for a gRPC-Web request, which the backend gets as gRPC.
    let web = if settings.grpc_web && client_upgrade.is_none() {
        grpc_web::translate_request(&mut parts.headers)
    } else {
        None
    };

    let copies: Vec<&Mirror> = match client_upgrade {
        None => route
            .mirror
            .iter()
            .filter(|mirror| mirror.takes_turn())
            .collect(),
        Some(_) => Vec::new(),
    };
    // Taken before the request is changed for the forward's backends.
    let mirrored = (!copies.is_empty()).then(|| {
        let mut copy = Request::new(());
        *copy.method_mut() = parts.method.clone();
        *copy.uri_mut() = parts.uri.clone();
        *copy.version_mut() = parts.version;
        *copy.headers_mut() = parts.headers.clone();
        copy
    });

    set_target(&mut parts, h2c);

    // Set when the request body turns out to be larger than `max_body_size`.
    let too_large: Option<Arc<AtomicBool>> = route.max_body_size.map(|_| Arc::default());
    // Answer to a request whose body the proxy itself gave up on.
    let refusal = || {
        if too_large
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Some(response::payload_too_large());
        }
        pace.as_ref()
            .is_some_and(|pace| pace.stalled())
            .then(response::request_timeout)
    };
    let mut outgoing = match (route.max_body_size, &too_large) {
        _ if client_upgrade.is_some() => body::empty(),
        (Some(limit), Some(too_large)) => {
            let too_large = Arc::clone(too_large);
            Limited::new(incoming, limit)
                .map_err(move |err| match err.downcast::<BodyError>() {
                    Ok(err) => *err,
                    Err(_) => {
                        too_large.store(true, Ordering::Release);
                        BodyError::TooLarge
                    }
                })
                .boxed()
        }
        _ => incoming,
    };
    if let Some(encoding) = web {
        outgoing = grpc_web::request_body(outgoing, encoding);
    }
    let mut is_buffered = settings.request_buffers > 0;
    if is_buffered && client_upgrade.is_none() {
        outgoing = match body::buffer(outgoing, settings.request_buffers).await {
            Ok(buffered) => buffered,
            Err(err) => return unreadable_body(site, &err, refusal()),
        };
    }
    if let Some(mirrored) = mirrored {
        let len = if hyper::body::Body::is_end_stream(&outgoing) {
            Some(0)
        } else {
            hyper::body::Body::size_hint(&outgoing).exact()
        };
        let copies: Vec<&Mirror> = copies
            .into_iter()
            .filter(|mirror| mirror.fits(len))
            .collect();
        if !copies.is_empty() {
            is_buffered = true;
            let bytes: Bytes = match outgoing.collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(err) => return unreadable_body(site, &err, refusal()),
            };
            outgoing = body::full(bytes.clone());
            for mirror in copies {
                let mut copy = rebuild(&mirrored).into_parts().0;
                set_target(&mut copy, mirror.group().transport.is_h2c());
                let client = mirror::Client {
                    peer_ip: connection.peer.ip(),
                    client_ip,
                    secure: site.tls,
                    preface: site
                        .proxy_protocol
                        .map(|version| {
                            proxy_protocol::header(version, connection.peer, connection.local)
                        })
                        .unwrap_or_default(),
                    sets_host: sets_host(route),
                };
                let request = Request::from_parts(copy, body::full(bytes.clone()));
                mirror.spawn(request, client, Arc::clone(site));
            }
        }
    }
    let mut outgoing = Request::from_parts(parts, outgoing);
    // hyper reports no `100` of an HTTP/2 backend, and a buffered body was
    // read already.
    let mut expectation = None;
    if http11
        && !h2c
        && !is_buffered
        && !hyper::body::Body::is_end_stream(outgoing.body())
        && expect::expects_continue(outgoing.headers())
    {
        let (held, state) = Expectation::hold(outgoing);
        outgoing = held;
        expectation = Some(state);
    }
    let transport = &group.transport;
    let preface: Vec<u8> = site
        .proxy_protocol
        .map(|version| proxy_protocol::header(version, connection.peer, connection.local))
        .unwrap_or_default();
    let preface = &preface;
    let mut stale_attempts = 0;
    let exchange = Exchange {
        group,
        site,
        preface,
        // Like Caddy, HTTPS backends get their own host as `Host` unless the user sets it.
        rewrite_host: !sets_host(route),
        response_header_timeout: route.response_header_timeout,
    };

    // Like Caddy, bodyless requests with a retryable method (safe methods
    // unless `retry_match.method` says otherwise) are retried on another
    // backend when the round trip fails after connecting, or when the
    // response status matches `retry_match.status`. A request without an
    // answer in time may still be running there, so after that only the
    // idempotent ones are, whatever `retry_match.method` says.
    let default_match = RetryMatch::default();
    let retry_match = settings.retry_match.as_ref().unwrap_or(&default_match);
    let mut round_trip_retries = settings.retries.unwrap_or(0);
    if settings.try_duration.is_some() {
        round_trip_retries = round_trip_retries.max(1);
    }
    // The head is only copied when the settings allow a retry or a hedge.
    let replay = ((round_trip_retries > 0 || settings.hedge_delay.is_some())
        && client_upgrade.is_none()
        && retry_match.retries_method(outgoing.method())
        && hyper::body::Body::is_end_stream(outgoing.body()))
    .then(|| head(&outgoing));
    let first_try = Instant::now();
    let in_budget = |retries: u32, tried: &[Arc<Upstream>]| {
        retries > 0
            && settings.try_duration.is_none_or(|limit| {
                first_try.elapsed() + upstream::wait_before_retry(&group.pool, tried) < limit
            })
    };

    // Counts the request against `retry_budget` from its first retry or hedge.
    let mut retry_permit: Option<RetryPermit> = None;
    // A request is hedged once, on its first attempt.
    let mut hedge_delay = settings.hedge_delay;
    // Backends the request failed on, passed over by its retries.
    let mut tried: Vec<Arc<Upstream>> = Vec::new();

    // Loops for retries, and when a pooled connection turned out to be closed
    // before the request was written, which is safe for any method.
    let (selection, guard, started, upload, (mut upstream_response, permit)) = loop {
        let context = SelectContext {
            peer_ip: connection.peer.ip(),
            client_ip,
            uri: Some(outgoing.uri()),
            headers: Some(outgoing.headers()),
            secure: site.tls,
        };

        let dialed = upstream::connect_avoiding(
            &group.pool,
            &context,
            &mut retry_permit,
            &mut tried,
            |upstream: Arc<Upstream>| async move {
                transport.connect(upstream.address(), preface).await
            },
        )
        .await;

        let (selection, guard, upstream_connection) = match dialed {
            Ok(dialed) => dialed,
            Err(DialError::NoUpstream) => return response::service_unavailable(),
            Err(DialError::Connect(_)) => return response::bad_gateway(),
        };

        let first = Arc::clone(&selection.upstream);
        let primary = exchange.round_trip(selection, guard, upstream_connection, outgoing);
        let attempt = match (hedge_delay.take(), &replay) {
            (Some(delay), Some(head)) => {
                let hedge = async {
                    let request = rebuild(head);
                    let context = SelectContext {
                        peer_ip: connection.peer.ip(),
                        client_ip,
                        uri: Some(request.uri()),
                        headers: Some(request.headers()),
                        secure: site.tls,
                    };
                    let (selection, guard) = exchange.acquire_other(&context, &first)?;
                    if !group.pool.allow_retry(&mut retry_permit) {
                        return None;
                    }
                    let address = selection.upstream.address();
                    match transport.connect(address, preface).await {
                        Ok(connection) => Some(
                            exchange
                                .round_trip(selection, guard, connection, request)
                                .await,
                        ),
                        Err(err) => {
                            selection.upstream.record_failure();
                            eprintln!("{} => hedge dial {address} failed: {err}", site.log_name);
                            None
                        }
                    }
                };
                race(primary, delay, hedge).await
            }
            _ => primary.await,
        };
        let Attempt {
            selection,
            guard,
            started,
            upload,
            sent,
        } = attempt;
        let address = selection.upstream.address();
        // The attempt already told passive health checks and the log.
        let Some(sent) = sent else {
            tried.push(Arc::clone(&selection.upstream));
            match &replay {
                Some(head)
                    if head.method().is_idempotent()
                        && in_budget(round_trip_retries, &tried)
                        && group.pool.allow_retry(&mut retry_permit) =>
                {
                    selection.upstream.record_retry();
                    round_trip_retries -= 1;
                    outgoing = rebuild(head);
                    continue;
                }
                _ => return response::gateway_timeout(),
            }
        };
        let unwanted = match &sent {
            Ok((response, _)) => {
                replay.is_some() && retry_match.retries_status(response.status().as_u16())
            }
            Err(SendError::Stale(_)) => false,
            Err(_) => true,
        };
        if unwanted {
            tried.push(Arc::clone(&selection.upstream));
        }

        match sent {
            Ok((response, _))
                if unwanted
                    && in_budget(round_trip_retries, &tried)
                    && group.pool.allow_retry(&mut retry_permit) =>
            {
                // The response is dropped unread; another backend gets the request.
                selection
                    .upstream
                    .record_response(response.status().as_u16(), started.elapsed());
                selection.upstream.record_retry();
                round_trip_retries -= 1;
                outgoing = rebuild(replay.as_ref().expect("guard checked replay"));
            }
            Ok(sent) => break (selection, guard, started, upload, sent),
            Err(SendError::Stale(request)) if stale_attempts < MAX_STALE_RETRIES => {
                stale_attempts += 1;
                transport.forget(address, preface);
                outgoing = *request;
            }
            Err(SendError::Stale(_)) => {
                selection.upstream.record_failure();
                eprintln!(
                    "{} => upstream {address} keeps closing connections",
                    site.log_name
                );
                return response::bad_gateway();
            }
            // The backend is not to blame for a request cut short by the limit.
            Err(SendError::Failed(_)) if let Some(response) = refusal() => return response,
            Err(SendError::Failed(err)) if client_failed(upload.as_deref()) => {
                return unreadable_body(site, &err, /* refusal= */ None);
            }
            // `read_timeout` passed while the backend waited for the client.
            Err(SendError::Failed(err))
                if upload.as_ref().is_some_and(|upload| upload.is_waiting())
                    && transport::is_idle_timeout(&err) =>
            {
                eprintln!(
                    "{} => the client sent nothing more of the request body within read_timeout",
                    site.log_name
                );
                return response::request_timeout();
            }
            Err(SendError::Refused(err)) => {
                eprintln!(
                    "{} => upstream {address} refused a request too long to send again: {err}",
                    site.log_name
                );
                return response::bad_gateway();
            }
            Err(SendError::Failed(err)) => {
                selection.upstream.record_failure();
                eprintln!("{} => upstream {address} failed: {err}", site.log_name);
                match &replay {
                    Some(head)
                        if in_budget(round_trip_retries, &tried)
                            && group.pool.allow_retry(&mut retry_permit) =>
                    {
                        selection.upstream.record_retry();
                        round_trip_retries -= 1;
                        outgoing = rebuild(head);
                    }
                    _ => return response::bad_gateway(),
                }
            }
        }
    };
    let answered = expectation.map(Expectation::answered);
    selection
        .upstream
        .record_response(upstream_response.status().as_u16(), started.elapsed());
    let upstream_elapsed = started.elapsed();

    if upstream_response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client_upgrade) = client_upgrade else {
            // The backend switched protocols without being asked to.
            return response::bad_gateway();
        };
        let server_upgrade = hyper::upgrade::on(&mut upstream_response);
        tokio::task::spawn(tunnel(
            client_upgrade,
            server_upgrade,
            (
                Tunnel::open(site.stream_close.is_some()),
                connection.places.clone(),
                (guard, permit, retry_permit),
            ),
            site.stream_timeout,
            site.stream_close.clone(),
        ));

        let (parts, _) = upstream_response.into_parts();
        let mut client_response = Response::from_parts(parts, body::empty());
        headers::prepare_response(
            &mut client_response,
            &route.response,
            &route.response_rules,
            &site.via,
            trailers,
        );
        finish(&mut client_response);
        note_upstream(
            &mut client_response,
            connection,
            &selection.upstream,
            upstream_elapsed,
        );
        return client_response;
    }

    let handler = route
        .handle_response
        .iter()
        .find(|handler| handler.matches(&upstream_response));
    if let (Some(handler), Some((request, host))) = (handler, &handled)
        && let Some(mut replaced) = handler.apply(request, host, &mut upstream_response).await
    {
        if let Some(leader) = leader.take() {
            leader.give_up(/* is_lasting= */ false);
        }
        // Those marked get the rules with the other errors.
        if replaced.extensions().get::<Generated>().is_none() {
            headers::finish_generated(
                &mut replaced,
                &route.response,
                &route.response_rules,
                values,
            );
        }
        // The upstream response is dropped unread.
        note_upstream(
            &mut replaced,
            connection,
            &selection.upstream,
            upstream_elapsed,
        );
        return replaced;
    }

    let mut client_response = upstream_response.map(body::incoming);
    if let Some(encoding) = web {
        grpc_web::translate_response(&mut client_response, encoding);
    }
    if settings.response_buffers > 0 {
        let (parts, body) = client_response.into_parts();
        client_response = match body::buffer(body, settings.response_buffers).await {
            Ok(buffered) => Response::from_parts(parts, buffered),
            Err(err) if client_failed(upload.as_deref()) => {
                return unreadable_body(site, &err, refusal());
            }
            Err(err) => {
                selection.upstream.record_failure();
                eprintln!(
                    "{} => upstream {} failed: {err}",
                    site.log_name,
                    selection.upstream.address()
                );
                return response::bad_gateway();
            }
        };
    }
    if let Some(interval) = settings.flush_interval
        && batches(client_response.headers())
    {
        client_response = client_response.map(|body| body::Batched::new(body, interval).boxed());
    }
    // Without either, HTTP/1 ends a body by closing the connection, which is
    // also what a backend that dies does.
    let is_delimited = client_response.version() == Version::HTTP_2
        || client_response
            .headers()
            .contains_key(header::CONTENT_LENGTH)
        || client_response
            .headers()
            .contains_key(header::TRANSFER_ENCODING);
    headers::prepare_response(
        &mut client_response,
        &route.response,
        &route.response_rules,
        &site.via,
        trailers,
    );

    if let (Some(cache), Some(lookup)) = (&route.cache, lookup) {
        let is_refused = lookup.is_refused();
        let (recorded, is_stored) = cache.record(lookup, client_response, is_delimited, leader);
        client_response = recorded;
        let status = match (is_refused, is_stored) {
            (true, true) => "rxh; fwd=request; stored",
            (true, false) => "rxh; fwd=request",
            (false, true) => "rxh; fwd=miss; stored",
            (false, false) => "rxh; fwd=miss",
        };
        note_cache(&mut client_response, route, status);
    }
    finish(&mut client_response);

    if let Some(cookie) = selection.set_cookie
        && let Ok(cookie) = HeaderValue::from_str(&cookie)
    {
        client_response
            .headers_mut()
            .append(header::SET_COOKIE, cookie);
    }

    note_upstream(
        &mut client_response,
        connection,
        &selection.upstream,
        upstream_elapsed,
    );
    let suspended = pace.map(Pace::suspend);
    let held = (guard, permit, retry_permit, suspended, answered);
    client_response.map(|body| Guarded::new(body, held).boxed())
}

/// One request sent to one backend.
struct Attempt {
    selection: Selection,
    guard: RequestGuard,
    started: Instant,
    /// Progress of the request body, if there is one.
    upload: Option<Arc<Upload>>,
    /// `None` when `response_header_timeout` passed first.
    sent: Option<Result<(Response<Incoming>, Permit), SendError>>,
}

impl Attempt {
    fn got_response(&self) -> bool {
        matches!(self.sent, Some(Ok(_)))
    }
}

/// What every attempt of a request shares.
#[derive(Clone, Copy)]
struct Exchange<'a> {
    group: &'a Group,
    site: &'a Site,
    preface: &'a [u8],
    /// Whether a TLS backend gets its own host as `Host`.
    rewrite_host: bool,
    /// Route-level override of `response_header_timeout`, or `None` to use
    /// the pool setting.
    response_header_timeout: Option<std::time::Duration>,
}

impl Exchange<'_> {
    /// Sends `request` on `connection` and waits for the response headers,
    /// for `response_header_timeout` at most once the body was sent. A
    /// request the backend refused comes back as [`SendError::Stale`] if it
    /// can be sent again.
    async fn round_trip(
        self,
        selection: Selection,
        guard: RequestGuard,
        connection: Connection,
        mut request: Request<body::Body>,
    ) -> Attempt {
        let address = selection.upstream.address();
        if self.rewrite_host && self.group.dialer.is_tls(address) {
            set_backend_host(&mut request, address);
        }
        let started = Instant::now();

        let transport = &self.group.transport;
        // Only HTTP/2 backends can refuse a request.
        let copy = transport.is_h2c().then(|| head(&request));
        let mut upload = None;
        if !hyper::body::Body::is_end_stream(request.body()) {
            request = request.map(|body| {
                let (body, progress) = Upload::track(body, /* replayable= */ copy.is_some());
                upload = Some(progress);
                body
            });
        }
        let sent = transport.send(&selection.upstream, self.preface, connection, request);
        let timeout =
            self.response_header_timeout
                .or(self.group.pool.settings().response_header_timeout);
        let expired = async {
            match (timeout, &upload) {
                (Some(limit), Some(upload)) => upload.unanswered_for(limit).await,
                (Some(limit), None) => tokio::time::sleep(limit).await,
                (None, _) => std::future::pending().await,
            }
        };
        let sent = tokio::select! {
            biased;
            sent = sent => Some(sent),
            () = expired => {
                selection.upstream.record_failure();
                eprintln!(
                    "{} => upstream {address} sent no response headers within {:?}",
                    self.site.log_name,
                    timeout.unwrap_or_default()
                );
                None
            }
        };
        let sent = match (sent, copy) {
            (Some(Err(SendError::Refused(err))), Some(copy)) => {
                let body = match &upload {
                    Some(upload) => upload.rewind(),
                    None => Some(body::empty()),
                };
                Some(Err(match body {
                    Some(body) => SendError::Stale(Box::new(rebuild(&copy).map(|_| body))),
                    None => SendError::Refused(err),
                }))
            }
            (sent, _) => sent,
        };
        Attempt {
            selection,
            guard,
            started,
            upload,
            sent,
        }
    }

    /// Backend for a hedge: one the policy picks that is not `first`, without
    /// waiting in the queue. `None` when there is no other one.
    fn acquire_other(
        self,
        context: &SelectContext<'_>,
        first: &Arc<Upstream>,
    ) -> Option<(Selection, RequestGuard)> {
        let pool = &self.group.pool;
        // `first` works, if slowly: no reason to use a backup.
        let is_spare = |upstream: &Arc<Upstream>| {
            upstream.is_backup() == first.is_backup()
                && upstream.is_available()
                && !Arc::ptr_eq(upstream, first)
        };
        if !pool.upstreams().iter().any(is_spare) {
            return None;
        }
        pool.try_acquire_avoiding(context, slice::from_ref(first))
    }
}

/// Runs `primary`; when it is not done after `delay`, runs `hedge` next to
/// it. The first attempt with a response wins and the other one is dropped,
/// which cancels its request. Without a response the outcome of `primary`
/// stands. `hedge` resolves to `None` when it could not be sent.
async fn race(
    primary: impl Future<Output = Attempt>,
    delay: Duration,
    hedge: impl Future<Output = Option<Attempt>>,
) -> Attempt {
    let mut primary = std::pin::pin!(primary);
    tokio::select! {
        attempt = &mut primary => return attempt,
        () = tokio::time::sleep(delay) => {}
    }
    let mut hedge = std::pin::pin!(hedge);
    let hedged = tokio::select! {
        attempt = &mut primary => {
            if attempt.got_response() {
                return attempt;
            }
            return match hedge.await {
                Some(hedged) if hedged.got_response() => hedged,
                _ => attempt,
            };
        }
        hedged = &mut hedge => hedged,
    };
    match hedged {
        Some(hedged) if hedged.got_response() => hedged,
        _ => primary.await,
    }
}

/// Whether a request failed because its body could not be read, which is not
/// the fault of the backend.
fn client_failed(upload: Option<&Upload>) -> bool {
    upload.is_some_and(Upload::failed)
}

/// Answer to a request whose body could not be read: `refusal` if the proxy
/// gave up on it, else `400`.
fn unreadable_body(
    site: &Site,
    err: &dyn std::error::Error,
    refusal: Option<BoxResponse>,
) -> BoxResponse {
    if let Some(response) = refusal {
        return response;
    }
    eprintln!(
        "{} => reading the request body failed: {err}",
        site.log_name
    );
    response::bad_request()
}

/// Whether the route sets `Host` itself, which then reaches HTTPS backends.
fn sets_host(route: &Route) -> bool {
    route
        .request
        .set
        .keys()
        .any(|name| name.eq_ignore_ascii_case("host"))
}

/// Request target and version for a backend: an absolute URI over HTTP/2
/// for h2c backends, the origin form over HTTP/1.1 for the others.
fn set_target(parts: &mut Parts, h2c: bool) {
    if h2c {
        parts.headers.remove(header::CONNECTION);
        parts.headers.remove(header::UPGRADE);
        let host = parts
            .headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("localhost");
        let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
        parts.uri = format!("http://{host}{path}")
            .parse()
            .unwrap_or_else(|_| Uri::from_static("/"));
        parts.version = Version::HTTP_2;
    } else {
        parts.uri = origin_form(mem::take(&mut parts.uri));
        parts.version = Version::HTTP_11;
    }
}

/// Request target sent to an HTTP/1.1 backend: path and query only. A target
/// already in that form, which is what HTTP/1.1 clients send, is kept as is.
fn origin_form(uri: Uri) -> Uri {
    if uri.scheme().is_none() && uri.authority().is_none() && uri.path_and_query().is_some() {
        return uri;
    }
    let mut parts = uri.into_parts();
    parts.scheme = None;
    parts.authority = None;
    parts
        .path_and_query
        .get_or_insert_with(|| PathAndQuery::from_static("/"));
    Uri::from_parts(parts).unwrap_or_else(|_| Uri::from_static("/"))
}

/// Remembers the backend and upstream latency of `response` for the JSON access
/// line, the only reader of them. The backend is shared, its address is not copied.
fn note_upstream<B>(
    response: &mut Response<B>,
    connection: &Service,
    upstream: &Arc<Upstream>,
    elapsed: Duration,
) {
    if connection.logger.is_json() {
        response
            .extensions_mut()
            .insert(UpstreamAddress(Arc::clone(upstream)));
        response.extensions_mut().insert(UpstreamLatency(elapsed));
    }
}

/// Whether `flush_interval` applies to a response with these headers. Like
/// Caddy, streams of unknown length and server-sent events are always
/// written as they come.
fn batches(headers: &HeaderMap) -> bool {
    let event_stream = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"));
    headers.contains_key(header::CONTENT_LENGTH) && !event_stream
}

/// Tells the client in `Cache-Status` (RFC 9211) what the cache did, after
/// what the caches behind it say, unless the route removes the header.
fn note_cache(response: &mut BoxResponse, route: &Route, status: &'static str) {
    const CACHE_STATUS: HeaderName = HeaderName::from_static("cache-status");
    if !route.response_rules.removes(&CACHE_STATUS) {
        let headers = response.headers_mut();
        headers.append(CACHE_STATUS, HeaderValue::from_static(status));
    }
}

/// Copy of a request head, to send it again.
fn head<B>(request: &Request<B>) -> Request<()> {
    let mut copy = Request::new(());
    *copy.method_mut() = request.method().clone();
    *copy.uri_mut() = request.uri().clone();
    *copy.version_mut() = request.version();
    *copy.headers_mut() = request.headers().clone();
    copy
}

/// Bodyless request built from a [`head`] copy.
fn rebuild(head: &Request<()>) -> Request<body::Body> {
    let mut request = Request::new(body::empty());
    *request.method_mut() = head.method().clone();
    *request.uri_mut() = head.uri().clone();
    *request.version_mut() = head.version();
    *request.headers_mut() = head.headers().clone();
    request
}

/// Points `Host` (and the authority of an absolute URI) at the backend.
pub(crate) fn set_backend_host<B>(request: &mut Request<B>, address: &str) {
    let Ok(BackendAddress::Tcp { host, port, .. }) = BackendAddress::parse(address) else {
        return;
    };
    let authority = if port == 443 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    let Ok(value) = HeaderValue::from_str(&authority) else {
        return;
    };
    request.headers_mut().insert(header::HOST, value);

    if request.uri().authority().is_some() {
        let mut parts = request.uri().clone().into_parts();
        parts.authority = authority.parse().ok();
        if let Ok(uri) = Uri::from_parts(parts) {
            *request.uri_mut() = uri;
        }
    }
}

/// Host the request was routed on: the URI authority, else `Host`.
fn host<B>(request: &Request<B>) -> String {
    request
        .uri()
        .authority()
        .map(|authority| authority.as_str())
        .or_else(|| {
            request
                .headers()
                .get(header::HOST)
                .and_then(|value| value.to_str().ok())
        })
        .unwrap_or_default()
        .to_owned()
}

/// Copies bytes both ways between an upgraded client and backend (WebSocket
/// or any other protocol). Runs until either side closes, `stream_timeout`
/// passes, or `stream_close_delay` passes after the listener shut down.
/// `_guard` is what the tunnel holds meanwhile.
async fn tunnel(
    client: OnUpgrade,
    server: OnUpgrade,
    _guard: impl Send,
    stream_timeout: Option<Duration>,
    stream_close: Option<(Duration, watch::Receiver<bool>)>,
) {
    let (Ok(client), Ok(server)) = (client.await, server.await) else {
        return;
    };

    let mut client = TokioIo::new(client);
    let mut server = TokioIo::new(server);

    let copy = tokio::io::copy_bidirectional(&mut client, &mut server);
    let copy = async {
        match stream_timeout {
            Some(limit) => tokio::time::timeout(limit, copy).await.ok(),
            None => Some(copy.await),
        }
    };
    let closed = async {
        let Some((delay, mut closing)) = stream_close else {
            return std::future::pending().await;
        };
        // A dropped sender means the listener is gone too.
        let _ = closing.wait_for(|closing| *closing).await;
        tokio::time::sleep(delay).await;
    };
    let result = tokio::select! {
        result = copy => result,
        () = closed => None,
    };
    let Some(result) = result else {
        return;
    };
    if let Err(err) = result {
        eprintln!("tunnel error: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_form_keeps_path_and_query_only() {
        let origin = |uri: &'static str| origin_form(Uri::from_static(uri)).to_string();
        assert_eq!(origin("/a/b?c=d"), "/a/b?c=d");
        assert_eq!(origin("*"), "*");
        assert_eq!(origin("http://example.com/a?b=1"), "/a?b=1");
        assert_eq!(origin("http://example.com"), "/");
        assert_eq!(origin("example.com:443"), "/");
    }
}
