//! Live load balancing groups of one configuration generation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::Arc;

use regex::Regex;
use rxh_core::config::{
    Action, Config, ConfigError, Forward, Protocol, Server as ServerConfig, UpstreamGroup,
};
use rxh_core::pool::{Pool, SmoothWeighted};
use tokio::task::JoinSet;

use crate::admin_guard::AdminGuard;
use crate::cluster::Cluster;
use crate::dynamic;
use crate::error::Error;
use crate::geoip::GeoIp;
use crate::health;
use crate::http::transport::Transport;
use crate::per_core;
use crate::stream::Dialer;

/// A pool plus the connections and checks attached to it.
#[derive(Debug)]
pub struct Group {
    /// Members, health and selection.
    pub pool: Pool,

    /// Opens connections to the members.
    pub(crate) dialer: Arc<Dialer>,

    /// Pooled upstream HTTP connections.
    pub(crate) transport: Transport,

    /// Compiled `health.body` expression.
    pub(crate) health_body: Option<Regex>,
}

impl Group {
    /// `runtimes` is the number of runtimes that keep their own upstream
    /// connections.
    fn new(pool: Pool, runtimes: usize, guard: AdminGuard) -> Result<Self, Error> {
        let body = pool
            .settings()
            .health
            .as_ref()
            .and_then(|health| health.body.as_deref());
        let health_body =
            match body {
                Some(body) => Some(Regex::new(body).map_err(|err| {
                    invalid(format!("upstream {}: health.body: {err}", pool.name()))
                })?),
                None => None,
            };
        let dialer = Dialer::new(pool.settings(), guard)
            .map(Arc::new)
            .map_err(|err| invalid(format!("upstream {}: tls: {err}", pool.name())))?;
        let transport = Transport::new(pool.settings(), Arc::clone(&dialer), runtimes);
        Ok(Self {
            pool,
            dialer,
            transport,
            health_body,
        })
    }
}

/// Every pool of a configuration, named and inline.
#[derive(Debug, Default)]
pub struct Registry {
    groups: BTreeMap<String, Arc<Group>>,
    guard: AdminGuard,
    /// The `[cluster]` the rate limiters of the routes share their tokens
    /// with.
    cluster: Option<Arc<Cluster>>,
    /// The `[geoip]` database, read once for every listener.
    geoip: Option<Arc<GeoIp>>,
}

impl Registry {
    /// Builds all pools described by `config`. Inline `forward` groups get
    /// names like `server[0]#1`, see [`Registry::inline_name`].
    pub fn build(config: &Config) -> Result<Self, Error> {
        let mut groups = BTreeMap::new();
        let runtimes = per_core::count(config.runtime);
        let guard = AdminGuard::new(&config.admin);

        // Pools that serve UDP servers cannot have unix socket or TLS members.
        let mut udp_pools = BTreeSet::new();
        for (server_index, server) in config.servers.iter().enumerate() {
            if server.protocol != Protocol::Udp {
                continue;
            }
            for (pattern_index, pattern) in &server.entries() {
                if let Action::Forward(forward) = &pattern.action {
                    match forward {
                        Forward::Group(name) => udp_pools.insert(name.clone()),
                        Forward::Inline(_) => {
                            udp_pools.insert(Self::inline_name(server_index, server, pattern_index))
                        }
                        // Validation rejects splits on UDP servers.
                        Forward::Split(_) => false,
                    };
                }
            }
        }
        let pool_for = |name: &String, group: &UpstreamGroup| -> Result<Pool, Error> {
            let pool =
                Pool::new(name.clone(), group).map_err(|err| invalid(format!("{name}: {err}")))?;
            Ok(if udp_pools.contains(name) {
                pool.for_udp()
            } else {
                pool
            })
        };

        for (name, group) in &config.upstreams {
            let pool = pool_for(name, group)?;
            groups.insert(
                name.clone(),
                Arc::new(Group::new(pool, runtimes, guard.clone())?),
            );
        }

        for (server_index, server) in config.servers.iter().enumerate() {
            for (pattern_index, pattern) in &server.entries() {
                if let Action::Forward(Forward::Inline(group)) = &pattern.action {
                    let name = Self::inline_name(server_index, server, pattern_index);
                    if config.upstreams.contains_key(&name) {
                        return Err(invalid(format!(
                            "upstream {name}: the name is taken by an inline forward pool, \
                             rename the upstream"
                        )));
                    }
                    let pool = pool_for(&name, group)?;
                    groups.insert(name, Arc::new(Group::new(pool, runtimes, guard.clone())?));
                }
            }
        }

        let geoip = config
            .geoip
            .as_ref()
            .map(|geoip| GeoIp::open(&geoip.database).map(Arc::new))
            .transpose()
            .map_err(|err| Error::Config(ConfigError::Invalid(err)))?;

        Ok(Self {
            groups,
            guard,
            geoip,
            cluster: None,
        })
    }

