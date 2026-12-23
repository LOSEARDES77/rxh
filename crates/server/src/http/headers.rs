//! Header rewriting between client and upstream.
//!
//! Requests get hop-by-hop headers removed (RFC 9110 section 7.6.1), the
//! `X-Forwarded-For`, `X-Forwarded-Proto` and `X-Forwarded-Host` headers set
//! like Caddy does, an RFC 7239 `Forwarded` header and a `Via` entry. Client
//! supplied `X-Forwarded-*`, `X-Real-IP` and `Forwarded` values are only kept
//! when the peer is listed in `trusted_proxies`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};

use hyper::HeaderMap;
use hyper::Method;
use hyper::Response;
use hyper::StatusCode;
use hyper::Uri;
use hyper::Version;
use hyper::header::{self, HeaderName, HeaderValue};
use regex::Regex;
use rxh_core::config::{ForwardedHeader, HeaderReplace, ResponseHeaders};
use rxh_core::net::IpNet;
use rxh_core::template::{HeaderTemplate, HeaderValues};

use crate::http::response;

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_METHOD: HeaderName = HeaderName::from_static("x-forwarded-method");
const X_FORWARDED_URI: HeaderName = HeaderName::from_static("x-forwarded-uri");
const X_FORWARDED_PREFIX: HeaderName = HeaderName::from_static("x-forwarded-prefix");

/// Identifier of a request, the same for the client, the backend and the
/// access log.
pub(crate) const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Longest `X-Request-Id` kept, in bytes.
const MAX_REQUEST_ID: usize = 128;

/// Client address headers rxh does not set. They are dropped when the peer
/// is not trusted, so a client cannot hand its own values to the backend.
const UNTRUSTED_CLIENT_HEADERS: [HeaderName; 3] = [
    HeaderName::from_static("x-real-ip"),
    HeaderName::from_static("x-forwarded-port"),
    HeaderName::from_static("x-forwarded-server"),
];

/// Headers a `Connection` token may not remove: the proxy routes on `Host`
/// and frames bodies with `Content-Length` (`Transfer-Encoding` is always
/// removed and rebuilt), and it set the others itself.
const END_TO_END: [HeaderName; 4] = [
    header::HOST,
    header::CONTENT_LENGTH,
    X_FORWARDED_PREFIX,
    X_REQUEST_ID,
];

const HOP_BY_HOP: [HeaderName; 10] = [
    header::CONNECTION,
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("keep-alive"),
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    // Only meaningful with `Upgrade: h2c`, which is never forwarded.
    HeaderName::from_static("http2-settings"),
];

/// Connection facts needed to rewrite a request.
pub(crate) struct Forwarding<'a> {
    /// Directly connected peer.
    pub peer: SocketAddr,

    /// Canonical IP of `peer` as a header value, see [`peer_ip_value`].
    pub peer_ip: &'a HeaderValue,

    /// Local socket that accepted the connection.
    pub local: SocketAddr,

    /// True if `peer` is a trusted proxy.
    pub trusted: bool,

    /// True if the client connection uses TLS.
    pub tls: bool,

    /// Proxy identifier for `Forwarded: by=`.
    pub by: &'a str,

    /// `Via` entries of the proxy.
    pub via: &'a Via,

    /// User settings of the `Forwarded` header.
    pub forwarded: &'a ForwardedHeader,
}

/// `X-Forwarded-For` entry of a peer. Built once per client connection.
pub(crate) fn peer_ip_value(peer: SocketAddr) -> HeaderValue {
    HeaderValue::from_str(&peer.ip().to_canonical().to_string())
        .expect("an IP address is visible ASCII")
}

/// Compiled `replace` rule of a header.
#[derive(Debug)]
pub(crate) struct Replacement {
    name: HeaderName,
    search: Regex,
    replace: String,
}

impl Replacement {
    /// Compiles the rules; an invalid regex is an error message.
    pub(crate) fn compile(rules: &HashMap<String, HeaderReplace>) -> Result<Vec<Self>, String> {
        rules
            .iter()
            .map(|(name, rule)| {
                Ok(Replacement {
                    name: HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| format!("invalid header name {name:?}"))?,
                    search: Regex::new(&rule.search)
                        .map_err(|err| format!("replace.{name}: invalid regex: {err}"))?,
                    replace: rule.replace.clone(),
                })
            })
            .collect()
    }
}

/// One header of `set` or `add`.
#[derive(Debug)]
struct Assignment<V> {
    name: HeaderName,
    value: V,
    /// Keeps the values the header has.
    add: bool,
}

/// Compiled header rules of a route, for one direction.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    remove: Vec<String>,
    replace: Vec<Replacement>,
    fixed: Vec<Assignment<HeaderValue>>,
    /// Every assignment of the headers with a placeholder in one of them.
    /// Kept apart so that no stored response has the values of a request.
    per_request: Vec<Assignment<HeaderTemplate>>,
}

