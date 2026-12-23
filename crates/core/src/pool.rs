//! Runtime state of a load balancing group: members, health and selection.
//!
//! A [`Pool`] is built from an [`UpstreamGroup`] and can change at runtime:
//! backends can be added or removed through the admin API without touching
//! the ones that keep running, so their counters and health survive.

use std::collections::VecDeque;
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use http::header;
use http::{HeaderMap, Uri};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::sync::Notify;

use crate::config::{
    Backend, CircuitBreaker, Fallback, HashType, PassiveHealth, Policy, UpstreamGroup,
};
use crate::duration;
use crate::random;

/// Default cookie name of the `cookie` policy, same as Caddy.
pub const DEFAULT_COOKIE_NAME: &str = "lb";

/// Error returned when changing pool membership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolError {
    /// A backend with this address is already a member.
    AlreadyExists(String),

    /// The address is not a valid `host:port`.
    InvalidAddress(String),
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PoolError::AlreadyExists(address) => write!(f, "{address} is already in the pool"),
            PoolError::InvalidAddress(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PoolError {}

/// Request data used by the selection policies. Layer 4 proxies only fill
/// in the IP addresses.
#[derive(Debug, Clone, Copy)]
pub struct SelectContext<'a> {
    /// IP of the directly connected peer.
    pub peer_ip: IpAddr,

    /// IP of the real client, taken from trusted `X-Forwarded-For` values.
    pub client_ip: IpAddr,

    /// Request URI, for HTTP.
    pub uri: Option<&'a Uri>,

    /// Request headers, for HTTP.
    pub headers: Option<&'a HeaderMap>,

    /// True when the client connection uses TLS.
    pub secure: bool,
}

impl SelectContext<'_> {
    /// Context for a layer 4 connection.
    #[must_use]
    pub fn l4(peer_ip: IpAddr) -> Self {
        Self {
            peer_ip,
            client_ip: peer_ip,
            uri: None,
            headers: None,
            secure: false,
        }
    }
}

/// Result of a selection.
#[derive(Debug, Clone)]
pub struct Selection {
    /// Chosen backend.
    pub upstream: Arc<Upstream>,

    /// `Set-Cookie` value to send back, for the `cookie` policy.
    pub set_cookie: Option<String>,
}

impl Selection {
    fn plain(upstream: Arc<Upstream>) -> Self {
        Selection {
            upstream,
            set_cookie: None,
        }
    }
}

/// Characters kept of the error of a connection.
const MAX_ERROR_LENGTH: usize = 300;

/// Snapshot of a backend, as reported by the admin API.
#[derive(Debug, Clone, Serialize)]
pub struct UpstreamStatus {
    /// Backend address.
    pub address: String,

    /// Configured weight.
    pub weight: u32,

    /// False when an active or passive check marked the backend down.
    pub healthy: bool,

    /// Healthy and below `unhealthy_request_count`.
    pub available: bool,

    /// Requests or connections in flight (Caddy `num_requests`).
    pub num_requests: usize,

    /// Requests or connections served since start.
    pub total_requests: u64,

    /// Failures remembered by passive health checks (Caddy `fails`).
    pub fails: u32,

    /// State of the circuit breaker, for pools that have one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circuit: Option<CircuitState>,

    /// State set by an operator: ready, draining or in maintenance.
    pub state: BackendState,

    /// Only takes requests while no other backend can.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub backup: bool,

    /// Why the last connection to it failed, until one is made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// State of a backend set by an operator, like HAProxy's `set server state`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackendState {
    /// Takes new requests.
    #[default]
    Ready,

    /// Takes no new requests, except those of its `cookie` sticky sessions.
    /// Requests and connections in flight finish.
    Drain,

    /// Takes no new requests at all. Requests and connections in flight
    /// finish.
    Maintenance,
}

impl BackendState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Drain,
            2 => Self::Maintenance,
            _ => Self::Ready,
        }
    }
}

impl fmt::Display for BackendState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ready => "ready",
            Self::Drain => "drain",
            Self::Maintenance => "maintenance",
        })
    }
}

/// State of the circuit breaker of a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CircuitState {
    /// Requests flow and are counted.
    Closed,

    /// The backend is out of rotation.
    Open,

    /// The backend gets one trial request that decides the next state.
    HalfOpen,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Closed,
    Open { until: Instant },
    HalfOpen,
}

/// Counters of the current window of a [`Breaker`].
#[derive(Debug)]
struct BreakerWindow {
    phase: Phase,
    started: Instant,
    requests: u32,
    errors: u32,
    slow: u32,
}

/// Circuit breaker of one backend.
#[derive(Debug)]
struct Breaker {
    settings: CircuitBreaker,
    /// False while closed, so the request path takes no lock.
    tripped: AtomicBool,
    window: Mutex<BreakerWindow>,
}

impl Breaker {
    fn new(settings: CircuitBreaker) -> Self {
        Self {
            settings,
            tripped: AtomicBool::new(false),
            window: Mutex::new(BreakerWindow {
                phase: Phase::Closed,
                started: Instant::now(),
                requests: 0,
                errors: 0,
                slow: 0,
            }),
        }
    }

    /// Current state; an open breaker whose time is up becomes half open.
    fn state(&self) -> CircuitState {
        if !self.tripped.load(Ordering::Relaxed) {
            return CircuitState::Closed;
        }
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        Self::phase(&mut window, Instant::now())
    }

    fn phase(window: &mut BreakerWindow, now: Instant) -> CircuitState {
        if let Phase::Open { until } = window.phase
            && now >= until
        {
            window.phase = Phase::HalfOpen;
        }
        match window.phase {
            Phase::Closed => CircuitState::Closed,
            Phase::Open { .. } => CircuitState::Open,
            Phase::HalfOpen => CircuitState::HalfOpen,
        }
    }

    /// Counts a finished request. Returns true when a trial request closed
    /// the breaker.
    fn record(&self, error: bool, slow: bool) -> bool {
        let settings = &self.settings;
        let now = Instant::now();
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);

        let open = match Self::phase(&mut window, now) {
            // Late result of a request sent before the breaker opened.
            CircuitState::Open => return false,
            CircuitState::HalfOpen => error || slow,
            CircuitState::Closed => {
                // shortcut: fixed windows, a burst split over two windows goes
                // unseen; use sliding buckets if that matters.
                if now.duration_since(window.started) >= settings.window {
                    (window.requests, window.errors, window.slow) = (0, 0, 0);
                    window.started = now;
                }
                window.requests += 1;
                window.errors += u32::from(error);
                window.slow += u32::from(slow);

                let reaches =
                    |count: u32, ratio: f64| f64::from(count) >= ratio * f64::from(window.requests);
                let trips = window.requests >= settings.min_requests
                    && (settings
                        .error_ratio
                        .is_some_and(|ratio| reaches(window.errors, ratio))
                        || (settings.latency.is_some()
                            && reaches(window.slow, settings.latency_ratio)));
                if !trips {
                    return false;
                }
                trips
            }
        };

        (window.requests, window.errors, window.slow) = (0, 0, 0);
        window.started = now;
        window.phase = if open {
            Phase::Open {
                until: now + settings.open_duration.min(duration::MAX),
            }
        } else {
            Phase::Closed
        };
        self.tripped.store(open, Ordering::Relaxed);
        !open
    }
}

/// Slow start of one backend: its share of the traffic grows linearly from
/// nothing to full over `duration`.
#[derive(Debug)]
struct Ramp {
    duration: Duration,
    /// False once the ramp is over, so the request path takes no lock.
    ramping: AtomicBool,
    started: Mutex<Instant>,
}

impl Ramp {
    fn new(duration: Duration) -> Self {
        Self {
            duration,
            ramping: AtomicBool::new(false),
            started: Mutex::new(Instant::now()),
        }
    }

    fn start(&self) {
        let mut started = self.started.lock().unwrap_or_else(PoisonError::into_inner);
        *started = Instant::now();
        self.ramping.store(true, Ordering::Relaxed);
    }

    /// Draws whether one request may go to the backend: always once the ramp
    /// is over, before that with a chance equal to the elapsed share of it.
    fn admits(&self) -> bool {
        if !self.ramping.load(Ordering::Relaxed) {
            return true;
        }
        let started = self.started.lock().unwrap_or_else(PoisonError::into_inner);
        let elapsed = started.elapsed();
        if elapsed >= self.duration {
            self.ramping.store(false, Ordering::Relaxed);
            return true;
        }
        let millis =
            |duration: Duration| usize::try_from(duration.as_millis()).unwrap_or(usize::MAX);
        random::below(millis(self.duration).max(1)) < millis(elapsed)
    }
}

/// Snapshot of a pool, as reported by the admin API.
#[derive(Debug, Clone, Serialize)]
pub struct PoolStatus {
    /// Pool name.
    pub name: String,

    /// Selection policy.
    pub policy: Policy,

    /// Requests waiting for a backend below `max_connections`.
    pub queued: usize,

    /// Whether active health checks run. Without them `healthy` only says
    /// that nothing marked a member down, not that it answers.
    pub checked: bool,

    /// Members.
    pub upstreams: Vec<UpstreamStatus>,
}

/// One backend and its live counters.
#[derive(Debug)]
pub struct Upstream {
    address: String,
    weight: u32,
    backup: bool,
    address_hash: u64,
    dynamic: bool,
    cookie: Option<String>,
    active: AtomicUsize,
    total: AtomicU64,
    failure_total: AtomicU64,
    /// Requests and connections tried again after an attempt here.
    retries_total: AtomicU64,
    /// HTTP responses received, with their summed latency and how many were 5xx.
    responses: AtomicU64,
    response_micros: AtomicU64,
    server_errors: AtomicU64,
    checked_healthy: AtomicBool,
    check_passes: AtomicU32,
    check_fails: AtomicU32,
    passive: Option<PassiveHealth>,
    fail_count: AtomicU32,
    failures: Mutex<VecDeque<Instant>>,
    /// Passive failures seen by this process since start, without those of
    /// cluster peers.
    passive_total: AtomicU64,
    breaker: Option<Breaker>,
    ramp: Option<Ramp>,
    /// Requests in flight allowed at once, `0` for no limit.
    max_connections: usize,
    /// Wake the queues of its pool when this backend can take a request:
    /// after a reload also that of the pool in the new configuration.
    released: RwLock<Vec<Weak<Notify>>>,
    /// [`BackendState`] as its discriminant.
    state: AtomicU8,
    /// Why the last connection failed, `None` once one is made.
    last_error: Mutex<Option<String>>,
    /// Whether `last_error` has one, so that connections do not take the
    /// lock to clear nothing.
    has_error: AtomicBool,
}

impl Upstream {
    fn new(
        backend: Backend,
        passive: Option<PassiveHealth>,
        breaker: Option<CircuitBreaker>,
        slow_start: Option<Duration>,
        cookie_secret: Option<&str>,
        max_connections: usize,
        released: Arc<Notify>,
    ) -> Self {
        let cookie = cookie_secret.map(|secret| cookie_value(secret, &backend.address));
        Self {
            address_hash: hash_bytes(backend.address.as_bytes()),
            address: backend.address,
            weight: backend.weight,
            backup: backend.backup,
            dynamic: false,
            cookie,
            active: AtomicUsize::new(0),
            total: AtomicU64::new(0),
            failure_total: AtomicU64::new(0),
            retries_total: AtomicU64::new(0),
            responses: AtomicU64::new(0),
            response_micros: AtomicU64::new(0),
            server_errors: AtomicU64::new(0),
            checked_healthy: AtomicBool::new(true),
            check_passes: AtomicU32::new(0),
            check_fails: AtomicU32::new(0),
            passive,
            fail_count: AtomicU32::new(0),
            failures: Mutex::new(VecDeque::new()),
            passive_total: AtomicU64::new(0),
            breaker: breaker.map(Breaker::new),
            ramp: slow_start.map(Ramp::new),
            max_connections,
            released: RwLock::new(vec![Arc::downgrade(&released)]),
            state: AtomicU8::new(BackendState::Ready as u8),
            last_error: Mutex::new(None),
            has_error: AtomicBool::new(false),
        }
    }

    /// Address of the backend as configured (`host:port`, `https://host[:port]`,
    /// `unix//path`, ...).
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Configured weight.
    #[must_use]
    pub fn weight(&self) -> u32 {
        self.weight
    }

    /// Whether the backend was found through `dynamic`.
    #[must_use]
    pub fn is_dynamic(&self) -> bool {
        self.dynamic
    }

    /// Whether the backend only takes requests while no other one can.
    #[must_use]
    pub fn is_backup(&self) -> bool {
        self.backup
    }

    /// Requests or connections in flight.
    #[must_use]
    pub fn active_requests(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    /// True unless active or passive health checks marked the backend down
    /// or its circuit breaker is open.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.checked_healthy.load(Ordering::Relaxed)
            && self.passive_ok()
            && self.circuit() != Some(CircuitState::Open)
    }

