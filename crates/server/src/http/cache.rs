//! Small in-memory response cache for `GET` requests, which follows the
//! rules of RFC 9111 for a cache shared by every client.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use hyper::HeaderMap;
use hyper::Response;
use hyper::StatusCode;
use hyper::Uri;
use hyper::Version;
use hyper::header::{self, HeaderName, HeaderValue};
use rxh_core::config;

use crate::http::body;
use crate::http::response::BoxResponse;

#[derive(Debug, Clone)]
struct Entry {
    status: StatusCode,
    version: Version,
    headers: HeaderMap,
    body: Bytes,
    /// The headers `Vary` names, with their values in the request.
    varied: Vec<(HeaderName, Vec<HeaderValue>)>,
    /// The response says itself that a shared cache may give it to anybody.
    shared: bool,
    stored_at: Instant,
    /// Age the response already had when it was stored.
    age: Duration,
    expires_at: Instant,
}

impl Entry {
    /// Whether the request with these headers would get the same response.
    fn matches(&self, request: &HeaderMap) -> bool {
        self.varied
            .iter()
            .all(|(name, values)| request.get_all(name).iter().eq(values))
    }

    fn current_age(&self, now: Instant) -> Duration {
        self.age + now.saturating_duration_since(self.stored_at)
    }
}

/// Cache key of a `GET` request to `pool`. The pool name and the client
/// controlled host carry their length, so no bytes inside them can make two
/// different requests share an entry (`h|/a` + `/b` against `h` + `/a|/b`).
pub(crate) fn key(pool: &str, host: &str, uri: &Uri) -> String {
    format!("{}:{pool}{}:{host}{uri}", pool.len(), host.len())
}

/// What the cache needs to know of a request.
#[derive(Debug)]
pub(crate) struct Lookup {
    pub(crate) key: String,
    /// Headers as sent to the backend, which are the ones its `Vary` names.
    pub(crate) headers: HeaderMap,
    /// The client is authenticated: its response is only stored, and it only
    /// gets a stored one, if the response allows sharing explicitly.
    pub(crate) authenticated: bool,
}

/// The `Cache-Control` directives the cache acts on.
#[derive(Debug, Default, PartialEq, Eq)]
struct Directives {
    no_store: bool,
    no_cache: bool,
    private: bool,
    public: bool,
    max_age: Option<u64>,
    s_maxage: Option<u64>,
}

impl Directives {
    /// Parses every `Cache-Control` field of `headers`. `private` and
    /// `no-cache` count whole also when they name fields. A lifetime that is
    /// not a number is none (RFC 9111, section 4.2.1), and of repeated ones
    /// the shortest counts.
    fn parse(headers: &HeaderMap) -> Self {
        let mut directives = Self::default();
        for value in headers.get_all(header::CACHE_CONTROL) {
            // Bytes outside ASCII can only be in values that are not used.
            let value = String::from_utf8_lossy(value.as_bytes());
            let mut quoted = false;
            let items = value.split(|c: char| {
                quoted ^= c == '"';
                c == ',' && !quoted
            });
            for item in items {
                let (name, argument) = item.split_once('=').unwrap_or((item, ""));
                let seconds = |previous: Option<u64>| {
                    let seconds = argument.trim().trim_matches('"').parse().unwrap_or(0);
                    Some(previous.map_or(seconds, |previous| previous.min(seconds)))
                };
                match name.trim().to_ascii_lowercase().as_str() {
                    "no-store" => directives.no_store = true,
                    "no-cache" => directives.no_cache = true,
                    "private" => directives.private = true,
                    "public" => directives.public = true,
                    "max-age" => directives.max_age = seconds(directives.max_age),
                    "s-maxage" => directives.s_maxage = seconds(directives.s_maxage),
                    _ => {}
                }
            }
        }
        directives
    }
}

/// Seconds in the `Age` of a response, 0 without a valid one.
fn age(headers: &HeaderMap) -> Duration {
    let age = headers
        .get(header::AGE)
        .and_then(|value| value.to_str().ok());
    Duration::from_secs(age.and_then(|age| age.trim().parse().ok()).unwrap_or(0))
}

