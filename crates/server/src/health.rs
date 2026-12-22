//! Active health checks. With `health.grpc` the check is a call of the gRPC
//! health checking protocol, with `health.uri` an HTTP request, otherwise a
//! TCP connect.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::Method;
use hyper::Request;
use hyper::Uri;
use hyper::client::conn::{http1, http2};
use hyper::header::{self, HeaderName, HeaderValue};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_core::address::BackendAddress;
use rxh_core::config::ActiveHealth;
use rxh_core::pool::Upstream;
use tokio::sync::mpsc;
use tokio::task::{self, JoinSet};
use tokio::time::MissedTickBehavior;

use crate::hooks::{Event, Hooks};
use crate::registry::Group;
use crate::stream::UpstreamStream;

const MAX_REDIRECTS: usize = 5;
const MAX_BODY: usize = 1024 * 1024;

/// Checks every member of `group` forever, at `health.interval`.
pub(crate) async fn run(group: Arc<Group>) {
    let Some(settings) = group.pool.settings().health.clone() else {
        return;
    };
    let settings = Arc::new(settings);

    // One worker per pool keeps hook runs in event order without delaying checks.
    let hooks = settings.hooks.as_ref().map(|hooks| {
        let hooks = Hooks::new(hooks, group.dialer.guard());
        let (sender, mut receiver) = mpsc::unbounded_channel::<Event>();
        task::spawn(async move {
            while let Some(event) = receiver.recv().await {
                hooks.run(&event).await;
            }
        });
        sender
    });

    let mut interval = tokio::time::interval(settings.interval);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    // The checks still running, so that a backend that hangs is not checked
    // twice at once and delays no other one.
    let mut running: HashMap<task::Id, Arc<Upstream>> = HashMap::new();
    let mut checks = JoinSet::new();
    loop {
        let finished = tokio::select! {
            _ = interval.tick() => {
                for upstream in group.pool.upstreams() {
                    if running.values().any(|busy| Arc::ptr_eq(busy, &upstream)) {
                        continue;
                    }
                    let group = Arc::clone(&group);
                    let settings = Arc::clone(&settings);
                    let address = upstream.address().to_owned();
                    let check = checks
                        .spawn(async move { check(&group, &settings, &address).await });
                    running.insert(check.id(), upstream);
                }
                continue;
            }
            Some(finished) = checks.join_next_with_id() => finished,
        };
        let (id, result) = match finished {
            Ok((id, result)) => (id, result),
            Err(err) => (err.id(), Err(format!("the check failed: {err}"))),
        };
        let Some(upstream) = running.remove(&id) else {
            continue;
        };

        let change = upstream.record_check(result.is_ok(), settings.passes, settings.fails);
        let (kind, reason) = match (change, result) {
            (Some(true), _) => {
                println!("{} => {} is healthy", group.pool.name(), upstream.address());
                ("healthy", None)
            }
            (Some(false), Err(reason)) => {
                eprintln!(
                    "{} => {} is unhealthy: {reason}",
                    group.pool.name(),
                    upstream.address()
                );
                ("unhealthy", Some(reason))
            }
            _ => continue,
        };
        if let Some(hooks) = &hooks {
            let _ = hooks.send(Event {
                event: kind,
                pool: group.pool.name().to_owned(),
                upstream: upstream.address().to_owned(),
                reason,
            });
        }
    }
}

/// Runs one check against `address`.
async fn check(group: &Group, settings: &ActiveHealth, address: &str) -> Result<(), String> {
    let target = match (&settings.upstream, settings.port) {
        (Some(upstream), _) => upstream.clone(),
        (None, Some(port)) => match BackendAddress::parse(address) {
            Ok(BackendAddress::Tcp { host, .. }) => format!("{host}:{port}"),
            _ => address.to_owned(),
        },
        (None, None) => address.to_owned(),
    };

    let attempt = async {
        match &settings.uri {
            _ if settings.grpc => grpc_check(group, settings, &target, address).await,
            None => group
                .dialer
                .dial_check(&target, address)
                .await
                .map(drop)
                .map_err(|err| err.to_string()),
            Some(uri) => http_check(group, settings, &target, address, uri).await,
        }
    };

    tokio::time::timeout(settings.timeout, attempt)
        .await
        .map_err(|_| format!("no answer within {:?}", settings.timeout))?
}