    /// Ready, healthy and not over the `unhealthy_request_count` limit.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.state() == BackendState::Ready && self.is_healthy() && !self.is_full()
    }

    /// Like [`Upstream::is_available`], but a draining backend still takes
    /// the requests of its sticky sessions.
    fn takes_sticky(&self) -> bool {
        self.state() != BackendState::Maintenance && self.is_healthy() && !self.is_full()
    }

    /// State set by an operator.
    #[must_use]
    pub fn state(&self) -> BackendState {
        BackendState::from_u8(self.state.load(Ordering::Relaxed))
    }

    /// Sets the operator state. A backend put back to ready ramps up again,
    /// for pools with slow start.
    pub fn set_state(&self, state: BackendState) {
        let before = BackendState::from_u8(self.state.swap(state as u8, Ordering::Relaxed));
        if state == BackendState::Ready && before != BackendState::Ready {
            self.start_ramp();
            self.wake_queues(Notify::notify_waiters);
        }
    }

    /// State of the circuit breaker, for pools that have one.
    #[must_use]
    pub fn circuit(&self) -> Option<CircuitState> {
        self.breaker.as_ref().map(Breaker::state)
    }

    /// Starts the slow start ramp, for pools that have one.
    fn start_ramp(&self) {
        if let Some(ramp) = &self.ramp {
            ramp.start();
        }
    }

    /// False when slow start turns away this request.
    fn ramp_admits(&self) -> bool {
        self.ramp.as_ref().is_none_or(Ramp::admits)
    }

    fn wake_queues(&self, wake: impl Fn(&Notify)) {
        // Requests only wait for backends with a limit.
        if self.max_connections == 0 {
            return;
        }
        let queues = self.released.read().unwrap_or_else(PoisonError::into_inner);
        for queue in queues.iter().filter_map(Weak::upgrade) {
            wake(&queue);
        }
    }

    fn at_max_connections(&self) -> bool {
        self.max_connections > 0 && self.active_requests() >= self.max_connections
    }

    /// Whether it would take requests if it were not at `max_connections`.
    fn is_saturated(&self) -> bool {
        self.state() == BackendState::Ready && self.is_healthy() && self.at_max_connections()
    }

    fn is_full(&self) -> bool {
        if self.at_max_connections() {
            return true;
        }
        // A half open breaker lets one trial request through at a time.
        if self.circuit() == Some(CircuitState::HalfOpen) && self.active_requests() > 0 {
            return true;
        }
        match &self.passive {
            Some(passive) if passive.unhealthy_request_count > 0 => {
                self.active_requests() >= passive.unhealthy_request_count
            }
            _ => false,
        }
    }

    fn passive_ok(&self) -> bool {
        let Some(passive) = &self.passive else {
            return true;
        };

        // Fast path: no lock unless enough failures were recorded.
        if self.fail_count.load(Ordering::Relaxed) < passive.max_fails {
            return true;
        }

        self.prune_failures(passive) < passive.max_fails
    }

    fn prune_failures(&self, passive: &PassiveHealth) -> u32 {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        while failures
            .front()
            .is_some_and(|at| now.duration_since(*at) >= passive.fail_duration)
        {
            failures.pop_front();
        }
        let count = failures.len() as u32;
        let before = self.fail_count.swap(count, Ordering::Relaxed);
        if before >= passive.max_fails && count < passive.max_fails {
            self.start_ramp();
        }
        count
    }

    /// Requests or connections served since start.
    #[must_use]
    pub fn total_requests(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Requests and connections that failed without a response since start,
    /// whether or not passive health checks are enabled. Responses that
    /// passive health checks count as failures are not included.
    #[must_use]
    pub fn total_failures(&self) -> u64 {
        self.failure_total.load(Ordering::Relaxed)
    }

    /// Requests and connections tried again, normally on another backend,
    /// after an attempt on this one since start.
    #[must_use]
    pub fn total_retries(&self) -> u64 {
        self.retries_total.load(Ordering::Relaxed)
    }

    /// Records that a request or connection attempted here is tried again.
    pub fn record_retry(&self) {
        self.retries_total.fetch_add(1, Ordering::Relaxed);
    }

    /// HTTP responses received since start.
    #[must_use]
    pub fn total_responses(&self) -> u64 {
        self.responses.load(Ordering::Relaxed)
    }

    /// Time to the response headers, summed over [`Self::total_responses`].
    #[must_use]
    pub fn total_response_time(&self) -> Duration {
        Duration::from_micros(self.response_micros.load(Ordering::Relaxed))
    }

    /// HTTP responses with a 5xx status received since start.
    #[must_use]
    pub fn total_server_errors(&self) -> u64 {
        self.server_errors.load(Ordering::Relaxed)
    }

    /// Failures currently remembered by passive health checks.
    #[must_use]
    pub fn fails(&self) -> u32 {
        match &self.passive {
            Some(passive) => self.prune_failures(passive),
            None => 0,
        }
    }

    /// Records a failed request or connection for passive health checks and
    /// the circuit breaker.
    pub fn record_failure(&self) {
        self.failure_total.fetch_add(1, Ordering::Relaxed);
        self.passive_failure();
        self.breaker_record(/* error= */ true, /* slow= */ false);
    }

    /// Remembers `error`, why a connection could not be made, for
    /// [`UpstreamStatus::last_error`].
    pub fn record_dial_error(&self, error: &dyn fmt::Display) {
        let mut text = error.to_string();
        if let Some((end, _)) = text.char_indices().nth(MAX_ERROR_LENGTH) {
            text.truncate(end);
        }
        let mut last = self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *last = Some(text);
        self.has_error.store(true, Ordering::Relaxed);
    }

    /// Forgets the error of [`Upstream::record_dial_error`]: a connection
    /// was made.
    pub fn clear_dial_error(&self) {
        if self.has_error.load(Ordering::Relaxed) {
            let mut last = self
                .last_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *last = None;
            self.has_error.store(false, Ordering::Relaxed);
        }
    }

    fn last_error(&self) -> Option<String> {
        let last = self
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        last.clone()
    }

    /// Records a connection that was established, for the circuit breaker of
    /// pools without HTTP responses to judge.
    pub fn record_success(&self) {
        self.breaker_record(/* error= */ false, /* slow= */ false);
    }

    fn breaker_record(&self, error: bool, slow: bool) {
        if let Some(breaker) = &self.breaker
            && breaker.record(error, slow)
        {
            self.start_ramp();
        }
    }

    fn passive_failure(&self) {
        if self.push_failures(1) {
            self.passive_total.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Remembers `count` passive failures seen now. Returns false for a pool
    /// without passive health checks.
    fn push_failures(&self, count: u32) -> bool {
        let Some(passive) = &self.passive else {
            return false;
        };
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        // More than `max_fails` changes nothing but the size of the queue.
        for _ in 0..count.min(passive.max_fails) {
            failures.push_back(now);
        }
        self.fail_count
            .store(failures.len() as u32, Ordering::Relaxed);
        drop(failures);
        // Keep the queue bounded and the counter fresh.
        self.prune_failures(passive);
        true
    }

    /// Passive health failures this process recorded since start. Failures
    /// added by [`Upstream::record_peer_failures`] are not counted, so a
    /// cluster never sends them back.
    #[must_use]
    pub fn passive_failures(&self) -> u64 {
        self.passive_total.load(Ordering::Relaxed)
    }

    /// Adds `count` passive health failures that a cluster peer saw, as if
    /// they had just happened here. Nothing for a pool without passive
    /// health checks.
    pub fn record_peer_failures(&self, count: u32) {
        self.push_failures(count);
    }

    /// Feeds a completed HTTP response to passive health checks and the
    /// circuit breaker.
    pub fn record_response(&self, status: u16, latency: Duration) {
        self.responses.fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
        self.response_micros.fetch_add(micros, Ordering::Relaxed);
        if status >= 500 {
            self.server_errors.fetch_add(1, Ordering::Relaxed);
        }

        if let Some(breaker) = &self.breaker {
            let settings = &breaker.settings;
            let error = settings
                .error_status
                .iter()
                .any(|matcher| matcher.matches(status));
            let slow = settings.latency.is_some_and(|limit| latency > limit);
            self.breaker_record(error, slow);
        }

        let Some(passive) = &self.passive else {
            return;
        };

        let bad_status = passive
            .unhealthy_status
            .iter()
            .any(|matcher| matcher.matches(status));
        let too_slow = passive
            .unhealthy_latency
            .is_some_and(|limit| latency > limit);

        if bad_status || too_slow {
            self.passive_failure();
        }
    }

    /// Feeds an active health check result. Returns the new health state
    /// when it changed.
    pub fn record_check(&self, passed: bool, passes: u32, fails: u32) -> Option<bool> {
        let healthy = self.checked_healthy.load(Ordering::Relaxed);

        if passed {
            self.check_fails.store(0, Ordering::Relaxed);
            let streak = self.check_passes.fetch_add(1, Ordering::Relaxed) + 1;
            if !healthy && streak >= passes {
                self.checked_healthy.store(true, Ordering::Relaxed);
                self.start_ramp();
                self.wake_queues(Notify::notify_waiters);
                return Some(true);
            }
        } else {
            self.check_passes.store(0, Ordering::Relaxed);
            let streak = self.check_fails.fetch_add(1, Ordering::Relaxed) + 1;
            if healthy && streak >= fails {
                self.checked_healthy.store(false, Ordering::Relaxed);
                return Some(false);
            }
        }

        None
    }

    /// Counts a request in flight until the returned guard is dropped, even
    /// over `max_connections`.
    #[must_use]
    pub fn start_request(self: &Arc<Self>) -> RequestGuard {
        self.active.fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
        RequestGuard(Arc::clone(self))
    }

    /// Like [`Upstream::start_request`], but `None` when the backend is at
    /// `max_connections`. Concurrent callers never exceed the limit.
    #[must_use]
    pub fn try_start_request(self: &Arc<Self>) -> Option<RequestGuard> {
        if self.max_connections == 0 {
            return Some(self.start_request());
        }
        self.active
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < self.max_connections).then_some(active + 1)
            })
            .ok()?;
        self.total.fetch_add(1, Ordering::Relaxed);
        Some(RequestGuard(Arc::clone(self)))
    }

    /// Snapshot for the admin API.
    #[must_use]
    pub fn status(&self) -> UpstreamStatus {
        UpstreamStatus {
            address: self.address.clone(),
            weight: self.weight,
            healthy: self.is_healthy(),
            available: self.is_available(),
            num_requests: self.active_requests(),
            total_requests: self.total.load(Ordering::Relaxed),
            fails: self.fails(),
            circuit: self.circuit(),
            state: self.state(),
            backup: self.backup,
            last_error: self.last_error(),
        }
    }
}

/// Keeps a request counted as in flight. See [`Upstream::start_request`].
#[derive(Debug)]
pub struct RequestGuard(Arc<Upstream>);

impl RequestGuard {
    /// Backend this request goes to.
    #[must_use]
    pub fn upstream(&self) -> &Arc<Upstream> {
        &self.0
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
        self.0.wake_queues(Notify::notify_one);
    }
}

/// A request counted against the `retry_budget` of its pool, from its first
/// retry or hedge until it is dropped. See [`Pool::allow_retry`].
#[derive(Debug)]
pub struct RetryPermit(Arc<AtomicUsize>);

impl Drop for RetryPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Immutable member list, swapped as a whole on changes.
#[derive(Debug, Default)]
struct Members {
    upstreams: Vec<Arc<Upstream>>,
    /// Smooth weighted round robin state of `upstreams`.
    weighted: SmoothWeighted,
    /// Maglev lookup table, as indexes into `upstreams`. Empty unless the
    /// pool uses `hash_type = "maglev"`.
    maglev: Vec<u32>,
}

impl Members {
    fn new(upstreams: Vec<Arc<Upstream>>, hash_type: HashType) -> Self {
        let maglev = match hash_type {
            HashType::Rendezvous => Vec::new(),
            HashType::Maglev => {
                let hashes: Vec<u64> = upstreams.iter().map(|u| u.address_hash).collect();
                maglev_table(&hashes, MAGLEV_TABLE_SIZE)
            }
        };
        Self {
            upstreams,
            weighted: SmoothWeighted::default(),
            maglev,
        }
    }
}

fn is_https(address: &str) -> bool {
    address.starts_with("https://")
}

/// `address`, of a member from DNS, with or without `https://`.
fn with_https(address: &str, https: bool) -> String {
    let bare = address.strip_prefix("https://").unwrap_or(address);
    format!("{}{bare}", if https { "https://" } else { "" })
}

/// Live load balancing group.
#[derive(Debug)]
pub struct Pool {
    name: String,
    settings: UpstreamGroup,
    /// The configuration has `https://` backends and no `tls` table: the
    /// members from DNS, which have no scheme of their own, are `https://`
    /// too.
    https: bool,
    members: RwLock<Arc<Members>>,
    cursor: AtomicUsize,
    udp: bool,
    /// Requests waiting in [`Pool::acquire`].
    queued: AtomicUsize,
    released: Arc<Notify>,
    /// Requests holding a [`RetryPermit`].
    retrying: Arc<AtomicUsize>,
}

impl Pool {
    /// Builds a pool from its configuration.
    pub fn new(name: impl Into<String>, group: &UpstreamGroup) -> Result<Self, PoolError> {
        let mut settings = group.clone();
        let https = settings.tls.is_none() && settings.uses_tls();
        let backends = settings
            .expanded_backends()
            .map_err(PoolError::InvalidAddress)?;
        settings.backends.clear();

        let pool = Self {
            name: name.into(),
            settings,
            https,
            members: RwLock::new(Arc::default()),
            cursor: AtomicUsize::new(0),
            udp: false,
            queued: AtomicUsize::new(0),
            released: Arc::default(),
            retrying: Arc::default(),
        };

        let mut upstreams: Vec<Arc<Upstream>> = Vec::with_capacity(backends.len());
        for backend in backends {
            if upstreams
                .iter()
                .any(|upstream| upstream.address == backend.address)
            {
                return Err(PoolError::AlreadyExists(backend.address));
            }
            upstreams.push(Arc::new(pool.make_upstream(backend)));
        }
        *pool.members.write().unwrap_or_else(PoisonError::into_inner) =
            Arc::new(Members::new(upstreams, pool.settings.hash_type));

        Ok(pool)
    }

    /// Makes [`Pool::add`] refuse `unix//` and `https://` backends, for pools
    /// that serve UDP.
    #[must_use]
    pub fn for_udp(mut self) -> Self {
        self.udp = true;
        self
    }

