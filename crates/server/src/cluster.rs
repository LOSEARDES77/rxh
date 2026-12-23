//! `[cluster]`: rate limit tokens and passive health failures shared with
//! the other RXH instances that run the same configuration.
//!
//! Every `interval` an instance resolves its `peers` and sends them, over
//! UDP, what happened here since the previous send: the tokens its rate
//! limiters took per client and the passive health failures of its backends.
//! A receiver takes those tokens from its own buckets and records those
//! failures, and never sends them on, so the instances agree within about
//! one interval and nothing echoes between them.
//!
//! Each datagram is an HMAC-SHA256 tag of `secret` followed by a JSON
//! [`Message`]. A sender id, a sequence number and a time let a receiver drop
//! altered, replayed and old datagrams. The payload is not encrypted, but a
//! client only appears as a hash keyed with `secret`, never as an address or a
//! header value.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use hmac::{Hmac, Mac};
use rxh_core::config;
use rxh_core::pool::Upstream;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::net::UdpSocket;

use crate::http::rate_limit::RateLimiter;
use crate::registry::Registry;

/// Length of the HMAC-SHA256 tag that starts a datagram.
const TAG_LENGTH: usize = 32;

/// Largest datagram sent: below the MTU of an overlay network, so a message
/// is never fragmented.
const MAX_DATAGRAM: usize = 1200;

/// Room for the fields of a [`Message`] other than its items, at their
/// longest.
const HEADER_ROOM: usize = 100;

/// Datagrams older or newer than this, by the clock of the receiver, are
/// dropped.
const MAX_AGE: Duration = Duration::from_secs(30);

/// Senders remembered for replay detection; past this the quiet ones are
/// forgotten.
const MAX_SENDERS: usize = 1024;

/// Shortest time between two log lines about datagrams with another secret,
/// for the senders that are peers and for all others.
const REFUSED_INTERVAL: Duration = Duration::from_secs(60);

/// State shared with the instances of a cluster.
pub(crate) struct Cluster {
    settings: config::Cluster,

    /// Random id of this process, so it ignores its own datagrams.
    node: u64,

    /// HMAC keyed with `secret`, cloned for each use.
    mac: Hmac<Sha256>,

    keys: ClientKeys,

    /// Rate limiters by id, of the running generation and of the ones still
    /// draining.
    limiters: Mutex<HashMap<String, Vec<Weak<RateLimiter>>>>,

    /// Pools of the running generation and of the ones still draining.
    registries: Mutex<Vec<Weak<Registry>>>,

    /// Datagrams refused so far, by [`Refusal`].
    refused: [AtomicU64; Refusal::ALL.len()],
}

/// Why a datagram was dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Not signed with the secret of this instance.
    Secret,
    /// Signed, but not a message this version reads.
    Malformed,
    /// Older or newer than [`MAX_AGE`].
    Time,
    /// Seen before, or from one sender too many.
    Replay,
}

impl Refusal {
    const ALL: [Self; 4] = [Self::Secret, Self::Malformed, Self::Time, Self::Replay];

    /// Value of the `reason` label.
    fn label(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Malformed => "malformed",
            Self::Time => "time",
            Self::Replay => "replay",
        }
    }
}

/// When a refused secret was logged last. Anyone can send datagrams, from
/// any address: two times are kept, not one for each sender, and strangers
/// do not use up the line of a peer.
#[derive(Default)]
struct SecretWarnings {
    peer: Option<Instant>,
    stranger: Option<Instant>,
}

impl SecretWarnings {
    /// Whether to log a datagram that arrives at `now`.
    fn admit(&mut self, is_peer: bool, now: Instant) -> bool {
        let last = if is_peer {
            &mut self.peer
        } else {
            &mut self.stranger
        };
        let due = last.is_none_or(|last| now.duration_since(last) >= REFUSED_INTERVAL);
        if due {
            *last = Some(now);
        }
        due
    }
}

impl fmt::Debug for Cluster {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cluster")
            .field("listen", &self.settings.listen)
            .field("peers", &self.settings.peers)
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

/// Hashes client keys the same on every instance of a cluster, in a way
/// that cannot be reversed without `secret`.
#[derive(Clone)]
pub(crate) struct ClientKeys(Hmac<Sha256>);

impl fmt::Debug for ClientKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientKeys")
    }
}

