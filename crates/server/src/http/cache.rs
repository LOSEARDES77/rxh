//! Small in-memory response cache for `GET` requests, which follows the
//! rules of RFC 9111 for a cache shared by every client.
//!
//! Requests that miss the same entry at once are joined: the first one, the
//! [`Leader`], asks the backend, and the others wait for what it stores. They
//! only ever get a stored response, under the same rules as any hit, and go
//! to the backend themselves when there is none for them.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::HeaderMap;
use hyper::Response;
use hyper::StatusCode;
use hyper::Uri;
use hyper::Version;
use hyper::body::{Frame, SizeHint};
use hyper::header::{self, HeaderName, HeaderValue};
use rxh_core::config;
use tokio::sync::watch;

use crate::files;
use crate::http::body::{self, Body, BodyError};
use crate::http::response::BoxResponse;

/// Longest time a request waits for the response to another one.
const JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the requests for a response that could not be shared are not
/// joined, so that they do not wait one after the other for nothing.
const UNSHARED_TIME: Duration = Duration::from_secs(60);

/// Memory of a header next to its text, roughly.
const HEADER_OVERHEAD: usize = 64;

/// Headers that ask for less than the whole response, or for one only if it
/// changed: the answer would not do for others.
const PARTIAL: [HeaderName; 6] = [
    header::RANGE,
    header::IF_RANGE,
    header::IF_MATCH,
    header::IF_NONE_MATCH,
    header::IF_MODIFIED_SINCE,
    header::IF_UNMODIFIED_SINCE,
];

#[derive(Debug)]
struct Entry {
    id: u64,
    /// Memory it takes, roughly.
    size: usize,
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

    /// The stored response, or `304` if `request` says it has it already.
    fn response(&self, request: &HeaderMap, age: u64) -> BoxResponse {
        let etag = self.headers.get(header::ETAG);
        let is_known = files::not_modified(
            request,
            etag.and_then(|etag| etag.to_str().ok()),
            date(&self.headers, header::LAST_MODIFIED),
        );
        let mut response = Response::new(body::empty());
        *response.version_mut() = self.version;
        *response.headers_mut() = self.headers.clone();
        response.headers_mut().insert(header::AGE, age.into());
        if is_known {
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            response.headers_mut().remove(header::CONTENT_LENGTH);
        } else {
            *response.status_mut() = self.status;
            *response.body_mut() = body::full(self.body.clone());
        }
        response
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

impl Lookup {
    /// Whether the client refuses a stored response.
    pub(crate) fn is_refused(&self) -> bool {
        let wanted = Directives::parse(&self.headers);
        wanted.no_cache || wanted.no_store || wanted.max_age == Some(0)
    }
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

fn headers_size(headers: &HeaderMap) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.len() + HEADER_OVERHEAD)
        .sum()
}

/// What the request of a [`Leader`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// The backend has not answered.
    Asking,
    /// The body is on its way.
    Reading,
    /// The response is stored, or never will be.
    Done,
}

#[derive(Debug, Default)]
struct State {
    /// Stored responses by [`key`], one for each variant `Vary` tells apart.
    entries: HashMap<Arc<str>, Vec<Entry>>,
    /// Key of every entry by when it expires, the first to leave first.
    order: BTreeMap<(Instant, u64), Arc<str>>,
    /// Sum of the sizes of the entries.
    bytes: usize,
    next_id: u64,
    /// Requests others can wait for.
    leaders: HashMap<String, watch::Receiver<Progress>>,
    /// Hashes of the requests not joined, and until when.
    unshared: HashMap<u64, Instant>,
}

impl State {
    /// Fresh stored response for `request`, whose `Cache-Control` is `wanted`.
    fn get(&self, request: &Lookup, wanted: &Directives) -> Option<BoxResponse> {
        if wanted.no_cache || wanted.no_store {
            return None;
        }
        let now = Instant::now();
        let entry = self.entries.get(&*request.key)?.iter().find(|entry| {
            now < entry.expires_at
                && (entry.shared || !request.authenticated)
                && entry.matches(&request.headers)
        })?;
        let age = entry.current_age(now).as_secs();
        let is_too_old = wanted.max_age.is_some_and(|limit| age >= limit);
        (!is_too_old).then(|| entry.response(&request.headers, age))
    }

    /// Name for the requests that wait for each other. When the page is known
    /// to vary, only those that would get the same variant.
    fn join_key(&self, request: &Lookup) -> String {
        let mut key = request.key.clone();
        let variants = self.entries.get(&*request.key);
        for (name, _) in variants
            .and_then(|v| v.first())
            .iter()
            .flat_map(|e| &e.varied)
        {
            for value in request.headers.get_all(name) {
                let value = String::from_utf8_lossy(value.as_bytes());
                key.push_str(&format!("\n{name}:{value}"));
            }
        }
        key
    }