    fn make_upstream(&self, backend: Backend) -> Upstream {
        Upstream::new(
            backend,
            self.settings.passive.clone(),
            self.settings.circuit_breaker.clone(),
            self.settings.slow_start,
            self.settings.cookie_secret(),
            self.settings.max_connections,
            Arc::clone(&self.released),
        )
    }

    fn members(&self) -> Arc<Members> {
        Arc::clone(&self.members.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// True when at least one member can take new requests.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.members()
            .upstreams
            .iter()
            .any(|upstream| upstream.is_available())
    }

    /// Pool name. Inline groups get generated names such as `server[0]/api`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Settings of this pool. The `backends` field is always empty, use
    /// [`Pool::upstreams`] for the live members.
    #[must_use]
    pub fn settings(&self) -> &UpstreamGroup {
        &self.settings
    }

    /// Current members.
    #[must_use]
    pub fn upstreams(&self) -> Vec<Arc<Upstream>> {
        self.members().upstreams.clone()
    }

    /// Configuration equivalent to the live state, members included.
    #[must_use]
    pub fn to_group(&self) -> UpstreamGroup {
        let mut group = self.settings.clone();
        group.backends = self
            .members()
            .upstreams
            .iter()
            .filter(|upstream| !upstream.dynamic)
            .map(|upstream| Backend {
                address: upstream.address.clone(),
                weight: upstream.weight,
                backup: upstream.backup,
            })
            .collect();
        group
    }

    /// Snapshot for the admin API.
    #[must_use]
    pub fn status(&self) -> PoolStatus {
        PoolStatus {
            name: self.name.clone(),
            policy: self.settings.policy,
            queued: self.queued.load(Ordering::Relaxed),
            checked: self.settings.health.is_some(),
            upstreams: self
                .members()
                .upstreams
                .iter()
                .map(|upstream| upstream.status())
                .collect(),
        }
    }

    /// Adds a backend. Existing members keep their state.
    pub fn add(&self, backend: Backend) -> Result<(), PoolError> {
        let mut expanded = UpstreamGroup::with_backends(vec![backend])
            .expanded_backends()
            .map_err(PoolError::InvalidAddress)?;

        let mut guard = self.members.write().unwrap_or_else(PoisonError::into_inner);
        let mut upstreams = guard.upstreams.clone();

        // Same rules as config validation: no unix sockets for UDP, and no
        // mixing of https:// and plain backends unless `tls` makes them all TLS.
        let pool_https = match upstreams.first() {
            _ if self.settings.tls.is_some() => None,
            // The next members from DNS will be `https://`.
            None if self.https && self.settings.dynamic.is_some() => Some(true),
            first => first.map(|upstream| is_https(&upstream.address)),
        };
        for backend in &expanded {
            let address = &backend.address;
            if self.udp && address.starts_with("unix/") {
                return Err(PoolError::InvalidAddress(format!(
                    "{address}: unix// backends are not supported in pools used by udp servers"
                )));
            }
            if self.udp && is_https(address) {
                return Err(PoolError::InvalidAddress(format!(
                    "{address}: https:// backends are not supported in pools used by udp \
                     servers, datagrams are sent unencrypted"
                )));
            }
            if pool_https.is_some_and(|https| https != is_https(address)) {
                return Err(PoolError::InvalidAddress(format!(
                    "{address}: schemes can't be mixed, pool {} uses {} backends",
                    self.name,
                    if pool_https == Some(true) {
                        "https://"
                    } else {
                        "plain"
                    }
                )));
            }
        }
        if self.settings.tls.is_none() && expanded.iter().any(|b| is_https(&b.address)) {
            self.settings
                .validate_https()
                .map_err(PoolError::InvalidAddress)?;
        }
        for backend in expanded.drain(..) {
            if upstreams
                .iter()
                .any(|upstream| upstream.address == backend.address)
            {
                return Err(PoolError::AlreadyExists(backend.address));
            }
            let upstream = self.make_upstream(backend);
            upstream.start_ramp();
            upstreams.push(Arc::new(upstream));
        }
        *guard = Arc::new(Members::new(upstreams, self.settings.hash_type));
        Ok(())
    }

    /// Replaces the members that came from DNS with `addresses`. Static
    /// members are never touched, and members present in both lists keep
    /// their health and counters. Addresses equal to a static member are
    /// ignored.
    ///
    /// In a pool of `https://` backends without a `tls` table the addresses,
    /// which come without a scheme, become `https://` ones.
    pub fn sync_dynamic(&self, mut addresses: Vec<Backend>) {
        let mut guard = self.members.write().unwrap_or_else(PoisonError::into_inner);
        let https = self.dynamic_https(&guard.upstreams);
        for backend in &mut addresses {
            backend.address = with_https(&backend.address, https);
        }
        let mut upstreams: Vec<Arc<Upstream>> = Vec::new();
        for upstream in &guard.upstreams {
            let keep = !upstream.dynamic
                || addresses.iter().any(|backend| {
                    backend.address == upstream.address && backend.weight == upstream.weight
                });
            if keep {
                upstreams.push(Arc::clone(upstream));
            }
        }
        for backend in addresses {
            if upstreams
                .iter()
                .any(|upstream| upstream.address == backend.address)
            {
                continue;
            }
            let mut upstream = self.make_upstream(backend);
            upstream.dynamic = true;
            upstream.start_ramp();
            upstreams.push(Arc::new(upstream));
        }
        let unchanged = upstreams.len() == guard.upstreams.len()
            && upstreams
                .iter()
                .zip(&guard.upstreams)
                .all(|(new, old)| Arc::ptr_eq(new, old));
        if !unchanged {
            *guard = Arc::new(Members::new(upstreams, self.settings.hash_type));
        }
    }

    /// Whether members from DNS are `https://` addresses next to `upstreams`.
    fn dynamic_https(&self, upstreams: &[Arc<Upstream>]) -> bool {
        self.settings.tls.is_none()
            && (self.https || upstreams.iter().any(|u| is_https(&u.address)))
    }

    /// Takes over the DNS members of `previous`, the same pool in the
    /// generation being replaced, so a reload does not start with an empty
    /// pool. Members keep their health and counters. Does nothing unless both
    /// pools resolve the same `a` or `srv` name.
    pub fn inherit_dynamic(&self, previous: &Pool) {
        let same = |pool: &Pool| {
            pool.settings
                .dynamic
                .as_ref()
                .map(|dynamic| (dynamic.a.clone(), dynamic.srv.clone()))
        };
        if same(self).is_none() || same(self) != same(previous) {
            return;
        }
        let reusable = self.judges_like(previous);
        let mut guard = self.members.write().unwrap_or_else(PoisonError::into_inner);
        let mut upstreams = guard.upstreams.clone();
        let https = self.dynamic_https(&upstreams);
        for upstream in &previous.members().upstreams {
            let address = with_https(&upstream.address, https);
            if !upstream.dynamic || upstreams.iter().any(|u| u.address == address) {
                continue;
            }
            if reusable && address == upstream.address {
                upstreams.push(self.share(upstream));
            } else {
                let mut rebuilt = self.make_upstream(Backend {
                    address,
                    weight: upstream.weight,
                    backup: upstream.backup,
                });
                rebuilt.dynamic = true;
                upstreams.push(Arc::new(rebuilt));
            }
        }
        *guard = Arc::new(Members::new(upstreams, self.settings.hash_type));
    }

    /// Whether the members of `previous` are judged by the same settings as
    /// those of this pool: what they are built with, how they are checked and
    /// how they are connected to. Only then their health and counters mean the
    /// same here. The other settings decide where requests go, not how a
    /// backend does.
    fn judges_like(&self, previous: &Pool) -> bool {
        let (new, old) = (&self.settings, &previous.settings);
        new.cookie_secret() == old.cookie_secret()
            && new.max_connections == old.max_connections
            && new.slow_start == old.slow_start
            && new.health == old.health
            && new.passive == old.passive
            && new.circuit_breaker == old.circuit_breaker
            && new.tls == old.tls
            && new.h2c == old.h2c
            && new.dial_timeout == old.dial_timeout
            && new.response_header_timeout == old.response_header_timeout
            && new.read_timeout == old.read_timeout
            && new.write_timeout == old.write_timeout
    }

    /// Takes over the members of `previous`, the same pool in the generation
    /// being replaced, so a reload does not put failing or drained backends
    /// back to work nor start their counters again.
    ///
    /// A member with the same address, weight and `backup`, in a pool that judges it
    /// by the same settings, stays the same [`Upstream`]: both generations
    /// share its active and passive health, circuit breaker, slow start,
    /// counters, requests in flight and operator state while the old one
    /// drains. One that changed starts afresh and only keeps the operator
    /// state.
    pub fn inherit_states(&self, previous: &Pool) {
        let same = self.judges_like(previous);
        let old_members = previous.members();
        let mut guard = self.members.write().unwrap_or_else(PoisonError::into_inner);
        let mut upstreams = guard.upstreams.clone();
        for new in &mut upstreams {
            let old = old_members
                .upstreams
                .iter()
                .find(|old| old.address == new.address);
            let Some(old) = old else {
                continue;
            };
            let alike =
                old.weight == new.weight && old.backup == new.backup && old.dynamic == new.dynamic;
            if same && alike {
                *new = self.share(old);
            } else {
                new.state.store(old.state() as u8, Ordering::Relaxed);
            }
        }
        *guard = Arc::new(Members::new(upstreams, self.settings.hash_type));
    }

    /// `upstream`, a member of the pool this one replaces, as a member of
    /// this one too.
    fn share(&self, upstream: &Arc<Upstream>) -> Arc<Upstream> {
        let queue = Arc::downgrade(&self.released);
        let mut queues = upstream
            .released
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        queues.retain(|other| other.strong_count() > 0 && !other.ptr_eq(&queue));
        queues.push(queue);
        Arc::clone(upstream)
    }

    /// Whether sessions already open to `upstream` may stay there: it is
    /// still a member and healthy, and at most draining. A backend that is
    /// full keeps its sessions, they are what fills it.
    #[must_use]
    pub fn keeps_sessions(&self, upstream: &Upstream) -> bool {
        let members = self.members();
        // By address: a DNS refresh that changes a weight replaces the member.
        let member = members
            .upstreams
            .iter()
            .find(|member| member.address == upstream.address);
        member.is_some_and(|member| {
            member.state() != BackendState::Maintenance && member.is_healthy()
        })
    }

    /// Sets the operator state of the member at `address`. Returns false if it
    /// is not a member.
    pub fn set_state(&self, address: &str, state: BackendState) -> bool {
        let members = self.members();
        let Some(upstream) = members.upstreams.iter().find(|u| u.address == address) else {
            return false;
        };
        upstream.set_state(state);
        true
    }

    /// Removes a backend. Returns false if it was not a member. Connections
    /// already open to it are not interrupted.
    pub fn remove(&self, address: &str) -> bool {
        let mut guard = self.members.write().unwrap_or_else(PoisonError::into_inner);
        let before = guard.upstreams.len();
        let upstreams: Vec<Arc<Upstream>> = guard
            .upstreams
            .iter()
            .filter(|upstream| upstream.address != address)
            .cloned()
            .collect();
        let removed = upstreams.len() != before;
        *guard = Arc::new(Members::new(upstreams, self.settings.hash_type));
        removed
    }

    /// Picks a backend for a request, or `None` if no backend is available.
    #[must_use]
    pub fn select(&self, context: &SelectContext<'_>) -> Option<Selection> {
        self.select_avoiding(context, &[])
    }

    /// Like [`Pool::select`], but never picks a member with the address of
    /// one in `avoid`, the backends a request already failed on. The backends
    /// marked `backup` only come into play when no other one can be picked.
    fn select_avoiding(
        &self,
        context: &SelectContext<'_>,
        avoid: &[Arc<Upstream>],
    ) -> Option<Selection> {
        let members = self.members();
        let settings = &self.settings;
        let node = Node {
            policy: settings.policy,
            choose: settings.choose,
            key: settings.key.as_deref(),
            fallback: settings.fallback.as_ref(),
        };
        let pick = |backup: bool| {
            let passed_over =
                |upstream: &Upstream| upstream.backup != backup || is_in(avoid, upstream);
            self.choose(node, &members, context, &passed_over)
        };
        pick(false).or_else(|| pick(true))
    }

    /// Whether a request that failed on the backends in `tried` can go to
    /// another one: at once, or through the queue if the pool has one.
    #[must_use]
    pub fn has_other(&self, tried: &[Arc<Upstream>]) -> bool {
        let weighted = self.settings.policy == Policy::WeightedRoundRobin;
        self.members().upstreams.iter().any(|upstream| {
            let can_be_picked = upstream.is_available() && !(weighted && upstream.weight == 0);
            let is_queued_for = self.settings.queue_size > 0 && upstream.is_saturated();
            (can_be_picked || is_queued_for) && !is_in(tried, upstream)
        })
    }

    /// Selects a backend and counts a request in flight on it, within its
    /// `max_connections`. `None` if no backend is available.
    #[must_use]
    pub fn try_acquire(&self, context: &SelectContext<'_>) -> Option<(Selection, RequestGuard)> {
        self.try_acquire_avoiding(context, &[])
    }

    /// [`Pool::try_acquire`] that never picks the backends in `avoid`, see
    /// [`Pool::acquire_avoiding`].
    #[must_use]
    pub fn try_acquire_avoiding(
        &self,
        context: &SelectContext<'_>,
        avoid: &[Arc<Upstream>],
    ) -> Option<(Selection, RequestGuard)> {
        loop {
            let selection = self.select_avoiding(context, avoid)?;
            // Lost only to a concurrent request that took the last slot.
            if let Some(guard) = selection.upstream.try_start_request() {
                return Some((selection, guard));
            }
        }
    }

    /// Like [`Pool::try_acquire`], but when the usable backends are all at
    /// `max_connections` the request waits in the queue of the pool until
    /// one of them is free. `None` if no backend is available for another
    /// reason, or if `queue_size` requests are waiting already. The caller
    /// bounds the wait (`queue_timeout`) by dropping the future.
    pub async fn acquire(&self, context: &SelectContext<'_>) -> Option<(Selection, RequestGuard)> {
        self.acquire_avoiding(context, &[]).await
    }

    /// [`Pool::acquire`] that never picks a member with the address of one
    /// in `avoid`, the backends a request already failed on, so a retry goes
    /// to another backend whatever the policy. `None` when there is no other.
    pub async fn acquire_avoiding(
        &self,
        context: &SelectContext<'_>,
        avoid: &[Arc<Upstream>],
    ) -> Option<(Selection, RequestGuard)> {
        if let Some(acquired) = self.try_acquire_avoiding(context, avoid) {
            return Some(acquired);
        }
        if self.queued.fetch_add(1, Ordering::Relaxed) >= self.settings.queue_size {
            self.queued.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let _queued = Queued(self);

        loop {
            let mut released = std::pin::pin!(self.released.notified());
            // Registered before looking, so a release in between is not lost.
            released.as_mut().enable();
            if let Some(acquired) = self.try_acquire_avoiding(context, avoid) {
                return Some(acquired);
            }
            if !self.is_saturated(avoid) {
                // Nothing to wait for; the other waiters must see that too.
                self.released.notify_one();
                return None;
            }
            released.await;
        }
    }

    /// Whether a request may be sent again, as a retry or as a hedge, within
    /// the `retry_budget` of the pool. A request counts against the budget
    /// from its first retry until `permit` is dropped, so one that holds a
    /// permit may always go on. Always true without a budget.
    #[must_use]
    pub fn allow_retry(&self, permit: &mut Option<RetryPermit>) -> bool {
        let Some(budget) = &self.settings.retry_budget else {
            return true;
        };
        if permit.is_some() {
            return true;
        }
        let active: usize = self
            .members()
            .upstreams
            .iter()
            .map(|upstream| upstream.active_requests())
            .sum();
        if self.retrying.fetch_add(1, Ordering::Relaxed) >= budget.limit(active) {
            self.retrying.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        *permit = Some(RetryPermit(Arc::clone(&self.retrying)));
        true
    }

    /// True when a member that is not in `avoid` would take requests if it
    /// were not at `max_connections`.
    fn is_saturated(&self, avoid: &[Arc<Upstream>]) -> bool {
        let members = self.members();
        let mut others = members.upstreams.iter().filter(|u| !is_in(avoid, u));
        others.any(|upstream| upstream.is_saturated())
    }

    /// Selects with `node`; when its policy cannot decide, with its fallback.
    /// Members `avoided` accepts are left out.
    fn choose(
        &self,
        node: Node<'_>,
        members: &Members,
        context: &SelectContext<'_>,
        avoided: Ready<'_>,
    ) -> Option<Selection> {
        let upstreams = &members.upstreams;
        let usable = |upstream: &Upstream| upstream.is_available() && !avoided(upstream);
        let slow_start =
            |pick: &dyn Fn(Ready<'_>) -> Option<Arc<Upstream>>| slow_start(&usable, pick);
        let missing = || match node.fallback {
            Some(next) => self.choose(Node::from(next), members, context, avoided),
            None => slow_start(&|ready| pick_random(upstreams, ready)).map(Selection::plain),
        };

        let hash = |key: &[u8]| pick_hash(members, key, self.settings.hash_balance_factor, &usable);

        let picked = match node.policy {
            Policy::Cookie => {
                return self.select_cookie(node, members, context, avoided, missing);
            }
            Policy::Random => slow_start(&|ready| pick_random(upstreams, ready)),
            Policy::RandomChoose => {
                slow_start(&|ready| pick_random_choose(upstreams, node.choose, ready))
            }
            Policy::First => {
                slow_start(&|ready| upstreams.iter().find(|upstream| ready(upstream)).cloned())
            }
            Policy::RoundRobin => slow_start(&|ready| self.rotate(upstreams, ready)),
            Policy::WeightedRoundRobin => slow_start(&|ready| {
                let weights = upstreams.iter().map(|upstream| {
                    if upstream.weight > 0 && ready(upstream) {
                        upstream.weight
                    } else {
                        0
                    }
                });
                let index = members.weighted.pick(weights)?;
                Some(Arc::clone(&upstreams[index]))
            }),
            Policy::LeastConn => slow_start(&|ready| pick_least_conn(upstreams, ready)),
            Policy::IpHash => hash(ip_key(context.peer_ip).as_bytes()),
            Policy::ClientIpHash => hash(ip_key(context.client_ip).as_bytes()),
            Policy::UriHash => match context.uri.and_then(Uri::path_and_query) {
                Some(path) => hash(path.as_str().as_bytes()),
                None => return missing(),
            },
            Policy::Query => match query_value(node.key, context) {
                Some(value) => hash(value.as_bytes()),
                None => return missing(),
            },
            Policy::Header => match header_value(node.key, context) {
                Some(value) => hash(value.as_bytes()),
                None => return missing(),
            },
        };
        picked.map(Selection::plain)
    }

    /// Round robin over the ready members. A turn that falls on a member
    /// that is not ready takes the next value of the cursor, so the turns of
    /// a member that is down are spread over all the others instead of going
    /// to its neighbour.
    fn rotate(&self, upstreams: &[Arc<Upstream>], ready: Ready<'_>) -> Option<Arc<Upstream>> {
        let len = upstreams.len();
        for _ in 0..len {
            let upstream = &upstreams[self.cursor.fetch_add(1, Ordering::Relaxed) % len];
            if ready(upstream) {
                return Some(Arc::clone(upstream));
            }
        }
        // Concurrent picks took the turns of the ready members.
        upstreams.iter().find(|upstream| ready(upstream)).cloned()
    }

    fn select_cookie(
        &self,
        node: Node<'_>,
        members: &Members,
        context: &SelectContext<'_>,
        avoided: Ready<'_>,
        missing: impl FnOnce() -> Option<Selection>,
    ) -> Option<Selection> {
        let name = node.key.unwrap_or(DEFAULT_COOKIE_NAME);

        if let Some(value) = context
            .headers
            .and_then(|headers| find_cookie(headers, name))
            && let Some(upstream) = members.upstreams.iter().find(|upstream| {
                upstream.cookie.as_deref() == Some(value)
                    && upstream.takes_sticky()
                    && !avoided(upstream)
            })
        {
            return Some(Selection::plain(Arc::clone(upstream)));
        }

        let upstream = missing()?.upstream;
        let value = upstream.cookie.as_deref().unwrap_or_default();
        // Scripts of the site have no use for the backend it names.
        let secure = if context.secure {
            "; Secure; SameSite=None"
        } else {
            ""
        };
        let set_cookie = Some(format!("{name}={value}; Path=/; HttpOnly{secure}"));
        Some(Selection {
            upstream,
            set_cookie,
        })
    }
}

/// Whether `upstreams` has one with the address of `upstream`.
fn is_in(upstreams: &[Arc<Upstream>], upstream: &Upstream) -> bool {
    upstreams.iter().any(|u| u.address == upstream.address)
}

/// A request counted in the queue of a pool.
struct Queued<'a>(&'a Pool);

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.queued.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Settings of one level of the policy chain.
#[derive(Clone, Copy)]
struct Node<'a> {
    policy: Policy,
    choose: usize,
    key: Option<&'a str>,
    fallback: Option<&'a Fallback>,
}

impl<'a> From<&'a Fallback> for Node<'a> {
    fn from(fallback: &'a Fallback) -> Self {
        Node {
            policy: fallback.policy,
            choose: fallback.choose,
            key: fallback.key.as_deref(),
            fallback: fallback.fallback.as_deref(),
        }
    }
}

fn query_value<'a>(key: Option<&str>, context: &SelectContext<'a>) -> Option<&'a str> {
    let key = key?;
    let query = context.uri?.query()?;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (name == key && !value.is_empty()).then_some(value)
    })
}