/// Date in the header `name`.
fn date(headers: &HeaderMap, name: HeaderName) -> Option<SystemTime> {
    httpdate::parse_http_date(headers.get(name)?.to_str().ok()?).ok()
}

/// The headers `Vary` names in `response`, or `None` for `Vary: *` or a
/// value that is not a list of names.
fn varied(response: &HeaderMap) -> Option<Vec<HeaderName>> {
    let mut names = Vec::new();
    for value in response.get_all(header::VARY) {
        for name in value.to_str().ok()?.split(',').map(str::trim) {
            match name {
                "" => {}
                "*" => return None,
                name => names.push(name.parse().ok()?),
            }
        }
    }
    Some(names)
}

/// Cache of one route.
#[derive(Debug)]
pub(crate) struct Cache {
    ttl: Duration,
    max_entries: usize,
    max_body_bytes: usize,
    /// Stored responses by [`key`], one for each variant `Vary` tells apart.
    entries: Mutex<HashMap<String, Vec<Entry>>>,
}

impl Cache {
    /// Returns `None` when the cache is disabled.
    pub(crate) fn new(settings: &config::Cache) -> Option<Self> {
        settings.enabled.then(|| Self {
            ttl: Duration::from_secs(settings.ttl_seconds.max(1)),
            max_entries: settings.max_entries.max(1),
            max_body_bytes: settings.max_body_bytes,
            entries: Mutex::default(),
        })
    }

    /// Largest body worth buffering for the cache.
    pub(crate) fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    /// Fresh cached response for `request`, unless the client asks for a
    /// newer one.
    pub(crate) fn get(&self, request: &Lookup) -> Option<BoxResponse> {
        let wanted = Directives::parse(&request.headers);
        if wanted.no_cache || wanted.no_store {
            return None;
        }

        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let entry = entries.get(&request.key)?.iter().find(|entry| {
            now < entry.expires_at
                && (entry.shared || !request.authenticated)
                && entry.matches(&request.headers)
        })?;
        let age = entry.current_age(now).as_secs();
        if wanted.max_age.is_some_and(|limit| age >= limit) {
            return None;
        }

        let mut response = Response::new(body::full(entry.body.clone()));
        *response.status_mut() = entry.status;
        *response.version_mut() = entry.version;
        *response.headers_mut() = entry.headers.clone();
        response.headers_mut().insert(header::AGE, age.into());
        Some(response)
    }

    /// How long the response to `request` may be kept, or `None` if it may
    /// not be stored in a shared cache (RFC 9111, section 3).
    pub(crate) fn lifetime(
        &self,
        request: &Lookup,
        response: &http::response::Parts,
    ) -> Option<Duration> {
        let headers = &response.headers;
        let directives = Directives::parse(headers);
        let shared = directives.public || directives.s_maxage.is_some();
        if response.status != StatusCode::OK
            || directives.no_store
            || directives.no_cache
            || directives.private
            || headers.contains_key(header::SET_COOKIE)
            // Only the body is stored.
            || headers.contains_key(header::TRAILER)
            || (request.authenticated && !shared)
            || Directives::parse(&request.headers).no_store
            || varied(headers).is_none()
        {
            return None;
        }

        let explicit = directives.s_maxage.or(directives.max_age);
        let lifetime = if let Some(seconds) = explicit {
            Duration::from_secs(seconds)
        } else if headers.contains_key(header::EXPIRES) {
            // An invalid date, like the usual `0`, is in the past.
            let expires = date(headers, header::EXPIRES)?;
            let sent = date(headers, header::DATE).unwrap_or_else(SystemTime::now);
            expires.duration_since(sent).ok()?
        } else {
            return Some(self.ttl);
        };
        let left = lifetime.saturating_sub(age(headers));
        (!left.is_zero()).then_some(left)
    }

