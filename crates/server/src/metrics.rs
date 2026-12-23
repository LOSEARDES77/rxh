//! Prometheus metrics in the text exposition format 0.0.4, written by hand.
//!
//! Request and connection counters live in a process wide registry keyed by
//! label values, so they survive configuration reloads. A server keeps its
//! counters while a listener or a connection holds them, see
//! [`Metrics::hold`]. Upstream metrics are read from the live pools when
//! scraped.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde::Serialize;

use crate::registry::Registry;

/// Upper bounds of the request duration histogram, in seconds.
pub(crate) const BUCKETS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Debug, Default)]
struct Histogram {
    /// Observations at most each bound, not cumulative.
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

#[derive(Debug, Default)]
struct HttpStats {
    codes: BTreeMap<u16, u64>,
    duration: Histogram,
}

/// Keyed by server so that lookups by `&str` do not allocate.
#[derive(Debug, Default)]
struct Counters {
    /// How many [`Held`] name each server. Only these are counted.
    holders: BTreeMap<String, usize>,
    http: BTreeMap<String, HttpStats>,
    l4: BTreeMap<String, BTreeMap<&'static str, u64>>,
    limits: BTreeMap<String, LimitStats>,
}

/// What `max_connections` did to the clients of a server.
#[derive(Debug, Default)]
struct LimitStats {
    /// Times the limit was reached.
    reached: u64,
    /// Idle connections closed for new clients.
    idle_closed: u64,
}

/// Counters of one server at one point in time.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(crate) struct ServerCounters {
    /// HTTP responses by status class, 1xx to 5xx.
    pub(crate) status: [u64; 5],
    pub(crate) duration_count: u64,
    pub(crate) duration_sum: f64,
    /// Requests per bucket of [`BUCKETS`], not cumulative.
    pub(crate) duration_buckets: [u64; BUCKETS.len()],
    /// Layer 4 connections and UDP sessions.
    pub(crate) connections: u64,
}

/// Entry of `map` for `key`, allocating the key only the first time.
fn entry<'a, V: Default>(map: &'a mut BTreeMap<String, V>, key: &str) -> &'a mut V {
    if !map.contains_key(key) {
        map.insert(key.to_owned(), V::default());
    }
    map.get_mut(key).expect("inserted above")
}

/// Process wide metrics.
#[derive(Debug, Default)]
pub(crate) struct Metrics {
    // ponytail: one mutex for all counters, shard per server if contention shows up.
    counters: Mutex<Counters>,
}

/// Keeps the counters of some servers, until dropped.
#[derive(Debug)]
pub(crate) struct Held {
    metrics: &'static Metrics,
    servers: BTreeSet<String>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut counters = self.metrics.lock();
        for server in &self.servers {
            let Some(holders) = counters.holders.get_mut(server) else {
                continue;
            };
            *holders -= 1;
            if *holders == 0 {
                counters.holders.remove(server);
                counters.http.remove(server);
                counters.l4.remove(server);
                counters.limits.remove(server);
            }
        }
    }
}

/// The metrics of this process.
pub(crate) fn global() -> &'static Metrics {
    static METRICS: OnceLock<Metrics> = OnceLock::new();
    METRICS.get_or_init(Metrics::default)
}

impl Metrics {
    fn lock(&self) -> std::sync::MutexGuard<'_, Counters> {
        self.counters.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts the requests and connections of `servers` until the result is
    /// dropped. A reload holds the servers of the new configuration before
    /// the old one lets go, so the counters of those that stay go on. The
    /// last holder of a server takes its counters away: one that comes back
    /// later starts at zero, like after a restart.
    pub(crate) fn hold(&'static self, servers: BTreeSet<String>) -> Held {
        let mut counters = self.lock();
        for server in &servers {
            *entry(&mut counters.holders, server) += 1;
        }
        drop(counters);
        Held {
            metrics: self,
            servers,
        }
    }

    /// Counts a finished HTTP request.
    pub(crate) fn record_http(&self, server: &str, status: u16, duration: Duration) {
        let mut counters = self.lock();
        if !counters.holders.contains_key(server) {
            return;
        }
        let stats = entry(&mut counters.http, server);
        *stats.codes.entry(status).or_default() += 1;

        let seconds = duration.as_secs_f64();
        let histogram = &mut stats.duration;
        if let Some(bucket) = BUCKETS.iter().position(|bound| seconds <= *bound) {
            histogram.buckets[bucket] += 1;
        }
        histogram.count += 1;
        histogram.sum += seconds;
    }

    /// Counts an accepted layer 4 connection or UDP session.
    pub(crate) fn record_l4(&self, server: &str, protocol: &'static str) {
        let mut counters = self.lock();
        if counters.holders.contains_key(server) {
            *entry(&mut counters.l4, server).entry(protocol).or_default() += 1;
        }
    }

