//! Automatic HTTPS: obtains and renews the certificates of `tls = "auto"`
//! servers with ACME HTTP-01, TLS-ALPN-01 or DNS-01 (`[acme] challenge`) and
//! swaps them into the TLS listeners.
//!
//! Files under `[acme] storage`, all written with mode 0600 in 0700
//! directories on unix:
//!
//! ```text
//! accounts/<CA>.json        account credentials
//! <CA>/<domain>/cert.pem    certificate chain
//! <CA>/<domain>/key.pem     private key
//! <CA>/<domain>/failed.json last failed order, until one succeeds
//! ```
//!
//! `<CA>` is the `ca` URL without `https://`, every character other than
//! letters, digits, `.` and `-` replaced by `_`. `<domain>` of a wildcard
//! `*.example.com` is `wildcard_.example.com`. Certificates are kept per CA,
//! so switching `ca` (staging to production) obtains new ones instead of
//! serving the old CA's.
//!
//! On start the stored certificates go into the resolvers right away. A
//! background task then obtains the missing ones and the ones expiring
//! within `renew_before` or whose renewal window has started according to
//! the CA (ARI), and checks again every day.
//!
//! Issuance state is process wide, so it survives reloads: an order runs in
//! a detached task (with a deadline) that a reload does not abort, a name is
//! never ordered twice at once, and a name whose order failed at a CA waits
//! before the next one there, whichever generation asks: [`RETRY_INTERVAL`]
//! after the first failure, twice as long after each next one, at most
//! [`MAX_RETRY_INTERVAL`], until an order succeeds. The last failed order is
//! stored, so a restart waits too. An administrator who asks for a renewal
//! ([`Manager::renew`]) does not wait: that is one order, not a loop. A CA that cannot be reached is tried again
//! sooner, see [`UNREACHABLE_INTERVAL`], and nothing is stored for it.
//! Rounds that stop before contacting the CA (port or storage problems)
//! start no backoff. The generation that did not order a certificate picks it
//! up from the storage. The challenge-only listener is process wide too; a
//! reload that puts a server on its port closes it first, and opens it again
//! if the new configuration does not start.
//!
//! Up to [`PARALLEL_ORDERS`] orders of a round run at the same time. Nothing
//! is ordered while the storage cannot be written. A certificate that cannot
//! be stored after all is served from memory, by later generations too, and
//! stored as soon as that works.
//!
//! TLS-ALPN-01 needs no port of its own: the TLS listeners of the
//! `tls = "auto"` servers answer a handshake with ALPN `acme-tls/1` with the
//! pending challenge certificate of the name and close the connection.
//!
//! DNS-01 needs no port either: the TXT record `_acme-challenge.NAME` is
//! created at the DNS provider of `[acme.dns]` (see [`crate::dns01`]), the
//! order waits `propagation_wait` and the record is deleted when the
//! validation ends, however it ends. It is the only challenge for wildcard
//! names. DNS-01 orders of the whole process run one at a time, because a
//! wildcard and its base name are validated at the same record name. A
//! daemon that stops ends its DNS-01 orders and waits for them to delete
//! their record, see [`finish`]; the next process orders again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::fs;
use std::io;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use hyper::Method;
use hyper::header;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, CertificateIdentifier, ChallengeType,
    ExternalAccountKey, Identifier, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use rxh_core::config::{self, AcmeChallenge, AcmeDns, Config, Protocol, Tls};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::sign::CertifiedKey;

use crate::dns01;
use crate::http::body;
use crate::http::response::{self, BoxResponse};
use crate::master::Master;
use crate::tls::CertResolver;

/// Path prefix of HTTP-01 challenge requests.
const CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";

/// Time between two renewal checks.
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Time before retrying a name after a failed issuance, well under the CA
/// rate limits for failed validations.
const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Longest time between two failed orders for a name.
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Time before trying again a CA that could not be reached: no order was
/// made, so no rate limit is at stake. Doubled after each time in a row.
const UNREACHABLE_INTERVAL: Duration = Duration::from_secs(30);

/// Longest time between two attempts to reach a CA.
const MAX_UNREACHABLE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Time between attempts to store a certificate that is only in memory.
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

/// Most orders of one round running at the same time, so that a name whose
/// validation hangs does not hold up the others.
const PARALLEL_ORDERS: usize = 4;

/// Time between checks while another generation's order for a name runs.
const IN_FLIGHT_POLL: Duration = Duration::from_secs(10);

/// Upper bound for loading or registering the account.
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound for each question about the renewal window (ARI).
const ARI_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest wait of a stopping daemon without `grace_period` for its DNS-01
/// orders to delete their records.
const WITHDRAW_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound for one issuance, network included.
const ISSUE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Pending HTTP-01 tokens and their key authorizations. Process wide, so
/// every listener of every generation answers them; tokens are unique.
static CHALLENGES: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(RwLock::default);

/// ALPN protocol of a TLS-ALPN-01 validation handshake (RFC 8737).
pub(crate) const TLS_ALPN_PROTOCOL: &[u8] = b"acme-tls/1";

/// Pending TLS-ALPN-01 challenge certificates by lowercase name. Process
/// wide, like [`CHALLENGES`].
static TLS_CHALLENGES: LazyLock<RwLock<HashMap<String, Arc<CertifiedKey>>>> =
    LazyLock::new(RwLock::default);

/// Held by the DNS-01 order that has records published.
static DNS_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Orders in flight and recent failures, by name, for every generation.
static ISSUANCE: LazyLock<Mutex<Issuance>> = LazyLock::new(Mutex::default);

/// The challenge-only listener, shared by the rounds of every generation.
static CHALLENGE_LISTENER: LazyLock<Mutex<Weak<ChallengeListener>>> = LazyLock::new(Mutex::default);

/// Answers `GET /.well-known/acme-challenge/TOKEN` for a pending token, or
/// returns `None` to let the request be routed normally.
pub(crate) fn challenge_response(method: &Method, path: &str) -> Option<BoxResponse> {
    if method != Method::GET {
        return None;
    }
    let token = path.strip_prefix(CHALLENGE_PREFIX)?;
    let key_authorization = CHALLENGES
        .read()
        .expect("nothing panics while holding the challenge lock")
        .get(token)?
        .clone();
    let mut response = hyper::Response::new(body::full(key_authorization));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain"),
    );
    Some(response)
}

/// The certificate a TLS-ALPN-01 validation handshake for `name` gets, if a
/// challenge is pending for it.
pub(crate) fn challenge_certificate(name: &str) -> Option<Arc<CertifiedKey>> {
    TLS_CHALLENGES
        .read()
        .expect("nothing panics while holding the challenge lock")
        .get(&name.to_ascii_lowercase())
        .cloned()
}

/// Self-signed TLS-ALPN-01 certificate for `name`: the name as its only
/// SAN and the critical `acmeIdentifier` extension holding `digest`, the
/// SHA-256 of the key authorization (RFC 8737, section 3).
fn challenge_certified_key(
    domain: &Domain,
    digest: &[u8],
) -> Result<Arc<CertifiedKey>, Box<dyn std::error::Error>> {
    let mut params = rcgen::CertificateParams::new(vec![domain.name.clone()])?;
    params.custom_extensions = vec![rcgen::CustomExtension::new_acme_identifier(digest)];
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    let resolver = domain.resolvers.first().ok_or("the name has no listener")?;
    // Not `CertResolver::certified_key`: its check that key and certificate
    // match rejects the critical extension.
    let key = PrivateKeyDer::try_from(key.serialize_der())?;
    let key = resolver.provider().key_provider.load_private_key(key)?;
    Ok(Arc::new(CertifiedKey::new(vec![cert.der().clone()], key)))
}

/// Challenge answers published while an order runs, withdrawn when dropped.
#[derive(Default)]
struct Published {
    /// HTTP-01 tokens.
    tokens: Vec<String>,
    /// Names with a TLS-ALPN-01 certificate.
    names: Vec<String>,
    /// DNS-01 TXT records and the provider settings they were created with.
    records: Vec<(AcmeDns, dns01::Record)>,
    /// The record being created. An order that is stopped meanwhile cannot
    /// tell whether the provider has it: the task goes on.
    creating: Option<(AcmeDns, JoinHandle<Result<dns01::Record, String>>)>,
}

impl Published {
    fn add(&mut self, token: String, key_authorization: String) {
        CHALLENGES
            .write()
            .expect("nothing panics while holding the challenge lock")
            .insert(token.clone(), key_authorization);
        self.tokens.push(token);
    }

    fn add_certificate(&mut self, name: &str, certificate: Arc<CertifiedKey>) {
        TLS_CHALLENGES
            .write()
            .expect("nothing panics while holding the challenge lock")
            .insert(name.to_owned(), certificate);
        self.names.push(name.to_owned());
    }

    /// Creates the TXT record `name` with `value`.
    async fn create_record(
        &mut self,
        dns: &AcmeDns,
        name: &str,
        value: &str,
    ) -> Result<(), String> {
        let task = {
            let (dns, name, value) = (dns.clone(), name.to_owned(), value.to_owned());
            tokio::task::spawn(async move { dns01::publish(&dns, &name, &value).await })
        };
        let (_, task) = self.creating.insert((dns.clone(), task));
        let created = task.await;
        self.creating = None;
        let record = created.map_err(|err| err.to_string())??;
        self.records.push((dns.clone(), record));
        Ok(())
    }

    /// Deletes the DNS-01 records now. What is left when the order is
    /// cancelled is deleted by a task started on drop.
    async fn withdraw_records(&mut self) {
        withdraw(self.creating.take(), std::mem::take(&mut self.records)).await;
    }
}

/// Deletes `records`, and the one `creating` once it is there.
async fn withdraw(
    creating: Option<(AcmeDns, JoinHandle<Result<dns01::Record, String>>)>,
    mut records: Vec<(AcmeDns, dns01::Record)>,
) {
    if let Some((dns, task)) = creating
        && let Ok(Ok(record)) = task.await
    {
        records.push((dns, record));
    }
    for (dns, record) in records {
        if let Err(err) = dns01::withdraw(&dns, &record).await {
            error!(
                "ACME => Deleting a DNS-01 record at {}: {err}",
                dns.provider
            );
        }
    }
}