    /// Stores the response to `request` for `lifetime`.
    pub(crate) fn put(
        &self,
        request: Lookup,
        parts: &http::response::Parts,
        body: Bytes,
        lifetime: Duration,
    ) {
        let now = Instant::now();
        // A lifetime past what the clock can count is no useful one either.
        let (Some(names), Some(expires_at)) = (varied(&parts.headers), now.checked_add(lifetime))
        else {
            return;
        };
        let directives = Directives::parse(&parts.headers);
        let varied = names.into_iter().map(|name| {
            let values = request.headers.get_all(&name).iter().cloned().collect();
            (name, values)
        });
        let entry = Entry {
            status: parts.status,
            version: parts.version,
            headers: parts.headers.clone(),
            body,
            varied: varied.collect(),
            shared: directives.public || directives.s_maxage.is_some(),
            stored_at: now,
            age: age(&parts.headers),
            expires_at,
        };

        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        // The new response replaces the ones this request would have got.
        if let Some(variants) = entries.get_mut(&request.key) {
            variants.retain(|entry| !entry.matches(&request.headers));
        }
        let full = |entries: &HashMap<String, Vec<Entry>>| {
            entries.values().map(Vec::len).sum::<usize>() >= self.max_entries
        };
        if full(&entries) {
            entries.retain(|_, variants| {
                variants.retain(|entry| entry.expires_at > now);
                !variants.is_empty()
            });
        }
        // ponytail: O(n) count and eviction of the oldest entry, use an LRU
        // list if caches with many thousands of entries show up in profiles.
        if full(&entries) {
            let oldest = entries
                .iter()
                .flat_map(|(key, variants)| variants.iter().map(move |entry| (key, entry)))
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, entry)| (key.clone(), entry.expires_at));
            if let Some((key, expires_at)) = oldest
                && let Some(variants) = entries.get_mut(&key)
            {
                variants.retain(|entry| entry.expires_at != expires_at);
                if variants.is_empty() {
                    entries.remove(&key);
                }
            }
        }
        entries.entry(request.key).or_default().push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_keep_pool_host_and_uri_apart() {
        let uri = |text: &str| -> Uri { text.parse().unwrap() };
        assert_ne!(key("p", "h|/a", &uri("/b")), key("p", "h", &uri("/a|/b")));
        assert_ne!(key("|", "", &uri("/")), key("", "|", &uri("/")));
        assert_eq!(key("p", "h", &uri("/a")), key("p", "h", &uri("/a")));
    }

    fn headers(fields: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in fields {
            headers.append(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn directives_are_tokens() {
        let parse = |value| Directives::parse(&headers(&[("cache-control", value)]));
        assert_eq!(
            parse("not-private, x=\"no-store, private\", no-storex"),
            Directives::default()
        );
        assert!(parse(" NO-STORE ,foo").no_store);
        assert!(parse("private=\"a, b\", max-age=5").private);
        assert_eq!(parse("private=\"a, b\", max-age=5").max_age, Some(5));
        assert_eq!(parse("max-age=\"7\", max-age=9").max_age, Some(7));
        assert_eq!(parse("max-age=-1").max_age, Some(0));
        assert_eq!(parse("max-age").max_age, Some(0));
    }

    /// Stores a response to `/{path}` that varies on `x-user`.
    fn store(cache: &Cache, path: usize, user: &'static str) {
        let (parts, ()) = Response::builder()
            .header("vary", "x-user")
            .body(())
            .unwrap()
            .into_parts();
        let lifetime = Duration::from_secs(60);
        cache.put(lookup(path, user), &parts, Bytes::new(), lifetime);
    }

    fn lookup(path: usize, user: &'static str) -> Lookup {
        Lookup {
            key: path.to_string(),
            headers: headers(&[("x-user", user)]),
            authenticated: false,
        }
    }

    #[test]
    fn variants_count_toward_max_entries() {
        let settings = config::Cache {
            enabled: true,
            max_entries: 2,
            ..config::Cache::default()
        };
        let cache = Cache::new(&settings).unwrap();
        let stored = || {
            let entries = cache.entries.lock().unwrap();
            entries.values().map(Vec::len).sum::<usize>()
        };
        store(&cache, 0, "a");
        store(&cache, 0, "a");
        assert_eq!(stored(), 1, "the same variant is replaced");
        store(&cache, 0, "b");
        store(&cache, 0, "c");
        store(&cache, 1, "a");
        assert_eq!(stored(), 2);
        // The oldest ones left.
        assert!(cache.get(&lookup(0, "a")).is_none());
        assert!(cache.get(&lookup(0, "b")).is_none());
        assert!(cache.get(&lookup(0, "c")).is_some());
        assert!(cache.get(&lookup(1, "a")).is_some());
    }
}
