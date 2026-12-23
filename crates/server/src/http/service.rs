//! Per-connection HTTP service: routes each request to the proxy or the file
//! server according to the server's `match` list.

use std::borrow::Cow;
use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{ALT_SVC, CONTENT_LENGTH, HeaderName, HeaderValue};
use hyper::http::uri::Authority;
use hyper::{HeaderMap, Method, Request, StatusCode, Uri};
use rxh_core::config::{
    self, Action, ConfigError, Encoding, RequestHeaders, ResponseHeaders, SecurityHeaders,
};
use rxh_core::matcher::{self, MatchInput, RequestMatcher};
use rxh_core::net::{self, IpNet};
use rxh_core::path;
use rxh_core::pool::Upstream;
use rxh_core::template::{HeaderValues, Template};
use serde_json::Value;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::acme;
use crate::error::Error;
use crate::files::Files;
use crate::geoip::CountryLists;
use crate::http::access_line::{AccessLine, Answer, Sent};
use crate::http::auth::{BasicAuth, ForwardAuth};
use crate::http::body::{self, Body};
use crate::http::cache::Cache;
use crate::http::cors::Cors;
use crate::http::encode;
use crate::http::error_pages::ErrorPages;
use crate::http::headers::{self, Forwarding, Rules, Via};
use crate::http::mirror::Mirror;
use crate::http::proxy;
use crate::http::rate_limit::RateLimiter;
use crate::http::response::{self, BoxResponse, Generated};
use crate::http::response_handler::ResponseHandler;
use crate::http::sending;
use crate::log::Logger;
use crate::metrics;
use crate::registry::{Registry, Split};
use crate::server::Places;
use crate::tracer::{self, Span, Trace, Tracer};

/// Settings of one `[[server]]`, shared by its routes. Several sites can
/// share one listener, each route keeps its own site.
#[derive(Debug)]
pub(crate) struct Site {
    /// Name used in logs, like `127.0.0.1:80 (web)`.
    pub(crate) log_name: String,

    /// Proxy identifier for `Forwarded: by=` and `Via`.
    pub(crate) by: String,

    /// `Via` entries naming `by`.
    pub(crate) via: Via,

    /// Peers allowed to set `X-Forwarded-*`.
    pub(crate) trusted_proxies: Vec<IpNet>,

    /// Server `ip_allow` and `ip_deny`, checked against the client IP.
    pub(crate) ip_allow: Vec<IpNet>,
    pub(crate) ip_deny: Vec<IpNet>,

    /// Server `country_allow` and `country_deny`, checked against the
    /// country of the client IP.
    pub(crate) countries: CountryLists,

    /// Server `rate_limit`, shared by the routes of the site.
    pub(crate) rate_limit: Option<Arc<RateLimiter>>,

    /// Server `basic_auth` and `forward_auth`, for the routes without their
    /// own.
    pub(crate) basic_auth: Option<BasicAuth>,
    pub(crate) forward_auth: Option<ForwardAuth>,

    /// Server `security_headers` and `cors`, for the routes without their
    /// own.
    pub(crate) security_headers: Option<SecurityHeaders>,
    pub(crate) cors: Option<Cors>,

    /// Server `error_pages`, for the error responses RXH generates itself.
    pub(crate) error_pages: ErrorPages,

    /// True if the listener terminates TLS.
    pub(crate) tls: bool,

    /// Request header that carries the client certificate subject to the
    /// backends (`client_auth.header`).
    pub(crate) client_subject_header: Option<HeaderName>,

    /// PROXY protocol header sent on new connections to backends.
    pub(crate) proxy_protocol: Option<config::ProxyProtocol>,

    /// Longest time without progress of a request body.
    pub(crate) read_body_timeout: Duration,

    /// Maximum lifetime of upgraded tunnels.
    pub(crate) stream_timeout: Option<Duration>,

    /// `stream_close_delay`, and the flag the listener raises when it shuts
    /// down.
    pub(crate) stream_close: Option<(Duration, watch::Receiver<bool>)>,
}