impl Drop for Published {
    fn drop(&mut self) {
        if !self.tokens.is_empty() {
            let mut challenges = CHALLENGES
                .write()
                .expect("nothing panics while holding the challenge lock");
            for token in &self.tokens {
                challenges.remove(token);
            }
        }
        if !self.names.is_empty() {
            let mut challenges = TLS_CHALLENGES
                .write()
                .expect("nothing panics while holding the challenge lock");
            for name in &self.names {
                challenges.remove(name);
            }
        }
        if (!self.records.is_empty() || self.creating.is_some())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            // Not a `Published`: a runtime that is shutting down drops the
            // task at once, which would end up here again, without end.
            let records = std::mem::take(&mut self.records);
            runtime.spawn(withdraw(self.creating.take(), records));
        }
    }
}

/// Ends the DNS-01 orders of the managers with this `stopping` and waits
/// until they have deleted their records, at most until `deadline`, the end
/// of `grace_period`.
pub(crate) async fn finish(stopping: &watch::Sender<bool>, deadline: Option<tokio::time::Instant>) {
    stopping.send_replace(true);
    let deadline = deadline.unwrap_or_else(|| tokio::time::Instant::now() + WITHDRAW_TIMEOUT);
    // Each running order has a receiver.
    let ended = tokio::time::timeout_at(deadline, stopping.closed()).await;
    if ended.is_err() {
        warn!(
            "ACME => Stopping before a DNS-01 record is deleted: look for TXT records named \
             _acme-challenge at the DNS provider"
        );
    }
}

/// Issuance history of the names, see the module documentation.
#[derive(Default)]
struct Issuance {
    names: HashMap<String, Attempt>,
}

#[derive(Default)]
struct Attempt {
    /// Per name, whatever the CA: two orders would race on the same files.
    in_flight: bool,
    /// The last failed orders. The backoff only applies to their CA, so
    /// switching `ca` retries at once.
    failed: Option<Failure>,
    /// Why the last attempt obtained nothing, until the next one starts.
    error: Option<String>,
    /// The certificate in use, while it could not be stored.
    unsaved: Option<Unsaved>,
}

/// A certificate that is only in memory. Not `Debug`: it holds the key.
#[derive(Clone)]
struct Unsaved {
    /// CA directory URL.
    ca: String,
    cert: Vec<u8>,
    key: Vec<u8>,
    /// Why it is not stored.
    error: String,
}

#[derive(Debug)]
struct Failure {
    /// CA directory URL.
    ca: String,
    /// Earliest time of the next order.
    until: Instant,
    /// Failed orders in a row at `ca`.
    count: u32,
    /// Times in a row that `ca` could not be reached since then.
    unreachable: u32,
}

/// Contents of `failed.json`: a [`Failure`] for the next process.
#[derive(Debug, Serialize, Deserialize)]
struct SavedFailure {
    /// CA directory URL.
    ca: String,
    /// Failed orders in a row at `ca`.
    count: u32,
    /// Earliest time of the next order, in seconds since the Unix epoch.
    retry_at: u64,
    /// Why the last order failed.
    error: String,
}

/// `first`, doubled for each failure in a row after the first one, at most
/// `longest`.
fn backoff(first: Duration, longest: Duration, count: u32) -> Duration {
    let doublings = count.saturating_sub(1).min(16);
    first.saturating_mul(1 << doublings).min(longest)
}

/// Seconds since the Unix epoch.
fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Answer of [`Issuance::claim`].
#[derive(Debug, PartialEq, Eq)]
enum Claim {
    /// The caller orders the certificate and must call
    /// [`Issuance::finish`].
    Granted,

    /// Another order for the name is running.
    InFlight,

    /// The last order at this CA failed; the next one may start after this
    /// time.
    BackingOff(Duration),
}

/// How a granted claim ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// Certificate installed: clears the backoff.
    Succeeded,

    /// The CA was contacted and the order failed: starts the backoff.
    Failed,

    /// The CA could not be reached, so nothing was ordered: starts the
    /// shorter backoff.
    Unreachable,

    /// Stopped before contacting the CA (configuration, local port or
    /// storage problem): leaves the backoff as it was.
    NotAttempted,
}

/// Why no certificate was obtained.
#[derive(Debug)]
struct Stopped {
    outcome: Outcome,
    error: String,
}

impl Stopped {
    fn not_attempted(error: String) -> Self {
        Self {
            outcome: Outcome::NotAttempted,
            error,
        }
    }

    /// For a request made before anything is ordered. In those,
    /// `instant_acme` reports the errors of the connection as `Other`.
    fn before_order(err: &instant_acme::Error) -> Self {
        let outcome = match err {
            instant_acme::Error::Other(_) | instant_acme::Error::Hyper(_) => Outcome::Unreachable,
            _ => Outcome::Failed,
        };
        // The error of the HTTP client only names its cause as a source.
        let mut error = err.to_string();
        let mut source = std::error::Error::source(err);
        while let Some(cause) = source {
            error = format!("{error}: {cause}");
            source = cause.source();
        }
        Self { outcome, error }
    }
}

impl From<String> for Stopped {
    fn from(error: String) -> Self {
        Self {
            outcome: Outcome::Failed,
            error,
        }
    }
}

impl From<&str> for Stopped {
    fn from(error: &str) -> Self {
        Self::from(error.to_owned())
    }
}

impl Issuance {
    fn claim(&mut self, name: &str, ca: &str, now: Instant) -> Claim {
        let attempt = self.names.entry(name.to_owned()).or_default();
        if attempt.in_flight {
            return Claim::InFlight;
        }
        if let Some(failure) = &attempt.failed
            && failure.ca == ca
        {
            let left = failure.until.saturating_duration_since(now);
            if !left.is_zero() {
                return Claim::BackingOff(left);
            }
        }
        attempt.in_flight = true;
        attempt.error = None;
        Claim::Granted
    }

    /// Ends the wait after the last failed order of `name`. How many failed
    /// stays, so the wait after another failure is not short again.
    fn end_wait(&mut self, name: &str, now: Instant) {
        let attempt = self.names.get_mut(name);
        if let Some(failure) = attempt.and_then(|attempt| attempt.failed.as_mut()) {
            failure.until = now;
        }
    }

    fn finish(&mut self, name: &str, ca: &str, outcome: Outcome, now: Instant) {
        let attempt = self.names.entry(name.to_owned()).or_default();
        attempt.in_flight = false;
        if matches!(outcome, Outcome::Failed | Outcome::Unreachable) && attempt.error.is_none() {
            attempt.error = Some(String::from("stopped before it finished"));
        }
        let (count, unreachable) = match &attempt.failed {
            Some(failure) if failure.ca == ca => (failure.count, failure.unreachable),
            Some(_) | None => (0, 0),
        };
        let (count, unreachable, delay) = match outcome {
            Outcome::Succeeded => {
                attempt.failed = None;
                return;
            }
            Outcome::NotAttempted => return,
            Outcome::Failed => {
                let count = count.saturating_add(1);
                (count, 0, backoff(RETRY_INTERVAL, MAX_RETRY_INTERVAL, count))
            }
            Outcome::Unreachable => {
                let times = unreachable.saturating_add(1);
                let delay = backoff(UNREACHABLE_INTERVAL, MAX_UNREACHABLE_INTERVAL, times);
                (count, times, delay)
            }
        };
        attempt.failed = Some(Failure {
            ca: ca.to_owned(),
            until: now + delay,
            count,
            unreachable,
        });
    }

    /// The last failure of `name`, for the next process.
    fn saved(&self, name: &str, now: Instant, clock: SystemTime) -> Option<SavedFailure> {
        let attempt = self.names.get(name)?;
        let failure = attempt.failed.as_ref()?;
        Some(SavedFailure {
            ca: failure.ca.clone(),
            count: failure.count,
            retry_at: unix_seconds(clock + failure.until.saturating_duration_since(now)),
            error: attempt.error.clone().unwrap_or_default(),
        })
    }

    /// Takes in what an earlier process saved about `name`, unless this one
    /// knows better. The wait is never longer than the one the failure
    /// started, whatever the clock did in between.
    fn restore(&mut self, name: &str, saved: SavedFailure, now: Instant, clock: SystemTime) {
        let attempt = self.names.entry(name.to_owned()).or_default();
        let known = attempt.failed.as_ref();
        if attempt.in_flight || known.is_some_and(|failure| failure.ca == saved.ca) {
            return;
        }
        let left = Duration::from_secs(saved.retry_at.saturating_sub(unix_seconds(clock)));
        let longest = backoff(RETRY_INTERVAL, MAX_RETRY_INTERVAL, saved.count);
        attempt.failed = Some(Failure {
            ca: saved.ca,
            until: now + left.min(longest),
            count: saved.count,
            unreachable: 0,
        });
        attempt.error = Some(saved.error);
    }

    /// Time until `name` may be tried again, if its last attempt failed.
    fn retry_in(&self, name: &str, now: Instant) -> Option<Duration> {
        let attempt = self.names.get(name)?;
        attempt.error.as_ref()?;
        let failure = attempt.failed.as_ref();
        Some(failure.map_or(RETRY_INTERVAL, |failure| {
            failure.until.saturating_duration_since(now)
        }))
    }

    fn in_flight(&self, name: &str) -> bool {
        self.names
            .get(name)
            .is_some_and(|attempt| attempt.in_flight)
    }

    /// The certificate of `name` from `ca` that is not stored, if any.
    fn unsaved(&self, name: &str, ca: &str) -> Option<&Unsaved> {
        let unsaved = self.names.get(name)?.unsaved.as_ref()?;
        (unsaved.ca == ca).then_some(unsaved)
    }

    fn set_unsaved(&mut self, name: &str, unsaved: Option<Unsaved>) {
        self.names.entry(name.to_owned()).or_default().unsaved = unsaved;
    }

    /// Remembers why the running attempt for `name` fails.
    fn note_error(&mut self, name: &str, error: &str) {
        self.names.entry(name.to_owned()).or_default().error = Some(error.to_owned());
    }

    fn status(&self, name: &str, served: bool, now: Instant) -> NameStatus {
        let attempt = self.names.get(name);
        let error = attempt.and_then(|attempt| {
            let unsaved = attempt.unsaved.as_ref().map(|unsaved| &unsaved.error);
            attempt.error.as_ref().or(unsaved).cloned()
        });
        let state = if attempt.is_some_and(|attempt| attempt.in_flight) {
            NameState::Ordering
        } else if error.is_some() {
            NameState::Failed
        } else if served {
            NameState::Valid
        } else {
            NameState::Waiting
        };
        let retry_in_seconds = attempt
            .and_then(|attempt| attempt.failed.as_ref())
            .filter(|_| state == NameState::Failed)
            .map(|failure| failure.until.saturating_duration_since(now).as_secs());
        NameStatus {
            name: name.to_owned(),
            state,
            served,
            error,
            retry_in_seconds,
        }
    }
}