impl ClientKeys {
    /// Hash of `bytes`. `kind` separates the kinds of keys; it is never `{`,
    /// the first byte of a signed message.
    pub(crate) fn key(&self, kind: u8, bytes: &[u8]) -> u64 {
        let mut mac = self.0.clone();
        mac.update(&[kind]);
        mac.update(bytes);
        let tag = mac.finalize().into_bytes();
        let mut first = [0; 8];
        first.copy_from_slice(&tag[..8]);
        u64::from_le_bytes(first)
    }
}

/// What one datagram carries.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Message {
    /// Id of the sending process.
    node: u64,

    /// Increases with every datagram of `node`.
    seq: u64,

    /// Unix time of the send, in seconds.
    time: u64,

    items: Vec<Item>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Item {
    /// `count` tokens taken from the bucket `key` of the rate limiter
    /// `limiter`.
    Tokens {
        limiter: String,
        key: u64,
        count: u32,
    },

    /// `count` passive health failures of `upstream` in `pool`.
    Failures {
        pool: String,
        upstream: String,
        count: u32,
    },
}

/// Highest sequence number and last datagram of each sender.
#[derive(Default)]
struct Seen(HashMap<u64, (u64, Instant)>);

impl Cluster {
    pub(crate) fn new(settings: &config::Cluster) -> Self {
        use hmac::KeyInit;

        let mut node = [0; 8];
        aws_lc_rs::rand::fill(&mut node).expect("the random generator of the system works");
        let mac = Hmac::<Sha256>::new_from_slice(settings.secret.as_bytes())
            .expect("HMAC accepts keys of any size");
        Self {
            keys: ClientKeys(mac.clone()),
            mac,
            settings: settings.clone(),
            node: u64::from_le_bytes(node),
            limiters: Mutex::default(),
            registries: Mutex::default(),
            refused: Default::default(),
        }
    }

    /// Datagrams refused so far for each reason.
    pub(crate) fn refused(&self) -> impl Iterator<Item = (&'static str, u64)> {
        Refusal::ALL
            .into_iter()
            .zip(&self.refused)
            .map(|(reason, count)| (reason.label(), count.load(Ordering::Relaxed)))
    }

    /// The `[cluster]` table this cluster runs with.
    pub(crate) fn settings(&self) -> &config::Cluster {
        &self.settings
    }

    /// How rate limiters of this cluster key their clients.
    pub(crate) fn client_keys(&self) -> &ClientKeys {
        &self.keys
    }

    /// Shares the tokens of `limiter` under `id`, the same on every
    /// instance.
    pub(crate) fn register(&self, id: String, limiter: &Arc<RateLimiter>) {
        let mut limiters = self.limiters.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = limiters.entry(id).or_default();
        entry.retain(|limiter| limiter.strong_count() > 0);
        entry.push(Arc::downgrade(limiter));
    }

    /// Shares the passive health failures of the pools of `registry`.
    pub(crate) fn follow(&self, registry: &Arc<Registry>) {
        let mut registries = self
            .registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registries.retain(|registry| registry.strong_count() > 0);
        registries.push(Arc::downgrade(registry));
    }