/// One compiled pattern.
#[derive(Debug)]
pub(crate) struct Route {
    pub(crate) site: Arc<Site>,
    pub(crate) uri: String,
    pub(crate) matcher: RequestMatcher,
    pub(crate) action: RouteAction,
    /// Canonical path prefix taken off the request path, see [`path::strip_prefix`].
    pub(crate) strip_prefix: Option<String>,
    /// New URI of the request, see [`moved`].
    pub(crate) rewrite: Option<Template>,
    /// Method the request is forwarded or served with.
    pub(crate) method: Option<Method>,
    /// Largest request body accepted, in bytes.
    pub(crate) max_body_size: Option<usize>,
    pub(crate) request: RequestHeaders,
    pub(crate) response: ResponseHeaders,
    /// Compiled header rules of `request` and `response`.
    pub(crate) request_rules: Rules,
    pub(crate) response_rules: Rules,
    /// `handle_response` entries; the first one matching an upstream
    /// response runs.
    pub(crate) handle_response: Vec<ResponseHandler>,
    /// `mirror` entries, each copying its share of the proxied requests.
    pub(crate) mirror: Vec<Mirror>,
    pub(crate) cache: Option<Arc<Cache>>,
    pub(crate) encode: Vec<Encoding>,
    /// Entry `ip_allow` and `ip_deny`, on top of the site's.
    pub(crate) ip_allow: Vec<IpNet>,
    pub(crate) ip_deny: Vec<IpNet>,
    /// Entry `country_allow` and `country_deny`, on top of the site's.
    pub(crate) countries: CountryLists,
    /// Entry `rate_limit`, on top of the site's.
    pub(crate) rate_limit: Option<Arc<RateLimiter>>,
    /// Entry `basic_auth` and `forward_auth`, each replacing the site's.
    pub(crate) basic_auth: Option<BasicAuth>,
    pub(crate) forward_auth: Option<ForwardAuth>,
    /// Entry `security_headers` and `cors`, each replacing the site's.
    pub(crate) security_headers: Option<SecurityHeaders>,
    pub(crate) cors: Option<Cors>,
    /// Per-route override of the pool's `response_header_timeout`. When
    /// `Some`, it replaces the pool setting for requests on this route.
    pub(crate) response_header_timeout: Option<std::time::Duration>,
}

impl Route {
    /// Whether clients pass `basic_auth` or `forward_auth` first.
    pub(crate) fn authenticates(&self) -> bool {
        self.basic_auth.is_some()
            || self.forward_auth.is_some()
            || self.site.basic_auth.is_some()
            || self.site.forward_auth.is_some()
    }

    fn cors(&self) -> Option<&Cors> {
        self.cors.as_ref().or(self.site.cors.as_ref())
    }

    /// Adds the headers of the `security_headers` preset the response lacks.
    fn add_security_headers(&self, response: &mut HeaderMap) {
        let Some(preset) = self.security_headers.or(self.site.security_headers) else {
            return;
        };
        for (name, value) in preset.headers(self.site.tls) {
            response
                .entry(name)
                .or_insert(HeaderValue::from_static(value));
        }
    }

    /// Whether a header rule has a placeholder.
    fn fills_headers(&self) -> bool {
        self.request_rules.uses_request() || self.response_rules.uses_request()
    }

    /// Takes a token from the site's bucket of `client`, then from the
    /// route's. On an empty one, returns how long until its next token.
    fn rate_limited(&self, client: IpAddr, headers: &HeaderMap) -> Option<Duration> {
        let limiters = [&self.site.rate_limit, &self.rate_limit];
        limiters
            .into_iter()
            .flatten()
            .find_map(|limiter| limiter.check(client, headers).err())
    }

    /// Whether the route can handle the path of `uri`. With `forward_auth`,
    /// one with a `..` segment could be authorized as another resource than
    /// the one the backend serves.
    fn accepts_path(&self, uri: &Uri) -> bool {
        let authorized = self.forward_auth.is_some() || self.site.forward_auth.is_some();
        !(authorized && path::has_parent_segment(uri.path()))
    }

    /// Returns true if both the site and the route accept `client`, by its
    /// address and by its country.
    fn permits(&self, client: IpAddr) -> bool {
        net::permitted(client, &self.site.ip_allow, &self.site.ip_deny)
            && net::permitted(client, &self.ip_allow, &self.ip_deny)
            && self.site.countries.permits(client)
            && self.countries.permits(client)
    }
}

/// What a route does.
#[derive(Debug)]
pub(crate) enum RouteAction {
    /// Reverse proxy to a group, picked from the split of the `forward`.
    Proxy(Split),

    /// Static files from a directory.
    Files(Files),

    /// Redirect to the rendered `to` with `status`.
    Redirect { to: Template, status: StatusCode },
}

/// `uri` with `target` for its path: scheme and authority are kept, and so is
/// the query unless `target` has its own. `None` if that is not a valid URI.
fn with_target(uri: &Uri, mut target: String) -> Option<Uri> {
    if let Some(query) = uri.query()
        && !target.contains('?')
    {
        target.push('?');
        target.push_str(query);
    }
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(target.parse().ok()?);
    Uri::from_parts(parts).ok()
}

/// [`with_target`] for a request that must not leave the directory its new
/// path puts it in: `None` if the path has a `..` segment.
fn moved(uri: &Uri, target: String) -> Option<Uri> {
    with_target(uri, target).filter(|uri| !path::has_parent_segment(uri.path()))
}

