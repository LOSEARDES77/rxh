//! `rate_limit`: a token bucket per client, in memory, shared with the
//! peers of a `[cluster]`.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::mem;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hyper::HeaderMap;
use hyper::header::HeaderName;
use rxh_core::config;

use crate::cluster::{ClientKeys, Cluster};

/// Number of buckets before the first sweep of the idle ones.
const SWEEP_AT: usize = 1024;

/// Clients whose tokens are kept for the next send to the cluster.
// ponytail: past this, the tokens of new clients stay local until the next
// send; raise it if a flood of distinct clients must be shared too.
const MAX_PENDING: usize = 65_536;

/// Runtime state of one `rate_limit` table.
#[derive(Debug)]
pub(crate) struct RateLimiter {
    /// Tokens a bucket gains per second.
    refill: f64,

    /// Capacity of a bucket; a new client starts with a full one.
    burst: f64,

    /// Header whose value identifies a client, else the client IP does.
    header: Option<HeaderName>,

    /// Hashes header values, so a client cannot make the keys large.
    hasher: RandomState,

    /// Keys every client by a hash that all the instances of the cluster
    /// compute the same; `None` outside a cluster.
    cluster: Option<ClientKeys>,

    buckets: Mutex<Buckets>,
}

#[derive(Debug)]
struct Buckets {
    map: HashMap<Key, Bucket>,

    /// Size of `map` at which full buckets are removed.
    sweep_at: usize,

    /// Tokens taken here per client since the last send to the cluster.
    pending: HashMap<u64, u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Ip(IpAddr),
    Hash(u64),
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    updated: Instant,
}

impl RateLimiter {
    /// The limiter of `limit`, keying clients like the instances of
    /// `cluster` do.
    pub(crate) fn new(limit: &config::RateLimit, cluster: Option<&Cluster>) -> Self {
        let header = match &limit.key {
            config::RateLimitKey::ClientIp => None,
            config::RateLimitKey::Header(name) => Some(
                HeaderName::from_bytes(name.as_bytes())
                    .expect("the configuration parser checked the header name"),
            ),
        };
        Self {
            refill: f64::from(limit.rate) / limit.per.as_secs_f64(),
            burst: f64::from(limit.burst()),
            header,
            hasher: RandomState::new(),
            cluster: cluster.map(|cluster| cluster.client_keys().clone()),
            buckets: Mutex::new(Buckets {
                map: HashMap::new(),
                sweep_at: SWEEP_AT,
                pending: HashMap::new(),
            }),
        }
    }

    /// Takes one token for the request of `client`. On an empty bucket,
    /// returns how long until the next token.
    pub(crate) fn check(&self, client: IpAddr, headers: &HeaderMap) -> Result<(), Duration> {
        let value = self.header.as_ref().and_then(|name| headers.get(name));
        let client = client.to_canonical();
        let key = match (&self.cluster, value) {
            (Some(keys), Some(value)) => Key::Hash(keys.key(b'h', value.as_bytes())),
            (Some(keys), None) => Key::Hash(match client {
                IpAddr::V4(ip) => keys.key(b'4', &ip.octets()),
                IpAddr::V6(ip) => keys.key(b'6', &ip.octets()),
            }),
            (None, Some(value)) => Key::Hash(self.hasher.hash_one(value.as_bytes())),
            (None, None) => Key::Ip(client),
        };
        self.take(key, Instant::now())
    }

    fn take(&self, key: Key, now: Instant) -> Result<(), Duration> {
        let mut buckets = self.lock(now);
        let bucket = self.bucket(&mut buckets, key, now);
        if bucket.tokens < 1.0 {
            return Err(Duration::from_secs_f64((1.0 - bucket.tokens) / self.refill));
        }
        bucket.tokens -= 1.0;
        if self.cluster.is_some()
            && let Key::Hash(hash) = key
            && (buckets.pending.len() < MAX_PENDING || buckets.pending.contains_key(&hash))
        {
            let count = buckets.pending.entry(hash).or_insert(0);
            *count = count.saturating_add(1);
        }
        Ok(())
    }