impl Rules {
    /// Fails with a message on what the validation of the configuration
    /// rejects.
    pub(crate) fn compile(
        remove: &[String],
        replace: &HashMap<String, HeaderReplace>,
        set: &HashMap<String, String>,
        add: &HashMap<String, String>,
    ) -> Result<Self, String> {
        let mut parsed: Vec<Assignment<HeaderTemplate>> = Vec::with_capacity(set.len() + add.len());
        for (add, rules) in [(false, set), (true, add)] {
            for (name, value) in rules {
                parsed.push(Assignment {
                    name: HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| format!("invalid header name {name:?}"))?,
                    value: value.parse().map_err(|err| format!("{name}: {err}"))?,
                    add,
                });
            }
        }
        let filled: Vec<HeaderName> = parsed
            .iter()
            .filter(|rule| rule.value.as_text().is_none())
            .map(|rule| rule.name.clone())
            .collect();
        let (per_request, fixed): (Vec<_>, Vec<_>) = parsed
            .into_iter()
            .partition(|rule| filled.contains(&rule.name));
        let fixed = fixed.into_iter().filter_map(|rule| {
            Some(Assignment {
                name: rule.name,
                value: HeaderValue::from_str(rule.value.as_text()?).ok()?,
                add: rule.add,
            })
        });
        Ok(Self {
            remove: remove.to_vec(),
            replace: Replacement::compile(replace)?,
            fixed: fixed.collect(),
            per_request,
        })
    }

    /// Whether a rule removes, changes or sets the header `name`.
    pub(crate) fn touch(&self, name: &HeaderName) -> bool {
        self.removes(name)
            || self.replace.iter().any(|rule| rule.name == *name)
            || self.fixed.iter().any(|rule| rule.name == *name)
            || self.per_request.iter().any(|rule| rule.name == *name)
    }

    /// Whether [`Rules::apply_per_request`] has anything to do.
    pub(crate) fn uses_request(&self) -> bool {
        !self.per_request.is_empty()
    }

    /// Whether `remove` names the header `name`.
    pub(crate) fn removes(&self, name: &HeaderName) -> bool {
        self.remove.iter().any(|rule| match rule.strip_suffix('*') {
            Some(prefix) => name.as_str().starts_with(&*prefix.to_ascii_lowercase()),
            None => name.as_str().eq_ignore_ascii_case(rule),
        })
    }

    /// Applies the rules with placeholders, after [`apply_rules`].
    pub(crate) fn apply_per_request(&self, headers: &mut HeaderMap, values: &HeaderValues) {
        for rule in &self.per_request {
            // Parts of a parsed request are valid values. If one were not,
            // the header must not keep what the client sent in it.
            match HeaderValue::from_str(&rule.value.render(values)) {
                Ok(value) if rule.add => {
                    headers.append(&rule.name, value);
                }
                Ok(value) => {
                    headers.insert(&rule.name, value);
                }
                Err(_) if rule.add => {}
                Err(_) => {
                    headers.remove(&rule.name);
                }
            }
        }
    }
}

/// Applies `remove`, `replace`, `set` then `add`, without the headers that
/// have placeholders.
fn apply_rules(headers: &mut HeaderMap, rules: &Rules) {
    let Rules {
        remove,
        replace,
        fixed,
        per_request: _,
    } = rules;
    for name in remove {
        match name.strip_suffix('*') {
            Some(prefix) => {
                let prefix = prefix.to_ascii_lowercase();
                let matching: Vec<HeaderName> = headers
                    .keys()
                    .filter(|name| name.as_str().starts_with(&prefix))
                    .cloned()
                    .collect();
                for name in matching {
                    headers.remove(name);
                }
            }
            None => {
                if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
                    headers.remove(name);
                }
            }
        }
    }

    for rule in replace {
        let values: Vec<HeaderValue> = headers.get_all(&rule.name).iter().cloned().collect();
        if values.is_empty() {
            continue;
        }
        headers.remove(&rule.name);
        for value in values {
            let rewritten = value
                .to_str()
                .ok()
                .map(|text| rule.search.replace_all(text, rule.replace.as_str()))
                .and_then(|text| HeaderValue::from_str(&text).ok());
            headers.append(&rule.name, rewritten.unwrap_or(value));
        }
    }

    for Assignment { name, value, add } in fixed {
        if *add {
            headers.append(name, value.clone());
        } else {
            headers.insert(name, value.clone());
        }
    }
}

/// Real client IP. When the peer is a trusted proxy, `X-Forwarded-For` is
/// read from the right and the first address that is not in `trusted` is
/// the client, like Nginx `real_ip_recursive`: entries left of it were
/// written by the client and prove nothing. An entry that is not an IP ends
/// the walk at the last trusted address; when every entry is trusted the
/// left-most one is the client. Otherwise the client is the peer itself.
/// Returns the IP and whether the peer is trusted.
pub(crate) fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[IpNet]) -> (IpAddr, bool) {
    let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(peer) {
        return (peer, false);
    }

    let mut client = peer;
    for line in headers.get_all(&X_FORWARDED_FOR).iter().rev() {
        let Ok(line) = line.to_str() else {
            return (client, true);
        };
        for entry in line.split(',').rev() {
            let Ok(ip) = entry.trim().parse::<IpAddr>() else {
                return (client, true);
            };
            client = ip;
            if !is_trusted(ip) {
                return (client, true);
            }
        }
    }
    (client, true)
}