/// `uri` with its path in the canonical form, or `None` if it already is.
fn canonical_uri(uri: &Uri) -> Option<Uri> {
    let Cow::Owned(target) = path::canonical_path(uri.path()) else {
        return None;
    };
    with_target(uri, target)
}

impl Site {
    /// Compiles the routes of `server`, appending them to `routes`.
    pub(crate) fn build_routes(
        server_index: usize,
        server: &config::Server,
        registry: &Registry,
        log_name: String,
        local: SocketAddr,
        closing: &watch::Receiver<bool>,
        routes: &mut Vec<Route>,
    ) -> Result<(), Error> {
        let by = server.name.clone().unwrap_or_else(|| local.to_string());
        // Named the same on every instance of a cluster that runs this
        // configuration.
        let site_id = server
            .name
            .clone()
            .unwrap_or_else(|| format!("server[{server_index}]"));
        let rate_limiter = |limit: &Option<config::RateLimit>, id: String| {
            let limiter = Arc::new(RateLimiter::new(limit.as_ref()?, registry.cluster()));
            if let Some(cluster) = registry.cluster() {
                cluster.register(id, &limiter);
            }
            Some(limiter)
        };
        let forward_auth = |settings: &Option<config::ForwardAuth>, label: &str| {
            let built = settings
                .as_ref()
                .map(|settings| ForwardAuth::new(settings, registry.guard().clone()))
                .transpose();
            built.map_err(|err| {
                Error::Config(ConfigError::Invalid(format!("{label}forward_auth: {err}")))
            })
        };
        let site = Arc::new(Self {
            log_name,
            via: Via::new(&by),
            by,
            trusted_proxies: server.trusted_proxies.clone(),
            ip_allow: server.ip_allow.clone(),
            ip_deny: server.ip_deny.clone(),
            countries: CountryLists::new(
                &server.country_allow,
                &server.country_deny,
                registry.geoip(),
            ),
            rate_limit: rate_limiter(&server.rate_limit, site_id.clone()),
            basic_auth: server.basic_auth.as_ref().map(BasicAuth::new),
            forward_auth: forward_auth(&server.forward_auth, "")?,
            security_headers: server.security_headers,
            cors: server.cors.as_ref().map(Cors::new),
            error_pages: ErrorPages::load(server).map_err(|err| {
                Error::Config(ConfigError::Invalid(format!("error_pages: {err}")))
            })?,
            tls: server.tls.is_some(),
            client_subject_header: server
                .client_auth
                .as_ref()
                .and_then(|client_auth| client_auth.header.as_deref())
                .map(|name| {
                    HeaderName::from_bytes(name.as_bytes())
                        .expect("validation checked client_auth.header")
                }),
            proxy_protocol: server.proxy_protocol,
            read_body_timeout: server.body_timeout(),
            stream_timeout: server.stream_timeout,
            stream_close: server
                .stream_close_delay
                .map(|delay| (delay, closing.clone())),
        });

        for (pattern_index, pattern) in server.patterns.iter().enumerate() {
            let invalid = |key: &str, err: String| {
                Error::Config(ConfigError::Invalid(format!(
                    "match[{pattern_index}]: {key}: {err}"
                )))
            };
            let action = match &pattern.action {
                Action::Forward(forward) => RouteAction::Proxy(registry.resolve(
                    forward,
                    server_index,
                    server,
                    pattern_index,
                )?),
                Action::Subroute(_) => {
                    unreachable!("validation rejects subroute on http servers")
                }
                Action::Serve(root) => RouteAction::Files(Files::new(root)),
                Action::Redirect(redirect) => RouteAction::Redirect {
                    to: Template::for_route(&redirect.to)
                        .map_err(|err| invalid("redirect", err))?,
                    status: StatusCode::from_u16(redirect.status)
                        .map_err(|err| invalid("redirect", err.to_string()))?,
                },
            };
            let rewrite: Option<Template> = pattern
                .rewrite
                .as_deref()
                .map(Template::for_route)
                .transpose()
                .map_err(|err| invalid("rewrite", err))?;
            let method: Option<Method> = pattern
                .request
                .method
                .as_ref()
                .map(|method| Method::from_bytes(method.to_ascii_uppercase().as_bytes()))
                .transpose()
                .map_err(|err| invalid("request.method", err.to_string()))?;

            let RequestHeaders {
                set,
                add,
                remove,
                replace,
                ..
            } = &pattern.request.headers;
            let request_rules = Rules::compile(remove, replace, set, add)
                .map_err(|err| invalid("request.headers", err))?;
            let ResponseHeaders {
                set,
                add,
                remove,
                replace,
                ..
            } = &pattern.response.headers;
            let response_rules = Rules::compile(remove, replace, set, add)
                .map_err(|err| invalid("response.headers", err))?;
            let handle_response: Vec<ResponseHandler> = pattern
                .handle_response
                .iter()
                .map(ResponseHandler::compile)
                .collect::<Result<_, _>>()
                .map_err(|err| invalid("handle_response", err))?;
            let mut mirror = Vec::with_capacity(pattern.mirror.len());
            for entry in &pattern.mirror {
                let group = registry.get(&entry.pool).ok_or_else(|| {
                    invalid("mirror", format!("unknown upstream group @{}", entry.pool))
                })?;
                mirror.push(Mirror::new(group, entry));
            }

            routes.push(Route {
                site: Arc::clone(&site),
                uri: pattern.uri.clone(),
                matcher: RequestMatcher::new(pattern, &server.host).map_err(|err| {
                    Error::Config(ConfigError::Invalid(format!(
                        "match[{pattern_index}]: {err}"
                    )))
                })?,
                action,
                strip_prefix: pattern.stripped_prefix(),
                rewrite,
                method,
                max_body_size: pattern.request.max_body_size,
                request: pattern.request.headers.clone(),
                response: pattern.response.headers.clone(),
                request_rules,
                response_rules,
                handle_response,
                mirror,
                cache: Cache::new(&pattern.cache),
                encode: pattern.encode.clone(),
                ip_allow: pattern.ip_allow.clone(),
                ip_deny: pattern.ip_deny.clone(),
                countries: CountryLists::new(
                    &pattern.country_allow,
                    &pattern.country_deny,
                    registry.geoip(),
                ),
                rate_limit: rate_limiter(
                    &pattern.rate_limit,
                    format!("{site_id}/match[{pattern_index}]"),
                ),
                basic_auth: pattern.basic_auth.as_ref().map(BasicAuth::new),
                forward_auth: forward_auth(
                    &pattern.forward_auth,
                    &format!("match[{pattern_index}]: "),
                )?,
                security_headers: pattern.security_headers,
                cors: pattern.cors.as_ref().map(Cors::new),
                response_header_timeout: pattern.response_header_timeout,
            });
        }

        Ok(())
    }
}