    /// Counts one time that a listener reached `max_connections`.
    pub(crate) fn record_limit_reached(&self, server: &str) {
        let mut counters = self.lock();
        if counters.holders.contains_key(server) {
            entry(&mut counters.limits, server).reached += 1;
        }
    }

    /// Counts `count` idle connections closed to make room for new clients.
    pub(crate) fn record_idle_closed(&self, server: &str, count: usize) {
        let mut counters = self.lock();
        if count > 0 && counters.holders.contains_key(server) {
            entry(&mut counters.limits, server).idle_closed += count as u64;
        }
    }

    /// Copy of the request and connection counters of every server.
    pub(crate) fn snapshot(&self) -> BTreeMap<String, ServerCounters> {
        let counters = self.lock();
        let mut snapshot: BTreeMap<String, ServerCounters> = BTreeMap::new();
        for (server, stats) in &counters.http {
            let server_counters = snapshot.entry(server.clone()).or_default();
            for (code, count) in &stats.codes {
                if let class @ 1..=5 = usize::from(code / 100) {
                    server_counters.status[class - 1] += count;
                }
            }
            server_counters.duration_count = stats.duration.count;
            server_counters.duration_sum = stats.duration.sum;
            server_counters.duration_buckets = stats.duration.buckets;
        }
        for (server, protocols) in &counters.l4 {
            snapshot.entry(server.clone()).or_default().connections = protocols.values().sum();
        }
        snapshot
    }

    /// Renders every metric for the pools of `registry`.
    pub(crate) fn render(&self, registry: &Registry) -> String {
        let mut out = String::new();
        let counters = self.lock();

        header(&mut out, "rxh_build_info", "Build information.", "gauge");
        let _ = writeln!(
            out,
            "rxh_build_info{{version=\"{}\"}} 1",
            escape(crate::VERSION)
        );

        header(
            &mut out,
            "rxh_http_requests_total",
            "HTTP requests served.",
            "counter",
        );
        for (server, stats) in &counters.http {
            for (code, count) in &stats.codes {
                let _ = writeln!(
                    out,
                    "rxh_http_requests_total{{server=\"{}\",code=\"{code}\"}} {count}",
                    escape(server)
                );
            }
        }

        header(
            &mut out,
            "rxh_http_request_duration_seconds",
            "Time to send the response headers.",
            "histogram",
        );
        for (server, stats) in &counters.http {
            let histogram = &stats.duration;
            let server = escape(server);
            let mut cumulative = 0;
            for (bound, count) in BUCKETS.iter().zip(histogram.buckets) {
                cumulative += count;
                let _ = writeln!(
                    out,
                    "rxh_http_request_duration_seconds_bucket{{server=\"{server}\",le=\"{bound}\"}} {cumulative}"
                );
            }
            let _ = writeln!(
                out,
                "rxh_http_request_duration_seconds_bucket{{server=\"{server}\",le=\"+Inf\"}} {}",
                histogram.count
            );
            let _ = writeln!(
                out,
                "rxh_http_request_duration_seconds_sum{{server=\"{server}\"}} {}",
                histogram.sum
            );
            let _ = writeln!(
                out,
                "rxh_http_request_duration_seconds_count{{server=\"{server}\"}} {}",
                histogram.count
            );
        }

        header(
            &mut out,
            "rxh_l4_connections_total",
            "Layer 4 connections and UDP sessions accepted.",
            "counter",
        );
        for (server, protocols) in &counters.l4 {
            for (protocol, count) in protocols {
                let _ = writeln!(
                    out,
                    "rxh_l4_connections_total{{server=\"{}\",protocol=\"{protocol}\"}} {count}",
                    escape(server)
                );
            }
        }

        type Limit = fn(&LimitStats) -> u64;
        let limits: [(&str, &str, Limit); 2] = [
            (
                "rxh_max_connections_reached_total",
                "Times the server reached max_connections.",
                |stats| stats.reached,
            ),
            (
                "rxh_idle_connections_closed_total",
                "Idle client connections closed at max_connections for new clients.",
                |stats| stats.idle_closed,
            ),
        ];
        for (name, help, value) in limits {
            header(&mut out, name, help, "counter");
            for (server, stats) in &counters.limits {
                let server = escape(server);
                let _ = writeln!(out, "{name}{{server=\"{server}\"}} {}", value(stats));
            }
        }
        drop(counters);

        if let Some(cluster) = registry.cluster() {
            let name = "rxh_cluster_refused_datagrams_total";
            let help = "Datagrams sent to the [cluster] address that were ignored.";
            header(&mut out, name, help, "counter");
            for (reason, count) in cluster.refused() {
                let _ = writeln!(out, "{name}{{reason=\"{reason}\"}} {count}");
            }
        }

        let upstreams: Vec<_> = registry
            .groups()
            .flat_map(|group| {
                let pool = group.pool.name().to_owned();
                group
                    .pool
                    .upstreams()
                    .into_iter()
                    .map(move |upstream| (pool.clone(), upstream))
            })
            .collect();

        // Counts print as integers: `Display` of a whole `f64` has no decimals.
        type Value = fn(&rxh_core::pool::Upstream) -> f64;
        let families: [(&str, &str, &str, Value); 8] = [
            (
                "rxh_upstream_requests_total",
                "Requests and connections sent to the upstream.",
                "counter",
                |upstream| upstream.total_requests() as f64,
            ),
            (
                "rxh_upstream_failures_total",
                "Requests and connections to the upstream that failed without a response.",
                "counter",
                |upstream| upstream.total_failures() as f64,
            ),
            (
                "rxh_upstream_retries_total",
                "Requests and connections tried again after failing on the upstream.",
                "counter",
                |upstream| upstream.total_retries() as f64,
            ),
            (
                "rxh_upstream_responses_total",
                "HTTP responses received from the upstream.",
                "counter",
                |upstream| upstream.total_responses() as f64,
            ),
            (
                "rxh_upstream_server_errors_total",
                "HTTP responses with a 5xx status received from the upstream.",
                "counter",
                |upstream| upstream.total_server_errors() as f64,
            ),
            (
                "rxh_upstream_response_seconds_total",
                "Time to the response headers of the upstream, summed over its responses.",
                "counter",
                |upstream| upstream.total_response_time().as_secs_f64(),
            ),
            (
                "rxh_upstream_active_requests",
                "Requests and connections in flight.",
                "gauge",
                |upstream| upstream.active_requests() as f64,
            ),
            (
                "rxh_upstream_healthy",
                "1 if the upstream is healthy, 0 otherwise.",
                "gauge",
                |upstream| f64::from(u8::from(upstream.is_healthy())),
            ),
        ];
        for (name, help, kind, value) in families {
            header(&mut out, name, help, kind);
            for (pool, upstream) in &upstreams {
                let _ = writeln!(
                    out,
                    "{name}{{pool=\"{}\",upstream=\"{}\"}} {}",
                    escape(pool),
                    escape(upstream.address()),
                    value(upstream)
                );
            }
        }

        out
    }
}