    /// Name given to the inline group of a pattern.
    #[must_use]
    pub fn inline_name(
        server_index: usize,
        server: &ServerConfig,
        pattern_index: impl Display,
    ) -> String {
        match &server.name {
            Some(name) => format!("{name}#{pattern_index}"),
            None => format!("server[{server_index}]#{pattern_index}"),
        }
    }

    /// Groups referenced by a pattern's `forward`.
    pub(crate) fn resolve(
        &self,
        forward: &Forward,
        server_index: usize,
        server: &ServerConfig,
        pattern_index: impl Display,
    ) -> Result<Split, Error> {
        let lookup = |name: &str| {
            self.get(name)
                .ok_or_else(|| invalid(format!("unknown upstream group @{name}")))
        };
        match forward {
            Forward::Group(name) => Ok(Split::single(lookup(name)?)),
            Forward::Inline(_) => Ok(Split::single(lookup(&Self::inline_name(
                server_index,
                server,
                pattern_index,
            ))?)),
            Forward::Split(targets) => {
                let mut groups = Vec::with_capacity(targets.len());
                for target in targets {
                    groups.push(lookup(&target.pool)?);
                }
                Ok(Split {
                    groups,
                    weights: targets.iter().map(|target| target.weight).collect(),
                    weighted: SmoothWeighted::default(),
                })
            }
        }
    }

    /// What the connections of this configuration keep away from, for the
    /// dialers outside the pools.
    pub(crate) fn guard(&self) -> &AdminGuard {
        &self.guard
    }

    /// Shares the rate limiters built with this registry with `cluster`.
    #[must_use]
    pub(crate) fn with_cluster(mut self, cluster: Option<Arc<Cluster>>) -> Self {
        self.cluster = cluster;
        self
    }

    /// The cluster this registry was built for, see [`Registry::with_cluster`].
    pub(crate) fn cluster(&self) -> Option<&Cluster> {
        self.cluster.as_deref()
    }

    /// The `[geoip]` database, if the configuration has one.
    pub(crate) fn geoip(&self) -> Option<&Arc<GeoIp>> {
        self.geoip.as_ref()
    }

    /// Looks up a group by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<Group>> {
        self.groups.get(name).cloned()
    }

    /// All groups, sorted by name.
    pub fn groups(&self) -> impl Iterator<Item = &Arc<Group>> {
        self.groups.values()
    }

    /// Seeds the DNS driven pools with the members of the same pools in
    /// `previous` and keeps the health, counters and operator states of the
    /// members, see [`Pool::inherit_dynamic`] and [`Pool::inherit_states`].
    pub(crate) fn inherit(&self, previous: &Registry) {
        for (name, group) in &self.groups {
            if let Some(old) = previous.groups.get(name) {
                group.pool.inherit_dynamic(&old.pool);
                group.pool.inherit_states(&old.pool);
            }
        }
    }

    /// Starts the active health checks and the DNS refreshers of the groups
    /// that configure them. Dropping the returned set stops them all.
    #[must_use]
    pub fn start_background_tasks(&self) -> JoinSet<()> {
        let mut tasks = JoinSet::new();
        for group in self.groups.values() {
            if group.pool.settings().health.is_some() {
                tasks.spawn(health::run(Arc::clone(group)));
            }
            if group.pool.settings().dynamic.is_some() {
                tasks.spawn(dynamic::run(Arc::clone(group)));
            }
        }
        tasks
    }
}