    /// Sends the state to the peers every `interval` and applies what they
    /// send, until aborted.
    pub(crate) async fn run(self: Arc<Self>, socket: UdpSocket) {
        let mut ticks = tokio::time::interval(self.settings.interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut buffer = vec![0; 65_536];
        let mut seen = Seen::default();
        let mut sent = HashMap::new();
        let mut seq = 0;
        let mut peers = BTreeSet::new();
        let mut problems = Vec::new();
        let mut warnings = SecretWarnings::default();
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    let (resolved, failed) = resolve(&self.settings.peers).await;
                    if resolved != peers {
                        let list: Vec<String> =
                            resolved.iter().map(SocketAddr::to_string).collect();
                        info!("Cluster => {} peer addresses: {}", list.len(), list.join(", "));
                        peers = resolved;
                    }
                    if failed != problems {
                        for problem in &failed {
                            error!("Cluster => peer {problem}");
                        }
                        problems = failed;
                    }
                    let items = self.collect(&mut sent);
                    if items.is_empty() || peers.is_empty() {
                        continue;
                    }
                    for message in pack(self.node, &mut seq, unix_time(), items) {
                        let datagram = seal(&self.mac, &message);
                        for peer in &peers {
                            // A peer that is gone misses this state, nothing more.
                            let _ = socket.send_to(&datagram, peer).await;
                        }
                    }
                }
                received = socket.recv_from(&mut buffer) => {
                    let Ok((length, sender)) = received else {
                        continue;
                    };
                    let refusal = match self.open(&buffer[..length], unix_time(), &mut seen) {
                        Ok(Some(message)) => {
                            self.apply(message.items);
                            continue;
                        }
                        Ok(None) => continue,
                        Err(refusal) => refusal,
                    };
                    self.refused[refusal as usize].fetch_add(1, Ordering::Relaxed);
                    let is_peer = peers.contains(&sender);
                    if refusal == Refusal::Secret && warnings.admit(is_peer, Instant::now()) {
                        let who = if is_peer { "peer " } else { "" };
                        warn!(
                            "Cluster => ignoring datagrams of {who}{sender}: not signed with the \
                             `secret` of this instance (logged once a minute at most, counted in \
                             rxh_cluster_refused_datagrams_total)"
                        );
                    }
                }
            }
        }
    }

    /// What happened here since the previous call. `sent` holds the passive
    /// failure count of each backend at that call.
    fn collect(&self, sent: &mut HashMap<usize, (Weak<Upstream>, u64)>) -> Vec<Item> {
        let mut items = Vec::new();

        let mut limiters = self.limiters.lock().unwrap_or_else(PoisonError::into_inner);
        limiters.retain(|_, instances| {
            instances.retain(|limiter| limiter.strong_count() > 0);
            !instances.is_empty()
        });
        for (id, instances) in limiters.iter() {
            for limiter in instances.iter().filter_map(Weak::upgrade) {
                for (key, count) in limiter.take_pending() {
                    items.push(Item::Tokens {
                        limiter: id.clone(),
                        key,
                        count,
                    });
                }
            }
        }
        drop(limiters);

        // Keyed by the backend itself: a reload makes new ones of those that
        // changed, which start counting from zero, and shares the others
        // between both configurations. The weak reference keeps the address from being
        // reused by another backend.
        let mut counted = HashMap::new();
        for registry in self.registries() {
            for group in registry.groups() {
                for upstream in group.pool.upstreams() {
                    let total = upstream.passive_failures();
                    let identity = Arc::as_ptr(&upstream) as usize;
                    if counted.contains_key(&identity) {
                        continue;
                    }
                    let before = sent.get(&identity).map_or(0, |(_, total)| *total);
                    if total > before {
                        items.push(Item::Failures {
                            pool: group.pool.name().to_owned(),
                            upstream: upstream.address().to_owned(),
                            count: u32::try_from(total - before).unwrap_or(u32::MAX),
                        });
                    }
                    counted.insert(identity, (Arc::downgrade(&upstream), total));
                }
            }
        }
        *sent = counted;
        items
    }

    /// Applies the state of a peer. Nothing of it is sent on.
    fn apply(&self, items: Vec<Item>) {
        let registries = self.registries();
        for item in items {
            match item {
                Item::Tokens {
                    limiter,
                    key,
                    count,
                } => {
                    let limiters = self.limiters.lock().unwrap_or_else(PoisonError::into_inner);
                    let instances = limiters.get(&limiter).into_iter().flatten();
                    for limiter in instances.filter_map(Weak::upgrade) {
                        limiter.absorb(key, count);
                    }
                }
                Item::Failures {
                    pool,
                    upstream,
                    count,
                } => {
                    let mut told: Vec<Arc<Upstream>> = Vec::new();
                    for registry in &registries {
                        let Some(group) = registry.get(&pool) else {
                            continue;
                        };
                        for member in group.pool.upstreams() {
                            let known = told.iter().any(|other| Arc::ptr_eq(other, &member));
                            if member.address() == upstream && !known {
                                member.record_peer_failures(count);
                                told.push(member);
                            }
                        }
                    }
                }
            }
        }
    }

    fn registries(&self) -> Vec<Arc<Registry>> {
        let mut registries = self
            .registries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registries.retain(|registry| registry.strong_count() > 0);
        registries.iter().filter_map(Weak::upgrade).collect()
    }

    /// The message of `datagram`, if it is signed with `secret`, is recent
    /// and was not seen before; `None` if this process sent it. `now` is the
    /// Unix time in seconds.
    fn open(&self, datagram: &[u8], now: u64, seen: &mut Seen) -> Result<Option<Message>, Refusal> {
        let (tag, body) = datagram
            .split_at_checked(TAG_LENGTH)
            .ok_or(Refusal::Secret)?;
        let mut mac = self.mac.clone();
        mac.update(body);
        mac.verify_slice(tag).map_err(|_| Refusal::Secret)?;
        let message: Message = serde_json::from_slice(body).map_err(|_| Refusal::Malformed)?;
        if message.node == self.node {
            return Ok(None);
        }
        if message.time.abs_diff(now) > MAX_AGE.as_secs() {
            return Err(Refusal::Time);
        }
        if !seen.admit(message.node, message.seq) {
            return Err(Refusal::Replay);
        }
        Ok(Some(message))
    }
}