async fn http_check(
    group: &Group,
    settings: &ActiveHealth,
    target: &str,
    address: &str,
    uri: &str,
) -> Result<(), String> {
    let method = Method::from_bytes(settings.method.as_bytes()).map_err(|err| err.to_string())?;
    let mut path = uri.to_owned();
    let host_header = match BackendAddress::parse(target) {
        Ok(address) => address
            .host_port()
            .unwrap_or_else(|| String::from("localhost")),
        Err(_) => target.to_owned(),
    };

    for _ in 0..=MAX_REDIRECTS {
        let stream = group
            .dialer
            .dial_check(target, address)
            .await
            .map_err(|err| err.to_string())?;
        // `h2c` says what the backends speak. Another port or host may be
        // there because the check does not, unless TLS says it does.
        let elsewhere = settings.port.is_some() || settings.upstream.is_some();
        let scheme = match stream.get_ref() {
            UpstreamStream::Tls(_) => "https",
            _ => "http",
        };
        let http2 =
            stream.get_ref().negotiated_http2() || (group.pool.settings().h2c && !elsewhere);

        let body = settings.request_body.clone().unwrap_or_default();
        let mut request = Request::new(Full::new(Bytes::from(body)));
        *request.method_mut() = method.clone();
        *request.uri_mut() = path
            .parse()
            .map_err(|_| format!("invalid health uri {path:?}"))?;
        let headers = request.headers_mut();
        headers.insert(
            header::HOST,
            HeaderValue::from_str(&host_header).map_err(|err| err.to_string())?,
        );
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static("rxh-health-check"),
        );
        for (name, value) in &settings.headers {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| err.to_string())?;
            let value = HeaderValue::from_str(value).map_err(|err| err.to_string())?;
            headers.insert(name, value);
        }

        // Kept until the body is read.
        let (mut http1_sender, mut http2_sender) = (None, None);
        let response = if http2 {
            // The authority of the URI takes the place of `Host`.
            let host = request.headers_mut().remove(header::HOST);
            let host = host
                .as_ref()
                .and_then(|host| host.to_str().ok())
                .unwrap_or_default();
            *request.uri_mut() = format!("{scheme}://{host}{path}")
                .parse()
                .map_err(|_| format!("invalid health uri {path:?} or host {host:?}"))?;
            let (sender, connection) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .map_err(|err| err.to_string())?;
            task::spawn(connection);
            http2_sender.insert(sender).send_request(request).await
        } else {
            let (sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|err| err.to_string())?;
            task::spawn(connection);
            http1_sender.insert(sender).send_request(request).await
        };
        let response = response.map_err(|err| err.to_string())?;
        let status = response.status();

        if status.is_redirection() && settings.follow_redirects {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|location| redirect_target(&path, location));
            match location {
                Some(location) => {
                    path = location;
                    continue;
                }
                None => return Err(format!("redirect {status} without a usable Location")),
            }
        }

        let expected = settings.status.unwrap_or_default();
        if !expected.matches(status.as_u16()) {
            return Err(format!("status {status}, expected {expected}"));
        }

        if let Some(pattern) = &group.health_body {
            let body = Limited::new(response.into_body(), MAX_BODY)
                .collect()
                .await
                .map_err(|err| err.to_string())?
                .to_bytes();
            if !pattern.is_match(&String::from_utf8_lossy(&body)) {
                return Err(format!("body does not match {:?}", pattern.as_str()));
            }
        }

        return Ok(());
    }

    Err(String::from("too many redirects"))
}

