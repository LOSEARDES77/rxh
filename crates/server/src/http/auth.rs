//! `basic_auth` and `forward_auth`: who may send requests to a route.

use std::collections::HashSet;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{HeaderMap, Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use rxh_core::config::{self, UpstreamGroup, UpstreamTls};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::admin_guard::AdminGuard;
use crate::http::body::{self, Guarded};
use crate::http::headers;
use crate::http::response::{self, BoxResponse};
use crate::session::{self, Attempts};
use crate::stream::Dialer;

/// Bytes of a password that bcrypt looks at.
const BCRYPT_MAX: usize = 72;

/// Passwords compared at a time, for all the sites of the process: half of
/// the processors, so that guessing passwords leaves the rest to the other
/// requests. The admin API has its own.
static HASHING: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let processors = thread::available_parallelism().map_or(1, usize::from);
    Arc::new(Semaphore::new((processors / 2).max(1)))
});

/// Time a request waits for its turn in [`HASHING`].
#[cfg(not(test))]
const HASH_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const HASH_WAIT: Duration = Duration::from_millis(300);

/// Runtime state of one `basic_auth` table.
#[derive(Debug)]
pub(crate) struct BasicAuth {
    users: Arc<config::BasicAuth>,

    /// `WWW-Authenticate` of the `401` answers.
    challenge: HeaderValue,

    /// SHA-256 of the credentials that passed: bcrypt takes tens of
    /// milliseconds, and browsers send the credentials with every request.
    /// One entry per user at most, since only correct passwords get in.
    verified: Mutex<HashSet<[u8; 32]>>,

    /// Wrong passwords of each client.
    failures: Mutex<Attempts>,
}

impl BasicAuth {
    pub(crate) fn new(settings: &config::BasicAuth) -> Self {
        let challenge = format!("Basic realm=\"{}\", charset=\"UTF-8\"", settings.realm);
        Self {
            users: Arc::new(settings.clone()),
            challenge: HeaderValue::from_str(&challenge)
                .expect("the configuration parser checked the realm"),
            verified: Mutex::default(),
            failures: Mutex::default(),
        }
    }

    /// `None` if `headers`, sent by `client`, carry the name and password of
    /// a user, else the answer. A client that sent too many wrong passwords
    /// gets `429` for any that is not known to be right, without a look at
    /// it.
    pub(crate) async fn check(&self, headers: &HeaderMap, client: IpAddr) -> Option<BoxResponse> {
        let credentials = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
            .and_then(|(_, credentials)| config::BasicAuth::decode_credentials(credentials));
        let Some((user, password)) = credentials else {
            return Some(self.challenge());
        };

        // Only what bcrypt compares, or a user could fill the set with
        // suffixes of a long password.
        let significant = &password[..password.len().min(BCRYPT_MAX)];
        let digest: [u8; 32] = Sha256::new()
            .chain_update(&user)
            .chain_update(b":")
            .chain_update(significant)
            .finalize()
            .into();
        if self.verified().contains(&digest) {
            return None;
        }

        let client = session::client(client);
        let is_limited = || self.failures().are_too_many(client, Instant::now());
        if is_limited() {
            return Some(response::too_many_requests(session::LOCKOUT));
        }
        let permit = Arc::clone(&HASHING).acquire_owned();
        let Ok(Ok(permit)) = tokio::time::timeout(HASH_WAIT, permit).await else {
            return Some(response::too_many_requests(Duration::from_secs(1)));
        };
        // What requests sent at the same time found out in the meantime.
        if self.verified().contains(&digest) {
            return None;
        }
        if is_limited() {
            return Some(response::too_many_requests(session::LOCKOUT));
        }

        let users = Arc::clone(&self.users);
        // The permit lasts as long as the work, also when the client leaves.
        let work = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            users.verify(&user, &password)
        });
        if work.await.unwrap_or(false) {
            self.verified().insert(digest);
            None
        } else {
            self.failures().count(client, Instant::now());
            Some(self.challenge())
        }
    }

    fn failures(&self) -> MutexGuard<'_, Attempts> {
        self.failures
            .lock()
            .expect("nothing panics while holding the failures")
    }

    fn verified(&self) -> MutexGuard<'_, HashSet<[u8; 32]>> {
        self.verified
            .lock()
            .expect("nothing panics while holding the verified credentials")
    }

    /// `401 Unauthorized` asking for credentials.
    fn challenge(&self) -> BoxResponse {
        let mut response = response::plain(StatusCode::UNAUTHORIZED, "HTTP 401 UNAUTHORIZED\n");
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, self.challenge.clone());
        response
    }
}

