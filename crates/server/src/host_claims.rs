//! Whether a server that a caller without the `admin` role writes takes
//! requests from a server the caller may not modify.
//!
//! The servers of an address are one list of routes, and the first that
//! matches answers: a `host` that is the one of another server, or a wildcard
//! over it, takes the requests of that server when it goes first. So a name
//! belongs to the servers that have it, wherever they are in the files.

use std::net::SocketAddr;

use rxh_core::config::{Config, Pattern, Protocol, Server};
use rxh_core::matcher::HostPattern;

/// The configuration a caller changes, and what it may do with it.
pub(crate) struct Change<'a> {
    /// The configuration before the change, `None` for a new server.
    pub(crate) before: Option<&'a Config>,
    /// The configuration with the change.
    pub(crate) after: &'a Config,
    /// Position of the server that is written, in `after` and in `before`.
    pub(crate) index: usize,
    /// The servers made by the providers, which run after the ones of the
    /// files.
    pub(crate) provided: &'a [Server],
}

/// Checks that the server at `change.index` takes no requests from another
/// one for which `may_modify`, asked with its position among the servers of
/// the files and then the provided ones, is false. The error is the answer to
/// the caller.
///
/// A new name must not overlap one of those servers, whichever goes first. A
/// name the server had stays, but takes no other requests than before in
/// front of them. A server without `host` has no names: it keeps what
/// reaches it when it belongs to a group, and is the page for names nobody
/// has when it does not.
pub(crate) fn check(change: &Change<'_>, may_modify: impl Fn(usize) -> bool) -> Result<(), String> {
    let after = routes(change.after, change.provided);
    let before = match change.before {
        Some(before) => routes(before, change.provided),
        None => Vec::new(),
    };
    let had: Vec<&Route> = before
        .iter()
        .filter(|route| route.owner == change.index)
        .collect();
    let others: Vec<&Route> = after
        .iter()
        .filter(|route| route.owner != change.index && !may_modify(route.owner))
        .collect();
    for route in after.iter().filter(|route| route.owner == change.index) {
        for name in &route.names {
            let covering: Vec<&&Route> = had
                .iter()
                .filter(|had| had.address == route.address)
                .filter(|had| had.names.iter().any(|had| had.covers(name)))
                .collect();
            let is_kept = covering
                .iter()
                .any(|had| had.takes_everything() || had.same_matchers(route));
            if is_kept {
                continue;
            }
            let taken = others
                .iter()
                .filter(|other| meet(other.address, route.address))
                .any(|other| {
                    let goes_first =
                        other.address != route.address || route.position < other.position;
                    other.names.iter().any(|theirs| match (theirs, name) {
                        (Name::Any, Name::Any) => goes_first,
                        (Name::Any, _) => goes_first && other.has_group,
                        _ => theirs.overlaps(name) && (goes_first || covering.is_empty()),
                    })
                });
            if taken {
                return Err(format!(
                    "this needs the admin role: {name} on {} is of a host you may not change",
                    route.address
                ));
            }
        }
    }
    Ok(())
}

/// One `match` entry on one address.
struct Route {
    /// Position of the server among the ones of the files and then the
    /// provided ones. A redirect to HTTPS is of the server it redirects to.
    owner: usize,
    /// Position of the server among the ones that run.
    position: usize,
    address: SocketAddr,
    names: Vec<Name>,
    has_group: bool,
    pattern: Pattern,
}

impl Route {
    /// Whether no matcher besides `host` leaves a request out.
    fn takes_everything(&self) -> bool {
        let Pattern {
            uri,
            path,
            method,
            header,
            query,
            remote_ip,
            ..
        } = &self.pattern;
        uri == "/"
            && path.is_empty()
            && method.is_empty()
            && header.is_empty()
            && query.is_empty()
            && remote_ip.is_empty()
    }