/// Lets the connection task know that requests arrived, which matters for
/// graceful shutdown: idle keep-alive connections are closed, connections
/// that never sent a request are left alone until they do.
///
/// It also tells how long a connection is idle, and carries the request to
/// close it for a new client (see [`crate::idle`]).
#[derive(Debug)]
pub(crate) struct Activity {
    pub(crate) requests: AtomicUsize,
    in_flight: AtomicUsize,
    pub(crate) notify: Notify,
    /// [`uptime`] at the end of the last request, or when the connection was
    /// accepted, in milliseconds.
    idle_since: AtomicU64,
    asked_to_close: AtomicBool,
    close: Notify,
}

/// Time since the first call in this process.
fn uptime() -> Duration {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

fn uptime_millis() -> u64 {
    u64::try_from(uptime().as_millis()).unwrap_or(u64::MAX)
}

/// Counts a request as in flight until dropped.
pub(crate) struct InFlight(Arc<Activity>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.idle_since.store(uptime_millis(), Ordering::Relaxed);
        self.0.in_flight.fetch_sub(1, Ordering::Release);
    }
}

impl Activity {
    /// Activity of a connection just accepted.
    pub(crate) fn new() -> Self {
        Self {
            requests: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            notify: Notify::new(),
            idle_since: AtomicU64::new(uptime_millis()),
            asked_to_close: AtomicBool::new(false),
            close: Notify::new(),
        }
    }

    /// Time without a request in flight. `None` while there is one, and for
    /// a connection that was asked to close already.
    pub(crate) fn idle(&self) -> Option<Duration> {
        if self.in_flight() > 0 || self.asked_to_close.load(Ordering::Relaxed) {
            return None;
        }
        let since = self.idle_since.load(Ordering::Relaxed);
        Some(Duration::from_millis(uptime_millis().saturating_sub(since)))
    }

    /// Asks the task of the connection to close it, see
    /// [`Activity::closes_for_others`].
    pub(crate) fn ask_to_close(&self) {
        self.asked_to_close.store(true, Ordering::Release);
        self.close.notify_waiters();
    }

    /// Completes once the connection was asked to close and has no request in
    /// flight. A request that came in the meantime wins: the connection goes
    /// on as if nobody had asked.
    pub(crate) async fn closes_for_others(&self) {
        loop {
            let mut asked = std::pin::pin!(self.close.notified());
            // Registered before the check, as in `first_request`.
            asked.as_mut().enable();
            if self.asked_to_close.load(Ordering::Acquire) {
                if self.in_flight() == 0 {
                    return;
                }
                self.asked_to_close.store(false, Ordering::Release);
            }
            asked.await;
        }
    }