/// Runtime state of one `forward_auth`.
#[derive(Debug)]
pub(crate) struct ForwardAuth {
    dialer: Dialer,

    /// `scheme://host[:port]` of the service, as the dialer takes it.
    address: String,

    /// `Host` of the requests to the service.
    host: HeaderValue,

    /// Path and query of the verification endpoint.
    target: Uri,

    copy_headers: Vec<HeaderName>,
    timeout: Duration,
}

impl ForwardAuth {
    /// Fails when the TLS settings for an `https://` service cannot be built.
    pub(crate) fn new(settings: &config::ForwardAuth, guard: AdminGuard) -> io::Result<Self> {
        let url: Uri = settings
            .url
            .parse()
            .expect("the configuration parser checked the url");
        let scheme = url.scheme_str().unwrap_or("http");
        let authority = url.authority().map_or("", |authority| authority.as_str());
        let group = UpstreamGroup {
            dial_timeout: settings.timeout,
            tls: (scheme == "https").then(UpstreamTls::default),
            ..UpstreamGroup::default()
        };
        let target = url.path_and_query().map_or("/", |path| path.as_str());
        Ok(Self {
            dialer: Dialer::new(&group, guard)?,
            address: format!("{scheme}://{authority}"),
            host: HeaderValue::from_str(authority).expect("a URI authority is visible ASCII"),
            target: target.parse().expect("part of a valid URI"),
            copy_headers: settings
                .copy_headers
                .iter()
                .map(|name| {
                    HeaderName::from_bytes(name.as_bytes())
                        .expect("the configuration parser checked the header names")
                })
                .collect(),
            timeout: settings.timeout,
        })
    }

    /// Sends `headers` (see [`headers::prepare_auth_request`]) to the service
    /// in a bodyless `GET`. On a `2xx` answer the request may go on: `None`,
    /// after replacing the `copy_headers` of `request_headers` with those of
    /// the answer. Any other answer is returned for the client, as is `502`
    /// or `504` when the service fails: no answer, no access.
    pub(crate) async fn check(
        &self,
        mut headers: HeaderMap,
        request_headers: &mut HeaderMap,
    ) -> Option<BoxResponse> {
        headers.insert(header::HOST, self.host.clone());
        let mut request = Request::new(body::empty());
        *request.uri_mut() = self.target.clone();
        *request.headers_mut() = headers;

        // shortcut: one connection per check, pool them when the latency of
        // the service shows up in profiles.
        let exchange = async {
            let stream = self.dialer.dial(&self.address).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
                .await
                .map_err(io::Error::other)?;
            tokio::task::spawn(connection);
            let response = sender
                .send_request(request)
                .await
                .map_err(io::Error::other)?;
            Ok::<_, io::Error>((response, sender))
        };
        let (response, sender) = match tokio::time::timeout(self.timeout, exchange).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => return Some(response::bad_gateway()),
            Err(_) => return Some(response::gateway_timeout()),
        };

        if response.status().is_success() {
            for name in &self.copy_headers {
                // Removed even when the service does not send it: a client
                // must not be able to set it.
                request_headers.remove(name);
                for value in response.headers().get_all(name) {
                    request_headers.append(name.clone(), value.clone());
                }
            }
            return None;
        }

        // The connection lives as long as the body is being read.
        let mut response =
            response.map(|incoming| Guarded::new(body::incoming(incoming), sender).boxed());
        headers::remove_hop_by_hop(response.headers_mut());
        Some(response)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[tokio::test]
    async fn passwords_wait_for_their_turn_and_known_ones_do_not() {
        let hash = bcrypt::hash("secret", 4).unwrap();
        let auth = BasicAuth::new(&config::BasicAuth {
            realm: String::from("a"),
            users: BTreeMap::from([(String::from("alice"), hash)]),
        });
        let client = IpAddr::from([192, 0, 2, 1]);
        let check = async |credentials: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, HeaderValue::from_static(credentials));
            let answer = auth.check(&headers, client).await;
            answer.map_or(StatusCode::OK, |answer| answer.status())
        };
        // base64 of "alice:secret" and of "alice:wrong".
        let (right, wrong) = ("Basic YWxpY2U6c2VjcmV0", "Basic YWxpY2U6d3Jvbmc=");
        assert_eq!(check(right).await, StatusCode::OK);

        let all = u32::try_from(HASHING.available_permits()).unwrap();
        let busy = HASHING.acquire_many(all).await.unwrap();
        assert_eq!(check(wrong).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(check(right).await, StatusCode::OK);
        drop(busy);
        assert_eq!(check(wrong).await, StatusCode::UNAUTHORIZED);
    }
}