fn header_value<'a>(key: Option<&str>, context: &SelectContext<'a>) -> Option<&'a str> {
    let value = context.headers?.get(key?)?.to_str().ok()?;
    (!value.is_empty()).then_some(value)
}

fn find_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key == name).then_some(value)
        })
}

fn cookie_value(secret: &str, address: &str) -> String {
    use hmac::KeyInit;

    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any size");
    mac.update(address.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn ip_key(ip: IpAddr) -> String {
    ip.to_canonical().to_string()
}

/// Test of whether a member may take the request being placed.
type Ready<'a> = &'a dyn Fn(&Upstream) -> bool;

/// Runs a policy over the `usable` members with slow start: members still
/// ramping up are turned away at random. When that leaves no member, the
/// policy runs again without slow start, so a pool of ramping members still
/// answers.
fn slow_start(
    usable: Ready<'_>,
    pick: &dyn Fn(Ready<'_>) -> Option<Arc<Upstream>>,
) -> Option<Arc<Upstream>> {
    pick(&|upstream| usable(upstream) && upstream.ramp_admits()).or_else(|| pick(usable))
}

fn pick_random(upstreams: &[Arc<Upstream>], ready: Ready<'_>) -> Option<Arc<Upstream>> {
    // Reservoir sampling over the ready members.
    let mut chosen = None;
    let mut seen = 0;
    for upstream in upstreams.iter().filter(|upstream| ready(upstream)) {
        seen += 1;
        if random::below(seen) == 0 {
            chosen = Some(upstream);
        }
    }
    chosen.cloned()
}

fn pick_random_choose(
    upstreams: &[Arc<Upstream>],
    choose: usize,
    ready: Ready<'_>,
) -> Option<Arc<Upstream>> {
    let mut sample: Vec<&Arc<Upstream>> = Vec::with_capacity(choose);
    let mut seen = 0;
    for upstream in upstreams.iter().filter(|upstream| ready(upstream)) {
        seen += 1;
        if sample.len() < choose {
            sample.push(upstream);
        } else {
            let slot = random::below(seen);
            if slot < choose {
                sample[slot] = upstream;
            }
        }
    }
    sample
        .into_iter()
        .min_by_key(|upstream| upstream.active_requests())
        .cloned()
}

fn pick_least_conn(upstreams: &[Arc<Upstream>], ready: Ready<'_>) -> Option<Arc<Upstream>> {
    let mut best: Option<&Arc<Upstream>> = None;
    let mut best_load = usize::MAX;
    let mut ties = 0;

    for upstream in upstreams.iter().filter(|upstream| ready(upstream)) {
        let load = upstream.active_requests();
        if load < best_load {
            best = Some(upstream);
            best_load = load;
            ties = 1;
        } else if load == best_load {
            ties += 1;
            if random::below(ties) == 0 {
                best = Some(upstream);
            }
        }
    }

    best.cloned()
}

/// Backend of a key for the hash policies. The same key keeps mapping to
/// the same backend while it is available, and only keys owned by a removed
/// backend move when membership changes.
///
/// The owner of a key is its entry in the Maglev table when the pool has
/// one, otherwise the member with the highest random weight (rendezvous
/// hashing). When the owner is unavailable, or at the load bound of
/// `balance_factor`, the key goes to the next member in rendezvous order.
fn pick_hash(
    members: &Members,
    key: &[u8],
    balance_factor: Option<u32>,
    usable: Ready<'_>,
) -> Option<Arc<Upstream>> {
    let key_hash = hash_bytes(key);
    let upstreams = &members.upstreams;

    // Consistent hashing with bounded loads: no backend takes more than
    // `balance_factor` percent of the average load, this request included.
    let bound = balance_factor.map(|factor| {
        let available = upstreams.iter().filter(|upstream| usable(upstream));
        let (count, load) = available.fold((0, 1), |(count, load), upstream| {
            (count + 1, load + upstream.active_requests())
        });
        let factor = usize::try_from(factor).unwrap_or(usize::MAX);
        load.saturating_mul(factor).div_ceil(100 * count.max(1))
    });
    let fits = |upstream: &Upstream| bound.is_none_or(|bound| upstream.active_requests() < bound);

    let owner = match members.maglev.len() {
        0 => None,
        size => usize::try_from(key_hash % (size as u64))
            .ok()
            .and_then(|slot| usize::try_from(members.maglev[slot]).ok()),
    };
    if let Some(upstream) = owner.map(|index| &upstreams[index])
        && usable(upstream)
        && fits(upstream)
    {
        return Some(Arc::clone(upstream));
    }

    // Members over the bound stay candidates, after the others: the loads
    // move while they are read, so the bound can leave nobody.
    upstreams
        .iter()
        .filter(|upstream| usable(upstream))
        .max_by_key(|upstream| (fits(upstream), mix(key_hash ^ mix(upstream.address_hash))))
        .cloned()
}

/// Entries of the Maglev table, a prime as the algorithm requires. Same
/// default as Envoy.
const MAGLEV_TABLE_SIZE: usize = 65_537;

/// Maglev lookup table (Eisenbud et al., NSDI 2016, section 3.4) of `size`
/// entries, a prime, over members given by their hashes: each entry is the
/// index of a member. Members take turns claiming the next free entry of
/// their own permutation of the table, so every member owns an almost equal
/// share, and a membership change moves few entries besides those of the
/// member that left. Empty without members.
fn maglev_table(hashes: &[u64], size: usize) -> Vec<u32> {
    const FREE: u32 = u32::MAX;

    let reduce = |hash: u64, modulus: usize| {
        usize::try_from(hash % (modulus as u64)).expect("a remainder of a usize fits in usize")
    };
    // Next entry each member wants, and the step to the one after.
    let mut wanted: Vec<(usize, usize)> = hashes
        .iter()
        .map(|hash| (reduce(*hash, size), reduce(mix(*hash), size - 1) + 1))
        .collect();
    let mut table = vec![FREE; if hashes.is_empty() { 0 } else { size }];
    let mut free = table.len();

    while free > 0 {
        for (member, (entry, step)) in (0_u32..).zip(&mut wanted) {
            while table[*entry] != FREE {
                *entry = (*entry + *step) % size;
            }
            table[*entry] = member;
            free -= 1;
            if free == 0 {
                break;
            }
        }
    }
    table
}

/// FNV-1a, finished with [`mix`] for good bit dispersion.
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    mix(hash)
}

/// SplitMix64 finalizer.
fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Nginx style smooth weighted round robin. Weights `[5, 1, 1]` give the
/// picks `a, a, b, a, c, a, a` instead of `a, a, a, a, a, b, c`, and over
/// `sum(weights)` picks among the same members each one is picked exactly
/// its weight in times. A pick costs O(members) whatever the weights.
#[derive(Debug, Default)]
pub struct SmoothWeighted {
    /// Current weight of each member.
    current: Mutex<Vec<i64>>,
}

impl SmoothWeighted {
    /// Next pick, as an index into `weights`. A weight of zero leaves the
    /// member out of this pick: it keeps its current weight, so the share of
    /// a member that is down goes to the others in proportion to their
    /// weights. `None` when every weight is zero.
    pub fn pick(&self, weights: impl IntoIterator<Item = u32>) -> Option<usize> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let mut total = 0_i64;
        let mut best: Option<usize> = None;
        for (index, weight) in weights.into_iter().enumerate() {
            if index == current.len() {
                current.push(0);
            }
            if weight == 0 {
                continue;
            }
            current[index] += i64::from(weight);
            total += i64::from(weight);
            if best.is_none_or(|best| current[index] > current[best]) {
                best = Some(index);
            }
        }
        let best = best?;
        current[best] -= total;
        Some(best)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::config::{DynamicUpstreams, PassiveHealth, RetryBudget};

    fn group(policy: Policy, backends: &[(&str, u32)]) -> UpstreamGroup {
        let mut group = UpstreamGroup::with_backends(
            backends
                .iter()
                .map(|(address, weight)| Backend {
                    address: (*address).into(),
                    weight: *weight,
                    backup: false,
                })
                .collect(),
        );
        group.policy = policy;
        group
    }

    #[test]
    fn record_response_counts_latency_and_server_errors() {
        let pool = Pool::new("p", &group(Policy::RoundRobin, &[("10.0.0.1:80", 1)])).unwrap();
        let upstream = &pool.upstreams()[0];
        upstream.record_response(200, Duration::from_millis(10));
        upstream.record_response(499, Duration::from_millis(20));
        upstream.record_response(503, Duration::from_millis(30));
        assert_eq!(upstream.total_responses(), 3);
        assert_eq!(upstream.total_response_time(), Duration::from_millis(60));
        assert_eq!(upstream.total_server_errors(), 1);
        // Responses, even 5xx ones, are not connection failures.
        assert_eq!(upstream.total_failures(), 0);
    }

    #[test]
    fn sync_dynamic_adds_removes_and_keeps_state() {
        let pool = Pool::new("p", &group(Policy::RoundRobin, &[("10.0.0.1:80", 1)])).unwrap();
        let dns = |addresses: &[&str]| addresses.iter().map(|a| Backend::new(*a)).collect();
        let addresses = |pool: &Pool| -> Vec<String> {
            pool.upstreams()
                .iter()
                .map(|u| u.address().to_owned())
                .collect()
        };

        pool.sync_dynamic(dns(&["10.0.1.1:80", "10.0.1.2:80", "10.0.0.1:80"]));
        assert_eq!(
            addresses(&pool),
            ["10.0.0.1:80", "10.0.1.1:80", "10.0.1.2:80"]
        );

        let kept = pool.upstreams()[1].clone();
        let _guard = kept.start_request();
        pool.sync_dynamic(dns(&["10.0.1.1:80", "10.0.1.3:80"]));
        assert_eq!(
            addresses(&pool),
            ["10.0.0.1:80", "10.0.1.1:80", "10.0.1.3:80"]
        );
        assert!(Arc::ptr_eq(&kept, &pool.upstreams()[1]));
        assert_eq!(pool.upstreams()[1].active_requests(), 1);

        // Dynamic members are not part of the persisted configuration.
        assert_eq!(pool.to_group().backends.len(), 1);

        // A changed weight replaces the member.
        pool.sync_dynamic(vec![Backend {
            address: "10.0.1.1:80".into(),
            weight: 4,
            backup: false,
        }]);
        assert_eq!(pool.upstreams()[1].weight(), 4);
        assert!(!Arc::ptr_eq(&kept, &pool.upstreams()[1]));

        pool.sync_dynamic(Vec::new());
        assert_eq!(addresses(&pool), ["10.0.0.1:80"]);

        // A rebuilt pool inherits the DNS members and their state.
        let mut settings = group(Policy::RoundRobin, &[]);
        settings.dynamic = Some(DynamicUpstreams {
            a: Some("x:80".into()),
            srv: None,
            refresh: Duration::from_secs(1),
            resolvers: Vec::new(),
            versions: None,
        });
        let old = Pool::new("p", &settings).unwrap();
        old.sync_dynamic(dns(&["10.0.2.1:80"]));
        let new = Pool::new("p", &settings).unwrap();
        assert!(new.upstreams().is_empty());
        new.inherit_dynamic(&old);
        assert!(Arc::ptr_eq(&new.upstreams()[0], &old.upstreams()[0]));
        let mut changed = settings.clone();
        changed.passive = Some(PassiveHealth {
            fail_duration: Duration::from_secs(1),
            max_fails: 7,
            unhealthy_status: Vec::new(),
            unhealthy_latency: None,
            unhealthy_request_count: 0,
        });
        let rebuilt = Pool::new("p", &changed).unwrap();
        rebuilt.inherit_dynamic(&old);
        assert_eq!(rebuilt.upstreams()[0].address(), "10.0.2.1:80");
        assert!(!Arc::ptr_eq(&rebuilt.upstreams()[0], &old.upstreams()[0]));

        let mut cookie = settings.clone();
        cookie.policy = Policy::Cookie;
        cookie.secret = Some("a".into());
        let old_cookie = Pool::new("p", &cookie).unwrap();
        old_cookie.sync_dynamic(dns(&["10.0.2.1:80"]));
        let mut rotated = cookie.clone();
        rotated.secret = Some("b".into());
        let new_cookie = Pool::new("p", &rotated).unwrap();
        new_cookie.inherit_dynamic(&old_cookie);
        assert_eq!(new_cookie.upstreams().len(), 1);
        assert!(!Arc::ptr_eq(
            &new_cookie.upstreams()[0],
            &old_cookie.upstreams()[0]
        ));
        let same = Pool::new("p", &cookie).unwrap();
        same.inherit_dynamic(&old_cookie);
        assert!(Arc::ptr_eq(
            &same.upstreams()[0],
            &old_cookie.upstreams()[0]
        ));

        let other = Pool::new("p", &group(Policy::RoundRobin, &[])).unwrap();
        other.inherit_dynamic(&old);
        assert!(other.upstreams().is_empty());
    }

    fn context() -> SelectContext<'static> {
        SelectContext::l4("10.0.0.1".parse().unwrap())
    }

    fn pick(pool: &Pool, context: &SelectContext<'_>) -> String {
        pool.select(context).unwrap().upstream.address().to_owned()
    }

    #[test]
    fn weighted_round_robin_is_smooth_and_exact() {
        let pool = Pool::new(
            "t",
            &group(
                Policy::WeightedRoundRobin,
                &[("a:1", 5), ("b:1", 1), ("c:1", 1)],
            ),
        )
        .unwrap();
        let picks: Vec<String> = (0..7).map(|_| pick(&pool, &context())).collect();
        assert_eq!(picks, ["a:1", "a:1", "b:1", "a:1", "c:1", "a:1", "a:1"]);
    }

    #[test]
    fn weight_zero_is_never_picked() {
        let pool = Pool::new(
            "t",
            &group(Policy::WeightedRoundRobin, &[("a:1", 0), ("b:1", 1)]),
        )
        .unwrap();
        for _ in 0..10 {
            assert_eq!(pick(&pool, &context()), "b:1");
        }
    }

    #[test]
    fn round_robin_ignores_weights() {
        let pool = Pool::new("t", &group(Policy::RoundRobin, &[("a:1", 9), ("b:1", 1)])).unwrap();
        let picks: Vec<String> = (0..4).map(|_| pick(&pool, &context())).collect();
        assert_eq!(picks, ["a:1", "b:1", "a:1", "b:1"]);
    }

    /// Picks of each member over `picks` selections.
    fn shares(pool: &Pool, picks: usize) -> HashMap<String, usize> {
        let mut shares = HashMap::new();
        for _ in 0..picks {
            *shares.entry(pick(pool, &context())).or_default() += 1;
        }
        shares
    }

    #[test]
    fn huge_weights_cost_nothing() {
        let pool = Pool::new(
            "t",
            &group(
                Policy::WeightedRoundRobin,
                &[("a:1", 4_000_000_000), ("b:1", 3_999_999_999)],
            ),
        )
        .unwrap();
        let picks: Vec<String> = (0..4).map(|_| pick(&pool, &context())).collect();
        assert_eq!(picks, ["a:1", "b:1", "a:1", "b:1"]);
        pool.add(Backend {
            address: "c:1".into(),
            weight: u32::MAX,
            backup: false,
        })
        .unwrap();
        let shares = shares(&pool, 3000);
        assert!((1000..1400).contains(&shares["c:1"]), "{shares:?}");
    }

    #[test]
    fn a_drained_member_shares_its_turns_with_every_other() {
        for (policy, weights, expected) in [
            (Policy::RoundRobin, [1, 1, 1], [15, 15]),
            (Policy::WeightedRoundRobin, [2, 1, 1], [15, 15]),
            (Policy::WeightedRoundRobin, [3, 1, 2], [10, 20]),
        ] {
            let pool = Pool::new(
                "t",
                &group(
                    policy,
                    &[
                        ("a:1", weights[0]),
                        ("b:1", weights[1]),
                        ("c:1", weights[2]),
                    ],
                ),
            )
            .unwrap();
            pool.set_state("a:1", BackendState::Drain);
            let shares = shares(&pool, 30);
            assert_eq!([shares["b:1"], shares["c:1"]], expected, "{policy:?}");
        }
    }

    #[test]
    fn avoided_members_are_never_picked() {
        let context = context();
        let address = |acquired: Option<(Selection, RequestGuard)>| {
            acquired.unwrap().0.upstream.address.clone()
        };
        for policy in [
            Policy::First,
            Policy::RoundRobin,
            Policy::WeightedRoundRobin,
            Policy::IpHash,
            Policy::Cookie,
        ] {
            let pool = Pool::new("t", &group(policy, &[("a:1", 1), ("b:1", 1)])).unwrap();
            let [a, b] = [0, 1].map(|index| Arc::clone(&pool.upstreams()[index]));
            for _ in 0..4 {
                assert_eq!(
                    address(pool.try_acquire_avoiding(&context, std::slice::from_ref(&a))),
                    "b:1",
                    "{policy:?}"
                );
                assert_eq!(
                    address(pool.try_acquire_avoiding(&context, std::slice::from_ref(&b))),
                    "a:1",
                    "{policy:?}"
                );
            }
            assert!(pool.has_other(std::slice::from_ref(&a)), "{policy:?}");
            // Every member tried: the caller decides whether to start over.
            assert!(!pool.has_other(&[Arc::clone(&a), Arc::clone(&b)]));
            assert!(
                pool.try_acquire_avoiding(&context, &[a, b]).is_none(),
                "{policy:?}"
            );
        }
    }

    /// Pool of the primary `a:1` and the backup `z:1`, listed first.
    fn with_backup(policy: Policy, limit: usize) -> Pool {
        let mut config = group(policy, &[("z:1", 5), ("a:1", 1)]);
        config.backends[0].backup = true;
        config.max_connections = limit;
        config.queue_size = 1;
        Pool::new("t", &config).unwrap()
    }

    #[test]
    fn a_backup_is_only_picked_when_no_other_member_can_be() {
        for policy in [
            Policy::First,
            Policy::Random,
            Policy::RandomChoose,
            Policy::RoundRobin,
            Policy::WeightedRoundRobin,
            Policy::LeastConn,
            Policy::IpHash,
            Policy::Cookie,
        ] {
            let pool = with_backup(policy, 0);
            let context = context();
            let picks = |expected: &str| {
                for _ in 0..8 {
                    assert_eq!(pick(&pool, &context), expected, "{policy:?}");
                }
            };
            picks("a:1");
            for state in [BackendState::Drain, BackendState::Maintenance] {
                pool.set_state("a:1", state);
                picks("z:1");
            }
            pool.set_state("a:1", BackendState::Ready);
            picks("a:1");

            // A retry goes to the backup too, and never back.
            let [z, a] = [0, 1].map(|index| Arc::clone(&pool.upstreams()[index]));
            assert!(pool.has_other(std::slice::from_ref(&a)));
            let next = pool.try_acquire_avoiding(&context, std::slice::from_ref(&a));
            assert_eq!(next.unwrap().0.upstream.address(), "z:1", "{policy:?}");
            assert!(pool.try_acquire_avoiding(&context, &[a, z]).is_none());
        }
        let status = with_backup(Policy::First, 0).status();
        assert!(status.upstreams[0].backup && !status.upstreams[1].backup);
        assert!(with_backup(Policy::First, 0).to_group().backends[0].backup);
    }

    #[tokio::test]
    async fn a_full_pool_uses_its_backup_before_its_queue() {
        let pool = with_backup(Policy::First, 1);
        let context = context();
        let first = pool.acquire(&context).await.unwrap();
        let second = pool.acquire(&context).await.unwrap();
        assert_eq!(first.0.upstream.address(), "a:1");
        assert_eq!(second.0.upstream.address(), "z:1");
        let short = Duration::from_millis(20);
        let queued = tokio::time::timeout(short, pool.acquire(&context)).await;
        assert!(queued.is_err(), "both are full: it waits");
    }

    #[test]
    fn a_cookie_of_a_backup_ends_when_the_others_are_back() {
        let pool = with_backup(Policy::Cookie, 0);
        let sent = |selection: &Selection| {
            let cookie = selection.set_cookie.as_deref().unwrap();
            let mut headers = HeaderMap::new();
            let pair = cookie.split(';').next().unwrap();
            headers.insert(header::COOKIE, pair.parse().unwrap());
            headers
        };
        let select = |headers: &HeaderMap| {
            let mut context = context();
            context.headers = Some(headers);
            pool.select(&context).unwrap()
        };
        let main = sent(&select(&HeaderMap::new()));
        pool.set_state("a:1", BackendState::Drain);
        let backup = sent(&select(&HeaderMap::new()));
        // Sessions of a draining member stay there; the new ones stay on the
        // backup as long as it is in use.
        assert_eq!(select(&main).upstream.address(), "a:1");
        let kept = select(&backup);
        assert_eq!(kept.upstream.address(), "z:1");
        assert!(kept.set_cookie.is_none());

        pool.set_state("a:1", BackendState::Ready);
        let moved = select(&backup);
        assert_eq!(moved.upstream.address(), "a:1");
        assert!(moved.set_cookie.is_some());
    }

    #[test]
    fn first_fails_over_on_passive_failure() {
        let mut config = group(Policy::First, &[("a:1", 1), ("b:1", 1)]);
        config.passive = Some(PassiveHealth {
            fail_duration: Duration::from_secs(60),
            max_fails: 2,
            unhealthy_status: vec!["5xx".parse().unwrap()],
            unhealthy_latency: None,
            unhealthy_request_count: 0,
        });
        let pool = Pool::new("t", &config).unwrap();

        let first = pool.select(&context()).unwrap().upstream;
        assert_eq!(first.address(), "a:1");
        first.record_response(503, Duration::ZERO);
        assert_eq!(
            pick(&pool, &context()),
            "a:1",
            "one failure is below max_fails"
        );
        first.record_failure();
        assert_eq!(pick(&pool, &context()), "b:1");
        assert_eq!(first.status().fails, 2);
        // The 503 is a server error, not a failure without a response, so the
        // metrics do not count it twice.
        assert_eq!(
            (first.total_failures(), first.total_server_errors()),
            (1, 1)
        );
    }

    #[test]
    fn peer_failures_count_but_are_not_exported() {
        let mut config = group(Policy::First, &[("a:1", 1), ("b:1", 1)]);
        config.passive = Some(PassiveHealth {
            fail_duration: Duration::from_secs(60),
            max_fails: 3,
            unhealthy_status: vec!["5xx".parse().unwrap()],
            unhealthy_latency: None,
            unhealthy_request_count: 0,
        });
        let pool = Pool::new("t", &config).unwrap();
        let a = &pool.upstreams()[0];

        a.record_response(503, Duration::ZERO);
        a.record_failure();
        assert_eq!(a.passive_failures(), 2);
        assert_eq!(pick(&pool, &context()), "a:1", "2 failures are below 3");

        a.record_peer_failures(1);
        assert_eq!(
            pick(&pool, &context()),
            "b:1",
            "a peer's failure is the third"
        );
        assert_eq!(a.passive_failures(), 2, "peer failures are never sent back");
        assert_eq!(a.total_failures(), 1, "nor counted in the metrics");

        // A huge count from a peer keeps the queue at max_fails.
        let b = &pool.upstreams()[1];
        b.record_peer_failures(u32::MAX);
        assert_eq!(b.status().fails, 3);

        // Without passive health checks there is nothing to count.
        let plain = Pool::new("t", &group(Policy::First, &[("a:1", 1)])).unwrap();
        let a = &plain.upstreams()[0];
        a.record_failure();
        a.record_peer_failures(5);
        assert_eq!((a.passive_failures(), a.fails()), (0, 0));
    }

    #[test]
    fn active_checks_need_streaks() {
        let pool = Pool::new("t", &group(Policy::First, &[("a:1", 1), ("b:1", 1)])).unwrap();
        let a = &pool.upstreams()[0];

        assert_eq!(a.record_check(false, 2, 2), None);
        assert_eq!(a.record_check(false, 2, 2), Some(false));
        assert_eq!(pick(&pool, &context()), "b:1");
        assert_eq!(a.record_check(true, 2, 2), None);
        assert_eq!(a.record_check(true, 2, 2), Some(true));
        assert_eq!(pick(&pool, &context()), "a:1");
    }

    #[test]
    fn least_conn_prefers_idle_backends() {
        let pool = Pool::new("t", &group(Policy::LeastConn, &[("a:1", 1), ("b:1", 1)])).unwrap();
        let busy = pool.select(&context()).unwrap().upstream;
        let _guard = busy.start_request();
        for _ in 0..10 {
            assert_ne!(pick(&pool, &context()), busy.address());
        }
    }

    #[test]
    fn request_count_limit_marks_backend_full() {
        let mut config = group(Policy::First, &[("a:1", 1), ("b:1", 1)]);
        config.passive = Some(PassiveHealth {
            fail_duration: Duration::from_secs(1),
            max_fails: 1,
            unhealthy_status: Vec::new(),
            unhealthy_latency: None,
            unhealthy_request_count: 1,
        });
        let pool = Pool::new("t", &config).unwrap();
        let guard = pool.select(&context()).unwrap().upstream.start_request();
        assert_eq!(pick(&pool, &context()), "b:1");
        drop(guard);
        assert_eq!(pick(&pool, &context()), "a:1");
    }

    fn limited(max_connections: usize, queue_size: usize) -> Pool {
        let mut config = group(Policy::First, &[("a:1", 1), ("b:1", 1)]);
        config.max_connections = max_connections;
        config.queue_size = queue_size;
        Pool::new("t", &config).unwrap()
    }

    /// Polls a future once: the queue needs no runtime.
    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
        future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    #[test]
    fn max_connections_spills_over_then_refuses() {
        let pool = limited(1, 0);
        let context = context();
        let (first, _a) = pool.try_acquire(&context).unwrap();
        let (second, b) = pool.try_acquire(&context).unwrap();
        assert_eq!(
            (first.upstream.address(), second.upstream.address()),
            ("a:1", "b:1")
        );
        assert!(pool.try_acquire(&context).is_none());
        assert!(second.upstream.try_start_request().is_none());
        // Without a queue, `acquire` refuses at once too.
        let mut refused = std::pin::pin!(pool.acquire(&context));
        assert!(matches!(
            poll(refused.as_mut()),
            std::task::Poll::Ready(None)
        ));

        drop(b);
        assert_eq!(
            pool.try_acquire(&context).unwrap().0.upstream.address(),
            "b:1"
        );
    }

    #[test]
    fn queue_waits_for_a_release_and_is_bounded() {
        let pool = limited(1, 1);
        let context = context();
        let (_, a) = pool.try_acquire(&context).unwrap();
        let (_, _b) = pool.try_acquire(&context).unwrap();

        let mut waiting = std::pin::pin!(pool.acquire(&context));
        assert!(poll(waiting.as_mut()).is_pending());
        assert_eq!(pool.status().queued, 1);
        // The queue holds one request: the next is refused.
        let mut over = std::pin::pin!(pool.acquire(&context));
        assert!(matches!(poll(over.as_mut()), std::task::Poll::Ready(None)));

        drop(a);
        let std::task::Poll::Ready(Some((selection, _guard))) = poll(waiting.as_mut()) else {
            panic!("the released slot goes to the queued request");
        };
        assert_eq!(selection.upstream.address(), "a:1");
        assert_eq!(pool.status().queued, 0);
    }

    #[test]
    fn queue_does_not_wait_for_down_backends() {
        let pool = limited(1, 4);
        let context = context();
        for upstream in pool.upstreams() {
            upstream.set_state(BackendState::Maintenance);
        }
        let mut refused = std::pin::pin!(pool.acquire(&context));
        assert!(matches!(
            poll(refused.as_mut()),
            std::task::Poll::Ready(None)
        ));
    }

    #[test]
    fn leaving_the_queue_frees_its_place() {
        let pool = limited(1, 1);
        let context = context();
        let _guards = [pool.try_acquire(&context), pool.try_acquire(&context)];
        {
            let mut waiting = std::pin::pin!(pool.acquire(&context));
            assert!(poll(waiting.as_mut()).is_pending());
        }
        assert_eq!(pool.status().queued, 0);
    }

    #[test]
    fn retry_budget_bounds_concurrent_retries() {
        let mut group = group(Policy::RoundRobin, &[("10.0.0.1:80", 1)]);
        assert!(
            Pool::new("p", &group).unwrap().allow_retry(&mut None),
            "no budget, no bound"
        );

        group.retry_budget = Some(RetryBudget {
            percent: 50.0,
            min_retries: 1,
        });
        let pool = Pool::new("p", &group).unwrap();
        let (mut first, mut second, mut third) = (None, None, None);
        assert!(pool.allow_retry(&mut first));
        assert!(pool.allow_retry(&mut first), "counted once per request");
        assert!(!pool.allow_retry(&mut second), "min_retries is used up");
        assert!(second.is_none());

        // Four requests in flight: half as many may retry.
        let guards: Vec<RequestGuard> = (0..4)
            .map(|_| pool.try_acquire(&context()).unwrap().1)
            .collect();
        assert!(pool.allow_retry(&mut second));
        assert!(!pool.allow_retry(&mut third));
        drop(guards);

        drop(first);
        drop(second);
        assert!(pool.allow_retry(&mut third), "finished retries give back");
    }

    #[test]
    fn maglev_table_gives_equal_shares() {
        let hashes: Vec<u64> = (0..7_u8).map(|member| hash_bytes(&[member])).collect();
        let table = maglev_table(&hashes, MAGLEV_TABLE_SIZE);
        assert_eq!(table.len(), MAGLEV_TABLE_SIZE);
        let mut shares = [0_usize; 7];
        for member in &table {
            shares[usize::try_from(*member).unwrap()] += 1;
        }
        // Members claim entries in turns, so shares differ by one at most.
        let fair = MAGLEV_TABLE_SIZE / 7;
        assert!(
            shares.iter().all(|share| (fair..=fair + 1).contains(share)),
            "{shares:?}"
        );

        // Members with the same hash want the same entries and still end.
        assert_eq!(maglev_table(&[1, 1, 1], 13).len(), 13);
        assert!(maglev_table(&[], 13).is_empty());
    }

    #[test]
    fn maglev_is_sticky_and_moves_few_keys() {
        let mut group = group(
            Policy::IpHash,
            &[("a:1", 1), ("b:1", 1), ("c:1", 1), ("d:1", 1)],
        );
        group.hash_type = HashType::Maglev;
        let pool = Pool::new("t", &group).unwrap();
        let owners = |pool: &Pool| -> Vec<String> {
            (0..2000_u16)
                .map(|key| {
                    let [high, low] = key.to_be_bytes();
                    pick(pool, &SelectContext::l4(IpAddr::from([10, 0, high, low])))
                })
                .collect()
        };

        let before = owners(&pool);
        assert_eq!(before, owners(&pool), "same IP must stick");
        for address in ["a:1", "b:1", "c:1", "d:1"] {
            let share = before.iter().filter(|owner| *owner == address).count();
            assert!(
                (400..=600).contains(&share),
                "{address} owns {share} of 2000"
            );
        }

        // An unavailable owner hands its keys over and takes them back.
        pool.set_state("d:1", BackendState::Maintenance);
        let without: Vec<String> = owners(&pool);
        for (old, new) in before.iter().zip(&without) {
            assert_ne!(new, "d:1");
            assert!(old == "d:1" || old == new, "{old} lost a key to {new}");
        }
        pool.set_state("d:1", BackendState::Ready);
        assert_eq!(before, owners(&pool));

        // Removing a member rebuilds the table: besides its own keys, only
        // a few move.
        assert!(pool.remove("d:1"));
        let moved = before
            .iter()
            .zip(owners(&pool))
            .filter(|(old, new)| *old != "d:1" && **old != *new)
            .count();
        assert!(
            moved < 100,
            "{moved} of 2000 keys moved between other backends"
        );
    }

    #[test]
    fn bounded_loads_move_keys_off_busy_backends() {
        for hash_type in [HashType::Rendezvous, HashType::Maglev] {
            let mut group = group(Policy::IpHash, &[("a:1", 1), ("b:1", 1), ("c:1", 1)]);
            group.hash_type = hash_type;
            let context = SelectContext::l4(IpAddr::from([10, 0, 0, 1]));

            // Without a bound the key stays, whatever the load.
            let unbounded = Pool::new("t", &group).unwrap();
            let owner = unbounded.select(&context).unwrap().upstream;
            let _busy: Vec<RequestGuard> = (0..4).map(|_| owner.start_request()).collect();
            assert_eq!(pick(&unbounded, &context), owner.address());

            group.hash_balance_factor = Some(125);
            let pool = Pool::new("t", &group).unwrap();
            let owner = pool.select(&context).unwrap().upstream;
            assert_eq!(owner.address(), pick(&unbounded, &context));

            // 2 of 2 requests in flight are on the owner: with this one the
            // bound is 125% of 3 / 3, rounded up to 2.
            let mut busy = vec![owner.start_request(), owner.start_request()];
            let second = pool.select(&context).unwrap().upstream;
            assert_ne!(second.address(), owner.address());
            assert_eq!(
                pick(&pool, &context),
                second.address(),
                "the next one is stable"
            );

            // With 3 requests on each of the two, the bound is 125% of 7 / 3,
            // rounded up to 3: the last backend takes over.
            busy.push(owner.start_request());
            busy.extend((0..3).map(|_| second.start_request()));
            let third = pick(&pool, &context);
            assert!(third != owner.address() && third != second.address());

            // An unavailable backend does not count in the average.
            pool.set_state(&third, BackendState::Maintenance);
            assert_eq!(pick(&pool, &context), owner.address());
            pool.set_state(&third, BackendState::Ready);

            drop(busy);
            assert_eq!(pick(&pool, &context), owner.address());
        }
    }

    #[test]
    fn hashes_are_sticky_and_spread() {
        let pool = Pool::new(
            "t",
            &group(Policy::IpHash, &[("a:1", 1), ("b:1", 1), ("c:1", 1)]),
        )
        .unwrap();
        let mut owners = HashMap::new();
        for last in 0..=255_u8 {
            let ip = IpAddr::from([10, 0, 0, last]);
            let owner = pick(&pool, &SelectContext::l4(ip));
            assert_eq!(
                owner,
                pick(&pool, &SelectContext::l4(ip)),
                "same IP must stick"
            );
            *owners.entry(owner).or_insert(0) += 1;
        }
        assert_eq!(
            owners.len(),
            3,
            "every backend should own some keys: {owners:?}"
        );
        for count in owners.values() {
            assert!(*count > 40, "distribution is too skewed: {owners:?}");
        }

        // Removing a backend only moves the keys it owned.
        let before: Vec<String> = (0..=255_u8)
            .map(|last| pick(&pool, &SelectContext::l4(IpAddr::from([10, 0, 0, last]))))
            .collect();
        assert!(pool.remove("c:1"));
        for (last, owner) in (0..=255_u8).zip(before) {
            if owner != "c:1" {
                assert_eq!(
                    owner,
                    pick(&pool, &SelectContext::l4(IpAddr::from([10, 0, 0, last])))
                );
            }
        }
    }

    #[test]
    fn header_and_query_policies_fall_back_without_key() {
        let mut config = group(Policy::Header, &[("a:1", 1), ("b:1", 1)]);
        config.key = Some("x-user".into());
        let pool = Pool::new("t", &config).unwrap();

        let mut headers = HeaderMap::new();
        headers.insert("x-user", "alice".parse().unwrap());
        let with_header = SelectContext {
            headers: Some(&headers),
            ..context()
        };
        let owner = pick(&pool, &with_header);
        for _ in 0..10 {
            assert_eq!(pick(&pool, &with_header), owner);
        }
        assert!(
            pool.select(&context()).is_some(),
            "fallback must pick something"
        );

        let mut config = group(Policy::Query, &[("a:1", 1), ("b:1", 1)]);
        config.key = Some("user".into());
        let pool = Pool::new("t", &config).unwrap();
        let uri: Uri = "/path?user=bob&x=1".parse().unwrap();
        let with_query = SelectContext {
            uri: Some(&uri),
            ..context()
        };
        let owner = pick(&pool, &with_query);
        for _ in 0..10 {
            assert_eq!(pick(&pool, &with_query), owner);
        }
    }

    #[test]
    fn nested_fallbacks_use_their_own_keys() {
        let fallback = |policy, key: Option<&str>, next: Option<Fallback>| Fallback {
            policy,
            choose: 2,
            key: key.map(Into::into),
            secret: None,
            fallback: next.map(Box::new),
        };
        let mut config = group(Policy::Header, &[("a:1", 1), ("b:1", 1), ("c:1", 1)]);
        config.key = Some("x-user".into());
        config.fallback = Some(fallback(
            Policy::Query,
            Some("user"),
            Some(fallback(Policy::First, None, None)),
        ));
        let pool = Pool::new("t", &config).unwrap();

        // No header, no query: the innermost `first` fallback decides.
        for _ in 0..5 {
            assert_eq!(pick(&pool, &context()), "a:1");
        }

        // No header, but the query fallback has its own key.
        let uri: Uri = "/?user=bob".parse().unwrap();
        let with_query = SelectContext {
            uri: Some(&uri),
            ..context()
        };
        let owner = pick(&pool, &with_query);
        for _ in 0..10 {
            assert_eq!(pick(&pool, &with_query), owner);
        }
    }

    #[test]
    fn cookie_fallback_sets_cookie_for_other_policies() {
        let mut config = group(Policy::Header, &[("a:1", 1), ("b:1", 1)]);
        config.key = Some("x-user".into());
        config.fallback = Some(Fallback {
            policy: Policy::Cookie,
            choose: 2,
            key: Some("sid".into()),
            secret: Some("s3cret".into()),
            fallback: None,
        });
        let pool = Pool::new("t", &config).unwrap();
        let selection = pool.select(&context()).unwrap();
        let cookie = selection.set_cookie.expect("cookie fallback sets a cookie");
        assert!(cookie.starts_with("sid="), "{cookie}");
    }

    #[test]
    fn cookie_policy_sets_and_honours_cookie() {
        let mut config = group(Policy::Cookie, &[("a:1", 1), ("b:1", 1)]);
        config.secret = Some("s3cret".into());
        let pool = Pool::new("t", &config).unwrap();

        let first = pool.select(&context()).unwrap();
        let set_cookie = first.set_cookie.expect("first request must get a cookie");
        assert!(set_cookie.starts_with("lb="));
        assert!(set_cookie.contains("; HttpOnly"), "{set_cookie}");
        assert!(
            !set_cookie.contains(first.upstream.address()),
            "address must not leak"
        );

        let pair = set_cookie.split(';').next().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("other=1; {pair}").parse().unwrap());
        let sticky = SelectContext {
            headers: Some(&headers),
            ..context()
        };
        for _ in 0..10 {
            let selection = pool.select(&sticky).unwrap();
            assert_eq!(selection.upstream.address(), first.upstream.address());
            assert!(selection.set_cookie.is_none());
        }
    }

    #[test]
    fn drained_and_maintenance_backends_take_no_new_requests() {
        for policy in [Policy::RoundRobin, Policy::LeastConn, Policy::IpHash] {
            let pool = Pool::new("t", &group(policy, &[("a:1", 1), ("b:1", 1)])).unwrap();
            assert!(pool.set_state("a:1", BackendState::Drain));
            for _ in 0..10 {
                assert_eq!(pick(&pool, &context()), "b:1", "{policy:?}");
            }
            assert!(pool.set_state("b:1", BackendState::Maintenance));
            assert!(pool.select(&context()).is_none(), "{policy:?}");
            assert!(!pool.is_available());

            assert!(pool.set_state("a:1", BackendState::Ready));
            assert_eq!(pick(&pool, &context()), "a:1", "{policy:?}");
        }

        let pool = Pool::new("t", &group(Policy::RoundRobin, &[("a:1", 1)])).unwrap();
        assert!(!pool.set_state("z:1", BackendState::Drain));
        let status = pool.status();
        assert_eq!(status.upstreams[0].state, BackendState::Ready);
        pool.set_state("a:1", BackendState::Drain);
        let status = pool.status();
        assert_eq!(status.upstreams[0].state, BackendState::Drain);
        assert!(status.upstreams[0].healthy);
        assert!(!status.upstreams[0].available);
    }

    #[test]
    fn drained_backend_keeps_its_sticky_sessions_until_maintenance() {
        let mut config = group(Policy::Cookie, &[("a:1", 1), ("b:1", 1)]);
        config.secret = Some("s3cret".into());
        let pool = Pool::new("t", &config).unwrap();
        let first = pool.select(&context()).unwrap();
        let address = first.upstream.address().to_owned();
        let pair = first.set_cookie.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            pair.split(';').next().unwrap().parse().unwrap(),
        );
        let sticky = SelectContext {
            headers: Some(&headers),
            ..context()
        };

        pool.set_state(&address, BackendState::Drain);
        assert_eq!(pool.select(&sticky).unwrap().upstream.address(), address);
        for _ in 0..10 {
            assert_ne!(pick(&pool, &context()), address, "new sessions avoid it");
        }

        pool.set_state(&address, BackendState::Maintenance);
        let moved = pool.select(&sticky).unwrap();
        assert_ne!(moved.upstream.address(), address);
        assert!(
            moved.set_cookie.is_some(),
            "the session moves to another backend"
        );
    }

    #[test]
    fn ready_again_ramps_up_with_slow_start() {
        let mut config = group(Policy::RoundRobin, &[("a:1", 1), ("b:1", 1)]);
        config.slow_start = Some(Duration::from_secs(3600));
        let pool = Pool::new("t", &config).unwrap();
        pool.set_state("a:1", BackendState::Maintenance);
        pool.set_state("a:1", BackendState::Ready);
        let to_a = (0..50).filter(|_| pick(&pool, &context()) == "a:1").count();
        assert!(
            to_a <= 3,
            "{to_a} of 50 requests went to the ramping backend"
        );
    }

    #[test]
    fn reload_keeps_operator_states() {
        let config = group(Policy::RoundRobin, &[("a:1", 1), ("b:1", 1)]);
        let old = Pool::new("t", &config).unwrap();
        old.set_state("a:1", BackendState::Drain);
        let new = Pool::new("t", &config).unwrap();
        new.inherit_states(&old);
        assert_eq!(new.upstreams()[0].state(), BackendState::Drain);
        assert_eq!(new.upstreams()[1].state(), BackendState::Ready);
    }

    #[test]
    fn reload_keeps_the_state_of_unchanged_members_only() {
        let config = |text: &str| -> UpstreamGroup { toml::from_str(text).unwrap() };
        let base = "backends = [\"a:1\", \"b:1\"]\nqueue_size = 5\n";
        let judged = "passive = { fail_duration = \"1h\" }\n\
                      circuit_breaker = { error_ratio = 0.5, min_requests = 1 }\n\
                      health = { interval = \"1m\" }\nmax_connections = 2\n";
        let old = Pool::new("t", &config(&format!("{base}{judged}"))).unwrap();
        let ejected = Arc::clone(&old.upstreams()[0]);
        let in_flight = ejected.start_request();
        ejected.record_failure();
        ejected.record_check(false, 1, 1);
        old.set_state("b:1", BackendState::Drain);
        let reloaded = |text: &str| {
            let new = Pool::new("t", &config(text)).unwrap();
            new.inherit_states(&old);
            new
        };

        // Where requests go is not how a backend does.
        for extra in ["", "policy = \"least_conn\"\nretries = 3\n"] {
            let new = reloaded(&format!("{base}{judged}{extra}"));
            let [a, b] = &new.upstreams()[..] else {
                panic!("two members");
            };
            assert!(!a.is_healthy());
            assert_eq!(a.circuit(), Some(CircuitState::Open));
            assert_eq!(
                (a.total_requests(), a.total_failures(), a.fails()),
                (1, 1, 1)
            );
            assert_eq!(a.active_requests(), 1);
            assert_eq!(b.state(), BackendState::Drain);
        }

        // Another weight, health check, limit or way to connect: afresh, but
        // for what the operator set.
        for text in [
            format!("{judged}backends = [{{ address = \"a:1\", weight = 2 }}, \"b:1\"]\n"),
            format!("{base}{}", judged.replace("1m", "2m")),
            format!("{base}{}", judged.replace("1h", "2h")),
            format!("{base}{}", judged.replace("0.5", "0.6")),
            format!("{base}{}", judged.replace("= 2", "= 3")),
            format!("{base}{judged}dial_timeout = \"1s\"\n"),
            format!("{base}{judged}tls = {{ insecure_skip_verify = true }}\n"),
            base.to_owned(),
        ] {
            let new = reloaded(&text);
            let [a, b] = &new.upstreams()[..] else {
                panic!("two members");
            };
            assert!(a.is_healthy(), "{text}");
            assert_eq!((a.total_requests(), a.active_requests()), (0, 0), "{text}");
            assert_eq!(b.state(), BackendState::Drain, "{text}");
        }
        drop(in_flight);
    }

    #[tokio::test]
    async fn requests_of_the_old_generation_make_room_in_the_queue_of_the_new_one() {
        let mut settings = group(Policy::RoundRobin, &[("a:1", 1)]);
        settings.max_connections = 1;
        settings.queue_size = 1;
        let old = Pool::new("t", &settings).unwrap();
        let (_, guard) = old.try_acquire(&context()).unwrap();
        let new = Pool::new("t", &settings).unwrap();
        new.inherit_states(&old);
        assert!(new.try_acquire(&context()).is_none(), "the backend is full");

        let context = context();
        let mut queued = std::pin::pin!(new.acquire(&context));
        let short = Duration::from_millis(20);
        assert!(tokio::time::timeout(short, &mut queued).await.is_err());
        drop(guard);
        let long = Duration::from_secs(5);
        let acquired = tokio::time::timeout(long, queued).await;
        assert!(acquired.expect("the release wakes the queue").is_some());
    }

    #[test]
    fn membership_changes_keep_state() {
        let pool = Pool::new("t", &group(Policy::RoundRobin, &[("a:1", 1)])).unwrap();
        let a = pool.upstreams()[0].clone();
        let _guard = a.start_request();

        pool.add(Backend::new("b:1")).unwrap();
        assert_eq!(
            pool.add(Backend::new("b:1")),
            Err(PoolError::AlreadyExists("b:1".into()))
        );
        assert_eq!(pool.upstreams()[0].active_requests(), 1);
        assert!(pool.remove("a:1"));
        assert!(!pool.remove("a:1"));
        assert_eq!(pick(&pool, &context()), "b:1");
        assert_eq!(pool.to_group().backends, vec![Backend::new("b:1")]);
    }

    #[test]
    fn empty_pool_selects_nothing() {
        let pool = Pool::new("t", &UpstreamGroup::default()).unwrap();
        assert!(pool.select(&context()).is_none());
    }

    fn breaker_pool(settings: CircuitBreaker) -> (Pool, Arc<Upstream>) {
        let mut group = group(Policy::First, &[("10.0.0.1:80", 1), ("10.0.0.2:80", 1)]);
        group.circuit_breaker = Some(settings);
        let pool = Pool::new("p", &group).unwrap();
        let first = Arc::clone(&pool.upstreams()[0]);
        (pool, first)
    }

    fn breaker(error_ratio: Option<f64>, latency: Option<Duration>) -> CircuitBreaker {
        CircuitBreaker {
            error_ratio,
            error_status: vec![crate::status::StatusMatcher::Class(5)],
            latency,
            latency_ratio: 0.5,
            window: Duration::from_secs(60),
            min_requests: 4,
            open_duration: Duration::from_millis(40),
        }
    }

    fn selected(pool: &Pool) -> String {
        let context = SelectContext::l4(IpAddr::from([127, 0, 0, 1]));
        pool.select(&context).unwrap().upstream.address().to_owned()
    }

    #[test]
    fn breaker_opens_on_error_ratio_and_recovers_through_half_open() {
        let (pool, first) = breaker_pool(breaker(Some(0.5), None));
        let fast = Duration::ZERO;

        // Three errors out of three: under `min_requests`, still closed.
        first.record_failure();
        first.record_response(503, fast);
        first.record_response(500, fast);
        assert_eq!(first.circuit(), Some(CircuitState::Closed));
        assert_eq!(selected(&pool), "10.0.0.1:80");

        first.record_response(200, fast);
        assert_eq!(first.circuit(), Some(CircuitState::Open));
        assert!(!first.is_healthy());
        assert_eq!(selected(&pool), "10.0.0.2:80");
        // Results of requests already in flight do not close it.
        first.record_response(200, fast);
        assert_eq!(first.circuit(), Some(CircuitState::Open));

        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(first.circuit(), Some(CircuitState::HalfOpen));
        assert_eq!(selected(&pool), "10.0.0.1:80");
        // One trial at a time.
        let trial = first.start_request();
        assert_eq!(selected(&pool), "10.0.0.2:80");

        // A failed trial reopens the breaker at once.
        first.record_response(502, fast);
        drop(trial);
        assert_eq!(first.circuit(), Some(CircuitState::Open));

        std::thread::sleep(Duration::from_millis(60));
        first.record_response(404, fast);
        assert_eq!(first.circuit(), Some(CircuitState::Closed));
        // The window starts again: old errors are forgotten.
        first.record_response(500, fast);
        first.record_response(200, fast);
        first.record_response(200, fast);
        first.record_response(200, fast);
        assert_eq!(first.circuit(), Some(CircuitState::Closed));
        assert_eq!(selected(&pool), "10.0.0.1:80");
    }

    #[test]
    fn breaker_open_for_ever_does_not_overflow() {
        let mut settings = breaker(Some(0.5), None);
        settings.open_duration = Duration::MAX;
        let (pool, first) = breaker_pool(settings);
        for _ in 0..4 {
            first.record_failure();
        }
        assert_eq!(first.circuit(), Some(CircuitState::Open));
        assert_eq!(selected(&pool), "10.0.0.2:80");
    }

    #[test]
    fn breaker_stays_closed_below_the_ratio_and_forgets_old_windows() {
        let mut settings = breaker(Some(0.5), None);
        settings.window = Duration::from_millis(40);
        let (_pool, first) = breaker_pool(settings);

        for status in [500, 200, 200, 200, 200, 200] {
            first.record_response(status, Duration::ZERO);
        }
        assert_eq!(first.circuit(), Some(CircuitState::Closed));

        first.record_failure();
        first.record_failure();
        first.record_failure();
        std::thread::sleep(Duration::from_millis(60));
        // The fourth error falls in a new window.
        first.record_failure();
        assert_eq!(first.circuit(), Some(CircuitState::Closed));
    }

    #[test]
    fn breaker_opens_on_latency() {
        let limit = Duration::from_millis(100);
        let (_pool, first) = breaker_pool(breaker(None, Some(limit)));

        // Errors alone do not open a latency breaker.
        for _ in 0..4 {
            first.record_response(500, limit);
        }
        assert_eq!(first.circuit(), Some(CircuitState::Closed));

        let slow = Duration::from_millis(101);
        for latency in [slow, slow, slow, slow] {
            first.record_response(200, latency);
        }
        assert_eq!(first.circuit(), Some(CircuitState::Open));

        // A slow trial reopens it.
        std::thread::sleep(Duration::from_millis(60));
        first.record_response(200, slow);
        assert_eq!(first.circuit(), Some(CircuitState::Open));
    }

    #[test]
    fn breaker_counts_connections_and_is_absent_without_settings() {
        let (_pool, first) = breaker_pool(breaker(Some(0.5), None));
        first.record_success();
        first.record_success();
        first.record_success();
        first.record_failure();
        assert_eq!(first.circuit(), Some(CircuitState::Closed));
        first.record_failure();
        first.record_failure();
        assert_eq!(first.circuit(), Some(CircuitState::Open));

        let pool = Pool::new("p", &group(Policy::First, &[("10.0.0.1:80", 1)])).unwrap();
        let plain = &pool.upstreams()[0];
        for _ in 0..20 {
            plain.record_failure();
        }
        assert_eq!(plain.circuit(), None);
        assert!(plain.is_healthy());
    }

    fn slow_start_pool(policy: Policy, slow_start: Duration) -> Pool {
        let mut group = group(policy, &[("10.0.0.1:80", 1), ("10.0.0.2:80", 1)]);
        group.slow_start = Some(slow_start);
        group.passive = Some(PassiveHealth {
            fail_duration: Duration::from_millis(40),
            max_fails: 1,
            unhealthy_status: Vec::new(),
            unhealthy_latency: None,
            unhealthy_request_count: 0,
        });
        Pool::new("p", &group).unwrap()
    }

    /// Requests out of 1000 that go to `address`.
    fn picks_of(pool: &Pool, address: &str) -> usize {
        (0..1000).filter(|_| selected(pool) == address).count()
    }

    #[test]
    fn slow_start_ramps_up_added_backends() {
        let long = Duration::from_secs(3600);
        for policy in [
            Policy::RoundRobin,
            Policy::WeightedRoundRobin,
            Policy::Random,
            Policy::RandomChoose,
            Policy::LeastConn,
            Policy::First,
        ] {
            let pool = slow_start_pool(policy, long);
            // Members at startup take their full share at once.
            for upstream in pool.upstreams() {
                assert!(upstream.ramp_admits());
            }

            // Busy old members, so load aware policies would favour the new one.
            let _busy: Vec<RequestGuard> = pool
                .upstreams()
                .iter()
                .map(Upstream::start_request)
                .collect();
            pool.add(Backend::new("10.0.0.3:80")).unwrap();
            assert_eq!(picks_of(&pool, "10.0.0.3:80"), 0, "{policy:?}");

            // Without slow start the new member gets traffic at once.
            let plain = Pool::new("p", &group(policy, &[("10.0.0.1:80", 1)])).unwrap();
            let _busy = plain.upstreams()[0].start_request();
            plain.add(Backend::new("10.0.0.3:80")).unwrap();
            if policy != Policy::First {
                assert!(picks_of(&plain, "10.0.0.3:80") > 100, "{policy:?}");
            }
        }

        // Members found by DNS ramp up as well.
        let pool = slow_start_pool(Policy::RoundRobin, long);
        pool.sync_dynamic(vec![Backend::new("10.0.1.1:80")]);
        assert_eq!(picks_of(&pool, "10.0.1.1:80"), 0);
    }

    #[test]
    fn slow_start_share_grows_with_time_and_ends() {
        let pool = slow_start_pool(Policy::RoundRobin, Duration::from_secs(10));
        pool.add(Backend::new("10.0.0.3:80")).unwrap();
        let added = Arc::clone(&pool.upstreams()[2]);
        let ramp = added.ramp.as_ref().unwrap();

        // Half way: half of its round robin share of 1000 / 3.
        *ramp.started.lock().unwrap() = Instant::now() - Duration::from_secs(5);
        let picks = picks_of(&pool, "10.0.0.3:80");
        assert!((100..240).contains(&picks), "{picks}");

        *ramp.started.lock().unwrap() = Instant::now() - Duration::from_secs(10);
        assert!((330..=334).contains(&picks_of(&pool, "10.0.0.3:80")));
        assert!(!ramp.ramping.load(Ordering::Relaxed));
    }

    #[test]
    fn slow_start_still_serves_when_only_ramping_members_are_left() {
        let pool = slow_start_pool(Policy::RoundRobin, Duration::from_secs(3600));
        pool.remove("10.0.0.1:80");
        pool.remove("10.0.0.2:80");
        pool.add(Backend::new("10.0.0.3:80")).unwrap();
        assert_eq!(picks_of(&pool, "10.0.0.3:80"), 1000);
    }

    #[test]
    fn slow_start_ramps_up_recovered_backends() {
        let long = Duration::from_secs(3600);

        // Active health checks.
        let pool = slow_start_pool(Policy::RoundRobin, long);
        let second = Arc::clone(&pool.upstreams()[1]);
        assert_eq!(second.record_check(false, 1, 1), Some(false));
        assert_eq!(picks_of(&pool, "10.0.0.2:80"), 0);
        assert_eq!(second.record_check(true, 1, 1), Some(true));
        assert!(second.is_available());
        assert_eq!(picks_of(&pool, "10.0.0.2:80"), 0);

        // Passive health checks, once the failure expires.
        let pool = slow_start_pool(Policy::RoundRobin, long);
        let second = Arc::clone(&pool.upstreams()[1]);
        second.record_failure();
        assert!(!second.is_healthy());
        std::thread::sleep(Duration::from_millis(60));
        assert!(second.is_healthy());
        assert_eq!(picks_of(&pool, "10.0.0.2:80"), 0);

        // Circuit breaker, after a good trial request.
        let mut group = group(
            Policy::RoundRobin,
            &[("10.0.0.1:80", 1), ("10.0.0.2:80", 1)],
        );
        group.slow_start = Some(long);
        group.circuit_breaker = Some(breaker(Some(0.5), None));
        let pool = Pool::new("p", &group).unwrap();
        let second = Arc::clone(&pool.upstreams()[1]);
        for _ in 0..4 {
            second.record_failure();
        }
        assert_eq!(second.circuit(), Some(CircuitState::Open));
        std::thread::sleep(Duration::from_millis(60));
        // The half open trial is not held back by slow start.
        assert!(picks_of(&pool, "10.0.0.2:80") > 0);
        second.record_response(200, Duration::ZERO);
        assert_eq!(second.circuit(), Some(CircuitState::Closed));
        assert_eq!(picks_of(&pool, "10.0.0.2:80"), 0);
    }

    #[test]
    fn dns_members_get_the_scheme_of_the_pool() {
        let addresses = |pool: &Pool| -> Vec<String> {
            pool.upstreams()
                .iter()
                .map(|upstream| upstream.address().to_owned())
                .collect()
        };
        let config = |backends: &str| {
            let text = format!(
                "[upstream.p]\nbackends = [{backends}]\ndynamic = {{ srv = \"_a._tcp.x.test\" }}\n"
            );
            let config = crate::config::Config::from_toml(&text).expect("valid config");
            Pool::new("p", &config.upstreams["p"]).expect("valid pool")
        };
        let found = || vec![Backend::new("s:1")];

        let secure = config("\"https://a\"");
        secure.sync_dynamic(found());
        assert_eq!(addresses(&secure), ["https://a", "https://s:1"]);
        // The same answer again changes nothing, and the scheme outlives
        // the backend it comes from.
        let member = Arc::clone(&secure.upstreams()[1]);
        assert!(secure.remove("https://a"));
        secure.sync_dynamic(found());
        assert!(Arc::ptr_eq(&member, &secure.upstreams()[0]));
        secure.sync_dynamic(Vec::new());
        assert!(secure.add(Backend::new("b:1")).is_err());
        secure.sync_dynamic(found());
        assert_eq!(addresses(&secure), ["https://s:1"]);
        assert!(secure.to_group().tls.is_none());

        // A reload that adds or removes the scheme.
        let plain = config("");
        plain.inherit_dynamic(&secure);
        assert_eq!(addresses(&plain), ["s:1"]);
        let secure = config("\"https://a\"");
        secure.inherit_dynamic(&plain);
        assert_eq!(addresses(&secure), ["https://a", "https://s:1"]);

        // The first `https://` backend added live.
        let empty = config("");
        empty.add(Backend::new("https://a")).expect("empty pool");
        empty.sync_dynamic(found());
        assert_eq!(addresses(&empty), ["https://a", "https://s:1"]);
    }

    #[test]
    fn https_backend_added_live_needs_what_the_configuration_needs() {
        for (settings, message) in [
            ("dynamic = { a = \"x.test:80\" }", "tls.server_name"),
            ("health = { grpc = true }", "h2c = true"),
        ] {
            let text = format!("[upstream.p]\nbackends = []\n{settings}\n");
            let config = crate::config::Config::from_toml(&text).expect("valid config");
            let pool = Pool::new("p", &config.upstreams["p"]).expect("valid pool");
            let err = pool.add(Backend::new("https://a")).unwrap_err().to_string();
            assert!(err.contains(message), "{err}");
            assert!(pool.add(Backend::new("a:1")).is_ok());
        }
    }

    #[test]
    fn udp_pools_take_no_encrypted_backends() {
        for backends in [&[("10.0.0.1:53", 1)][..], &[]] {
            let settings = group(Policy::RoundRobin, backends);
            let pool = Pool::new("dns", &settings).unwrap().for_udp();
            for address in ["https://10.0.0.2:53", "unix//run/dns.sock"] {
                let err = pool.add(Backend::new(address)).unwrap_err().to_string();
                assert!(err.contains("used by udp servers"), "{err}");
            }
            pool.add(Backend::new("10.0.0.2:53")).unwrap();
        }
    }
}