    /// Requests whose response has not been fully sent yet.
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Waits until at least one request has been received. Level triggered:
    /// every waiter returns, however many there are.
    pub(crate) async fn first_request(&self) {
        loop {
            let notified = self.notify.notified();
            let mut notified = std::pin::pin!(notified);
            // Registered before the check, so a `notify_waiters` between the
            // check and the await is not missed.
            notified.as_mut().enable();
            if self.requests.load(Ordering::Acquire) > 0 {
                return;
            }
            notified.await;
        }
    }
}

/// [`hyper::service::Service`] of one client connection.
#[derive(Clone)]
pub(crate) struct Service {
    /// Routes of every server sharing the listener, in configuration order.
    pub(crate) routes: Arc<[Route]>,
    /// Name of the listener, for requests that match no route.
    pub(crate) log_name: Arc<str>,
    pub(crate) peer: SocketAddr,
    /// `X-Forwarded-For` entry of `peer`.
    pub(crate) peer_ip: HeaderValue,
    /// Subject of the certificate the client presented in the TLS handshake.
    pub(crate) client_subject: Option<HeaderValue>,
    pub(crate) local: SocketAddr,
    pub(crate) activity: Arc<Activity>,
    pub(crate) logger: Arc<Logger>,
    /// Set when the `[tracing]` table is.
    pub(crate) tracer: Option<Arc<Tracer>>,
    /// `Alt-Svc` value to add to responses that have none: set on HTTP/1.1
    /// and HTTP/2 connections of a server that also serves HTTP/3.
    pub(crate) alt_svc: Option<HeaderValue>,
    /// Places of a TCP connection in the connection limits, for the tunnel
    /// that outlives it after an upgrade.
    pub(crate) places: Option<Arc<Places>>,
}

/// Response extension set by the proxy for JSON access lines: the backend
/// that served the response.
#[derive(Debug, Clone)]
pub(crate) struct UpstreamAddress(pub(crate) Arc<Upstream>);

/// Response extension set by the proxy for JSON access lines: the upstream
/// round-trip elapsed time.
#[derive(Debug, Clone)]
pub(crate) struct UpstreamLatency(pub(crate) Duration);

/// Size of the body `response` sends to a `method` request, or `None` when it
/// is streamed without a declared length.
fn body_length(method: &Method, response: &BoxResponse) -> Option<u64> {
    let status = response.status();
    // Their `Content-Length` tells the size of a body that is not sent.
    if method == Method::HEAD
        || status.is_informational()
        || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
    {
        return Some(0);
    }
    let exact = hyper::body::Body::size_hint(response.body()).exact();
    exact.or_else(|| {
        let length = response.headers().get(CONTENT_LENGTH)?;
        length.to_str().ok()?.parse().ok()
    })
}

impl hyper::service::Service<Request<Incoming>> for Service {
    type Response = BoxResponse;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, request: Request<Incoming>) -> Self::Future {
        let service = self.clone();
        Box::pin(async move { Ok(service.respond(request.map(body::incoming)).await) })
    }
}

impl Service {
    /// Answers a request from any HTTP version: counts it as activity and
    /// keeps the connection counted as in flight until the response body ends.
    pub(crate) async fn respond(self, request: Request<Body>) -> BoxResponse {
        self.activity.requests.fetch_add(1, Ordering::Release);
        self.activity.notify.notify_waiters();

        self.activity.in_flight.fetch_add(1, Ordering::Release);
        let in_flight = InFlight(Arc::clone(&self.activity));

        let alt_svc = self.alt_svc.clone();
        let (mut response, line) = self.handle(request).await;
        if let Some(alt_svc) = alt_svc {
            response.headers_mut().entry(ALT_SVC).or_insert(alt_svc);
        }
        sending::observed(response).map(|body| Sent::new(body, line, in_flight).boxed())
    }