    /// Removes the entry that expires first.
    fn evict(&mut self) {
        let Some(((_, id), key)) = self.order.pop_first() else {
            return;
        };
        let Some(variants) = self.entries.get_mut(&key) else {
            return;
        };
        if let Some(position) = variants.iter().position(|entry| entry.id == id) {
            self.bytes -= variants.swap_remove(position).size;
        }
        if variants.is_empty() {
            self.entries.remove(&key);
        }
    }
}

/// What the cache has for a request.
pub(crate) enum Found {
    Hit(BoxResponse),
    /// The request goes to the backend, for others too with a leader.
    Miss(Option<Leader>),
}

/// The request others with the same key wait for, until it is dropped.
#[derive(Debug)]
pub(crate) struct Leader {
    cache: Arc<Cache>,
    key: String,
    progress: watch::Sender<Progress>,
}

impl Leader {
    /// The backend gave no response to share. When this `is_lasting`, the
    /// next requests are not joined.
    pub(crate) fn give_up(self, is_lasting: bool) {
        if is_lasting {
            self.cache.mark_unshared(&mut self.cache.lock(), &self.key);
        }
        self.progress.send_replace(Progress::Done);
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        // Before the sender goes, which wakes those who wait: one of them
        // takes the place.
        self.cache.lock().leaders.remove(&self.key);
    }
}

/// Cache of one route.
#[derive(Debug)]
pub(crate) struct Cache {
    ttl: Duration,
    max_entries: usize,
    max_body_bytes: usize,
    max_total_bytes: usize,
    hasher: RandomState,
    state: Mutex<State>,
}