/// Where the certificate of one `tls = "auto"` name stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum NameState {
    /// A certificate is served and nothing is going on.
    Valid,

    /// No certificate yet and no order started.
    Waiting,

    /// An order is running.
    Ordering,

    /// The last order, the preparation for it or storing its certificate
    /// failed.
    Failed,
}

/// One name of `GET /acme`.
#[derive(Debug, Serialize)]
pub(crate) struct NameStatus {
    name: String,
    state: NameState,
    /// Whether handshakes for the name get a certificate: a failed or
    /// running renewal keeps the previous one.
    served: bool,
    error: Option<String>,
    /// Shortest time until the next order after a failed one.
    retry_in_seconds: Option<u64>,
}

/// State of every `tls = "auto"` name of the listeners of `resolvers`, by
/// name.
pub(crate) fn statuses<'a>(
    resolvers: impl Iterator<Item = &'a Arc<CertResolver>>,
) -> Vec<NameStatus> {
    let mut names: BTreeMap<String, bool> = BTreeMap::new();
    for resolver in resolvers {
        for name in resolver.reserved() {
            let served = resolver.select(Some(&name)).is_some();
            *names.entry(name).or_insert(true) &= served;
        }
    }
    let issuance = issuance();
    let now = Instant::now();
    names
        .iter()
        .map(|(name, served)| issuance.status(name, *served, now))
        .collect()
}

fn issuance() -> MutexGuard<'static, Issuance> {
    ISSUANCE
        .lock()
        .expect("nothing panics while holding the issuance lock")
}

/// A granted claim on the global [`ISSUANCE`]; finishes it when dropped
/// with `outcome`, a failure unless changed.
struct ClaimGuard {
    name: String,
    ca: String,
    outcome: Outcome,
}

impl ClaimGuard {
    fn set_outcome(&mut self, outcome: Outcome) {
        self.outcome = outcome;
    }

    fn stop(&mut self, stopped: &Stopped) {
        issuance().note_error(&self.name, &stopped.error);
        self.outcome = stopped.outcome;
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        issuance().finish(&self.name, &self.ca, self.outcome, Instant::now());
    }
}

/// Certificate files of `[acme] storage` for one CA, see the module
/// documentation.
#[derive(Debug, Clone)]
struct Storage {
    root: PathBuf,
    /// `<CA>` of the module documentation.
    ca_name: String,
}

impl Storage {
    fn new(root: PathBuf, ca: &str) -> Self {
        let ca_name = ca
            .trim_start_matches("https://")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Self { root, ca_name }
    }

    /// Directory of `domain`, refusing names that are not domain names so a
    /// name can never escape `root`. A wildcard gets a name that every file
    /// system accepts.
    fn domain_dir(&self, domain: &str) -> io::Result<PathBuf> {
        let (base, dir) = match domain.strip_prefix("*.") {
            Some(base) => (base, format!("wildcard_.{base}")),
            None => (domain, domain.to_owned()),
        };
        config::validate_domain(base).map_err(io::Error::other)?;
        Ok(self.root.join(&self.ca_name).join(dir))
    }

    fn account_path(&self) -> PathBuf {
        self.root
            .join("accounts")
            .join(format!("{}.json", self.ca_name))
    }

    /// Certificate chain and key of `domain`, if both files exist.
    fn load(&self, domain: &str) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let dir = self.domain_dir(domain)?;
        Ok((
            fs::read(dir.join("cert.pem"))?,
            fs::read(dir.join("key.pem"))?,
        ))
    }

    fn save(&self, domain: &str, cert_pem: &[u8], key_pem: &[u8]) -> io::Result<()> {
        let dir = self.domain_dir(domain)?;
        write_private(&dir.join("key.pem"), key_pem)?;
        write_private(&dir.join("cert.pem"), cert_pem)
    }

    /// Fails if a certificate of `domain`, or the account when there is none
    /// yet, could not be stored.
    fn check_writable(&self, domain: &str) -> io::Result<()> {
        let account = self.account_path();
        let accounts = account.parent().filter(|_| !account.exists());
        let domain = self.domain_dir(domain)?;
        for dir in accounts.into_iter().chain([domain.as_path()]) {
            let probe = dir.join("write-test");
            // As much as a certificate chain, to notice a full disk.
            write_private(&probe, &[0; 16 * 1024])
                .and_then(|()| fs::remove_file(&probe))
                .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", dir.display())))?;
        }
        Ok(())
    }

    fn failure_path(&self, domain: &str) -> io::Result<PathBuf> {
        Ok(self.domain_dir(domain)?.join("failed.json"))
    }

    /// The last failed order for `domain`, `None` if there is none.
    fn load_failure(&self, domain: &str) -> io::Result<Option<SavedFailure>> {
        match fs::read(self.failure_path(domain)?) {
            Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn save_failure(&self, domain: &str, failure: &SavedFailure) -> io::Result<()> {
        write_private(&self.failure_path(domain)?, &serde_json::to_vec(failure)?)
    }

    fn clear_failure(&self, domain: &str) -> io::Result<()> {
        match fs::remove_file(self.failure_path(domain)?) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
    }
}

/// Writes `contents` through a temporary file and a rename, creating the
/// parent directories. Owner only permissions on unix. The temporary name is
/// unique, so concurrent writers never mix their contents.
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or(Path::new("."));
    let mut dirs = fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
    dirs.create(parent)?;

    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}.{unique}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Expiry of the first certificate of a PEM chain.
fn not_after(cert_pem: &[u8]) -> Option<SystemTime> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(cert_pem).ok()?;
    let certificate = pem.parse_x509().ok()?;
    let seconds = u64::try_from(certificate.validity().not_after.timestamp()).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
}

/// True if a certificate must be obtained: there is none, it cannot be
/// parsed, or it expires within `renew_before` of `now`.
fn renewal_due(cert_pem: Option<&[u8]>, now: SystemTime, renew_before: Duration) -> bool {
    match cert_pem.and_then(not_after) {
        Some(expiry) => expiry <= now + renew_before,
        None => true,
    }
}

/// One certified name and the listeners that serve it.
#[derive(Clone)]
struct Domain {
    name: String,
    resolvers: Vec<Arc<CertResolver>>,
}

impl Domain {
    /// True if every listener has a certificate for the name.
    fn served(&self) -> bool {
        self.resolvers
            .iter()
            .all(|resolver| resolver.select(Some(&self.name)).is_some())
    }

    /// True if every listener serves the first certificate of `cert_pem`.
    fn serves(&self, cert_pem: &[u8]) -> bool {
        let Ok((_, pem)) = x509_parser::pem::parse_x509_pem(cert_pem) else {
            return false;
        };
        self.resolvers.iter().all(|resolver| {
            let served = resolver.select(Some(&self.name));
            let leaf = served.as_ref().and_then(|served| served.cert.first());
            leaf.is_some_and(|leaf| leaf.as_ref() == pem.contents)
        })
    }
}

/// Who answers the challenges: for HTTP-01, whoever listens on `http_port`.
/// DNS-01 is answered by the DNS provider, with no listener at all.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChallengePort {
    /// A listener of the configuration: a plain `http` server for HTTP-01,
    /// the TLS listeners of the `tls = "auto"` servers for TLS-ALPN-01.
    Served,

    /// Nothing of the configuration uses the port: a challenge-only
    /// listener on this address while issuing.
    Listener(SocketAddr),

    /// A server that cannot answer (TLS or `tcp`) uses the port.
    Blocked(String),
}

impl ChallengePort {
    fn of(config: &Config) -> Self {
        if config.acme.challenge != AcmeChallenge::Http01 {
            return Self::Served;
        }
        let port = config.acme.http_port;
        let mut users = config.servers.iter().enumerate().filter(|(_, server)| {
            server.protocol != Protocol::Udp
                && server.listen.iter().any(|address| address.port() == port)
        });
        let mut blocker = None;
        for (index, server) in users.by_ref() {
            if server.protocol == Protocol::Http && server.tls.is_none() {
                return Self::Served;
            }
            blocker.get_or_insert((index, server));
        }
        match blocker {
            None => Self::Listener(SocketAddr::from(([0, 0, 0, 0], port))),
            Some((index, server)) => Self::Blocked(format!(
                "port {port} is used by {} ({}{}), which cannot answer HTTP-01 challenges; \
                 add a plain http server on it or change [acme] http_port",
                server.label(index),
                server.protocol,
                if server.tls.is_some() {
                    " with TLS"
                } else {
                    ""
                },
            )),
        }
    }
}

/// Why [`Manager::renew`] orders nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenewError {
    /// No `tls = "auto"` server has the name.
    UnknownName,

    /// An order for the name is running already.
    InFlight,
}

/// Obtains and renews the certificates of one configuration.
#[derive(Clone)]
pub(crate) struct Manager {
    settings: config::Acme,
    ca_root: Option<PathBuf>,
    storage: Storage,
    domains: Vec<Domain>,
    challenge_port: ChallengePort,
    /// Names whose backoff was already logged, to log it once.
    backoff_logged: Arc<Mutex<HashSet<String>>>,
    /// Raised by [`finish`]. A DNS-01 order has a receiver while it may have
    /// records.
    stopping: watch::Sender<bool>,
}

impl Manager {
    /// Manager for the `tls = "auto"` servers of `config`, or `None` if there
    /// are none. Relative `storage` and `ca_root` paths are joined to `base`.
    /// Stored certificates are installed into the listeners of `master`
    /// before this returns.
    pub(crate) fn new(config: &Config, master: &Master, base: &Path) -> Option<Self> {
        let mut domains: Vec<Domain> = Vec::new();
        for (index, server) in config.servers.iter().enumerate() {
            if server.tls != Some(Tls::Auto) {
                continue;
            }
            let resolvers = master.cert_resolvers(index);
            for host in &server.host {
                let name = host.to_ascii_lowercase();
                match domains.iter_mut().find(|domain| domain.name == name) {
                    Some(domain) => domain.resolvers.extend(resolvers.iter().cloned()),
                    None => domains.push(Domain {
                        name,
                        resolvers: resolvers.clone(),
                    }),
                }
            }
        }
        if domains.is_empty() {
            return None;
        }

        let settings = config.acme.clone();
        let manager = Self {
            ca_root: settings.ca_root.as_ref().map(|root| base.join(root)),
            storage: Storage::new(base.join(&settings.storage), &settings.ca),
            challenge_port: ChallengePort::of(config),
            backoff_logged: Arc::default(),
            stopping: watch::Sender::new(false),
            settings,
            domains,
        };

        for domain in &manager.domains {
            if let Err(err) = manager.load_stored(domain)
                && err.kind() != io::ErrorKind::NotFound
            {
                error!("ACME => Stored certificate of {}: {err}", domain.name);
            }
            match manager.storage.load_failure(&domain.name) {
                Ok(Some(saved)) if saved.ca == manager.settings.ca => {
                    issuance().restore(&domain.name, saved, Instant::now(), SystemTime::now());
                }
                Ok(_) => {}
                Err(err) => warn!(
                    "ACME => Ignoring the last failed order of {} (failed.json): {err}",
                    domain.name
                ),
            }
        }
        Some(manager)
    }