/// Path and query a `Location` header leads to from `current`, those of the
/// request it answers (RFC 3986, section 5.2). A host in it is ignored: the
/// check stays on the backend.
fn redirect_target(current: &str, location: &str) -> Option<String> {
    let location = location.split('#').next().unwrap_or_default();
    // A scheme ends in a colon, which no first segment of a relative path has.
    let first = location.split(['/', '?']).next().unwrap_or_default();
    if first.contains(':') || location.starts_with("//") {
        let absolute = match location.strip_prefix("//") {
            Some(rest) => format!("http://{rest}"),
            None => location.to_owned(),
        };
        let uri: Uri = absolute.parse().ok()?;
        return uri.path_and_query().map(|path| path.as_str().to_owned());
    }

    let (path, query) = current
        .split_once('?')
        .map_or((current, None), |(path, query)| (path, Some(query)));
    if location.is_empty() {
        return Some(current.to_owned());
    }
    let (target, target_query) = location
        .split_once('?')
        .map_or((location, None), |(path, query)| (path, Some(query)));
    let (merged, query) = if target.is_empty() {
        (path.to_owned(), target_query.or(query))
    } else if target.starts_with('/') {
        (target.to_owned(), target_query)
    } else {
        let directory = path.rfind('/').map_or("/", |end| &path[..=end]);
        (format!("{directory}{target}"), target_query)
    };

    let mut segments: Vec<&str> = Vec::new();
    let mut parts = merged.split('/').skip(1).peekable();
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        match part {
            "." | ".." => {
                if part == ".." {
                    segments.pop();
                }
                // `/a/..` is the directory `/`, not the file before it.
                if last {
                    segments.push("");
                }
            }
            part => segments.push(part),
        }
    }
    let path = format!("/{}", segments.join("/"));
    Some(match query {
        Some(query) => format!("{path}?{query}"),
        None => path,
    })
}

/// Calls `grpc.health.v1.Health/Check` over HTTP/2 and passes on `SERVING`.
async fn grpc_check(
    group: &Group,
    settings: &ActiveHealth,
    target: &str,
    address: &str,
) -> Result<(), String> {
    let authority = match BackendAddress::parse(target) {
        Ok(address) => address
            .host_port()
            .unwrap_or_else(|| String::from("localhost")),
        Err(_) => target.to_owned(),
    };
    let stream = group
        .dialer
        .dial_check(target, address)
        .await
        .map_err(|err| err.to_string())?;
    let (mut sender, connection) = http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
        .await
        .map_err(|err| err.to_string())?;
    task::spawn(connection);

    let service = settings.grpc_service.as_deref().unwrap_or_default();
    let mut request = Request::new(Full::new(Bytes::from(grpc_health_request(service))));
    *request.method_mut() = Method::POST;
    *request.uri_mut() = format!("http://{authority}/grpc.health.v1.Health/Check")
        .parse()
        .map_err(|_| format!("invalid health target {target:?}"))?;
    let headers = request.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/grpc"),
    );
    headers.insert(header::TE, HeaderValue::from_static("trailers"));
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static("rxh-health-check"),
    );
    for (name, value) in &settings.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| err.to_string())?;
        let value = HeaderValue::from_str(value).map_err(|err| err.to_string())?;
        headers.insert(name, value);
    }

    let response = sender
        .send_request(request)
        .await
        .map_err(|err| err.to_string())?;
    let (parts, body) = response.into_parts();
    if !parts.status.is_success() {
        return Err(format!("status {}, expected 200", parts.status));
    }
    let collected = Limited::new(body, MAX_BODY)
        .collect()
        .await
        .map_err(|err| err.to_string())?;
    // An error without a message comes as headers only.
    let grpc_status = collected
        .trailers()
        .and_then(|trailers| trailers.get("grpc-status"))
        .or_else(|| parts.headers.get("grpc-status"))
        .and_then(|value| value.to_str().ok())
        .unwrap_or("missing");
    if grpc_status != "0" {
        return Err(format!("grpc-status {grpc_status}, expected 0"));
    }
    grpc_health_serving(&collected.to_bytes())
}