    /// Location of the directory a `method` request for `uri` found through
    /// `route`, with a final slash. `request` is what is left of the request
    /// after the `rewrite`. `None` if the path has the slash, if the rewrite
    /// chose the directory and not the client, or if the location would not
    /// lead to `route`.
    fn slashed(
        &self,
        route: &Route,
        method: &Method,
        uri: &Uri,
        request: &Request<Body>,
    ) -> Option<String> {
        let asked = path::canonical_path(uri.path());
        let served = path::canonical_path(request.uri().path());
        let name = asked.rsplit('/').next().filter(|name| !name.is_empty())?;
        if served.rsplit('/').next() != Some(name) {
            return None;
        }
        // One slash at the start: browsers take two, or backslashes, for a host.
        let path = uri.path().trim_start_matches(['/', '\\']);
        let query = uri.query().map(|query| format!("?{query}"));
        let location = format!("/{path}/{}", query.unwrap_or_default());
        let input = MatchInput {
            method,
            uri: &location.parse().ok()?,
            headers: request.headers(),
            peer: self.peer.ip(),
        };
        let found = matcher::find_route(&self.routes, |route| &route.matcher, &input);
        found
            .is_ok_and(|found| found.is_some_and(|found| std::ptr::eq(found, route)))
            .then_some(location)
    }

    /// Checks a request against the `basic_auth` and the `forward_auth` of
    /// `route`, or of its site for the one the route does not set. Returns
    /// the answer for a request that may not go on.
    async fn authenticate(
        &self,
        route: &Route,
        method: &Method,
        uri: &Uri,
        request_headers: &mut HeaderMap,
    ) -> Option<BoxResponse> {
        if !route.authenticates() {
            return None;
        }
        let site = &route.site;
        let (client_ip, trusted) =
            headers::client_ip(self.peer.ip(), request_headers, &site.trusted_proxies);
        if let Some(basic_auth) = route.basic_auth.as_ref().or(site.basic_auth.as_ref())
            && let Some(denied) = basic_auth.check(request_headers, client_ip).await
        {
            return Some(denied);
        }

        let forward_auth = route.forward_auth.as_ref().or(site.forward_auth.as_ref())?;
        let forwarding = Forwarding {
            peer: self.peer,
            peer_ip: &self.peer_ip,
            local: self.local,
            trusted,
            tls: site.tls,
            by: &site.by,
            via: &site.via,
            forwarded: &route.request.forwarded,
        };
        let mut headers = request_headers.clone();
        headers::set_forwarded_prefix(&mut headers, trusted, /* stripped= */ None);
        // One spelling per path, so the rules of the service cannot be
        // avoided with another one.
        let canonical = canonical_uri(uri);
        let uri = canonical.as_ref().unwrap_or(uri);
        headers::prepare_auth_request(&mut headers, method, uri, client_ip, &forwarding);
        forward_auth.check(headers, request_headers).await
    }