    /// Installs the stored certificate of `domain`.
    fn load_stored(&self, domain: &Domain) -> io::Result<()> {
        let (cert, key) = self.stored(&domain.name)?;
        install(domain, &cert, &key).map_err(io::Error::other)
    }

    /// Certificate chain and key of `name`: the ones that could not be
    /// stored, else the ones in the storage.
    fn stored(&self, name: &str) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let unsaved = issuance().unsaved(name, &self.settings.ca).cloned();
        match unsaved {
            Some(unsaved) => Ok((unsaved.cert, unsaved.key)),
            None => self.storage.load(name),
        }
    }

    /// Stores the certificates that could not be stored before. Returns true
    /// if some still cannot.
    fn save_unsaved(&self) -> bool {
        let mut left = false;
        for Domain { name, .. } in &self.domains {
            let unsaved = {
                let issuance = issuance();
                // A running order stores a newer one.
                if issuance.in_flight(name) {
                    continue;
                }
                issuance.unsaved(name, &self.settings.ca).cloned()
            };
            let Some(unsaved) = unsaved else { continue };
            if self.storage.save(name, &unsaved.cert, &unsaved.key).is_ok() {
                issuance().set_unsaved(name, None);
                info!("ACME => Certificate for {name} stored");
            } else {
                left = true;
            }
        }
        left
    }

    /// The same manager, whose orders end when `stopping` is given to
    /// [`finish`], the ones of [`Manager::renew`] too.
    pub(crate) fn stopped_by(mut self, stopping: watch::Sender<bool>) -> Self {
        self.stopping = stopping;
        self
    }

    /// Obtains missing and expiring certificates now, then checks daily.
    /// Runs until aborted; an order already started finishes anyway, unless
    /// `stopping` is given to [`finish`].
    pub(crate) async fn run(self) {
        loop {
            let wait = self.check().await;
            let next = tokio::time::Instant::now() + wait;
            while self.save_unsaved() && tokio::time::Instant::now() < next {
                let again = tokio::time::Instant::now() + SAVE_INTERVAL;
                tokio::time::sleep_until(again.min(next)).await;
            }
            tokio::time::sleep_until(next).await;
        }
    }

    /// One renewal check. Returns the time until the next one.
    async fn check(&self) -> Duration {
        let now = SystemTime::now();
        let mut wait = CHECK_INTERVAL;
        let mut due = Vec::new();
        // Loaded once per check, by the first certificate not due yet.
        let mut ari_account: Option<Option<Account>> = None;
        for domain in &self.domains {
            // Before the storage is read: an order that ends in between is
            // then seen here or at the next check.
            let in_flight = issuance().in_flight(&domain.name);
            let cert = self.stored(&domain.name).ok();
            // Possibly ordered by another generation in the meantime.
            if let Some((cert, key)) = &cert
                && !domain.serves(cert)
                && install(domain, cert, key).is_ok()
            {
                info!("ACME => Stored certificate for {} installed", domain.name);
            }
            if in_flight {
                wait = wait.min(IN_FLIGHT_POLL);
                continue;
            }
            // A stored pair that does not install is replaced too.
            let mut needed = !domain.served()
                || renewal_due(
                    cert.as_ref().map(|(cert, _)| cert.as_slice()),
                    now,
                    self.settings.renew_before,
                );
            if !needed && let Some((cert, _)) = &cert {
                if ari_account.is_none() {
                    ari_account = Some(self.ari_account().await);
                }
                if let Some(Some(account)) = &ari_account {
                    needed = self.ari_window_started(account, &domain.name, cert).await;
                }
            }
            if !needed {
                continue;
            }
            let claim = issuance().claim(&domain.name, &self.settings.ca, Instant::now());
            let mut backoff_logged = self
                .backoff_logged
                .lock()
                .expect("nothing panics while holding the backoff log lock");
            match claim {
                Claim::Granted => {
                    backoff_logged.remove(&domain.name);
                    due.push((domain.clone(), self.guard(domain)));
                }
                Claim::InFlight => wait = wait.min(IN_FLIGHT_POLL),
                Claim::BackingOff(left) => {
                    if backoff_logged.insert(domain.name.clone()) {
                        info!(
                            "ACME => Next order for {} in {}s, after a failed one at {}",
                            domain.name,
                            left.as_secs(),
                            self.settings.ca
                        );
                    }
                    wait = wait.min(left);
                }
            }
        }
        if due.is_empty() {
            return wait;
        }

        let names: Vec<String> = due.iter().map(|(domain, _)| domain.name.clone()).collect();
        // A round that panics leaves its names failed.
        let _ = self.start_round(due).await;
        let issuance = issuance();
        let now = Instant::now();
        let retries = names.iter().filter_map(|name| issuance.retry_in(name, now));
        retries.fold(wait, Duration::min)
    }

    /// The guard of a claim on `domain` that was granted.
    fn guard(&self, domain: &Domain) -> ClaimGuard {
        ClaimGuard {
            name: domain.name.clone(),
            ca: self.settings.ca.clone(),
            outcome: Outcome::Failed,
        }
    }

    /// Orders the certificate of `name` now, once, however long the current
    /// one lasts and whatever the wait after a failed order. Returns as soon
    /// as the order starts; `GET /acme` says how it ends.
    ///
    /// # Errors
    ///
    /// Fails when there is nothing to order, see [`RenewError`].
    pub(crate) fn renew(&self, name: &str) -> Result<(), RenewError> {
        let domain = self
            .domains
            .iter()
            .find(|domain| domain.name.eq_ignore_ascii_case(name))
            .ok_or(RenewError::UnknownName)?;
        {
            let mut issuance = issuance();
            if issuance.in_flight(&domain.name) {
                return Err(RenewError::InFlight);
            }
            let now = Instant::now();
            issuance.end_wait(&domain.name, now);
            let claim = issuance.claim(&domain.name, &self.settings.ca, now);
            debug_assert_eq!(claim, Claim::Granted, "neither in flight nor waiting");
        }
        let guard = self.guard(domain);
        if let Err(err) = self.storage.clear_failure(&domain.name) {
            error!(
                "ACME => Deleting the last failed order of {} (failed.json): {err}",
                domain.name
            );
        }
        info!("ACME => Renewal of {} asked for", domain.name);
        drop(self.start_round(vec![(domain.clone(), guard)]));
        Ok(())
    }

    /// Runs [`Self::issue_round`] in a task of its own: a reload aborts the
    /// one of [`Self::run`], not the orders. The deadline frees the names and
    /// the challenge port even if the CA stalls. It allows for DNS-01 orders,
    /// which run one by one.
    fn start_round(&self, due: Vec<(Domain, ClaimGuard)>) -> JoinHandle<()> {
        let count = u32::try_from(due.len()).unwrap_or(u32::MAX);
        let deadline = ACCOUNT_TIMEOUT + self.issue_timeout().saturating_mul(count);
        let round = self.clone().issue_round(due);
        tokio::task::spawn(async move {
            if tokio::time::timeout(deadline, round).await.is_err() {
                error!("ACME => Issuance stopped after {deadline:?}");
            }
        })
    }

    /// Issues a certificate for every domain of `due`.
    async fn issue_round(self, due: Vec<(Domain, ClaimGuard)>) {
        // Local problems are not the CA's: no backoff, so a fixed
        // configuration is retried as soon as it is reloaded.
        let local_problem = |message: String, guards: &mut [(Domain, ClaimGuard)]| {
            error!("ACME => {message}; retrying in {RETRY_INTERVAL:?} or on reload");
            let stopped = Stopped::not_attempted(message);
            for (_, guard) in guards {
                guard.stop(&stopped);
            }
        };
        // A certificate that cannot be stored is lost at the next restart,
        // which would order it again.
        let mut storable = Vec::with_capacity(due.len());
        for mut order in due {
            match self.storage.check_writable(&order.0.name) {
                Ok(()) => storable.push(order),
                Err(err) => local_problem(
                    format!("Cannot store a certificate for {}: {err}", order.0.name),
                    std::slice::from_mut(&mut order),
                ),
            }
        }
        let mut due = storable;
        if due.is_empty() {
            return;
        }
        let _listener = match &self.challenge_port {
            ChallengePort::Served => None,
            ChallengePort::Listener(address) => {
                match ChallengeListener::acquire_soon(*address).await {
                    Ok(listener) => Some(listener),
                    Err(err) => {
                        local_problem(
                            format!("Cannot answer HTTP-01 challenges on {address}: {err}"),
                            &mut due,
                        );
                        return;
                    }
                }
            }
            ChallengePort::Blocked(why) => {
                local_problem(format!("Cannot obtain certificates: {why}"), &mut due);
                return;
            }
        };
        let account = tokio::time::timeout(ACCOUNT_TIMEOUT, self.account())
            .await
            .unwrap_or_else(|_| {
                Err(Stopped {
                    outcome: Outcome::Unreachable,
                    error: String::from("timed out"),
                })
            });
        let account = match account {
            Ok(account) => account,
            Err(mut stopped) => {
                stopped.error = format!("Account at {}: {}", self.settings.ca, stopped.error);
                error!("ACME => {}", stopped.error);
                for (domain, guard) in due {
                    self.record_failure(&domain.name, guard, &stopped);
                }
                return;
            }
        };

        let slots = Arc::new(Semaphore::new(match self.settings.challenge {
            AcmeChallenge::Dns01 => 1,
            AcmeChallenge::Http01 | AcmeChallenge::TlsAlpn01 => PARALLEL_ORDERS,
        }));
        let mut orders = JoinSet::new();
        for (domain, guard) in due {
            // Before the task starts, to keep the order of the configuration.
            let slot = Arc::clone(&slots).acquire_owned().await;
            let (manager, account) = (self.clone(), account.clone());
            orders.spawn(async move {
                let _slot = slot.expect("the semaphore is never closed");
                manager.order(&account, &domain, guard).await;
            });
        }
        // Dropped at the deadline, which stops the orders still running.
        while orders.join_next().await.is_some() {}
    }

    /// Obtains and installs the certificate of `domain`, claimed by `guard`.
    async fn order(&self, account: &Account, domain: &Domain, mut guard: ClaimGuard) {
        // Before the timeout: the wait is not this order's time.
        let one_dns_order = match self.settings.challenge {
            AcmeChallenge::Dns01 => Some(DNS_ORDER.lock().await),
            AcmeChallenge::Http01 | AcmeChallenge::TlsAlpn01 => None,
        };
        let mut stopping = one_dns_order.as_ref().map(|_| self.stopping.subscribe());
        let stopped = async {
            match &mut stopping {
                // Fails without a sender, and `self` is one.
                Some(stopping) => drop(stopping.wait_for(|stopping| *stopping).await),
                None => std::future::pending().await,
            }
        };
        let mut published = Published::default();
        let order = async {
            info!("ACME => Obtaining a certificate for {}", domain.name);
            issue(account, domain, &self.settings, &mut published).await
        };
        let issued = tokio::select! {
            biased;
            () = stopped => Err(Stopped::not_attempted(String::from("rxh is stopping"))),
            issued = tokio::time::timeout(self.issue_timeout(), order) => {
                issued.unwrap_or_else(|_| Err(Stopped::from("timed out")))
            }
        };
        // Before the next DNS-01 order starts and a stopping daemon exits.
        published.withdraw_records().await;
        drop(published);
        drop(stopping);
        let installed = issued.and_then(|(cert, key)| {
            install(domain, cert.as_bytes(), key.as_bytes())?;
            Ok((cert, key))
        });
        let (cert, key) = match installed {
            Ok(pair) => pair,
            Err(stopped) => {
                error!(
                    "ACME => Certificate for {} failed: {}",
                    domain.name, stopped.error
                );
                self.record_failure(&domain.name, guard, &stopped);
                return;
            }
        };
        info!("ACME => Certificate for {} installed", domain.name);
        self.keep(&domain.name, cert.as_bytes(), key.as_bytes());
        if let Err(err) = self.storage.clear_failure(&domain.name) {
            error!(
                "ACME => Deleting the last failed order of {} (failed.json): {err}",
                domain.name
            );
        }
        guard.set_outcome(Outcome::Succeeded);
        let renew_before = self.settings.renew_before;
        if renewal_due(Some(cert.as_bytes()), SystemTime::now(), renew_before) {
            warn!(
                "ACME => The new certificate of {} is already within renew_before \
                 ({renew_before:?}) of its expiry, it will be renewed at every \
                 daily check; lower [acme] renew_before",
                domain.name
            );
        }
    }

    /// Stores the certificate of `name`, or remembers it until that works.
    fn keep(&self, name: &str, cert: &[u8], key: &[u8]) {
        let unsaved = self.storage.save(name, cert, key).err().map(|err| {
            let root = self.storage.root.display();
            let error = format!("not stored in {root}, served from memory only: {err}");
            warn!("ACME => Certificate for {name} {error}; retrying every {SAVE_INTERVAL:?}");
            Unsaved {
                ca: self.settings.ca.clone(),
                cert: cert.to_vec(),
                key: key.to_vec(),
                error,
            }
        });
        issuance().set_unsaved(name, unsaved);
    }

    /// Ends the claim `guard` on `name` with `stopped`. A failed order is
    /// stored for the next process.
    fn record_failure(&self, name: &str, mut guard: ClaimGuard, stopped: &Stopped) {
        guard.stop(stopped);
        drop(guard);
        if stopped.outcome != Outcome::Failed {
            return;
        }
        let saved = issuance().saved(name, Instant::now(), SystemTime::now());
        if let Some(saved) = saved
            && let Err(err) = self.storage.save_failure(name, &saved)
        {
            error!(
                "ACME => The failed order of {name} is not stored, a restart orders again: {err}"
            );
        }
    }

    /// Upper bound for one order: [`ISSUE_TIMEOUT`] plus the DNS-01
    /// propagation wait, which is not the CA's time.
    fn issue_timeout(&self) -> Duration {
        match (&self.settings.dns, self.settings.challenge) {
            (Some(dns), AcmeChallenge::Dns01) => ISSUE_TIMEOUT + dns.propagation_wait,
            _ => ISSUE_TIMEOUT,
        }
    }

    /// The account ARI is asked with, or `None` when ARI is off, no account
    /// is stored (asking about a renewal must not register one) or the CA
    /// does not answer.
    async fn ari_account(&self) -> Option<Account> {
        if !self.settings.ari || !self.storage.account_path().exists() {
            return None;
        }
        tokio::time::timeout(ARI_TIMEOUT, self.account())
            .await
            .ok()?
            .ok()
    }

    /// True when the renewal window the CA suggests (ARI, RFC 9773) for the
    /// certificate `pem` of `name` has started. False on any error, so
    /// `renew_before` decides alone.
    async fn ari_window_started(&self, account: &Account, name: &str, pem: &[u8]) -> bool {
        let Ok((_, pem)) = x509_parser::pem::parse_x509_pem(pem) else {
            return false;
        };
        let certificate = CertificateDer::from(pem.contents);
        let Ok(id) = CertificateIdentifier::try_from(&certificate) else {
            return false;
        };
        let answer = tokio::time::timeout(ARI_TIMEOUT, account.renewal_info(&id)).await;
        let Ok(Ok((info, _))) = answer else {
            return false;
        };
        let started = SystemTime::from(info.suggested_window.start) <= SystemTime::now();
        if started {
            info!("ACME => The CA suggests renewing the certificate of {name} now");
        }
        started
    }

    /// Loads the stored account for the CA, or registers a new one (agreeing
    /// to the CA's terms of service) and stores it.
    async fn account(&self) -> Result<Account, Stopped> {
        let builder = || {
            match &self.ca_root {
                Some(root) => Account::builder_with_root(root),
                None => Account::builder(),
            }
            .map_err(|err| Stopped::not_attempted(err.to_string()))
        };
        let path = self.storage.account_path();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let credentials: AccountCredentials = serde_json::from_str(&text)
                    .map_err(|err| Stopped::not_attempted(format!("{}: {err}", path.display())))?;
                return builder()?
                    .from_credentials(credentials)
                    .await
                    .map_err(|err| Stopped::before_order(&err));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                let error = format!("{}: {err}", path.display());
                return Err(Stopped::not_attempted(error));
            }
        }

        let contact = self
            .settings
            .email
            .as_ref()
            .map(|email| format!("mailto:{email}"));
        let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
        let new_account = NewAccount {
            contact: &contacts,
            terms_of_service_agreed: true,
            only_return_existing: false,
        };

        let eab_key = self
            .settings
            .eab_hmac_key_bytes()
            .map_err(|err| Stopped::not_attempted(format!("eab_hmac_key {err}")))?;
        let eab = self
            .settings
            .eab_kid
            .clone()
            .zip(eab_key)
            .map(|(kid, key)| ExternalAccountKey::new(kid, &key));

        let (account, credentials) = builder()?
            .create(&new_account, self.settings.ca.clone(), eab.as_ref())
            .await
            .map_err(|err| Stopped::before_order(&err))?;
        let json = serde_json::to_vec(&credentials).map_err(|err| err.to_string())?;
        write_private(&path, &json).map_err(|err| format!("{}: {err}", path.display()))?;
        info!("ACME => Registered an account at {}", self.settings.ca);
        Ok(account)
    }
}