/// The `X-Request-Id` of a request whose peer is a trusted proxy, if it is one
/// short word that is safe in a log line and in a header.
pub(crate) fn request_id(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(&X_REQUEST_ID).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return None;
    };
    let is_safe = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_.:+/=".contains(byte);
    let is_kept =
        (1..=MAX_REQUEST_ID).contains(&value.len()) && value.as_bytes().iter().all(is_safe);
    value.to_str().ok().filter(|_| is_kept).map(str::to_owned)
}

/// Makes `X-Forwarded-Prefix` the path that proxies took off the request:
/// what a `trusted` peer says, then `stripped`, the `strip_prefix` of the
/// route if it applied.
pub(crate) fn set_forwarded_prefix(headers: &mut HeaderMap, trusted: bool, stripped: Option<&str>) {
    if !trusted {
        headers.remove(&X_FORWARDED_PREFIX);
    }
    let Some(stripped) = stripped else {
        return;
    };
    let earlier = headers.get(&X_FORWARDED_PREFIX);
    let earlier = earlier.and_then(|value| value.to_str().ok()).unwrap_or("");
    let prefix = format!("{}{stripped}", earlier.trim_end_matches('/'));
    let prefix = HeaderValue::try_from(prefix).expect("a header value and a canonical path");
    headers.insert(X_FORWARDED_PREFIX, prefix);
}

/// Returns the `Upgrade` value if the client asked for a protocol upgrade
/// the proxy carries out. `h2c` is dropped from it: a backend switching a
/// pooled connection to HTTP/2 would take requests past routing and auth.
pub(crate) fn requested_upgrade(headers: &HeaderMap) -> Option<HeaderValue> {
    let wants_upgrade = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    if !wants_upgrade {
        return None;
    }
    let protocols: Vec<&str> = headers
        .get_all(header::UPGRADE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|protocol| !protocol.is_empty() && !protocol.eq_ignore_ascii_case("h2c"))
        .collect();
    if protocols.is_empty() {
        return None;
    }
    HeaderValue::from_str(&protocols.join(", ")).ok()
}

/// Removes hop-by-hop headers, including those listed in `Connection`. A
/// `Connection` token never removes `Host` or `Content-Length`.
pub(crate) fn remove_hop_by_hop(headers: &mut HeaderMap) {
    let listed: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .filter(|name| !END_TO_END.contains(name))
        .collect();

    for name in listed {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
}

/// Checks the `Host` of a request before it is routed, and makes it agree
/// with the request target. Returns false for a request to answer with
/// `400 Bad Request`: one with several `Host` lines, or an HTTP/1.1 one
/// without `Host` (RFC 9112 section 3.2). HTTP/1.0 may omit it. When the
/// target has an authority (absolute form, HTTP/2 `:authority`) it replaces
/// `Host` (RFC 9112 section 3.2.2).
pub(crate) fn check_host(version: Version, uri: &Uri, headers: &mut HeaderMap) -> bool {
    let count = headers.get_all(header::HOST).iter().count();
    if count > 1 || (count == 0 && version == Version::HTTP_11) {
        return false;
    }
    if let Some(authority) = uri.authority()
        && let Ok(value) = HeaderValue::from_str(authority.as_str())
    {
        headers.insert(header::HOST, value);
    }
    true
}

/// Rewrites the headers of a request about to be sent upstream.
pub(crate) fn prepare_request(
    headers: &mut HeaderMap,
    version: Version,
    uri: &Uri,
    client_ip: IpAddr,
    forwarding: &Forwarding<'_>,
    rules: &Rules,
) {
    let wants_trailers = headers
        .get(header::TE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("trailers"));
    let upgrade = requested_upgrade(headers);

    remove_hop_by_hop(headers);

    if wants_trailers {
        headers.insert(header::TE, HeaderValue::from_static("trailers"));
    }
    if let Some(upgrade) = upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, upgrade);
    }

    let host = ensure_host(headers, uri, forwarding.local);
    let proto = if forwarding.tls { "https" } else { "http" };

    set_x_forwarded(headers, client_ip, forwarding, &host, proto);
    set_forwarded(headers, forwarding, &host, proto);
    forwarding.via.append_to(headers, version);

    apply_rules(headers, rules);
}

/// Makes `Host` the host the request was routed on, and returns it: the
/// authority of the URI when it has one (absolute form, HTTP/2
/// `:authority`), else the `Host` header, else `local` (HTTP/1.0 without
/// `Host`, which reaches the backend as HTTP/1.1 and so needs one).
fn ensure_host(headers: &mut HeaderMap, uri: &Uri, local: SocketAddr) -> HeaderValue {
    if let Some(authority) = uri.authority()
        && let Ok(value) = HeaderValue::from_str(authority.as_str())
    {
        headers.insert(header::HOST, value);
    }

    // A clone shares the bytes of the request head: the host name is not copied.
    match headers.get(header::HOST) {
        Some(value) if value.to_str().is_ok() => value.clone(),
        _ => {
            let value = HeaderValue::from_str(&local.to_string())
                .expect("a socket address is visible ASCII");
            headers.insert(header::HOST, value.clone());
            value
        }
    }
}