    /// Takes `count` tokens that a cluster peer took for the client `key`.
    /// They are not sent on.
    pub(crate) fn absorb(&self, key: u64, count: u32) {
        let now = Instant::now();
        let mut buckets = self.lock(now);
        let bucket = self.bucket(&mut buckets, Key::Hash(key), now);
        bucket.tokens = (bucket.tokens - f64::from(count)).max(0.0);
    }

    /// Tokens taken here per client since the previous call, for the
    /// cluster peers.
    pub(crate) fn take_pending(&self) -> Vec<(u64, u32)> {
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        mem::take(&mut buckets.pending).into_iter().collect()
    }

    /// The buckets, with the full ones swept when there are many.
    fn lock(&self, now: Instant) -> MutexGuard<'_, Buckets> {
        let mut buckets = self
            .buckets
            .lock()
            .expect("nothing panics while holding the bucket lock");
        if buckets.map.len() >= buckets.sweep_at {
            // A full bucket is the same as no bucket.
            buckets
                .map
                .retain(|_, bucket| self.tokens(bucket, now) < self.burst);
            buckets.sweep_at = (buckets.map.len() * 2).max(SWEEP_AT);
        }
        buckets
    }

    /// The bucket of `key`, refilled up to `now`.
    fn bucket<'a>(&self, buckets: &'a mut Buckets, key: Key, now: Instant) -> &'a mut Bucket {
        let bucket = buckets.map.entry(key).or_insert(Bucket {
            tokens: self.burst,
            updated: now,
        });
        bucket.tokens = self.tokens(bucket, now);
        bucket.updated = now;
        bucket
    }

    /// Tokens of `bucket` at `now`.
    fn tokens(&self, bucket: &Bucket, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(bucket.updated);
        (bucket.tokens + elapsed.as_secs_f64() * self.refill).min(self.burst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(rate: u32, per: Duration, burst: Option<u32>) -> RateLimiter {
        RateLimiter::new(
            &config::RateLimit {
                rate,
                per,
                burst,
                key: config::RateLimitKey::ClientIp,
            },
            None,
        )
    }

    fn ip(last: u32) -> Key {
        Key::Ip(IpAddr::from(last.to_be_bytes()))
    }

    #[test]
    fn bucket_empties_then_refills_at_the_rate() {
        let limiter = limiter(2, Duration::from_secs(1), Some(3));
        let start = Instant::now();

        for _ in 0..3 {
            assert_eq!(limiter.take(ip(1), start), Ok(()));
        }
        assert_eq!(
            limiter.take(ip(1), start),
            Err(Duration::from_millis(500)),
            "2 per second is one token every 500ms"
        );
        assert_eq!(limiter.take(ip(2), start), Ok(()), "one bucket per client");

        let later = start + Duration::from_millis(500);
        assert_eq!(limiter.take(ip(1), later), Ok(()));
        assert!(limiter.take(ip(1), later).is_err());

        // A long pause refills up to the burst, not beyond.
        let much_later = later + Duration::from_secs(3600);
        for _ in 0..3 {
            assert_eq!(limiter.take(ip(1), much_later), Ok(()));
        }
        assert!(limiter.take(ip(1), much_later).is_err());
    }

    #[test]
    fn per_scales_the_rate_and_burst_defaults_to_rate() {
        let limiter = limiter(2, Duration::from_secs(60), None);
        let start = Instant::now();

        assert_eq!(limiter.take(ip(1), start), Ok(()));
        assert_eq!(limiter.take(ip(1), start), Ok(()));
        assert_eq!(limiter.take(ip(1), start), Err(Duration::from_secs(30)));
    }

    #[test]
    fn header_values_get_their_own_buckets() {
        let limiter = RateLimiter::new(
            &config::RateLimit {
                rate: 1,
                per: Duration::from_secs(60),
                burst: None,
                key: config::RateLimitKey::Header(String::from("X-Api-Key")),
            },
            None,
        );
        let client = IpAddr::from([10, 0, 0, 1]);
        let headers = |key: &str| -> HeaderMap {
            let mut headers = HeaderMap::new();
            headers.insert("x-api-key", key.parse().unwrap());
            headers
        };

        assert!(limiter.check(client, &headers("alice")).is_ok());
        assert!(limiter.check(client, &headers("alice")).is_err());
        assert!(limiter.check(client, &headers("bob")).is_ok());
        // Without the header the client IP is the key.
        assert!(limiter.check(client, &HeaderMap::new()).is_ok());
        assert!(limiter.check(client, &HeaderMap::new()).is_err());
        assert!(
            limiter
                .check(IpAddr::from([10, 0, 0, 2]), &HeaderMap::new())
                .is_ok()
        );
    }

    #[test]
    fn clustered_limiters_key_clients_alike_and_export_only_their_own_tokens() {
        let settings = config::Cluster {
            listen: "127.0.0.1:0".parse().unwrap(),
            peers: vec![String::from("127.0.0.1:1")],
            secret: String::from("0123456789abcdef"),
            interval: Duration::from_secs(1),
        };
        let (a, b) = (Cluster::new(&settings), Cluster::new(&settings));
        let limit = config::RateLimit {
            rate: 1,
            per: Duration::from_secs(3600),
            burst: Some(3),
            key: config::RateLimitKey::Header(String::from("X-Api-Key")),
        };
        let (on_a, on_b) = (
            RateLimiter::new(&limit, Some(&a)),
            RateLimiter::new(&limit, Some(&b)),
        );
        let mut alice = HeaderMap::new();
        alice.insert("x-api-key", "alice".parse().unwrap());
        let client = IpAddr::from([10, 0, 0, 1]);

        assert!(on_a.check(client, &alice).is_ok());
        assert!(on_a.check(client, &alice).is_ok());
        assert!(on_a.check(client, &HeaderMap::new()).is_ok());
        let mut pending = on_a.take_pending();
        pending.sort_unstable();
        assert_eq!(pending.len(), 2, "one entry per client: {pending:?}");
        assert!(on_a.take_pending().is_empty(), "taken once");

        for (key, count) in pending {
            on_b.absorb(key, count);
        }
        assert!(on_b.check(client, &alice).is_ok(), "1 of 3 tokens left");
        assert!(on_b.check(client, &alice).is_err());
        // The client IP has 2 of 3 tokens left on b too.
        assert!(on_b.check(client, &HeaderMap::new()).is_ok());
        assert!(on_b.check(client, &HeaderMap::new()).is_ok());
        assert!(on_b.check(client, &HeaderMap::new()).is_err());
        let mut own = on_b.take_pending();
        own.sort_unstable();
        assert_eq!(
            own.iter().map(|(_, count)| count).sum::<u32>(),
            3,
            "only the tokens b took itself: {own:?}"
        );

        // Outside a cluster nothing is kept for peers.
        let alone = RateLimiter::new(&limit, None);
        assert!(alone.check(client, &alice).is_ok());
        assert!(alone.take_pending().is_empty());
    }

    #[test]
    fn full_buckets_are_swept() {
        let limiter = limiter(1, Duration::from_secs(1), Some(1));
        let start = Instant::now();
        for client in 0..SWEEP_AT as u32 {
            assert_eq!(limiter.take(ip(client), start), Ok(()));
        }
        assert_eq!(limiter.buckets.lock().unwrap().map.len(), SWEEP_AT);

        // Half a second later every bucket is still refilling: all are kept.
        let later = start + Duration::from_millis(500);
        assert!(limiter.take(ip(0), later).is_err());
        let buckets = limiter.buckets.lock().unwrap();
        assert_eq!(buckets.map.len(), SWEEP_AT);
        assert_eq!(buckets.sweep_at, SWEEP_AT * 2);
        drop(buckets);

        // Once they are full again they are dropped at the next sweep.
        for client in SWEEP_AT as u32..2 * SWEEP_AT as u32 {
            assert_eq!(limiter.take(ip(client), later), Ok(()));
        }
        let much_later = later + Duration::from_secs(5);
        assert_eq!(limiter.take(ip(0), much_later), Ok(()));
        let buckets = limiter.buckets.lock().unwrap();
        assert_eq!(buckets.map.len(), 1, "only the bucket just used is left");
        assert_eq!(buckets.sweep_at, SWEEP_AT);
    }
}