/// Parses `cert` and `key` and serves them for `domain` on its listeners.
fn install(domain: &Domain, cert: &[u8], key: &[u8]) -> Result<(), String> {
    for resolver in &domain.resolvers {
        let certified = resolver
            .certified_key(cert, key)
            .map_err(|err| err.to_string())?;
        resolver.set(std::slice::from_ref(&domain.name), certified)?;
    }
    Ok(())
}

/// Runs one order for `domain`, validated with the challenge of `settings`.
/// Returns the PEM certificate chain and the PEM private key. What is left in
/// `published` is for the caller to withdraw.
async fn issue(
    account: &Account,
    domain: &Domain,
    settings: &config::Acme,
    published: &mut Published,
) -> Result<(String, String), Stopped> {
    let error = |err: instant_acme::Error| err.to_string();
    let challenge = settings.challenge;
    let identifiers = [Identifier::Dns(domain.name.clone())];
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .map_err(|err| Stopped::before_order(&err))?;

    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(error)?;
        match authorization.status {
            AuthorizationStatus::Pending => {}
            AuthorizationStatus::Valid => continue,
            status => return Err(format!("authorization is {status:?}").into()),
        }
        let mut offered = match challenge {
            AcmeChallenge::Http01 => {
                let offered = authorization
                    .challenge(ChallengeType::Http01)
                    .ok_or("the CA offers no http-01 challenge")?;
                published.add(
                    offered.token.clone(),
                    offered.key_authorization().as_str().to_owned(),
                );
                offered
            }
            AcmeChallenge::TlsAlpn01 => {
                let offered = authorization
                    .challenge(ChallengeType::TlsAlpn01)
                    .ok_or("the CA offers no tls-alpn-01 challenge")?;
                let digest = offered.key_authorization().digest();
                let certificate = challenge_certified_key(domain, digest.as_ref())
                    .map_err(|err| format!("challenge certificate: {err}"))?;
                published.add_certificate(&domain.name, certificate);
                offered
            }
            AcmeChallenge::Dns01 => {
                let dns = settings.dns.as_ref().ok_or("[acme.dns] is missing")?;
                let offered = authorization
                    .challenge(ChallengeType::Dns01)
                    .ok_or("the CA offers no dns-01 challenge")?;
                let name = format!("_acme-challenge.{}", domain.name.trim_start_matches("*."));
                let value = offered.key_authorization().dns_value();
                published
                    .create_record(dns, &name, &value)
                    .await
                    .map_err(|err| format!("TXT record {name} at {}: {err}", dns.provider))?;
                info!(
                    "ACME => TXT record {name} created at {}, validating in {:?}",
                    dns.provider, dns.propagation_wait
                );
                tokio::time::sleep(dns.propagation_wait).await;
                offered
            }
        };
        offered.set_ready().await.map_err(error)?;
    }

    let retries = RetryPolicy::new().timeout(Duration::from_secs(120));
    let status = order.poll_ready(&retries).await;
    published.withdraw_records().await;
    *published = Published::default();
    let status = status.map_err(error)?;
    if status != OrderStatus::Ready {
        return Err(format!("order is {status:?} after validation").into());
    }
    let key = order.finalize().await.map_err(error)?;
    let cert = order.poll_certificate(&retries).await.map_err(error)?;
    Ok((cert, key))
}