/// Turns the headers of a client request into those of its `forward_auth`
/// check: without the hop-by-hop ones, with `X-Forwarded-For`, `-Proto` and
/// `-Host` as the backend would get them, and with the method and URI of the
/// request in `X-Forwarded-Method` and `X-Forwarded-Uri`.
pub(crate) fn prepare_auth_request(
    headers: &mut HeaderMap,
    method: &Method,
    uri: &Uri,
    client_ip: IpAddr,
    forwarding: &Forwarding<'_>,
) {
    remove_hop_by_hop(headers);
    // The check has no body.
    headers.remove(header::CONTENT_LENGTH);

    let host = ensure_host(headers, uri, forwarding.local);
    let proto = if forwarding.tls { "https" } else { "http" };
    set_x_forwarded(headers, client_ip, forwarding, &host, proto);

    let target = uri.path_and_query().map_or("/", |target| target.as_str());
    // Never the client's own values: they decide what gets authorized.
    headers.remove(&X_FORWARDED_METHOD);
    headers.remove(&X_FORWARDED_URI);
    if let (Ok(method), Ok(target)) = (
        HeaderValue::from_str(method.as_str()),
        HeaderValue::from_str(target),
    ) {
        headers.insert(X_FORWARDED_METHOD, method);
        headers.insert(X_FORWARDED_URI, target);
    }
}

fn set_x_forwarded(
    headers: &mut HeaderMap,
    client_ip: IpAddr,
    forwarding: &Forwarding<'_>,
    host: &HeaderValue,
    proto: &'static str,
) {
    if forwarding.trusted {
        append_list(headers, X_FORWARDED_FOR, forwarding.peer_ip);
    } else if client_ip == forwarding.peer.ip() {
        headers.insert(X_FORWARDED_FOR, forwarding.peer_ip.clone());
    } else {
        set_built(
            headers,
            X_FORWARDED_FOR,
            /* extend= */ false,
            |value| {
                push(value, format_args!("{}", client_ip.to_canonical()));
            },
        );
    }

    if !(forwarding.trusted && headers.contains_key(&X_FORWARDED_PROTO)) {
        headers.insert(X_FORWARDED_PROTO, HeaderValue::from_static(proto));
    }
    if !(forwarding.trusted && headers.contains_key(&X_FORWARDED_HOST)) {
        headers.insert(X_FORWARDED_HOST, host.clone());
    }
    if !forwarding.trusted {
        for name in UNTRUSTED_CLIENT_HEADERS {
            headers.remove(name);
        }
    }
}

/// RFC 7239 `Forwarded` header.
fn set_forwarded(
    headers: &mut HeaderMap,
    forwarding: &Forwarding<'_>,
    host: &HeaderValue,
    proto: &str,
) {
    let by = forwarding.forwarded.by.as_deref().unwrap_or(forwarding.by);
    let host = host.to_str().expect("prepare_request checked the host");

    // Only a trusted proxy's elements are kept: a client's would be believed.
    set_built(
        headers,
        header::FORWARDED,
        forwarding.forwarded.extend && forwarding.trusted,
        |element| {
            element.push_str("for=");
            push_node(element, forwarding.peer);
            element.push_str(";by=");
            push_quoted(element, by);
            element.push_str(";host=");
            push_quoted(element, host);
            element.push_str(";proto=");
            element.push_str(proto);
        },
    );
}

/// Appends the node identifier of RFC 7239 section 6. It always has a colon,
/// so it is always quoted, and IPv6 goes in brackets.
fn push_node(out: &mut String, address: SocketAddr) {
    match address.ip().to_canonical() {
        IpAddr::V4(ip) => push(out, format_args!("\"{ip}:{}\"", address.port())),
        IpAddr::V6(ip) => push(out, format_args!("\"[{ip}]:{}\"", address.port())),
    }
}

/// Appends `value`, quoted unless it is a plain token (RFC 9110 section 5.6.2).
fn push_quoted(out: &mut String, value: &str) {
    let is_token = !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
    if is_token {
        out.push_str(value);
        return;
    }
    out.push('"');
    for character in value.chars() {
        if matches!(character, '\\' | '"') {
            out.push('\\');
        }
        out.push(character);
    }
    out.push('"');
}

fn push(out: &mut String, arguments: fmt::Arguments<'_>) {
    fmt::Write::write_fmt(out, arguments).expect("writing to a String cannot fail");
}

/// Whether the client of a request takes trailers after the response. In
/// HTTP/1.1 it has to say so (RFC 9110 section 6.5.1).
pub(crate) fn accepts_trailers(version: Version, headers: &HeaderMap) -> bool {
    match version {
        Version::HTTP_2 | Version::HTTP_3 => true,
        Version::HTTP_11 => headers
            .get_all(header::TE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|coding| coding.trim().eq_ignore_ascii_case("trailers")),
        _ => false,
    }
}