impl Cache {
    /// Returns `None` when the cache is disabled.
    pub(crate) fn new(settings: &config::Cache) -> Option<Arc<Self>> {
        settings.enabled.then(|| {
            Arc::new(Self {
                ttl: Duration::from_secs(settings.ttl_seconds.max(1)),
                max_entries: settings.max_entries.max(1),
                max_body_bytes: settings.max_body_bytes,
                max_total_bytes: settings.max_total_bytes,
                hasher: RandomState::new(),
                state: Mutex::default(),
            })
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mark_unshared(&self, state: &mut State, key: &str) {
        let now = Instant::now();
        if state.unshared.len() >= self.max_entries {
            state.unshared.retain(|_, until| *until > now);
        }
        // Forgetting them all only costs a wait for each.
        if state.unshared.len() >= self.max_entries {
            state.unshared.clear();
        }
        let hash = self.hasher.hash_one(key);
        state.unshared.insert(hash, now + UNSHARED_TIME);
    }

    /// Fresh stored response for `request`, unless the client asks for a
    /// newer one. When another request is already getting it, waits for that
    /// one for [`JOIN_TIMEOUT`] at most.
    pub(crate) async fn find(self: &Arc<Self>, request: &Lookup) -> Found {
        let wanted = Directives::parse(&request.headers);
        // The others need an answer of their own.
        let joins = !request.authenticated
            && !wanted.no_cache
            && !wanted.no_store
            && wanted.max_age.is_none();
        let leads = joins
            && !PARTIAL
                .iter()
                .any(|name| request.headers.contains_key(name));
        let deadline = tokio::time::Instant::now() + JOIN_TIMEOUT;
        // A leader that left without an answer is replaced once. After that
        // the requests would only fail one after the other.
        for _ in 0..2 {
            let (key, mut progress) = {
                let mut state = self.lock();
                if let Some(response) = state.get(request, &wanted) {
                    return Found::Hit(response);
                }
                if !joins {
                    return Found::Miss(None);
                }
                let key = state.join_key(request);
                if let Some(progress) = state.leaders.get(&key) {
                    (key, progress.clone())
                } else {
                    let unshared = state.unshared.get(&self.hasher.hash_one(&*key));
                    if !leads || unshared.is_some_and(|until| *until > Instant::now()) {
                        return Found::Miss(None);
                    }
                    let (sender, receiver) = watch::channel(Progress::Asking);
                    state.leaders.insert(key.clone(), receiver);
                    return Found::Miss(Some(Leader {
                        cache: Arc::clone(self),
                        key,
                        progress: sender,
                    }));
                }
            };
            let done = progress.wait_for(|progress| *progress == Progress::Done);
            let waited = tokio::time::timeout_at(deadline, done).await;
            match waited.map(|done| done.is_ok()) {
                Ok(true) => break,
                Ok(false) => {}
                Err(_) => {
                    // A stream, or a slow client: not worth the wait again.
                    if *progress.borrow() == Progress::Reading {
                        self.mark_unshared(&mut self.lock(), &key);
                    }
                    break;
                }
            }
        }
        match self.lock().get(request, &wanted) {
            Some(response) => Found::Hit(response),
            None => Found::Miss(None),
        }
    }

    /// Sends the `response` to `request` on while keeping a copy, which is
    /// stored once it is complete. `is_delimited` tells that its body cannot
    /// be cut without notice. Returns whether it is meant to be stored.
    pub(crate) fn record(
        self: &Arc<Self>,
        request: Lookup,
        response: BoxResponse,
        is_delimited: bool,
        leader: Option<Leader>,
    ) -> (BoxResponse, bool) {
        let (parts, body) = response.into_parts();
        let length: Option<usize> = parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse().ok());
        let limit = self.max_body_bytes.min(self.max_total_bytes);
        let fits = length.is_none_or(|length| length <= limit);
        let Some(lifetime) = self
            .lifetime(&request, &parts)
            .filter(|_| fits && is_delimited)
        else {
            if let Some(leader) = leader {
                leader.give_up(/* is_lasting= */ !parts.status.is_server_error());
            }
            return (Response::from_parts(parts, body), false);
        };

        if let Some(leader) = &leader {
            leader.progress.send_replace(Progress::Reading);
        }
        let mut head = Response::new(());
        *head.status_mut() = parts.status;
        *head.version_mut() = parts.version;
        *head.headers_mut() = parts.headers.clone();
        let mut recorded = Recorded {
            inner: body,
            data: Vec::new(),
            length,
            limit,
            recording: Some(Recording {
                cache: Arc::clone(self),
                request,
                head: head.into_parts().0,
                lifetime,
                leader,
            }),
        };
        recorded.store_if_complete();
        (Response::from_parts(parts, recorded.boxed()), true)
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
            // Without an end there is nothing to store.
            || (is_event_stream(headers) && !headers.contains_key(header::CONTENT_LENGTH))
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
    fn put(&self, request: Lookup, parts: http::response::Parts, body: Bytes, lifetime: Duration) {
        let now = Instant::now();
        // A lifetime past what the clock can count is no useful one either.
        let (Some(names), Some(expires_at)) = (varied(&parts.headers), now.checked_add(lifetime))
        else {
            return;
        };
        let directives = Directives::parse(&parts.headers);
        let varied: Vec<(HeaderName, Vec<HeaderValue>)> = names
            .into_iter()
            .map(|name| {
                let values = request.headers.get_all(&name).iter().cloned().collect();
                (name, values)
            })
            .collect();
        let varied_size: usize = varied
            .iter()
            .flat_map(|(_, values)| values)
            .map(|value| value.len() + HEADER_OVERHEAD)
            .sum();
        let size = size_of::<Entry>()
            + request.key.len()
            + headers_size(&parts.headers)
            + varied_size
            + body.len();

        let mut state = self.lock();
        let state = &mut *state;
        let join_key = state.join_key(&request);
        state.unshared.remove(&self.hasher.hash_one(&*join_key));
        // The new response replaces the ones this request would have got.
        if let Some(variants) = state.entries.get_mut(&*request.key) {
            variants.retain(|entry| {
                let is_kept = !entry.matches(&request.headers);
                if !is_kept {
                    state.order.remove(&(entry.expires_at, entry.id));
                    state.bytes -= entry.size;
                }
                is_kept
            });
        }
        if size > self.max_total_bytes {
            if state.entries.get(&*request.key).is_some_and(Vec::is_empty) {
                state.entries.remove(&*request.key);
            }
            return;
        }
        while state.order.len() >= self.max_entries || state.bytes + size > self.max_total_bytes {
            state.evict();
        }
        let id = state.next_id;
        state.next_id += 1;
        state.bytes += size;
        let key: Arc<str> = request.key.into();
        state.order.insert((expires_at, id), Arc::clone(&key));
        state.entries.entry(key).or_default().push(Entry {
            id,
            size,
            status: parts.status,
            version: parts.version,
            shared: directives.public || directives.s_maxage.is_some(),
            stored_at: now,
            age: age(&parts.headers),
            headers: parts.headers,
            body,
            varied,
            expires_at,
        });
    }
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"))
}

/// Everything about a [`Recorded`] body but the body.
struct Recording {
    cache: Arc<Cache>,
    request: Lookup,
    head: http::response::Parts,
    lifetime: Duration,
    leader: Option<Leader>,
}

/// Body of a response that is stored once its end was reached. One that
/// breaks off, or whose client leaves, is not.
struct Recorded {
    inner: Body,
    data: Vec<u8>,
    /// What `Content-Length` says.
    length: Option<usize>,
    limit: usize,
    recording: Option<Recording>,
}

impl Recorded {
    fn store_if_complete(&mut self) {
        // With a length nobody asks for more once it was reached.
        let is_complete = self.length.map_or_else(
            || hyper::body::Body::is_end_stream(&self.inner),
            |length| self.data.len() == length,
        );
        if is_complete {
            self.store();
        }
    }

    fn store(&mut self) {
        let Some(recording) = self.recording.take() else {
            return;
        };
        let body = std::mem::take(&mut self.data).into();
        recording
            .cache
            .put(recording.request, recording.head, body, recording.lifetime);
        if let Some(leader) = recording.leader {
            leader.give_up(/* is_lasting= */ false);
        }
    }

    /// The response is one that cannot be stored after all.
    fn abandon(&mut self) {
        self.data = Vec::new();
        if let Some(leader) = self.recording.take().and_then(|recording| recording.leader) {
            leader.give_up(/* is_lasting= */ true);
        }
    }
}

impl hyper::body::Body for Recorded {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        let frame = ready!(Pin::new(&mut self.inner).poll_frame(context));
        if self.recording.is_some() {
            match &frame {
                Some(Ok(frame)) => match frame.data_ref() {
                    Some(data) if self.data.len() + data.len() <= self.limit => {
                        self.data.extend_from_slice(data);
                        self.store_if_complete();
                    }
                    // Over the limit, or trailers, which are not stored.
                    _ => self.abandon(),
                },
                Some(Err(_)) => self.recording = None,
                None if self.length.is_none() => self.store(),
                None => self.recording = None,
            }
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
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
        store_body(cache, path, user, Bytes::new());
    }

    fn store_body(cache: &Cache, path: usize, user: &'static str, body: Bytes) {
        let (parts, ()) = Response::builder()
            .header("vary", "x-user")
            .body(())
            .unwrap()
            .into_parts();
        let lifetime = Duration::from_secs(60);
        cache.put(lookup(path, user), parts, body, lifetime);
    }

    fn has(cache: &Cache, path: usize, user: &'static str) -> bool {
        let found = cache
            .lock()
            .get(&lookup(path, user), &Directives::default());
        found.is_some()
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
            let state = cache.lock();
            let count = state.entries.values().map(Vec::len).sum::<usize>();
            assert_eq!(state.order.len(), count);
            count
        };
        store(&cache, 0, "a");
        store(&cache, 0, "a");
        assert_eq!(stored(), 1, "the same variant is replaced");
        store(&cache, 0, "b");
        store(&cache, 0, "c");
        store(&cache, 1, "a");
        assert_eq!(stored(), 2);
        // The oldest ones left.
        assert!(!has(&cache, 0, "a"));
        assert!(!has(&cache, 0, "b"));
        assert!(has(&cache, 0, "c"));
        assert!(has(&cache, 1, "a"));
    }

    #[test]
    fn stored_bytes_stay_under_the_limit() {
        let settings = config::Cache {
            enabled: true,
            max_total_bytes: 10_000,
            ..config::Cache::default()
        };
        let cache = Cache::new(&settings).unwrap();
        let body = |length: usize| Bytes::from(vec![0; length]);
        for path in 0..20 {
            store_body(&cache, path, "a", body(1_000));
            assert!(cache.lock().bytes <= 10_000);
        }
        assert!(has(&cache, 19, "a") && !has(&cache, 0, "a"));
        // A large one takes the place of several.
        store_body(&cache, 20, "a", body(9_000));
        assert!(has(&cache, 20, "a") && !has(&cache, 19, "a"));
        // One that does not fit leaves the others, but not its old version.
        store_body(&cache, 21, "a", body(100));
        store_body(&cache, 22, "a", body(10_001));
        assert!(has(&cache, 21, "a") && !has(&cache, 22, "a"));
        store_body(&cache, 21, "a", body(10_001));
        assert!(!has(&cache, 21, "a"));
        let state = cache.lock();
        let sizes = state.entries.values().flatten().map(|entry| entry.size);
        assert_eq!(state.bytes, sizes.sum::<usize>());
        assert_eq!(state.entries.len(), state.order.len());
    }

    #[tokio::test]
    async fn requests_for_what_cannot_be_shared_are_not_joined() {
        let settings = config::Cache {
            enabled: true,
            ..config::Cache::default()
        };
        let cache = Cache::new(&settings).unwrap();
        let request = lookup(0, "a");
        let Found::Miss(Some(leader)) = cache.find(&request).await else {
            panic!("the first request leads");
        };
        leader.give_up(/* is_lasting= */ true);
        assert!(cache.lock().leaders.is_empty());
        let found = cache.find(&request).await;
        assert!(matches!(found, Found::Miss(None)));
        // Until one is stored: once it is gone they are joined again.
        store(&cache, 0, "a");
        cache.lock().evict();
        let found = cache.find(&request).await;
        assert!(matches!(found, Found::Miss(Some(_))));
    }
}