    /// The response to `request` and its access line, if there is one.
    async fn handle(self, mut request: Request<Body>) -> (BoxResponse, Option<AccessLine>) {
        if let Some(response) = acme::challenge_response(request.method(), request.uri().path()) {
            return (response, None);
        }

        let started = Instant::now();
        let trace = self
            .tracer
            .as_ref()
            .map(|tracer| tracer.start(request.headers_mut()));
        let sampled = trace.as_ref().is_some_and(Trace::is_sampled);
        let method = request.method().clone();
        let uri = request.uri().clone();
        // Missing or repeated `Host` gets 400 and no route (RFC 9112 section 3.2).
        let host_ok = headers::check_host(request.version(), &uri, request.headers_mut());

        let input = MatchInput {
            method: &method,
            uri: &uri,
            headers: request.headers(),
            peer: self.peer.ip(),
        };
        let route = if host_ok {
            matcher::find_route(&self.routes, |route| &route.matcher, &input)
        } else {
            Ok(None)
        };
        let route_ok = route.is_ok_and(|route| route.is_none_or(|route| route.accepts_path(&uri)));
        let is_connect = method == Method::CONNECT;
        let route = route
            .unwrap_or_default()
            .filter(|_| route_ok && !is_connect);

        // Requests no route matches count for the first server of the
        // listener and get its error pages, like the default server of Nginx.
        let site_route = route.or(self.routes.first());
        let server = site_route.map_or(&*self.log_name, |route| &*route.site.by);
        let json = self.logger.is_json();
        let (client_ip, trusted) = match route {
            Some(route) => headers::client_ip(
                self.peer.ip(),
                request.headers(),
                &route.site.trusted_proxies,
            ),
            None => (self.peer.ip(), false),
        };
        let forbidden = route.is_some_and(|route| !route.permits(client_ip));
        // Rejected clients do not use up tokens.
        let retry_after = route
            .filter(|_| !forbidden)
            .and_then(|route| route.rate_limited(client_ip, request.headers()));
        let version = request.version();
        // One for the backend, the client, the header rules and the access line.
        let request_id = trusted
            .then_some(request.headers())
            .and_then(headers::request_id)
            .unwrap_or_else(|| match trace.as_ref() {
                Some(trace) => trace.id(),
                None => format!("{:016x}", tracer::random()),
            });
        let request_id_value =
            HeaderValue::from_str(&request_id).expect("letters, digits and a few signs");
        let filled = route.filter(|route| route.fills_headers());
        // From here on the request gets its line, whatever happens to it.
        let mut line = self.logger.is_enabled().then(|| AccessLine {
            logger: Arc::clone(&self.logger),
            started,
            log_name: Arc::clone(&self.log_name),
            site: site_route.map(|route| Arc::clone(&route.site)),
            peer: self.peer,
            client_ip,
            method: method.clone(),
            uri: uri.clone(),
            version,
            request_id: json.then(|| request_id.clone()),
            trace_id: trace.as_ref().filter(|_| json).map(Trace::id),
            answer: None,
        });

        let accept_encoding = match route {
            Some(route) if !route.encode.is_empty() => encode::accept_encoding(request.headers()),
            _ => String::new(),
        };

        // The access log keeps the method and URI the client sent.
        let host = input.host().unwrap_or("");
        let span_host = sampled.then(|| host.to_owned());
        let header_values = filled.map(|route| HeaderValues {
            client_ip,
            remote_ip: self.peer.ip(),
            host: host.to_owned(),
            uri: uri.clone(),
            scheme: if route.site.tls { "https" } else { "http" },
            request_id,
        });
        let canonical = path::canonical_path(uri.path());
        let captures = |template: &Template| {
            template.captures().next()?;
            route?.matcher.captures(&canonical)
        };
        // The path is stripped first: `rewrite` and `redirect` see the rest.
        let stripped = route.and_then(|route| {
            let prefix = route.strip_prefix.as_deref()?;
            let rest = path::strip_prefix(uri.path(), prefix, route.matcher.case())?;
            Some((prefix, moved(&uri, rest)))
        });
        let (stripped, mut target) = match stripped {
            Some((prefix, target)) => (Some(prefix), target.map(Cow::Owned)),
            None => (None, Some(Cow::Borrowed(&uri))),
        };
        let location = match (route.map(|route| &route.action), &target) {
            (Some(RouteAction::Redirect { to, .. }), Some(target)) => {
                to.render_location(host, target, captures(to).as_ref(), None)
            }
            _ => String::new(),
        };
        if let Some(rewrite) = route.and_then(|route| route.rewrite.as_ref()) {
            target = target.and_then(|target| {
                let captures = captures(rewrite);
                let path = rewrite.render_captured(host, &target, captures.as_ref());
                moved(&target, path).map(Cow::Owned)
            });
        }
        let rewrite_failed = target.is_none();
        if let Some(Cow::Owned(target)) = target {
            *request.uri_mut() = target;
        }
        // After the last use of what the client sent.
        request
            .headers_mut()
            .insert(headers::X_REQUEST_ID, request_id_value.clone());
        if let Some(method) = route.and_then(|route| route.method.as_ref()) {
            *request.method_mut() = method.clone();
        }

        let origin = request.headers().get(hyper::header::ORIGIN).cloned();
        // Preflights carry no credentials, so they are answered before auth.
        let preflight = route
            .and_then(Route::cors)
            .filter(|_| Cors::is_preflight(&method, request.headers()));

        // The auth service gets the method and URI from before the rewrite.
        let mut denied = match route {
            Some(route) if !forbidden && retry_after.is_none() && preflight.is_none() => {
                self.authenticate(route, &method, &uri, request.headers_mut())
                    .await
            }
            _ => None,
        };

        // After the auth service, which gets the path with its prefix.
        headers::set_forwarded_prefix(request.headers_mut(), trusted, stripped);

        let is_html = response::prefers_html(request.headers());
        // Declared length; bodies without one are counted as they stream.
        let declared = hyper::body::Body::size_hint(request.body()).lower();
        let too_large = route
            .and_then(|route| route.max_body_size)
            .is_some_and(|limit| declared > limit as u64);

        let mut response = match route {
            None if !host_ok || !route_ok => response::bad_request(),
            // Every tunnel would go past the routes and their rules.
            None if is_connect => {
                response::plain(StatusCode::NOT_IMPLEMENTED, "HTTP 501 NOT IMPLEMENTED\n")
            }
            // About the server and no resource of it (RFC 9110 section 9.3.7).
            None if method == Method::OPTIONS && uri.path() == "*" => response::builder()
                .header(CONTENT_LENGTH, 0)
                .body(body::empty())
                .expect("static headers are valid"),
            None => response::not_found(),
            Some(_) if forbidden => response::forbidden(),
            Some(_) if retry_after.is_some() => {
                response::too_many_requests(retry_after.unwrap_or_default())
            }
            Some(_) if let Some(cors) = preflight => cors.preflight(request.headers()),
            Some(_) if denied.is_some() => denied.take().unwrap_or_else(response::forbidden),
            Some(_) if rewrite_failed => response::bad_request(),
            Some(_) if too_large => response::payload_too_large(),
            Some(route) => match &route.action {
                RouteAction::Proxy(split) => {
                    let group = split.pick();
                    proxy::forward(request, route, group, &self, header_values.as_ref()).await
                }
                RouteAction::Files(files) => {
                    files
                        .transfer(
                            request.method(),
                            request.headers(),
                            request.uri().path(),
                            &route.uri,
                            route.matcher.case(),
                            || self.slashed(route, &method, &uri, &request),
                        )
                        .await
                }
                RouteAction::Redirect { status, .. } => response::redirect(*status, &location),
            },
        };
        let has_page = site_route.is_some_and(|route| route.site.error_pages.apply(&mut response));
        if !has_page {
            let home = match route {
                Some(route) if matches!(route.action, RouteAction::Files(_)) => &*route.uri,
                _ => "/",
            };
            response::negotiate(&mut response, is_html, home);
        }
        if let Some(route) = route.filter(|_| preflight.is_none()) {
            // The proxy applied them to the responses of backends.
            let is_generated = !matches!(route.action, RouteAction::Proxy(_))
                || response.extensions().get::<Generated>().is_some();
            if is_generated {
                headers::finish_generated(
                    &mut response,
                    &route.response,
                    &route.response_rules,
                    header_values.as_ref(),
                );
            }
        }
        if let Some(route) = route
            && !route.encode.is_empty()
        {
            response = encode::apply(response, &route.encode, &accept_encoding);
        }
        if let Some(route) = route {
            if let Some(cors) = route.cors().filter(|_| preflight.is_none()) {
                cors.apply(origin.as_ref(), response.headers_mut());
            }
            route.add_security_headers(response.headers_mut());
        }
        // The one of a cached response is that of another request.
        if !route.is_some_and(|route| route.response_rules.touch(&headers::X_REQUEST_ID)) {
            response
                .headers_mut()
                .insert(headers::X_REQUEST_ID, request_id_value);
        }

        let elapsed = started.elapsed();
        let status = response.status().as_u16();
        let upstream = response
            .extensions_mut()
            .remove::<UpstreamAddress>()
            .map(|upstream| upstream.0);
        let upstream_latency = response
            .extensions_mut()
            .remove::<UpstreamLatency>()
            .map(|l| l.0);
        metrics::global().record_http(server, status, elapsed);
        if let (Some(tracer), Some(trace)) = (&self.tracer, &trace)
            && let Some(host) = span_host
        {
            let authority: Option<Authority> = host.parse().ok();
            let mut attributes: Vec<(&'static str, Value)> = vec![
                ("http.request.method", method.as_str().into()),
                (
                    "url.scheme",
                    if route.is_some_and(|route| route.site.tls) {
                        "https"
                    } else {
                        "http"
                    }
                    .into(),
                ),
                ("url.path", uri.path().into()),
                (
                    "network.protocol.version",
                    format!("{version:?}").trim_start_matches("HTTP/").into(),
                ),
                (
                    "server.address",
                    authority.as_ref().map_or(&*host, Authority::host).into(),
                ),
                ("client.address", client_ip.to_string().into()),
                ("http.response.status_code", status.into()),
                ("rxh.server", server.into()),
            ];
            if let Some(port) = authority.as_ref().and_then(Authority::port_u16) {
                attributes.push(("server.port", port.into()));
            }
            if let Some(query) = uri.query() {
                attributes.push(("url.query", query.into()));
            }
            if let Some(route) = route {
                attributes.push(("http.route", route.uri.as_str().into()));
            }
            if let Some(upstream) = &upstream {
                attributes.push(("rxh.upstream", upstream.address().into()));
            }
            let name = match route {
                Some(route) => format!("{method} {}", route.uri),
                None => method.to_string(),
            };
            tracer.finish(
                trace,
                Span {
                    name,
                    elapsed,
                    error: status >= 500,
                    attributes,
                },
            );
        }
        if method == Method::HEAD && !hyper::body::Body::is_end_stream(response.body()) {
            // hyper only leaves it out over HTTP/1.
            let length = hyper::body::Body::size_hint(response.body()).exact();
            *response.body_mut() = body::empty();
            if let Some(length) = length {
                let headers = response.headers_mut();
                headers.entry(CONTENT_LENGTH).or_insert(length.into());
            }
        }
        if let Some(line) = &mut line {
            line.answer = Some(Answer {
                status: response.status(),
                upstream,
                upstream_latency,
                length: body_length(&method, &response),
                sent: 0,
                // A body that ended before it was read is never read.
                ended: hyper::body::Body::is_end_stream(response.body()),
            });
        }
        (response, line)
    }
}