/// Rewrites the headers of an upstream response before it goes to the client.
/// With `trailers`, which the client takes, `Trailer` stays: hyper only
/// writes the HTTP/1.1 trailers it announces.
pub(crate) fn prepare_response<B>(
    response: &mut Response<B>,
    settings: &ResponseHeaders,
    rules: &Rules,
    via: &Via,
    trailers: bool,
) {
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        let announced = response.headers().get(header::TRAILER).cloned();
        remove_hop_by_hop(response.headers_mut());
        if let Some(announced) = announced.filter(|_| trailers) {
            response.headers_mut().insert(header::TRAILER, announced);
        }
    }

    let version = response.version();
    let headers = response.headers_mut();

    if settings.server.should_override {
        headers.insert(
            header::SERVER,
            response::server_header(settings.server.version),
        );
    }
    if settings.via.extend {
        via.append_to(headers, version);
    }
    // The version of the backend ends here: hyper would answer an HTTP/1.1
    // client with it.
    *response.version_mut() = Version::HTTP_11;
    let headers = response.headers_mut();
    apply_rules(headers, rules);
}

/// Applies the response rules of a route to a response RXH made itself: a
/// file, a redirect or an error. What frames the body stays as it is, and an
/// error keeps its own type and is never made cacheable: a `Cache-Control`
/// meant for the files would keep a `502` in every cache.
pub(crate) fn finish_generated<B>(
    response: &mut Response<B>,
    settings: &ResponseHeaders,
    rules: &Rules,
    values: Option<&HeaderValues>,
) {
    const FRAMING: [HeaderName; 3] = [
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::TRANSFER_ENCODING,
    ];
    const OF_ERRORS: [HeaderName; 4] = [
        header::CONTENT_TYPE,
        header::CONTENT_ENCODING,
        header::CACHE_CONTROL,
        header::EXPIRES,
    ];
    let status = response.status();
    let is_error = status.is_client_error() || status.is_server_error();
    let headers = response.headers_mut();
    let fixed = FRAMING
        .into_iter()
        .chain(OF_ERRORS.into_iter().filter(|_| is_error));
    let kept: Vec<(HeaderName, Option<HeaderValue>)> = fixed
        .map(|name| {
            let value = headers.get(&name).cloned();
            (name, value)
        })
        .collect();

    headers.insert(
        header::SERVER,
        response::server_header(settings.server.version),
    );
    apply_rules(headers, rules);
    if let Some(values) = values {
        rules.apply_per_request(headers, values);
    }
    for (name, value) in kept {
        match value {
            Some(value) => headers.insert(name, value),
            None => headers.remove(name),
        };
    }
}

/// `Via` entries of a proxy, one per HTTP version. They are built once and
/// shared by every message, which only bumps a reference count.
#[derive(Debug)]
pub(crate) struct Via([Option<HeaderValue>; 5]);

impl Via {
    const VERSIONS: [&'static str; 5] = ["0.9", "1.0", "1.1", "2", "3"];

    /// Entries of the proxy called `by`.
    pub(crate) fn new(by: &str) -> Self {
        Self(Self::VERSIONS.map(|version| HeaderValue::from_str(&format!("{version} {by}")).ok()))
    }

    /// Adds the entry of a message received with `version` to its `Via` list.
    fn append_to(&self, headers: &mut HeaderMap, version: Version) {
        let index = match version {
            Version::HTTP_09 => 0,
            Version::HTTP_10 => 1,
            Version::HTTP_2 => 3,
            Version::HTTP_3 => 4,
            _ => 2,
        };
        // `None` when `by` is not a valid header value: no entry, as before.
        if let Some(entry) = &self.0[index] {
            append_list(headers, header::VIA, entry);
        }
    }
}

thread_local! {
    /// Buffer header values are built in, so that building one does not
    /// allocate once the buffer has grown.
    static SCRATCH: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Sets `name` to the text written by `build`. With `extend` it goes after
/// the values the header already has, as a comma separated list.
fn set_built(
    headers: &mut HeaderMap,
    name: HeaderName,
    extend: bool,
    build: impl FnOnce(&mut String),
) {
    let value: Option<HeaderValue> = SCRATCH.with_borrow_mut(|scratch| {
        scratch.clear();
        if extend {
            for previous in headers.get_all(&name) {
                if let Ok(previous) = previous.to_str() {
                    scratch.push_str(previous.trim());
                    scratch.push_str(", ");
                }
            }
        }
        build(scratch);
        HeaderValue::from_str(scratch).ok()
    });
    if let Some(value) = value {
        headers.insert(name, value);
    }
}

/// Appends `value` to a comma separated list header.
fn append_list(headers: &mut HeaderMap, name: HeaderName, value: &HeaderValue) {
    if !headers.contains_key(&name) {
        headers.insert(name, value.clone());
        return;
    }
    if let Ok(text) = value.to_str() {
        set_built(headers, name, /* extend= */ true, |list| {
            list.push_str(text);
        });
    }
}

#[cfg(test)]
mod tests {
    use rxh_core::config::RequestHeaders;

    use super::*;

    fn forwarding(settings: &RequestHeaders, trusted: bool) -> Forwarding<'_> {
        let peer: SocketAddr = "10.0.0.2:5000".parse().unwrap();
        Forwarding {
            peer,
            peer_ip: Box::leak(Box::new(peer_ip_value(peer))),
            local: "127.0.0.1:8080".parse().unwrap(),
            trusted,
            tls: false,
            by: "edge",
            via: Box::leak(Box::new(Via::new("edge"))),
            forwarded: &settings.forwarded,
        }
    }

    #[test]
    fn untrusted_peer_cannot_spoof_client_ip() {
        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        headers.insert(X_FORWARDED_FOR, "1.2.3.4".parse().unwrap());
        headers.insert(header::HOST, "example.com".parse().unwrap());

        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let (client, trusted) = client_ip(peer, &headers, &[]);
        assert_eq!(client, peer);
        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("/"),
            client,
            &forwarding(&rules, trusted),
            &Rules::default(),
        );

        assert_eq!(headers[&X_FORWARDED_FOR], "10.0.0.2");
        assert_eq!(headers[&X_FORWARDED_PROTO], "http");
        assert_eq!(headers[&X_FORWARDED_HOST], "example.com");
        assert_eq!(
            headers[header::FORWARDED],
            "for=\"10.0.0.2:5000\";by=edge;host=example.com;proto=http"
        );
        assert_eq!(headers[header::VIA], "1.1 edge");
    }