/// Answers HTTP-01 challenges on `0.0.0.0:http_port` while a round holds it.
/// Bound without `SO_REUSEPORT`, so it never shares the port with another
/// socket: a conflict is an error instead of stolen connections.
struct ChallengeListener {
    /// Requested address, to share the listener between rounds.
    address: SocketAddr,
    /// Bound port, to release it for a new configuration.
    port: u16,
    /// Taken by [`release_challenge_port`] to close the socket early.
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ChallengeListener {
    /// The listener on `address`, opened unless a running round already
    /// holds it.
    fn acquire(address: SocketAddr) -> io::Result<Arc<Self>> {
        let mut current = CHALLENGE_LISTENER
            .lock()
            .expect("nothing panics while holding the challenge listener lock");
        if let Some(listener) = current.upgrade()
            && listener.address == address
        {
            return Ok(listener);
        }
        let socket = bind_exclusive(address)?;
        let listener = Arc::new(Self {
            address,
            port: socket.local_addr()?.port(),
            task: Mutex::new(Some(tokio::task::spawn(serve_challenges(socket)))),
        });
        info!("ACME => Answering HTTP-01 challenges on {address}");
        *current = Arc::downgrade(&listener);
        Ok(listener)
    }

    /// [`ChallengeListener::acquire`], retrying for a moment while a just
    /// dropped listener's socket is still closing.
    async fn acquire_soon(address: SocketAddr) -> io::Result<Arc<Self>> {
        while_in_use(|| Self::acquire(address)).await
    }

    /// Binds the port again after [`release`] closed it. Does nothing if
    /// another round opened a listener in the meantime.
    fn reopen(self: &Arc<Self>) -> io::Result<()> {
        let mut current = CHALLENGE_LISTENER
            .lock()
            .expect("nothing panics while holding the challenge listener lock");
        if current.upgrade().is_some() {
            return Ok(());
        }
        let socket = bind_exclusive(SocketAddr::new(self.address.ip(), self.port))?;
        *self
            .task
            .lock()
            .expect("nothing panics while holding the challenge task lock") =
            Some(tokio::task::spawn(serve_challenges(socket)));
        *current = Arc::downgrade(self);
        Ok(())
    }
}

/// Runs `open`, again for up to a second while its address is in use.
async fn while_in_use<T>(open: impl Fn() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..10 {
        match open() {
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            result => return result,
        }
    }
    open()
}

impl Drop for ChallengeListener {
    fn drop(&mut self) {
        let task = self
            .task
            .get_mut()
            .expect("nothing panics while holding the challenge task lock");
        if let Some(task) = task.take() {
            task.abort();
        }
    }
}

/// Closes the challenge-only listener now if a server of `config` listens on
/// its port, so the new generation can bind it. The round that opened it
/// keeps going: the new `http` servers answer its tokens, which are process
/// wide. Pass the result to [`reopen_challenge_port`] if they do not start.
pub(crate) async fn release_challenge_port(config: &Config) -> Option<ReleasedListener> {
    let ports: HashSet<u16> = config
        .servers
        .iter()
        .filter(|server| server.protocol != Protocol::Udp)
        .flat_map(|server| server.listen.iter().map(SocketAddr::port))
        .collect();
    let current = CHALLENGE_LISTENER
        .lock()
        .expect("nothing panics while holding the challenge listener lock")
        .upgrade();
    if let Some(listener) = current
        && ports.contains(&listener.port)
    {
        return release(listener.port).await;
    }
    None
}

/// A challenge-only listener closed by [`release_challenge_port`]. Does not
/// keep it alive: it belongs to the round that opened it.
pub(crate) struct ReleasedListener(Weak<ChallengeListener>);

/// Opens `released` again after the configuration that wanted its port did
/// not start, unless the round that needs it has ended.
pub(crate) async fn reopen_challenge_port(released: Option<ReleasedListener>) {
    let Some(ReleasedListener(listener)) = released else {
        return;
    };
    // Sockets of the configuration that failed may still be closing.
    let reopened = while_in_use(|| match listener.upgrade() {
        Some(listener) => listener.reopen().map(|()| Some(listener.port)),
        None => Ok(None),
    });
    match reopened.await {
        Ok(Some(port)) => info!("ACME => Answering HTTP-01 challenges on port {port} again"),
        Ok(None) => {}
        Err(err) => error!("ACME => Cannot answer HTTP-01 challenges again: {err}"),
    }
}

/// Closes the challenge-only listener bound to `port`, waiting until its
/// socket is closed. Returns `None` if there is none.
async fn release(port: u16) -> Option<ReleasedListener> {
    let (released, task) = {
        let mut current = CHALLENGE_LISTENER
            .lock()
            .expect("nothing panics while holding the challenge listener lock");
        let listener = current.upgrade().filter(|listener| listener.port == port)?;
        let task = listener
            .task
            .lock()
            .expect("nothing panics while holding the challenge task lock")
            .take()?;
        (std::mem::take(&mut *current), task)
    };
    task.abort();
    // Resolves once the task, and with it the socket, is dropped.
    let _ = task.await;
    info!("ACME => Closed the challenge listener on port {port} for the new configuration");
    Some(ReleasedListener(released))
}

fn bind_exclusive(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = if address.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    // Only lets the port be rebound while old connections are in TIME_WAIT.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket
        .bind(address)
        .map_err(|err| crate::server::listen_error(address, err))?;
    socket.listen(128)
}

async fn serve_challenges(listener: TcpListener) {
    let mut connections = JoinSet::new();
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(err) => {
                // Usually out of file descriptors; give it a moment.
                error!("ACME => Challenge listener accept failed: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        connections.spawn(async move {
            let service = service_fn(
                |request: hyper::Request<hyper::body::Incoming>| async move {
                    let response = challenge_response(request.method(), request.uri().path())
                        .unwrap_or_else(response::not_found);
                    Ok::<_, Infallible>(response)
                },
            );
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
        while connections.try_join_next().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use tokio_rustls::rustls::ServerConfig;

    use super::*;

    fn certificate(not_after: (i32, u8, u8)) -> (String, String) {
        let mut params = rcgen::CertificateParams::new(vec![String::from("a.test")]).unwrap();
        params.not_after = rcgen::date_time_ymd(not_after.0, not_after.1, not_after.2);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    #[test]
    fn renewal_follows_expiry() {
        let (pem, _) = certificate((2030, 1, 31));
        let expiry = not_after(pem.as_bytes()).unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let renew_before = 30 * day;

        assert!(!renewal_due(
            Some(pem.as_bytes()),
            expiry - 31 * day,
            renew_before
        ));
        assert!(renewal_due(
            Some(pem.as_bytes()),
            expiry - 29 * day,
            renew_before
        ));
        assert!(renewal_due(
            Some(pem.as_bytes()),
            expiry + day,
            renew_before
        ));
        assert!(renewal_due(None, expiry - 365 * day, renew_before));
        assert!(renewal_due(
            Some(b"garbage"),
            SystemTime::UNIX_EPOCH,
            renew_before
        ));
        assert_eq!(
            expiry,
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_896_048_000),
            "2030-01-31T00:00:00Z"
        );
    }

    #[test]
    fn storage_layout_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let ca = "https://acme-v02.api.letsencrypt.org/directory";
        let storage = Storage::new(dir.path().join("certs"), ca);
        let ca_dir = "certs/acme-v02.api.letsencrypt.org_directory";
        storage.save("a.test", b"CERT", b"KEY").unwrap();
        assert_eq!(
            fs::read(dir.path().join(ca_dir).join("a.test/cert.pem")).unwrap(),
            b"CERT"
        );
        assert_eq!(
            fs::read(dir.path().join(ca_dir).join("a.test/key.pem")).unwrap(),
            b"KEY"
        );
        // Another CA (staging to production) does not see these certificates.
        let staging = Storage::new(
            dir.path().join("certs"),
            "https://acme-staging-v02.api.letsencrypt.org/directory",
        );
        assert!(staging.load("a.test").is_err());
        storage.save("a.test", b"CERT2", b"KEY2").unwrap();
        assert_eq!(
            storage.load("a.test").unwrap(),
            (b"CERT2".to_vec(), b"KEY2".to_vec())
        );
        assert!(storage.load("b.test").is_err());
        let leftovers = fs::read_dir(dir.path().join(ca_dir).join("a.test"))
            .unwrap()
            .count();
        assert_eq!(leftovers, 2, "no temporary files are left behind");
        assert!(storage.save("../escape", b"C", b"K").is_err());
        assert!(storage.save("*.../escape", b"C", b"K").is_err());
        storage.save("*.a.test", b"WILD", b"KEY").unwrap();
        assert_eq!(
            fs::read(dir.path().join(ca_dir).join("wildcard_.a.test/cert.pem")).unwrap(),
            b"WILD"
        );
        assert_eq!(storage.load("*.a.test").unwrap().0, b"WILD");
        assert!(storage.load("..").is_err());

        assert_eq!(
            storage.account_path(),
            dir.path()
                .join("certs/accounts/acme-v02.api.letsencrypt.org_directory.json")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &str| {
                fs::metadata(dir.path().join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            let ca_dir = "certs/acme-v02.api.letsencrypt.org_directory";
            assert_eq!(mode(&format!("{ca_dir}/a.test/key.pem")), 0o600);
            assert_eq!(mode(&format!("{ca_dir}/a.test")), 0o700);
            assert_eq!(mode(ca_dir), 0o700);
        }
    }

    #[test]
    fn stored_certificates_reach_the_resolver() {
        let resolver = Arc::new(CertResolver::new(Arc::clone(
            ServerConfig::builder().crypto_provider(),
        )));
        resolver.reserve(&[String::from("a.test")]);
        let domain = Domain {
            name: String::from("a.test"),
            resolvers: vec![Arc::clone(&resolver)],
        };
        let (cert, key) = certificate((2030, 1, 1));
        assert!(install(&domain, cert.as_bytes(), b"not a key").is_err());
        assert!(resolver.select(Some("a.test")).is_none());
        install(&domain, cert.as_bytes(), key.as_bytes()).unwrap();
        assert!(resolver.select(Some("a.test")).is_some());
    }

    #[test]
    fn issuance_skips_names_in_flight_or_backing_off() {
        const CA: &str = "https://ca.test/dir";
        let mut issuance = Issuance::default();
        let start = Instant::now();
        assert_eq!(issuance.claim("a.test", CA, start), Claim::Granted);
        assert_eq!(issuance.claim("a.test", CA, start), Claim::InFlight);
        assert_eq!(
            issuance.claim("a.test", "https://other.test/dir", start),
            Claim::InFlight,
            "one order per name, whatever the CA"
        );
        assert_eq!(issuance.claim("b.test", CA, start), Claim::Granted);

        issuance.finish("a.test", CA, Outcome::Failed, start);
        let later = start + Duration::from_secs(600);
        assert_eq!(
            issuance.claim("a.test", CA, later),
            Claim::BackingOff(RETRY_INTERVAL - Duration::from_secs(600))
        );
        assert_eq!(
            issuance.claim("a.test", CA, start + RETRY_INTERVAL),
            Claim::Granted
        );
        // A configuration problem neither starts nor clears the backoff.
        issuance.finish("a.test", CA, Outcome::NotAttempted, start + RETRY_INTERVAL);
        assert_eq!(
            issuance.claim("a.test", CA, start + RETRY_INTERVAL),
            Claim::Granted
        );
        issuance.finish("a.test", CA, Outcome::Failed, start);
        issuance.claim("a.test", CA, start + RETRY_INTERVAL);
        issuance.finish("a.test", CA, Outcome::NotAttempted, later);
        assert!(matches!(
            issuance.claim("a.test", CA, later),
            Claim::BackingOff(_)
        ));
        // The backoff belongs to the CA that failed.
        assert_eq!(
            issuance.claim("a.test", "https://other.test/dir", later),
            Claim::Granted
        );

        issuance.finish("b.test", CA, Outcome::NotAttempted, start);
        assert_eq!(issuance.claim("b.test", CA, start), Claim::Granted);
        issuance.finish("b.test", CA, Outcome::Succeeded, start);
        assert_eq!(issuance.claim("b.test", CA, start), Claim::Granted);
    }

    #[test]
    fn status_follows_the_orders_of_a_name() {
        let now = Instant::now();
        let mut issuance = Issuance::default();
        let state = |issuance: &Issuance, served| issuance.status("a.test", served, now).state;
        assert_eq!(state(&issuance, false), NameState::Waiting);
        assert_eq!(state(&issuance, true), NameState::Valid);

        issuance.claim("a.test", "ca", now);
        assert_eq!(state(&issuance, true), NameState::Ordering);
        issuance.note_error("a.test", "rejected");
        issuance.finish("a.test", "ca", Outcome::Failed, now);
        let failed = issuance.status("a.test", true, now + Duration::from_secs(60));
        assert_eq!(failed.state, NameState::Failed);
        assert!(failed.served, "a failed renewal keeps the certificate");
        assert_eq!(failed.error.as_deref(), Some("rejected"));
        assert_eq!(failed.retry_in_seconds, Some(RETRY_INTERVAL.as_secs() - 60));

        // The next order forgets the error; one cut short has its own.
        let later = now + RETRY_INTERVAL;
        assert_eq!(issuance.claim("a.test", "ca", later), Claim::Granted);
        assert_eq!(issuance.status("a.test", true, later).error, None);
        issuance.finish("a.test", "ca", Outcome::Failed, later);
        assert!(issuance.status("a.test", true, later).error.is_some());

        issuance.claim("a.test", "other", later);
        issuance.finish("a.test", "other", Outcome::Succeeded, later);
        assert_eq!(state(&issuance, true), NameState::Valid);

        // A local problem fails the name without a backoff.
        issuance.claim("a.test", "ca", later);
        issuance.note_error("a.test", "port 80 is taken");
        issuance.finish("a.test", "ca", Outcome::NotAttempted, later);
        let blocked = issuance.status("a.test", false, later);
        assert_eq!(blocked.state, NameState::Failed);
        assert_eq!(blocked.retry_in_seconds, None);
    }

    #[test]
    fn failed_orders_back_off_exponentially_up_to_a_day() {
        const CA: &str = "https://ca.test/dir";
        let mut issuance = Issuance::default();
        let mut now = Instant::now();
        let hour = Duration::from_secs(60 * 60);
        for expected in [1, 2, 4, 8, 16, 24, 24] {
            assert_eq!(issuance.claim("a.test", CA, now), Claim::Granted);
            issuance.finish("a.test", CA, Outcome::Failed, now);
            assert_eq!(
                issuance.claim("a.test", CA, now),
                Claim::BackingOff(hour * expected)
            );
            now += hour * expected;
        }
        // A success starts again from the first delay.
        assert_eq!(issuance.claim("a.test", CA, now), Claim::Granted);
        issuance.finish("a.test", CA, Outcome::Succeeded, now);
        assert_eq!(issuance.claim("a.test", CA, now), Claim::Granted);
        issuance.finish("a.test", CA, Outcome::Failed, now);
        assert_eq!(issuance.claim("a.test", CA, now), Claim::BackingOff(hour));

        // So does a failure at another CA.
        now += hour;
        let other = "https://other.test/dir";
        assert_eq!(issuance.claim("a.test", other, now), Claim::Granted);
        issuance.finish("a.test", other, Outcome::Failed, now);
        assert_eq!(
            issuance.claim("a.test", other, now),
            Claim::BackingOff(hour)
        );
    }

    #[test]
    fn an_unreachable_ca_backs_off_from_seconds_to_minutes() {
        const CA: &str = "https://ca.test/dir";
        let mut issuance = Issuance::default();
        let mut now = Instant::now();
        let hour = Duration::from_secs(60 * 60);
        issuance.claim("a.test", CA, now);
        issuance.finish("a.test", CA, Outcome::Failed, now);
        now += hour;
        for expected in [30, 60, 120, 240, 480, 600, 600] {
            assert_eq!(issuance.claim("a.test", CA, now), Claim::Granted);
            issuance.finish("a.test", CA, Outcome::Unreachable, now);
            let expected = Duration::from_secs(expected);
            assert_eq!(
                issuance.claim("a.test", CA, now),
                Claim::BackingOff(expected)
            );
            assert_eq!(issuance.retry_in("a.test", now), Some(expected));
            now += expected;
        }
        // The failed orders are not forgotten, the lost connections are.
        issuance.claim("a.test", CA, now);
        issuance.finish("a.test", CA, Outcome::Failed, now);
        assert_eq!(
            issuance.claim("a.test", CA, now),
            Claim::BackingOff(2 * hour)
        );
        now += 2 * hour;
        issuance.claim("a.test", CA, now);
        issuance.finish("a.test", CA, Outcome::Unreachable, now);
        assert_eq!(
            issuance.claim("a.test", CA, now),
            Claim::BackingOff(UNREACHABLE_INTERVAL)
        );
    }

    #[test]
    fn a_saved_failure_continues_in_the_next_process() {
        const CA: &str = "https://ca.test/dir";
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path().to_owned(), CA);
        assert!(storage.load_failure("a.test").unwrap().is_none());
        storage.clear_failure("a.test").unwrap();

        let (now, clock) = (Instant::now(), SystemTime::now());
        let hour = Duration::from_secs(60 * 60);
        let mut first = Issuance::default();
        for start in [now, now + hour] {
            first.claim("a.test", CA, start);
            first.note_error("a.test", "rejected");
            first.finish("a.test", CA, Outcome::Failed, start);
        }
        let saved = first.saved("a.test", now + hour, clock).unwrap();
        storage.save_failure("a.test", &saved).unwrap();
        let load = || storage.load_failure("a.test").unwrap().unwrap();

        // Half an hour later, a new process.
        let mut second = Issuance::default();
        second.restore("a.test", load(), now, clock + hour / 2);
        let Claim::BackingOff(left) = second.claim("a.test", CA, now) else {
            panic!("the name waits");
        };
        assert!(left.abs_diff(hour * 3 / 2) <= Duration::from_secs(1));
        let status = second.status("a.test", false, now);
        assert_eq!(status.error.as_deref(), Some("rejected"));
        // Another CA is not affected, and the count goes on.
        let other = "https://other.test/dir";
        assert_eq!(second.claim("a.test", other, now), Claim::Granted);
        second.finish("a.test", other, Outcome::NotAttempted, now);
        assert_eq!(second.claim("a.test", CA, now + 2 * hour), Claim::Granted);
        second.finish("a.test", CA, Outcome::Failed, now);
        assert_eq!(second.claim("a.test", CA, now), Claim::BackingOff(4 * hour));
        // What this process knows wins over the file.
        second.restore("a.test", load(), now, clock);
        assert_eq!(second.claim("a.test", CA, now), Claim::BackingOff(4 * hour));

        // A clock set back does not make the wait longer.
        let mut third = Issuance::default();
        third.restore("a.test", load(), now, SystemTime::UNIX_EPOCH);
        assert_eq!(third.claim("a.test", CA, now), Claim::BackingOff(2 * hour));

        storage.clear_failure("a.test").unwrap();
        assert!(storage.load_failure("a.test").unwrap().is_none());
        fs::write(storage.failure_path("a.test").unwrap(), b"\xff{").unwrap();
        assert!(storage.load_failure("a.test").is_err());
    }

    #[test]
    fn challenge_port_needs_a_plain_http_server_or_a_free_port() {
        let port = |servers: &str| {
            let text = format!("[acme]\nhttp_port = 8080\n{servers}");
            ChallengePort::of(&Config::from_toml(&text).unwrap())
        };
        let server = |listen: &str, extra: &str| {
            format!("[[server]]\nlisten = \"{listen}\"\nforward = \"a:1\"\n{extra}\n")
        };
        let tls = "tls = { cert = \"c.pem\", key = \"k.pem\" }";

        assert_eq!(
            port(&server("0.0.0.0:443", tls)),
            ChallengePort::Listener("0.0.0.0:8080".parse().unwrap())
        );
        assert_eq!(
            port(&server("0.0.0.0:8080", "protocol = \"udp\"")),
            ChallengePort::Listener("0.0.0.0:8080".parse().unwrap())
        );
        assert_eq!(port(&server("0.0.0.0:8080", "")), ChallengePort::Served);
        assert!(matches!(
            port(&server("0.0.0.0:8080", tls)),
            ChallengePort::Blocked(why) if why.contains("with TLS")
        ));
        assert!(matches!(
            port(&server("0.0.0.0:8080", "protocol = \"tcp\"")),
            ChallengePort::Blocked(why) if why.contains("server[0] (tcp)")
        ));
        // TLS-ALPN-01 does not use the port at all.
        assert_eq!(
            port(&format!(
                "challenge = \"tls-alpn-01\"\n{}",
                server("0.0.0.0:8080", "protocol = \"tcp\"")
            )),
            ChallengePort::Served
        );
        assert_eq!(
            port(&format!(
                "challenge = \"dns-01\"\n{}[acme.dns]\nprovider = \"cloudflare\"\n\
                 api_token = \"t\"\n",
                server("0.0.0.0:8080", "protocol = \"tcp\"")
            )),
            ChallengePort::Served
        );
        assert_eq!(
            port(&format!(
                "{}{}",
                server("10.0.0.1:8080", "protocol = \"tcp\""),
                server("10.0.0.2:8080", "")
            )),
            ChallengePort::Served
        );
    }

    // One test, because the listener is process wide.
    #[tokio::test]
    async fn challenge_listener_is_shared_exclusive_and_released_on_demand() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let err = ChallengeListener::acquire(taken.local_addr().unwrap())
            .err()
            .expect("the port is taken");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);

        let address: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let first = ChallengeListener::acquire(address).unwrap();
        let second = ChallengeListener::acquire_soon(address).await.unwrap();
        assert!(Arc::ptr_eq(&first, &second), "rounds share one listener");
        drop(second);

        // A new configuration takes the port while the round still holds
        // the listener.
        let port = first.port;
        assert!(
            release(port.wrapping_add(1)).await.is_none(),
            "another port"
        );
        let config = Config::from_toml(&format!(
            "[[server]]\nlisten = \"127.0.0.1:{port}\"\nforward = \"a:1\"\n"
        ))
        .unwrap();
        release_challenge_port(&config).await;
        let rebound = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(rebound.is_ok(), "the port is free right after the release");
        drop(rebound);

        let third = ChallengeListener::acquire(address).unwrap();
        assert!(
            !Arc::ptr_eq(&first, &third),
            "a released listener is not reused"
        );
        // The round that held the released listener ends without trouble.
        drop(first);
        let released = release(third.port).await;
        assert!(released.is_some());

        // The configuration that wanted the port did not start.
        let busy = std::net::TcpListener::bind(("127.0.0.1", third.port)).unwrap();
        tokio::task::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            drop(busy);
        });
        let port = third.port;
        reopen_challenge_port(released).await;
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
        let released = release(port).await;
        assert!(released.is_some(), "a reopened listener is released again");
        // Nobody needs it once its round has ended.
        drop(third);
        reopen_challenge_port(released).await;
        assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok());
    }

    #[tokio::test]
    async fn challenge_responder_answers_pending_tokens_only() {
        let path = "/.well-known/acme-challenge/token-123";
        assert!(challenge_response(&Method::GET, path).is_none());

        let mut published = Published::default();
        published.add(String::from("token-123"), String::from("token-123.thumb"));
        assert!(challenge_response(&Method::POST, path).is_none());
        assert!(challenge_response(&Method::GET, "/token-123").is_none());
        let response = challenge_response(&Method::GET, path).unwrap();
        assert_eq!(response.status(), hyper::StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, "token-123.thumb");

        drop(published);
        assert!(challenge_response(&Method::GET, path).is_none());
    }

    /// `[acme.dns]` for `server`.
    fn dns_settings(server: &rxh_test_util::DnsServer) -> AcmeDns {
        let config = Config::from_toml(&format!(
            "[[server]]\nlisten = \"127.0.0.1:443\"\nforward = \"a:1\"\n\
             [acme.dns]\nprovider = \"rfc2136\"\nserver = \"{}\"\n",
            server.address()
        ));
        config.unwrap().acme.dns.unwrap()
    }

    #[test]
    fn stopping_with_a_dns_record_published_does_not_abort() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (sender, published) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            let server = rxh_test_util::DnsServer::spawn("127.0.0.1:0", "a.test").await;
            let dns = dns_settings(&server);
            let record = dns01::publish(&dns, "_acme-challenge.a.test", "v").await;
            let mut published = Published::default();
            published.records.push((dns, record.unwrap()));
            sender.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        published.recv().unwrap();
        // The runtime drops the order, as when the daemon exits.
        drop(runtime);
    }

    #[tokio::test]
    async fn dns_records_are_deleted_when_the_order_ends_or_is_cancelled() {
        let server = rxh_test_util::DnsServer::spawn("127.0.0.1:0", "a.test").await;
        let dns = dns_settings(&server);
        let name = "_acme-challenge.a.test";
        let publish = async |value: &str| {
            let record = dns01::publish(&dns, name, value).await.unwrap();
            let mut published = Published::default();
            published.records.push((dns.clone(), record));
            published
        };

        let mut published = publish("ended").await;
        assert_eq!(server.txt(name), ["ended"]);
        published.withdraw_records().await;
        assert!(server.txt(name).is_empty());

        // A timed out order only drops what it published.
        drop(publish("cancelled").await);
        for _ in 0..200 {
            if server.txt(name).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(server.txt(name).is_empty(), "deleted in the background");
    }

    /// TLS handshake with `address` for `name`, offering only `alpn`.
    /// Returns the leaf certificate, the negotiated protocol and whether the
    /// server closed the connection right after.
    async fn handshake(
        address: SocketAddr,
        name: &str,
        alpn: &[u8],
    ) -> io::Result<(Vec<u8>, Option<Vec<u8>>, bool)> {
        use tokio::io::AsyncReadExt;
        use tokio_rustls::rustls::ClientConfig;
        use tokio_rustls::rustls::pki_types::ServerName;

        let mut client = ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate))
            .with_no_client_auth();
        client.alpn_protocols = vec![alpn.to_vec()];
        let stream = tokio::net::TcpStream::connect(address).await?;
        let server_name = ServerName::try_from(name.to_owned()).unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(client))
            .connect(server_name, stream)
            .await?;
        let connection = tls.get_ref().1;
        let leaf = connection.peer_certificates().unwrap()[0].to_vec();
        let negotiated = connection.alpn_protocol().map(<[u8]>::to_vec);
        let mut byte = [0];
        let read = tokio::time::timeout(Duration::from_secs(2), tls.read(&mut byte)).await;
        // A close without close_notify is an error, and still a close.
        let closed = matches!(read, Ok(Ok(0) | Err(_)));
        Ok((leaf, negotiated, closed))
    }

    #[tokio::test]
    async fn tls_alpn_challenge_certificate_is_served_to_validations_only() {
        let config = Config::from_toml(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nhost = \"alpn.test\"\ntls = \"auto\"\n\
             forward = \"127.0.0.1:1\"\n",
        )
        .unwrap();
        let master = Master::from_config(&config).unwrap();
        let address = master.sockets()[0];
        let domain = Domain {
            name: String::from("alpn.test"),
            resolvers: master.cert_resolvers(0),
        };
        tokio::task::spawn(master.run());

        // No pending challenge: a validation handshake fails.
        assert!(
            handshake(address, "alpn.test", TLS_ALPN_PROTOCOL)
                .await
                .is_err()
        );

        let digest = [7; 32];
        let mut published = Published::default();
        published.add_certificate(
            &domain.name,
            challenge_certified_key(&domain, &digest).unwrap(),
        );

        // Case insensitive, as SNI is.
        let (leaf, negotiated, closed) = handshake(address, "ALPN.test", TLS_ALPN_PROTOCOL)
            .await
            .unwrap();
        assert_eq!(negotiated.as_deref(), Some(TLS_ALPN_PROTOCOL));
        assert!(closed, "nothing is served after a validation handshake");
        let (_, certificate) = x509_parser::parse_x509_certificate(&leaf).unwrap();
        let names = certificate.subject_alternative_name().unwrap().unwrap();
        assert_eq!(
            names.value.general_names,
            [x509_parser::extensions::GeneralName::DNSName("alpn.test")]
        );
        let identifier = certificate
            .extensions()
            .iter()
            .find(|extension| extension.oid.to_id_string() == "1.3.6.1.5.5.7.1.31")
            .expect("the acmeIdentifier extension");
        assert!(identifier.critical);
        // DER octet string of the 32 digest bytes.
        assert_eq!(identifier.value, [&[0x04, 0x20][..], &digest[..]].concat());

        // Only for that name, and never to ordinary clients.
        assert!(
            handshake(address, "other.test", TLS_ALPN_PROTOCOL)
                .await
                .is_err()
        );
        assert!(handshake(address, "alpn.test", b"http/1.1").await.is_err());

        // The real certificate goes to ordinary clients only.
        let (cert, key) = certificate_for("alpn.test");
        install(&domain, cert.as_bytes(), key.as_bytes()).unwrap();
        let (real, negotiated, closed) =
            handshake(address, "alpn.test", b"http/1.1").await.unwrap();
        assert_ne!(real, leaf);
        assert_eq!(negotiated.as_deref(), Some(&b"http/1.1"[..]));
        assert!(!closed, "an ordinary connection waits for a request");
        let (again, ..) = handshake(address, "alpn.test", TLS_ALPN_PROTOCOL)
            .await
            .unwrap();
        assert_eq!(again, leaf);

        drop(published);
        assert!(
            handshake(address, "alpn.test", TLS_ALPN_PROTOCOL)
                .await
                .is_err(),
            "a withdrawn challenge, even with a real certificate installed"
        );
    }

    /// Accepts any server certificate; the test inspects it itself.
    #[derive(Debug)]
    struct AnyCertificate;

    impl tokio_rustls::rustls::client::danger::ServerCertVerifier for AnyCertificate {
        fn verify_server_cert(
            &self,
            _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _: &[tokio_rustls::rustls::pki_types::CertificateDer<'_>],
            _: &tokio_rustls::rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: tokio_rustls::rustls::pki_types::UnixTime,
        ) -> Result<
            tokio_rustls::rustls::client::danger::ServerCertVerified,
            tokio_rustls::rustls::Error,
        > {
            Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _: &tokio_rustls::rustls::DigitallySignedStruct,
        ) -> Result<
            tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
            tokio_rustls::rustls::Error,
        > {
            Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _: &tokio_rustls::rustls::DigitallySignedStruct,
        ) -> Result<
            tokio_rustls::rustls::client::danger::HandshakeSignatureValid,
            tokio_rustls::rustls::Error,
        > {
            Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
            ServerConfig::builder()
                .crypto_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    fn certificate_for(name: &str) -> (String, String) {
        let certified = rcgen::generate_simple_self_signed(vec![name.to_owned()]).unwrap();
        (certified.cert.pem(), certified.signing_key.serialize_pem())
    }
}