/// The groups of one `forward` and how traffic is split between them.
#[derive(Debug)]
pub(crate) struct Split {
    groups: Vec<Arc<Group>>,
    /// Weight of each group.
    weights: Vec<u32>,
    weighted: SmoothWeighted,
}

impl Split {
    fn single(group: Arc<Group>) -> Self {
        Self {
            groups: vec![group],
            weights: vec![1],
            weighted: SmoothWeighted::default(),
        }
    }

    /// Group for the next request or connection, by smooth weighted round
    /// robin over the groups with an available member, so a canary whose
    /// members are all down sends its share to the other pools; when none
    /// has one, over all of them (the group answers with its usual error).
    pub(crate) fn pick(&self) -> &Arc<Group> {
        if let [group] = self.groups.as_slice() {
            return group;
        }
        let available = self
            .groups
            .iter()
            .zip(&self.weights)
            .map(|(group, weight)| {
                if group.pool.is_available() {
                    *weight
                } else {
                    0
                }
            });
        let index = self
            .weighted
            .pick(available)
            .or_else(|| self.weighted.pick(self.weights.iter().copied()))
            .unwrap_or_default();
        &self.groups[index]
    }
}

fn invalid(message: String) -> Error {
    Error::Config(ConfigError::Invalid(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_with_huge_weights_follows_them() {
        let config = Config::from_toml(
            "[upstream.a]\nbackends = [\"10.0.0.1:80\"]\n\
             [upstream.b]\nbackends = [\"10.0.0.2:80\"]\n\
             [[server]]\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
             forward = [{ pool = \"a\", weight = 4000000000 }, \
             { pool = \"b\", weight = 1000000000 }]\n",
        )
        .unwrap();
        let registry = Registry::build(&config).unwrap();
        let server = &config.servers[0];
        let Action::Forward(forward) = &server.entries()[0].1.action else {
            panic!("the server forwards");
        };
        let split = registry.resolve(forward, 0, server, 0).unwrap();
        let picks: Vec<&str> = (0..5).map(|_| split.pick().pool.name()).collect();
        assert_eq!(picks, ["a", "a", "b", "a", "a"]);

        // A pool without an available member gives its share to the others.
        registry
            .get("a")
            .unwrap()
            .pool
            .set_state("10.0.0.1:80", rxh_core::pool::BackendState::Drain);
        assert!((0..10).all(|_| split.pick().pool.name() == "b"));
    }

    #[test]
    fn inline_pool_named_like_an_upstream_is_rejected() {
        let mut config = Config::from_toml(
            "[[server]]\nname = \"web\"\nlisten = \"127.0.0.1:0\"\nprotocol = \"tcp\"\n\
             forward = \"10.0.0.2:80\"\n",
        )
        .unwrap();
        // Validation rejects '#' in group names; the registry still guards
        // configurations built in code.
        config.upstreams.insert(
            String::from("web#0"),
            rxh_core::config::UpstreamGroup::with_backends(vec![rxh_core::config::Backend::new(
                "10.0.0.1:80",
            )]),
        );
        let err = Registry::build(&config).unwrap_err().to_string();
        assert!(err.contains("web#0"), "{err}");
    }

    #[test]
    fn rebuilt_registry_inherits_dynamic_members_by_name() {
        let config = Config::from_toml(
            "[upstream.dns]\nbackends = []\ndynamic = { a = \"x.test:80\" }\n\
             [upstream.other]\nbackends = []\ndynamic = { a = \"y.test:80\" }\n",
        )
        .unwrap();
        let old = Registry::build(&config).unwrap();
        old.get("dns")
            .unwrap()
            .pool
            .sync_dynamic(vec![rxh_core::config::Backend::new("10.0.0.1:80")]);

        let new = Registry::build(&config).unwrap();
        new.inherit(&old);
        assert_eq!(new.get("dns").unwrap().pool.upstreams().len(), 1);
        assert!(new.get("other").unwrap().pool.upstreams().is_empty());
    }
}