    #[test]
    fn trusted_peer_extends_chain() {
        let rules = RequestHeaders::default();
        let trusted_nets = IpNet::private_ranges();
        let mut headers = HeaderMap::new();
        // The client wrote 6.6.6.6, the front proxy appended the address it
        // saw (1.2.3.4) and an inner proxy its own peer (10.0.0.9).
        headers.insert(
            X_FORWARDED_FOR,
            "6.6.6.6, 1.2.3.4, 10.0.0.9".parse().unwrap(),
        );

        let (client, trusted) = client_ip("10.0.0.2".parse().unwrap(), &headers, &trusted_nets);
        assert_eq!(client, "1.2.3.4".parse::<IpAddr>().unwrap());
        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("/"),
            client,
            &forwarding(&rules, trusted),
            &Rules::default(),
        );
        assert_eq!(
            headers[&X_FORWARDED_FOR],
            "6.6.6.6, 1.2.3.4, 10.0.0.9, 10.0.0.2"
        );
    }

    #[test]
    fn client_ip_is_the_right_most_untrusted_entry() {
        let trusted = IpNet::private_ranges();
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let client = |lines: &[&str]| {
            let mut headers = HeaderMap::new();
            for line in lines {
                headers.append(X_FORWARDED_FOR, line.parse().unwrap());
            }
            client_ip(peer, &headers, &trusted).0.to_string()
        };

        // Every line counts, the last one is the closest proxy.
        assert_eq!(client(&["6.6.6.6", "1.2.3.4, 10.0.0.9"]), "1.2.3.4");
        // Every entry trusted: the left-most one.
        assert_eq!(client(&["10.0.0.7, 10.0.0.9"]), "10.0.0.7");
        // Garbage stops the walk at the last trusted address.
        assert_eq!(client(&["6.6.6.6, garbage, 10.0.0.9"]), "10.0.0.9");
        assert_eq!(client(&["garbage"]), "10.0.0.2");
        assert_eq!(client(&[]), "10.0.0.2");
        // An untrusted peer is the client whatever it sends.
        let mut headers = HeaderMap::new();
        headers.insert(X_FORWARDED_FOR, "1.2.3.4".parse().unwrap());
        assert_eq!(
            client_ip("8.8.8.8".parse().unwrap(), &headers, &trusted),
            ("8.8.8.8".parse().unwrap(), false)
        );
    }

    #[test]
    fn h2c_is_never_an_upgrade() {
        let upgrade = |connection: &str, upgrade: &[&str]| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONNECTION, connection.parse().unwrap());
            for value in upgrade {
                headers.append(header::UPGRADE, value.parse().unwrap());
            }
            requested_upgrade(&headers)
        };
        assert_eq!(upgrade("Upgrade, HTTP2-Settings", &["h2c"]), None);
        assert_eq!(
            upgrade("upgrade", &["H2C, websocket"]).unwrap(),
            "websocket"
        );
        assert_eq!(upgrade("upgrade", &["h2c", "foo"]).unwrap(), "foo");
        assert_eq!(upgrade("keep-alive", &["websocket"]), None);

        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "example.com".parse().unwrap());
        headers.insert(
            header::CONNECTION,
            "Upgrade, HTTP2-Settings".parse().unwrap(),
        );
        headers.insert(header::UPGRADE, "h2c".parse().unwrap());
        headers.insert(
            "http2-settings",
            "AAMAAABkAAQCAAAAAAIAAAAA".parse().unwrap(),
        );
        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert!(!headers.contains_key(header::UPGRADE));
        assert!(!headers.contains_key(header::CONNECTION));
        assert!(!headers.contains_key("http2-settings"));
    }

    #[test]
    fn connection_tokens_cannot_remove_end_to_end_headers() {
        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "example.com".parse().unwrap());
        headers.insert(header::CONTENT_LENGTH, "5".parse().unwrap());
        headers.insert(
            header::CONNECTION,
            "Host, Content-Length, x-hop".parse().unwrap(),
        );
        headers.insert("x-hop", "1".parse().unwrap());
        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert_eq!(headers[header::HOST], "example.com");
        assert_eq!(headers[header::CONTENT_LENGTH], "5");
        assert_eq!(headers[&X_FORWARDED_HOST], "example.com");
        assert!(!headers.contains_key("x-hop"));
    }

    #[test]
    fn host_must_be_single_and_required_in_http_1_1() {
        let check = |version: Version, uri: &'static str, hosts: &[&str]| {
            let mut headers = HeaderMap::new();
            for host in hosts {
                headers.append(header::HOST, host.parse().unwrap());
            }
            let ok = check_host(version, &Uri::from_static(uri), &mut headers);
            ok.then(|| headers[header::HOST].to_str().unwrap().to_owned())
        };
        assert_eq!(check(Version::HTTP_11, "/", &["a"]).as_deref(), Some("a"));
        assert_eq!(check(Version::HTTP_11, "/", &[]), None);
        assert_eq!(check(Version::HTTP_11, "/", &["a", "b"]), None);
        assert_eq!(check(Version::HTTP_10, "/", &["a", "b"]), None);
        let mut headers = HeaderMap::new();
        assert!(check_host(
            Version::HTTP_10,
            &Uri::from_static("/"),
            &mut headers
        ));
        assert!(check_host(
            Version::HTTP_2,
            &Uri::from_static("https://h2.example/"),
            &mut headers
        ));
        assert_eq!(headers[header::HOST], "h2.example");
        // The authority of an absolute-form target wins over `Host`.
        assert_eq!(
            check(Version::HTTP_11, "http://other.example/x", &["x"]).as_deref(),
            Some("other.example")
        );
    }

    #[test]
    fn absolute_form_authority_replaces_host() {
        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "x".parse().unwrap());
        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("http://other.example:8080/x"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert_eq!(headers[header::HOST], "other.example:8080");
        assert_eq!(headers[&X_FORWARDED_HOST], "other.example:8080");
    }

    #[test]
    fn untrusted_client_address_headers_are_dropped() {
        let rules = RequestHeaders::default();
        let names = ["x-real-ip", "x-forwarded-port", "x-forwarded-server"];
        let request = || {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "example.com".parse().unwrap());
            for name in names {
                headers.insert(name, "6.6.6.6".parse().unwrap());
            }
            headers
        };

        let mut untrusted = request();
        prepare_request(
            &mut untrusted,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        let mut trusted = request();
        prepare_request(
            &mut trusted,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, true),
            &Rules::default(),
        );
        for name in names {
            assert!(!untrusted.contains_key(name), "{name} from a client");
            assert_eq!(trusted[name], "6.6.6.6", "{name} from a trusted proxy");
        }
    }

    #[test]
    fn hop_by_hop_headers_are_removed_but_upgrades_survive() {
        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            "keep-alive, x-secret, upgrade".parse().unwrap(),
        );
        headers.insert("x-secret", "1".parse().unwrap());
        headers.insert("keep-alive", "timeout=5".parse().unwrap());
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        headers.insert(header::TE, "trailers, deflate".parse().unwrap());

        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );

        assert!(!headers.contains_key("x-secret"));
        assert!(!headers.contains_key("keep-alive"));
        assert_eq!(headers[header::CONNECTION], "upgrade");
        assert_eq!(headers[header::UPGRADE], "websocket");
        assert_eq!(headers[header::TE], "trailers");
    }

    #[test]
    fn http2_authority_becomes_host() {
        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        let uri = Uri::from_static("https://example.com:8443/path");
        prepare_request(
            &mut headers,
            Version::HTTP_2,
            &uri,
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert_eq!(headers[header::HOST], "example.com:8443");
        assert_eq!(headers[header::VIA], "2 edge");
    }

    #[test]
    fn rules_apply_in_order_with_wildcards_and_regex() {
        let mut rules = RequestHeaders {
            remove: vec!["x-debug-*".into()],
            ..RequestHeaders::default()
        };
        rules.replace.insert(
            "x-path".into(),
            HeaderReplace {
                search: "^/v1/(.*)$".into(),
                replace: "/v2/$1".into(),
            },
        );
        rules.set.insert("x-set".into(), "set".into());
        rules.add.insert("x-multi".into(), "two".into());
        let rules = Rules::compile(&rules.remove, &rules.replace, &rules.set, &rules.add).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("x-debug-a", "1".parse().unwrap());
        headers.insert("x-debug-b", "1".parse().unwrap());
        headers.insert("x-keep", "1".parse().unwrap());
        headers.insert("x-path", "/v1/users".parse().unwrap());
        headers.append("x-multi", "one".parse().unwrap());
        apply_rules(&mut headers, &rules);

        assert!(!headers.contains_key("x-debug-a") && !headers.contains_key("x-debug-b"));
        assert_eq!(headers["x-keep"], "1");
        assert_eq!(headers["x-path"], "/v2/users");
        assert_eq!(headers["x-set"], "set");
        let multi: Vec<_> = headers.get_all("x-multi").iter().collect();
        assert_eq!(multi, ["one", "two"]);
    }

    #[test]
    fn headers_with_placeholders_are_kept_apart_whole() {
        let map = |rules: &[(&str, &str)]| -> HashMap<String, String> {
            let owned = rules
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()));
            owned.collect()
        };
        let rules = Rules::compile(
            &[],
            &HashMap::new(),
            &map(&[("X-A", "{host}"), ("x-fixed", "1")]),
            &map(&[("x-a", "two"), ("x-b", "{client_ip}")]),
        )
        .unwrap();
        assert!(rules.uses_request());

        let mut headers = HeaderMap::new();
        headers.insert("x-a", "client".parse().unwrap());
        headers.insert("x-b", "client".parse().unwrap());
        apply_rules(&mut headers, &rules);
        assert_eq!(headers["x-a"], "client", "left for later");
        assert_eq!(headers["x-fixed"], "1");

        let mut values = HeaderValues {
            client_ip: "1.2.3.4".parse().unwrap(),
            remote_ip: "10.0.0.2".parse().unwrap(),
            host: "a.test".to_owned(),
            uri: Uri::from_static("/"),
            scheme: "http",
            request_id: String::new(),
        };
        rules.apply_per_request(&mut headers, &values);
        let all = |headers: &HeaderMap, name: &str| -> Vec<HeaderValue> {
            headers.get_all(name).iter().cloned().collect()
        };
        assert_eq!(all(&headers, "x-a"), ["a.test", "two"]);
        assert_eq!(all(&headers, "x-b"), ["client", "1.2.3.4"]);

        // A value that is not valid leaves nothing of the client either.
        values.host = "a\r\nx-evil: 1".to_owned();
        rules.apply_per_request(&mut headers, &values);
        assert_eq!(all(&headers, "x-a"), ["two"]);
        assert!(!headers.contains_key("x-evil"));
    }

    #[test]
    fn invalid_regex_is_an_error() {
        let rules = HashMap::from([(
            "x".to_owned(),
            HeaderReplace {
                search: "(".into(),
                replace: String::new(),
            },
        )]);
        assert!(Replacement::compile(&rules).is_err());
    }

    #[test]
    fn ipv6_nodes_are_bracketed_and_quoted() {
        let mut node = String::new();
        push_node(&mut node, "[::1]:80".parse().unwrap());
        assert_eq!(node, "\"[::1]:80\"");
        node.clear();
        push_node(&mut node, "[::ffff:10.0.0.2]:80".parse().unwrap());
        assert_eq!(node, "\"10.0.0.2:80\"");
    }

    #[test]
    fn only_values_that_are_not_tokens_are_quoted_and_escaped() {
        let quoted = |value: &str| {
            let mut out = String::new();
            push_quoted(&mut out, value);
            out
        };
        assert_eq!(quoted("rxh"), "rxh");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("example.com:8080"), "\"example.com:8080\"");
        assert_eq!(quoted(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn lists_are_extended_and_forwarded_is_replaced_unless_extend() {
        let mut rules = RequestHeaders::default();
        rules.forwarded.extend = false;
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "example.com".parse().unwrap());
        headers.append(header::VIA, "1.0 first".parse().unwrap());
        headers.append(header::VIA, " 1.1 second ".parse().unwrap());
        headers.insert(header::FORWARDED, "for=1.2.3.4".parse().unwrap());

        let mut replaced = headers.clone();
        prepare_request(
            &mut replaced,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert_eq!(replaced[header::VIA], "1.0 first, 1.1 second, 1.1 edge");
        assert_eq!(replaced.get_all(header::VIA).iter().count(), 1);
        assert_eq!(
            replaced[header::FORWARDED],
            "for=\"10.0.0.2:5000\";by=edge;host=example.com;proto=http"
        );

        rules.forwarded.extend = true;
        rules.forwarded.by = Some("my proxy".into());
        // A client's own elements are never extended.
        let mut untrusted = headers.clone();
        prepare_request(
            &mut untrusted,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert_eq!(
            untrusted[header::FORWARDED],
            "for=\"10.0.0.2:5000\";by=\"my proxy\";host=example.com;proto=http"
        );

        prepare_request(
            &mut headers,
            Version::HTTP_11,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, true),
            &Rules::default(),
        );
        assert_eq!(
            headers[header::FORWARDED],
            "for=1.2.3.4, for=\"10.0.0.2:5000\";by=\"my proxy\";host=example.com;proto=http"
        );
    }

    #[test]
    fn missing_host_falls_back_to_the_local_address() {
        let rules = RequestHeaders::default();
        let mut headers = HeaderMap::new();
        prepare_request(
            &mut headers,
            Version::HTTP_10,
            &Uri::from_static("/"),
            "10.0.0.2".parse().unwrap(),
            &forwarding(&rules, false),
            &Rules::default(),
        );
        assert_eq!(headers[&X_FORWARDED_HOST], "127.0.0.1:8080");
        // The backend gets HTTP/1.1, which needs a `Host`.
        assert_eq!(headers[header::HOST], "127.0.0.1:8080");
        assert_eq!(headers[header::VIA], "1.0 edge");
    }

    #[test]
    fn response_gets_server_and_via() {
        let mut response = Response::new(());
        response
            .headers_mut()
            .insert(header::SERVER, "backend".parse().unwrap());
        let mut rules = ResponseHeaders::default();
        rules.via.extend = true;
        prepare_response(
            &mut response,
            &rules,
            &Rules::default(),
            &Via::new("edge"),
            /* trailers= */ false,
        );
        let server = format!("rxh/{}", crate::VERSION);
        assert_eq!(response.headers()[header::SERVER], server.as_str());
        assert_eq!(response.headers()[header::VIA], "1.1 edge");
    }
}