impl Seen {
    /// True if `seq` is higher than any seen from `node`, which is then
    /// remembered.
    // ponytail: datagrams reordered on the way are dropped as replays; a
    // sliding window (as in IPsec) keeps them if reordering shows up.
    fn admit(&mut self, node: u64, seq: u64) -> bool {
        let now = Instant::now();
        if let Some((last, _)) = self.0.get(&node)
            && seq <= *last
        {
            return false;
        }
        if self.0.len() >= MAX_SENDERS && !self.0.contains_key(&node) {
            // Peers that restarted get a new id; forget the quiet ones.
            self.0
                .retain(|_, (_, at)| now.duration_since(*at) < MAX_AGE * 2);
            if self.0.len() >= MAX_SENDERS {
                return false;
            }
        }
        self.0.insert(node, (seq, now));
        true
    }
}

/// Binds the UDP socket of `[cluster] listen`. On Unix the port can be bound
/// twice by the same user, so the process of `rxh upgrade` starts while the
/// old one still runs.
pub(crate) fn bind(listen: SocketAddr) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(
        Domain::for_address(listen),
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&listen.into())?;
    UdpSocket::from_std(socket.into())
}

/// Addresses of `peers`, and one message per peer that did not resolve.
async fn resolve(peers: &[String]) -> (BTreeSet<SocketAddr>, Vec<String>) {
    let mut addresses = BTreeSet::new();
    let mut failed = Vec::new();
    for peer in peers {
        match tokio::net::lookup_host(peer.as_str()).await {
            Ok(found) => addresses.extend(found),
            Err(err) => failed.push(format!("{peer}: {err}")),
        }
    }
    (addresses, failed)
}

/// `items` split into messages that each fit in a datagram. Every message
/// gets the next `seq`.
fn pack(node: u64, seq: &mut u64, time: u64, items: Vec<Item>) -> Vec<Message> {
    let room = MAX_DATAGRAM - TAG_LENGTH - HEADER_ROOM;
    let mut messages = Vec::new();
    let mut current = Vec::new();
    let mut size = 0;
    for item in items {
        let length = serde_json::to_vec(&item).map_or(0, |json| json.len()) + 1;
        if !current.is_empty() && size + length > room {
            messages.push(std::mem::take(&mut current));
            size = 0;
        }
        size += length;
        current.push(item);
    }
    if !current.is_empty() {
        messages.push(current);
    }
    messages
        .into_iter()
        .map(|items| {
            *seq += 1;
            Message {
                node,
                seq: *seq,
                time,
                items,
            }
        })
        .collect()
}