    /// Whether the matchers besides `host` are the ones of `other`.
    fn same_matchers(&self, other: &Self) -> bool {
        let (a, b) = (&self.pattern, &other.pattern);
        a.uri == b.uri
            && a.path == b.path
            && a.ignore_case == b.ignore_case
            && a.method == b.method
            && a.header == b.header
            && a.query == b.query
            && a.remote_ip == b.remote_ip
    }
}

/// The routes of the `http` servers of `config` and `provided`, redirects to
/// HTTPS included. The other protocols do not share an address.
fn routes(config: &Config, provided: &[Server]) -> Vec<Route> {
    let mut config = config.clone();
    config.servers.extend_from_slice(provided);
    let has_group: Vec<bool> = config
        .servers
        .iter()
        .map(|server| !server.groups.is_empty())
        .collect();
    // A redirect has the groups of its server, so they carry its position.
    for (owner, server) in config.servers.iter_mut().enumerate() {
        server.groups = vec![owner.to_string()];
    }
    let running = config.with_https_redirects();
    let mut routes: Vec<Route> = Vec::new();
    for (position, server) in running.servers.iter().enumerate() {
        if server.protocol != Protocol::Http {
            continue;
        }
        let owner: usize = server.groups[0].parse().expect("a position, set above");
        for pattern in &server.patterns {
            let hosts = if pattern.host.is_empty() {
                &server.host
            } else {
                &pattern.host
            };
            // A host that is not valid does not pass the validation.
            let names: Vec<Name> = if hosts.is_empty() {
                vec![Name::Any]
            } else {
                hosts.iter().filter_map(|host| Name::new(host)).collect()
            };
            for &address in &server.listen {
                routes.push(Route {
                    owner,
                    position,
                    address,
                    names: names.clone(),
                    has_group: has_group[owner],
                    pattern: pattern.clone(),
                });
            }
        }
    }
    routes
}

/// Whether a connection to one of the addresses may be one to the other: the
/// same, or every address of the machine on the same port.
fn meet(a: SocketAddr, b: SocketAddr) -> bool {
    let (a_ip, b_ip) = (a.ip().to_canonical(), b.ip().to_canonical());
    a.port() == b.port() && (a_ip == b_ip || a_ip.is_unspecified() || b_ip.is_unspecified())
}

/// The names a `host` stands for, in lowercase ASCII and without a final dot,
/// which names the same host.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Name {
    Any,
    Exact(String),
    /// Every name with this suffix, which starts with a dot.
    Under(String),
}

impl Name {
    fn new(host: &str) -> Option<Self> {
        let pattern: String = HostPattern::new(host).ok()?.to_string();
        let name = pattern.trim_end_matches('.');
        Some(match name.strip_prefix('*') {
            Some(suffix) => Self::Under(suffix.to_owned()),
            None => Self::Exact(name.to_owned()),
        })
    }