/// Length-prefixed `HealthCheckRequest` for `service`.
fn grpc_health_request(service: &str) -> Vec<u8> {
    let mut message = Vec::new();
    if !service.is_empty() {
        // Field 1, length-delimited, with a varint length.
        message.push(0x0a);
        let mut len = service.len();
        while len >= 0x80 {
            message.push(len as u8 | 0x80);
            len >>= 7;
        }
        message.push(len as u8);
        message.extend_from_slice(service.as_bytes());
    }
    let mut frame = vec![0];
    frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
    frame.extend_from_slice(&message);
    frame
}

/// Checks that `body` is one uncompressed `HealthCheckResponse` with status
/// `SERVING`.
fn grpc_health_serving(body: &[u8]) -> Result<(), String> {
    // The message has a single field: `status` (field 1, varint), omitted
    // when it is `UNKNOWN` (0).
    match body {
        [0, 0, 0, 0, 2, 0x08, 1] => Ok(()),
        [0, 0, 0, 0, 0] | [0, 0, 0, 0, 2, 0x08, 0] => Err(String::from("status UNKNOWN")),
        [0, 0, 0, 0, 2, 0x08, 2] => Err(String::from("status NOT_SERVING")),
        [0, 0, 0, 0, 2, 0x08, 3] => Err(String::from("status SERVICE_UNKNOWN")),
        _ => Err(String::from("unreadable HealthCheckResponse")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_resolve_against_the_current_path() {
        for (current, location, target) in [
            ("/a/health", "ready", "/a/ready"),
            ("/a/health", "ready/", "/a/ready/"),
            ("/a/health?x=1", "ready?y=2#top", "/a/ready?y=2"),
            ("/health", "ready", "/ready"),
            ("/a/b/c", "../d", "/a/d"),
            ("/a/b/c", "./d", "/a/b/d"),
            ("/a/b/c", "..", "/a/"),
            ("/a", "../../d", "/d"),
            ("/a/b", "?z=1", "/a/b?z=1"),
            ("/a/b?x=1", "", "/a/b?x=1"),
            ("/a/b", "/c?d=http://e", "/c?d=http://e"),
            ("/a/b", "http://other.test/c?d", "/c?d"),
            ("/a/b", "https://other.test", "/"),
            ("/a/b", "//other.test/c", "/c"),
        ] {
            assert_eq!(
                redirect_target(current, location).as_deref(),
                Some(target),
                "{location:?} from {current:?}"
            );
        }
    }

    #[test]
    fn grpc_health_request_frames_the_service_name() {
        assert_eq!(grpc_health_request(""), [0, 0, 0, 0, 0]);
        assert_eq!(
            grpc_health_request("a.B"),
            [0, 0, 0, 0, 5, 0x0a, 3, b'a', b'.', b'B']
        );
        let long = "x".repeat(300);
        let frame = grpc_health_request(&long);
        assert_eq!(frame[..5], [0, 0, 0, 1, 47]);
        // 300 as a varint.
        assert_eq!(frame[5..8], [0x0a, 0xac, 0x02]);
        assert_eq!(frame.len(), 5 + 3 + 300);
    }

    #[test]
    fn grpc_health_response_must_be_serving() {
        assert_eq!(grpc_health_serving(&[0, 0, 0, 0, 2, 8, 1]), Ok(()));
        let failure = |body: &[u8]| grpc_health_serving(body).unwrap_err();
        assert_eq!(failure(&[0, 0, 0, 0, 2, 8, 2]), "status NOT_SERVING");
        assert_eq!(failure(&[0, 0, 0, 0, 2, 8, 3]), "status SERVICE_UNKNOWN");
        assert_eq!(failure(&[0, 0, 0, 0, 0]), "status UNKNOWN");
        assert_eq!(failure(&[]), "unreadable HealthCheckResponse");
        // Compressed messages are not requested, so not understood.
        assert_eq!(
            failure(&[1, 0, 0, 0, 2, 8, 1]),
            "unreadable HealthCheckResponse"
        );
    }
}