/// `message` as a datagram: its tag, then its JSON.
fn seal(mac: &Hmac<Sha256>, message: &Message) -> Vec<u8> {
    let body = serde_json::to_vec(message).expect("a message serializes");
    let mut mac = mac.clone();
    mac.update(&body);
    let mut datagram = mac.finalize().into_bytes().to_vec();
    datagram.extend(body);
    datagram
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use hyper::HeaderMap;
    use rxh_core::config::Config;

    use super::*;

    const SECRET: &str = "0123456789abcdef";

    fn cluster(secret: &str) -> Cluster {
        Cluster::new(&config::Cluster {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            peers: vec![String::from("127.0.0.1:1")],
            secret: secret.to_owned(),
            interval: Duration::from_secs(1),
        })
    }

    fn message(node: u64, seq: u64, time: u64) -> Message {
        Message {
            node,
            seq,
            time,
            items: vec![Item::Tokens {
                limiter: String::from("web"),
                key: 7,
                count: 2,
            }],
        }
    }

    #[test]
    fn only_signed_fresh_new_datagrams_of_others_are_opened() {
        let (a, b) = (cluster(SECRET), cluster(SECRET));
        let mut seen = Seen::default();
        let now = 1_000_000;
        let datagram = seal(&a.mac, &message(a.node, 1, now));

        assert_eq!(
            b.open(&datagram, now, &mut seen),
            Ok(Some(message(a.node, 1, now)))
        );
        let refused = |reason| Err::<Option<Message>, _>(reason);
        assert_eq!(
            b.open(&datagram, now, &mut seen),
            refused(Refusal::Replay),
            "a replay"
        );
        let older = seal(&a.mac, &message(a.node, 1, now));
        assert_eq!(
            b.open(&older, now, &mut seen),
            refused(Refusal::Replay),
            "a sequence already seen"
        );
        let next = seal(&a.mac, &message(a.node, 2, now + 30));
        assert!(b.open(&next, now, &mut seen).is_ok(), "30s of skew is fine");

        let stale = seal(&a.mac, &message(a.node, 3, now - 31));
        assert_eq!(
            b.open(&stale, now, &mut seen),
            refused(Refusal::Time),
            "too old"
        );
        let future = seal(&a.mac, &message(a.node, 4, now + 31));
        assert_eq!(
            b.open(&future, now, &mut seen),
            refused(Refusal::Time),
            "too new"
        );

        let own = seal(&b.mac, &message(b.node, 1, now));
        assert_eq!(b.open(&own, now, &mut seen), Ok(None), "its own datagram");

        let other = cluster("another secret!!");
        let forged = seal(&other.mac, &message(a.node, 10, now));
        assert_eq!(
            b.open(&forged, now, &mut seen),
            refused(Refusal::Secret),
            "another secret"
        );

        let mut altered = seal(&a.mac, &message(a.node, 11, now));
        let last = altered.len() - 3;
        altered[last] ^= 1;
        assert_eq!(
            b.open(&altered, now, &mut seen),
            refused(Refusal::Secret),
            "altered body"
        );

        let mut garbage = a.mac.clone();
        garbage.update(b"not json");
        let mut signed = garbage.finalize().into_bytes().to_vec();
        signed.extend(b"not json");
        assert_eq!(
            b.open(&signed, now, &mut seen),
            refused(Refusal::Malformed),
            "signed, not a message"
        );
        assert_eq!(
            b.open(&[0; 10], now, &mut seen),
            refused(Refusal::Secret),
            "shorter than a tag"
        );
    }

    #[test]
    fn a_wrong_secret_is_logged_once_a_minute_for_peers_and_for_strangers() {
        let mut warnings = SecretWarnings::default();
        let start = Instant::now();
        assert!(warnings.admit(/* is_peer= */ false, start));
        for second in 0..60 {
            let now = start + Duration::from_secs(second);
            assert!(!warnings.admit(/* is_peer= */ false, now));
            // The flood of strangers does not hide a peer.
            assert_eq!(warnings.admit(/* is_peer= */ true, now), second == 0);
        }
        assert!(warnings.admit(/* is_peer= */ false, start + REFUSED_INTERVAL));
    }

    #[test]
    fn senders_are_forgotten_only_past_the_limit() {
        let mut seen = Seen::default();
        for node in 0..MAX_SENDERS as u64 {
            assert!(seen.admit(node, 1));
        }
        assert!(!seen.admit(5, 1));
        // All are recent: a new sender is refused rather than letting old
        // sequences be replayed.
        assert!(!seen.admit(u64::MAX, 1));
        assert!(seen.admit(5, 2));
    }

    #[test]
    fn large_states_are_split_into_small_datagrams() {
        let mac = cluster(SECRET).mac;
        let items: Vec<Item> = (0..500)
            .map(|key| Item::Tokens {
                limiter: String::from("servers[0]/match[3]"),
                key: u64::MAX - key,
                count: u32::MAX,
            })
            .collect();
        let mut seq = 41;
        let messages = pack(9, &mut seq, u64::MAX, items.clone());
        assert!(messages.len() > 1);
        assert_eq!(seq, 41 + messages.len() as u64);
        let mut unpacked = Vec::new();
        for (index, message) in messages.into_iter().enumerate() {
            assert_eq!(message.seq, 42 + index as u64);
            let datagram = seal(&mac, &message);
            assert!(datagram.len() <= MAX_DATAGRAM, "{} bytes", datagram.len());
            unpacked.extend(message.items);
        }
        assert_eq!(unpacked, items);
        assert!(pack(9, &mut seq, 0, Vec::new()).is_empty());
    }

    #[test]
    fn client_keys_depend_on_the_secret_only() {
        let (a, b, other) = (
            cluster(SECRET),
            cluster(SECRET),
            cluster("another secret!!"),
        );
        let key = |cluster: &Cluster, kind: u8| cluster.client_keys().key(kind, b"alice");
        assert_eq!(key(&a, b'h'), key(&b, b'h'));
        assert_ne!(key(&a, b'h'), key(&other, b'h'));
        assert_ne!(key(&a, b'h'), key(&a, b'4'));
    }

    /// A configuration with one rate limited server and one pool with
    /// passive health checks, with its limiter registered to `cluster`.
    fn instance(cluster: &Cluster) -> (Arc<RateLimiter>, Arc<Registry>) {
        let config = Config::from_toml(
            "[upstream.web]\nbackends = [\"127.0.0.1:1\"]\n\
             passive = { max_fails = 2, fail_duration = \"1m\" }\n",
        )
        .expect("valid");
        let registry = Arc::new(Registry::build(&config).expect("builds"));
        cluster.follow(&registry);
        let limit = config::RateLimit {
            rate: 1,
            per: Duration::from_secs(3600),
            burst: Some(2),
            key: config::RateLimitKey::ClientIp,
        };
        let limiter = Arc::new(RateLimiter::new(&limit, Some(cluster)));
        cluster.register(String::from("web"), &limiter);
        (limiter, registry)
    }

    #[test]
    fn state_moves_from_one_instance_to_the_other_and_never_back() {
        let (a, b) = (cluster(SECRET), cluster(SECRET));
        let (limiter_a, registry_a) = instance(&a);
        let (limiter_b, registry_b) = instance(&b);
        let client = IpAddr::from([192, 0, 2, 1]);
        let headers = HeaderMap::new();
        let upstream_a = &registry_a.get("web").expect("pool").pool.upstreams()[0];
        let upstream_b = &registry_b.get("web").expect("pool").pool.upstreams()[0];

        assert!(limiter_a.check(client, &headers).is_ok());
        assert!(limiter_a.check(client, &headers).is_ok());
        upstream_a.record_failure();
        upstream_a.record_failure();
        assert!(!upstream_a.is_healthy());

        let mut sent_a = HashMap::new();
        let items = a.collect(&mut sent_a);
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(a.collect(&mut sent_a).is_empty(), "sent once");

        assert!(upstream_b.is_healthy());
        b.apply(items);
        assert!(
            limiter_b.check(client, &headers).is_err(),
            "the burst was spent on the other instance"
        );
        assert!(
            !upstream_b.is_healthy(),
            "the failures of the other instance count"
        );

        // What came from a peer is not sent back to it.
        assert!(b.collect(&mut HashMap::new()).is_empty());
    }

    #[test]
    fn a_backend_two_generations_share_counts_once() {
        let a = cluster(SECRET);
        let (_limiter, old) = instance(&a);
        let (_other, new) = instance(&a);
        new.inherit(&old);
        let upstream = &new.get("web").expect("pool").pool.upstreams()[0];
        upstream.record_failure();

        let items = a.collect(&mut HashMap::new());
        let [Item::Failures { count: 1, .. }] = &items[..] else {
            panic!("one failure, told once: {items:?}");
        };
        let before = upstream.fails();
        a.apply(items);
        assert_eq!(upstream.fails(), before + 1);
    }

    #[test]
    fn dropped_generations_are_forgotten() {
        let a = cluster(SECRET);
        let (limiter, registry) = instance(&a);
        drop((limiter, registry));
        assert!(a.collect(&mut HashMap::new()).is_empty());
        assert!(a.limiters.lock().unwrap().is_empty());
        assert!(a.registries().is_empty());
    }
}