    /// Whether every name of `other` is one of this.
    fn covers(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Any, _) => true,
            (Self::Under(suffix), Self::Under(name) | Self::Exact(name)) => name.ends_with(suffix),
            (Self::Exact(name), Self::Exact(other)) => name == other,
            (Self::Exact(_) | Self::Under(_), _) => false,
        }
    }

    /// Whether a name is one of both. Of two suffixes with a name in common,
    /// one ends with the other.
    fn overlaps(&self, other: &Self) -> bool {
        self.covers(other) || other.covers(self)
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Any => f.write_str("a server without host"),
            Self::Exact(name) => f.write_str(name),
            Self::Under(suffix) => write!(f, "*{suffix}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A configuration with a TOML table for each server.
    fn config(servers: &[&str]) -> Config {
        let text: String = servers
            .iter()
            .map(|server| format!("[[server]]\nforward = \"127.0.0.1:9\"\n{server}\n"))
            .collect();
        Config::from_toml(&text).unwrap()
    }

    /// [`check`] of server 0, which is the only one the caller may modify.
    fn checked(before: Option<&[&str]>, after: &[&str], provided: &[&str]) -> bool {
        let before = before.map(config);
        let change = Change {
            before: before.as_ref(),
            after: &config(after),
            index: 0,
            provided: &config(provided).servers,
        };
        check(&change, |owner| owner == 0).is_ok()
    }

    const PAYROLL: &str = "listen = \"127.0.0.1:80\"\nhost = \"payroll.test\"";

    #[test]
    fn a_name_overlaps_the_wildcards_over_it() {
        let name = |host: &str| Name::new(host).unwrap();
        for (a, b) in [
            ("a.test", "A.Test."),
            ("*.test", "a.test"),
            ("*.test", "*.a.test"),
            ("*.a.test", "b.c.a.test"),
            ("bücher.test", "xn--bcher-kva.test"),
            ("*.bücher.test", "a.XN--bcher-kva.test."),
        ] {
            assert!(name(a).overlaps(&name(b)), "{a} {b}");
            assert!(name(b).overlaps(&name(a)), "{b} {a}");
        }
        for (a, b) in [
            ("a.test", "b.test"),
            ("*.a.test", "a.test"),
            ("*.a.test", "ba.test"),
            ("*.a.test", "*.b.test"),
        ] {
            assert!(!name(a).overlaps(&name(b)), "{a} {b}");
            assert!(!name(b).overlaps(&name(a)), "{b} {a}");
        }
    }

    #[test]
    fn a_name_is_taken_on_the_addresses_that_meet() {
        for (listen, is_free) in [
            ("127.0.0.1:80", false),
            ("0.0.0.0:80", false),
            ("[::]:80", false),
            ("127.0.0.1:81", true),
            ("127.0.0.2:80", true),
        ] {
            let mine = format!("listen = \"{listen}\"\nhost = \"payroll.test\"");
            assert_eq!(checked(None, &[&mine, PAYROLL], &[]), is_free, "{listen}");
        }
    }

    #[test]
    fn the_hosts_of_a_provider_are_taken_too() {
        let mine = "listen = \"127.0.0.1:80\"\nhost = \"*.test\"";
        assert!(checked(None, &[mine], &[]));
        assert!(!checked(None, &[mine], &[PAYROLL]));
    }

    #[test]
    fn a_redirect_to_https_takes_the_name_on_the_http_port() {
        let secure = "listen = \"127.0.0.1:443\"\nhost = \"payroll.test\"\ntls = \"auto\"";
        assert!(!checked(None, &[secure, PAYROLL], &[]));
        assert!(!checked(None, &[PAYROLL, secure], &[]));
        // The redirect of a server is not somebody else's.
        assert!(checked(Some(&[secure]), &[secure], &[]));
    }

    #[test]
    fn a_kept_name_takes_no_more_requests_in_front_of_the_others() {
        let wide = |rest: &str| format!("listen = \"127.0.0.1:80\"\nhost = \"*.test\"\n{rest}");
        let (all, some) = (wide(""), wide("uri = \"/a\""));
        // It took them all already.
        assert!(checked(Some(&[&all, PAYROLL]), &[&some, PAYROLL], &[]));
        assert!(!checked(Some(&[&some, PAYROLL]), &[&all, PAYROLL], &[]));
        let post = wide("uri = \"/a\"\nmethod = \"POST\"");
        assert!(!checked(Some(&[&post, PAYROLL]), &[&some, PAYROLL], &[]));
        // Without `host` it takes the names of the others as well.
        let any = "listen = \"127.0.0.1:80\"";
        assert!(!checked(Some(&[&all, PAYROLL]), &[any, PAYROLL], &[]));
        assert!(checked(Some(&[any, PAYROLL]), &[any, PAYROLL], &[]));
        // On another address nothing was kept.
        let moved = all.replace("127.0.0.1:80", "127.0.0.1:81");
        assert!(!checked(Some(&[&moved, PAYROLL]), &[&all, PAYROLL], &[]));
    }
}