fn header(out: &mut String, name: &str, help: &str, kind: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

/// Escapes a label value: backslash, double quote and newline.
fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().copied().map(String::from).collect()
    }

    #[test]
    fn counters_go_with_the_last_holder_of_their_server() {
        let metrics: &'static Metrics = Box::leak(Box::default());
        let old = metrics.hold(names(&["stays", "goes"]));
        metrics.record_http("stays", 200, Duration::ZERO);
        metrics.record_http("goes", 200, Duration::ZERO);
        metrics.record_l4("goes", "tcp");

        let new = metrics.hold(names(&["stays"]));
        assert_eq!(metrics.snapshot().len(), 2, "the old one still drains");
        metrics.record_limit_reached("goes");
        drop(old);
        metrics.record_http("goes", 200, Duration::ZERO);
        metrics.record_l4("goes", "tcp");
        metrics.record_limit_reached("goes");
        metrics.record_idle_closed("goes", 1);
        assert!(metrics.lock().limits.is_empty());
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.keys().collect::<Vec<_>>(), ["stays"]);
        assert_eq!(snapshot["stays"].duration_count, 1);

        let _back = metrics.hold(names(&["goes"]));
        metrics.record_http("goes", 200, Duration::ZERO);
        assert_eq!(metrics.snapshot()["goes"].duration_count, 1);
        drop(new);
        assert_eq!(metrics.snapshot().len(), 1);
    }

    #[test]
    fn escapes_label_values() {
        assert_eq!(escape("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
    }

    #[test]
    fn histogram_is_cumulative() {
        let metrics: &'static Metrics = Box::leak(Box::default());
        let _held = metrics.hold(names(&["s", "t"]));
        metrics.record_http("s", 200, Duration::from_millis(7));
        metrics.record_http("s", 500, Duration::from_secs(20));
        let registry = Registry::build(&rxh_core::config::Config::default()).expect("empty");
        let text = metrics.render(&registry);
        assert!(text.contains("le=\"0.005\"} 0"));
        assert!(text.contains("le=\"0.01\"} 1"));
        assert!(text.contains("le=\"10\"} 1"));
        assert!(text.contains("le=\"+Inf\"} 2"));
        assert!(text.contains("code=\"500\"} 1"));
    }

    #[test]
    fn snapshot_groups_status_classes() {
        let metrics: &'static Metrics = Box::leak(Box::default());
        let _held = metrics.hold(names(&["s", "t"]));
        for status in [200, 204, 404, 503] {
            metrics.record_http("s", status, Duration::from_millis(7));
        }
        metrics.record_l4("t", "tcp");
        metrics.record_l4("t", "udp");
        let snapshot = metrics.snapshot();
        let web = &snapshot["s"];
        assert_eq!(web.status, [0, 2, 0, 1, 1]);
        assert_eq!(web.duration_count, 4);
        assert_eq!(web.duration_buckets[1], 4);
        assert_eq!(snapshot["t"].connections, 2);
    }
}
