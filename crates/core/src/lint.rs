//! Findings of `rxh validate`: configurations the daemon loads but that
//! cannot do what they say.
//!
//! None of this stops the daemon, so an upgrade of rxh never refuses a file
//! that ran before. [`Config::validate`] holds the rules that do.

use std::collections::HashSet;

use crate::config::{
    Action, Cache, CatalogKind, Config, Forward, Pattern, Protocol, Server, Tls, UpstreamGroup,
};
use crate::matcher::HostPattern;
use crate::path::{self, Case};

/// How bad a [`Finding`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Part of the configuration can never work.
    Error,

    /// Probably not what was meant.
    Warning,
}

/// One problem of a configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Finding {
    /// How bad it is.
    pub severity: Severity,

    /// Where and what, for a person.
    pub message: String,
}

impl Finding {
    /// A finding of [`Severity::Error`].
    #[must_use]
    pub fn error(message: String) -> Self {
        Self {
            severity: Severity::Error,
            message,
        }
    }

    /// A finding of [`Severity::Warning`].
    #[must_use]
    pub fn warning(message: String) -> Self {
        Self {
            severity: Severity::Warning,
            message,
        }
    }
}

/// What a path of the configuration has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A certificate or a key. The daemon does not start without it.
    File,

    /// The root of a file server, which answers `404` without it.
    Directory,
}

/// A path the configuration needs to exist.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequiredFile<'a> {
    /// The key that names it, like `server[0] (web): tls.cert`.
    pub key: String,

    /// The path as written.
    pub path: &'a str,

    /// What has to be there.
    pub kind: FileKind,
}

/// Problems of `config`, which is valid, that can be told without looking at
/// the file system.
#[must_use]
pub fn lint(config: &Config) -> Vec<Finding> {
    let mut findings: Vec<Finding> = Vec::new();
    for (label, group) in pools(config) {
        lint_pool(&label, group, &mut findings);
    }
    lint_pool_use(config, &mut findings);
    for (index, server) in config.servers.iter().enumerate() {
        for (position, pattern) in server.entries() {
            let label = entry_label(server, index, &position);
            if !pattern.uri.is_empty() && !pattern.uri.starts_with('/') {
                findings.push(Finding::error(format!(
                    "{label}: uri {:?} never matches, a path starts with /",
                    pattern.uri
                )));
            }
            let uri = path::canonical_prefix(&pattern.uri);
            // `/.` was a prefix of every dotfile until `uri` took whole segments.
            if uri.split('/').any(|segment| matches!(segment, "." | "..")) {
                findings.push(Finding::error(format!(
                    "{label}: uri {:?} never matches, paths are compared without . and .. \
                     segments; path = \"/.*\" takes the names that start with a dot",
                    pattern.uri
                )));
            }
            if let Some(prefix) = pattern.stripped_prefix() {
                let case = Case::from_ignore(pattern.ignore_case);
                let (uri, prefix) = (case.apply(&uri), case.apply(&prefix));
                if !path::is_within(&uri, &prefix) && !path::is_within(&prefix, &uri) {
                    findings.push(Finding::warning(format!(
                        "{label}: strip_prefix does nothing, no path in uri {:?} starts with it",
                        pattern.uri
                    )));
                }
            }
            if !pattern.cache.enabled && pattern.cache != Cache::default() {
                findings.push(Finding::warning(format!(
                    "{label}: cache is off, it needs enabled = true"
                )));
            }
            if pattern.cache.enabled && pattern.cache.max_total_bytes < pattern.cache.max_body_bytes
            {
                findings.push(Finding::warning(format!(
                    "{label}: cache.max_total_bytes is below max_body_bytes, bodies over it are \
                     not stored"
                )));
            }
            if let Action::Serve(serve) = &pattern.action
                && !serve.try_files.is_empty()
                && !serve
                    .try_files
                    .iter()
                    .any(|entry| entry.starts_with("{path}"))
            {
                findings.push(Finding::warning(format!(
                    "{label}: serve.try_files never looks for the file a request asks for, start \
                     it with \"{{path}}\""
                )));
            }
        }
        lint_hidden(config, index, &mut findings);
    }
    findings
}

/// The certificates, keys and directories `config` names.
#[must_use]
pub fn required_files(config: &Config) -> Vec<RequiredFile<'_>> {
    fn file(key: String, path: &str) -> RequiredFile<'_> {
        let kind = FileKind::File;
        RequiredFile { key, path, kind }
    }

    let mut files: Vec<RequiredFile<'_>> = Vec::new();
    let admin = config.admin.tls.as_ref().filter(|_| config.admin.enabled);
    if let Some(Tls::Files { cert, key }) = admin {
        files.push(file(String::from("admin.tls.cert"), cert));
        files.push(file(String::from("admin.tls.key"), key));
    }
    for (label, group) in pools(config) {
        let Some(tls) = &group.tls else { continue };
        for (key, path) in [
            ("ca", &tls.ca),
            ("client_cert", &tls.client_cert),
            ("client_key", &tls.client_key),
        ] {
            if let Some(path) = path {
                files.push(file(format!("{label}: tls.{key}"), path));
            }
        }
    }
    for (index, server) in config.servers.iter().enumerate() {
        let label = server.label(index);
        if let Some(Tls::Files { cert, key }) = &server.tls {
            files.push(file(format!("{label}: tls.cert"), cert));
            files.push(file(format!("{label}: tls.key"), key));
        }
        for ca in server.client_auth.iter().flat_map(|auth| &auth.ca) {
            files.push(file(format!("{label}: client_auth.ca"), ca));
        }
        for (position, pattern) in server.entries() {
            if let Action::Serve(serve) = &pattern.action {
                files.push(RequiredFile {
                    key: format!("{}: serve", entry_label(server, index, &position)),
                    path: &serve.root,
                    kind: FileKind::Directory,
                });
            }
        }
    }
    files
}

/// Label of the entry at `position` of server `index`: the server alone when
/// it has no other.
fn entry_label(server: &Server, index: usize, position: &str) -> String {
    let label = server.label(index);
    let is_only = server.patterns.len() == 1 && position == "0";
    if is_only {
        label
    } else {
        format!("{label}: match[{position}]")
    }
}

/// Every pool, the ones written in place too, with a label for each.
fn pools(config: &Config) -> Vec<(String, &UpstreamGroup)> {
    let named = config.upstreams.iter();
    let mut pools: Vec<(String, &UpstreamGroup)> = named
        .map(|(name, group)| (format!("upstream.{name}"), group))
        .collect();
    for (index, server) in config.servers.iter().enumerate() {
        for (position, pattern) in server.entries() {
            if let Action::Forward(Forward::Inline(group)) = &pattern.action {
                let label = entry_label(server, index, &position);
                pools.push((format!("{label}: forward"), group));
            }
        }
    }
    pools
}

fn lint_pool(label: &str, group: &UpstreamGroup, findings: &mut Vec<Finding>) {
    if let Some(health) = &group.health {
        if let Some(uri) = &health.uri
            && !uri.starts_with('/')
        {
            findings.push(Finding::error(format!(
                "{label}: health.uri {uri:?} must start with /, every check fails"
            )));
        }
        if health.timeout > health.interval {
            findings.push(Finding::warning(format!(
                "{label}: health.timeout is longer than health.interval, so checks of a backend \
                 that hangs come later than the interval says"
            )));
        }
    }
    if !group.backends.is_empty()
        && group.dynamic.is_none()
        && group.backends.iter().all(|backend| backend.backup)
    {
        findings.push(Finding::warning(format!(
            "{label}: every backend is a backup, so backup changes nothing"
        )));
    }
    if let Some(passive) = &group.passive
        && passive.fail_duration.is_zero()
        && passive.unhealthy_request_count == 0
    {
        findings.push(Finding::warning(format!(
            "{label}: passive does nothing with a fail_duration of zero, failures are forgotten \
             at once"
        )));
    }
}

/// Pools without backends and pools nothing forwards to.
fn lint_pool_use(config: &Config, findings: &mut Vec<Finding>) {
    // Containers and catalog instances join pools by name and make routes.
    let is_provided = config.docker.is_some()
        || CatalogKind::ALL
            .iter()
            .any(|kind| config.catalog(*kind).is_some());
    if is_provided {
        return;
    }
    let mut used: HashSet<&str> = HashSet::new();
    for server in &config.servers {
        for (_, pattern) in server.entries() {
            used.extend(pattern.mirror.iter().map(|mirror| mirror.pool.as_str()));
            match &pattern.action {
                Action::Forward(Forward::Group(name)) => {
                    used.insert(name);
                }
                Action::Forward(Forward::Split(split)) => {
                    used.extend(split.iter().map(|target| target.pool.as_str()));
                }
                Action::Forward(Forward::Inline(_))
                | Action::Serve(_)
                | Action::Redirect(_)
                | Action::Subroute(_) => {}
            }
        }
    }
    for (label, group) in pools(config) {
        if group.backends.is_empty() && group.dynamic.is_none() {
            findings.push(Finding::warning(format!(
                "{label}: the pool has no backends and no dynamic"
            )));
        }
    }
    for name in config.upstreams.keys() {
        if !used.contains(name.as_str()) {
            findings.push(Finding::warning(format!(
                "upstream.{name}: no server uses the pool"
            )));
        }
    }
}

/// Entries of server `index` that never get a request or a connection,
/// because an earlier one takes everything they match.
fn lint_hidden(config: &Config, index: usize, findings: &mut Vec<Finding>) {
    let server = &config.servers[index];
    let label = server.label(index);
    // Servers on one address are tried in the order of the file. Only http
    // servers share one.
    let hider = |pattern: &Pattern| -> Option<String> {
        let mut hider: Option<String> = None;
        for address in &server.listen {
            let mut earlier = config.servers[..index].iter().enumerate();
            let (first, _) = earlier.find(|(_, other)| {
                address.port() != 0
                    && other.protocol == Protocol::Http
                    && server.protocol == Protocol::Http
                    && other.listen.contains(address)
                    && other
                        .patterns
                        .iter()
                        .any(|entry| covers(entry, &other.host, pattern, &server.host))
            })?;
            hider.get_or_insert_with(|| {
                format!("{} on {address}", config.servers[first].label(first))
            });
        }
        hider
    };
    let hiders: Vec<Option<String>> = server.patterns.iter().map(hider).collect();
    if let Some(Some(first)) = hiders.first()
        && hiders.iter().all(Option::is_some)
    {
        findings.push(Finding::warning(format!(
            "{label}: never gets a request, {first} comes first and takes the same ones"
        )));
        return;
    }
    for (position, hider) in hiders.iter().enumerate() {
        if let Some(hider) = hider {
            findings.push(Finding::warning(format!(
                "{label}: match[{position}] never gets a request, {hider} comes first and takes \
                 the same ones"
            )));
        }
    }
    lint_list(&label, "", &server.patterns, &server.host, findings);
}

/// Hidden entries within one list of entries, and within their subroutes.
fn lint_list(
    label: &str,
    prefix: &str,
    patterns: &[Pattern],
    server_host: &[String],
    findings: &mut Vec<Finding>,
) {
    for (position, pattern) in patterns.iter().enumerate() {
        let earlier = patterns[..position]
            .iter()
            .position(|earlier| covers(earlier, server_host, pattern, server_host));
        if let Some(earlier) = earlier {
            findings.push(Finding::warning(format!(
                "{label}: match[{prefix}{position}] is never reached, match[{prefix}{earlier}] \
                 comes first and takes everything it matches"
            )));
        }
        if let Action::Subroute(entries) = &pattern.action {
            let prefix = format!("{prefix}{position}.");
            lint_list(label, &prefix, entries, server_host, findings);
        }
    }
}

/// Whether the `uri` of `first` takes every path that of `second` does, and
/// its `ignore_case` those that the lists of `path` have in common.
fn covers_uri(first: &Pattern, second: &Pattern) -> bool {
    let uri = |pattern: &Pattern| path::canonical_prefix(&pattern.uri);
    if matches!(uri(first).as_str(), "" | "/") && first.path.is_empty() {
        return true;
    }
    let case = Case::from_ignore(first.ignore_case);
    (first.ignore_case || !second.ignore_case)
        && path::is_within(&case.apply(&uri(second)), &case.apply(&uri(first)))
}

/// Whether `first` surely matches everything `second` does. The hosts are
/// the ones of their servers, for entries without their own. In doubt it is
/// false.
fn covers(
    first: &Pattern,
    first_host: &[String],
    second: &Pattern,
    second_host: &[String],
) -> bool {
    /// A list matcher: empty matches everything, else any item may match.
    fn list<T: PartialEq>(first: &[T], second: &[T]) -> bool {
        first.is_empty() || (!second.is_empty() && second.iter().all(|item| first.contains(item)))
    }
    fn pairs<'a>(
        first: impl IntoIterator<Item = (&'a String, &'a String)>,
        second: impl Fn(&str) -> Option<&'a String>,
    ) -> bool {
        first
            .into_iter()
            .all(|(name, want)| second(name).is_some_and(|value| want == "*" || want == value))
    }
    fn hosts<'a>(entry: &'a [String], server: &'a [String]) -> &'a [String] {
        if entry.is_empty() { server } else { entry }
    }
    fn uppercase(methods: &[String]) -> Vec<String> {
        methods
            .iter()
            .map(|method| method.to_ascii_uppercase())
            .collect()
    }

    // When no entry of the subroute matches, the next entry is tried.
    if matches!(first.action, Action::Subroute(_)) {
        return false;
    }
    let patterns: Vec<HostPattern> = hosts(&first.host, first_host)
        .iter()
        .filter_map(|host| HostPattern::new(host).ok())
        .collect();
    let second_hosts = hosts(&second.host, second_host);
    let covers_hosts = patterns.is_empty()
        || (!second_hosts.is_empty()
            && second_hosts.iter().all(|host| {
                HostPattern::new(host).is_ok_and(|host| {
                    patterns.contains(&host)
                        || (!host.is_wildcard()
                            && patterns.iter().any(|p| p.matches(&host.to_string())))
                })
            }));
    covers_hosts
        && covers_uri(first, second)
        && list(&first.path, &second.path)
        && list(&uppercase(&first.method), &uppercase(&second.method))
        && pairs(&first.header, |name| {
            let mut headers = second.header.iter();
            let found = headers.find(|(other, _)| other.eq_ignore_ascii_case(name));
            found.map(|(_, value)| value)
        })
        && pairs(&first.query, |name| second.query.get(name))
        && list(&first.remote_ip, &second.remote_ip)
        && list(&first.sni, &second.sni)
        && list(&first.alpn, &second.alpn)
        && list(&first.http_host, &second.http_host)
        && (first.protocol.is_none() || first.protocol == second.protocol)
        && (first.regexp.is_none()
            || (first.regexp == second.regexp && first.regexp_count == second.regexp_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTEN: &str = "[[server]]\nlisten = \"127.0.0.1:1\"\n";

    /// The errors and the warnings of the configuration `text`.
    fn findings(text: &str) -> (Vec<String>, Vec<String>) {
        let config = Config::from_toml(text).unwrap_or_else(|err| panic!("{err}\n{text}"));
        let (errors, warnings): (Vec<Finding>, Vec<Finding>) = lint(&config)
            .into_iter()
            .partition(|finding| finding.severity == Severity::Error);
        let texts = |findings: Vec<Finding>| findings.into_iter().map(|f| f.message).collect();
        (texts(errors), texts(warnings))
    }

    #[track_caller]
    fn assert_only(text: &str, severity: Severity, expected: &str) {
        let (errors, warnings) = findings(text);
        let (found, others) = match severity {
            Severity::Error => (errors, warnings),
            Severity::Warning => (warnings, errors),
        };
        assert!(others.is_empty(), "{text}: {others:?}");
        assert_eq!(found.len(), 1, "{text}: {found:?}");
        assert!(found[0].contains(expected), "{text}: {found:?}");
    }

    #[test]
    fn a_pool_of_backups_only() {
        let pool = |other: &str| {
            format!(
                "{LISTEN}forward = {{ backends = [{{ address = \"127.0.0.1:2\", backup = true }}, \
                 {{ address = \"127.0.0.1:3\", backup = {other} }}] }}\n"
            )
        };
        assert_only(
            &pool("true"),
            Severity::Warning,
            "every backend is a backup",
        );
        assert_eq!(findings(&pool("false")), (vec![], vec![]));
    }

    #[test]
    fn paths_that_never_match_are_errors() {
        assert_only(
            &format!("{LISTEN}[[server.match]]\nuri = \"api\"\nserve = \"/srv\"\n"),
            Severity::Error,
            "server[0]: uri \"api\" never matches",
        );
        assert_only(
            &format!(
                "[upstream.a]\nbackends = [\"b:1\"]\nhealth = {{ uri = \"up\" }}\n\
                 {LISTEN}forward = \"@a\"\n"
            ),
            Severity::Error,
            "upstream.a: health.uri \"up\" must start with /",
        );
        for uri in ["*", "/.", "/a/..", "/%2E"] {
            assert_only(
                &format!("{LISTEN}[[server.match]]\nuri = \"{uri}\"\nserve = \"/srv\"\n"),
                Severity::Error,
                &format!("server[0]: uri {uri:?} never matches"),
            );
        }
        for uri in ["", "/", "/api", "/.well-known"] {
            let text = format!("{LISTEN}[[server.match]]\nuri = \"{uri}\"\nserve = \"/srv\"\n");
            assert_eq!(findings(&text), (vec![], vec![]), "{uri:?}");
        }
    }

    #[test]
    fn a_strip_prefix_outside_uri_is_a_warning() {
        let entry = |lines: &str| format!("{LISTEN}[[server.match]]\n{lines}\nforward = \"b:1\"\n");
        assert_only(
            &entry("uri = \"/apis\"\nstrip_prefix = \"/api\""),
            Severity::Warning,
            "server[0]: strip_prefix does nothing",
        );
        for lines in [
            "strip_prefix = \"/api\"",
            "uri = \"/api\"\nstrip_prefix = \"/api\"",
            "uri = \"/api/v1\"\nstrip_prefix = \"/api\"",
            "uri = \"/api/\"\nstrip_prefix = \"/api/v1\"",
            "uri = \"/API\"\nstrip_prefix = \"/api\"\nignore_case = true",
        ] {
            assert_eq!(findings(&entry(lines)), (vec![], vec![]), "{lines}");
        }
    }

    #[test]
    fn suspicious_pools_are_warnings() {
        let pool = |lines: &str| {
            format!("[upstream.a]\nbackends = [\"b:1\"]\n{lines}\n{LISTEN}forward = \"@a\"\n")
        };
        for (text, expected) in [
            (
                format!("[upstream.a]\n{LISTEN}forward = \"@a\"\n"),
                "upstream.a: the pool has no backends",
            ),
            (
                format!("[upstream.a]\nbackends = [\"b:1\"]\n{LISTEN}serve = \"/srv\"\n"),
                "upstream.a: no server uses the pool",
            ),
            (
                pool("health = { interval = \"1s\", timeout = \"2s\" }"),
                "upstream.a: health.timeout is longer than health.interval",
            ),
            (
                pool("passive = { fail_duration = \"0s\" }"),
                "upstream.a: passive does nothing",
            ),
            (
                format!("{LISTEN}forward = \"b:1\"\ncache = {{ ttl_seconds = 60 }}\n"),
                "server[0]: cache is off",
            ),
            (
                format!(
                    "{LISTEN}forward = \"b:1\"\ncache = {{ enabled = true, max_total_bytes = 9 }}\n"
                ),
                "server[0]: cache.max_total_bytes is below max_body_bytes",
            ),
            (
                format!("{LISTEN}serve = {{ root = \"/srv\", try_files = [\"/index.html\"] }}\n"),
                "server[0]: serve.try_files never looks for the file",
            ),
        ] {
            assert_only(&text, Severity::Warning, expected);
        }
        for text in [
            // Passive checks remember failures for 30 s unless told otherwise.
            pool("passive = {}"),
            format!(
                "{LISTEN}serve = {{ root = \"/srv\", try_files = [\"{{path}}\", \"/a.html\"] }}\n"
            ),
            pool("passive = { fail_duration = \"0s\", unhealthy_request_count = 5 }"),
            format!("[upstream.a]\ndynamic = {{ a = \"b:1\" }}\n{LISTEN}forward = \"@a\"\n"),
            // Containers join pools by name.
            format!("[docker]\nlisten = \"127.0.0.1:2\"\n[upstream.a]\n{LISTEN}serve = \"/srv\"\n"),
            // Used by a mirror and by a split.
            format!(
                "[upstream.a]\nbackends = [\"b:1\"]\n[upstream.b]\nbackends = [\"b:2\"]\n\
                 {LISTEN}forward = [{{ pool = \"a\" }}]\nmirror = {{ pool = \"b\" }}\n"
            ),
        ] {
            assert_eq!(findings(&text), (vec![], vec![]), "{text}");
        }
    }

    #[test]
    fn hidden_entries_are_warnings() {
        let entries = |first: &str, second: &str| {
            format!(
                "{LISTEN}[[server.match]]\n{first}\nserve = \"/a\"\n\
                 [[server.match]]\n{second}\nserve = \"/b\"\n"
            )
        };
        for (first, second) in [
            ("", ""),
            ("", "uri = \"/api\""),
            ("uri = \"/api\"", "uri = \"/api/v1\"\nmethod = \"GET\""),
            ("uri = \"/A\"\nignore_case = true", "uri = \"/a/b\""),
            ("", "uri = \"/a\"\nignore_case = true"),
            ("method = [\"get\", \"POST\"]", "method = \"GET\""),
            ("host = \"*.test\"", "host = \"a.test\""),
            ("path = [\"/x\", \"/y\"]", "path = \"/x\""),
            ("header = { X-A = \"*\" }", "header = { x-a = \"1\" }"),
            ("query = { a = \"1\" }", "query = { a = \"1\", b = \"2\" }"),
        ] {
            assert_only(
                &entries(first, second),
                Severity::Warning,
                "server[0]: match[1] is never reached, match[0] comes first",
            );
        }
        for (first, second) in [
            ("uri = \"/api\"", ""),
            ("uri = \"/a\"", "uri = \"/api\""),
            ("uri = \"/a\"", "uri = \"/a\"\nignore_case = true"),
            ("path = \"/a\"", "path = \"/a\"\nignore_case = true"),
            ("method = \"POST\"", ""),
            ("host = \"a.test\"", "host = \"*.test\""),
            ("host = \"a.test\"", ""),
            ("path = \"/x\"", "path = [\"/x\", \"/y\"]"),
            ("path = \"/x*\"", "uri = \"/x\""),
            ("header = { X-A = \"1\" }", "header = { X-A = \"*\" }"),
            ("query = { a = \"1\" }", "query = { a = \"2\" }"),
            ("remote_ip = [\"10.0.0.0/8\"]", ""),
        ] {
            let text = entries(first, second);
            assert_eq!(findings(&text), (vec![], vec![]), "{text}");
        }
        // A subroute without a match goes on with the next entry.
        let text = "[[server]]\nlisten = \"127.0.0.1:1\"\nprotocol = \"tcp\"\n\
                    [[server.match]]\nsubroute = [{ sni = \"a.test\", forward = \"b:1\" }]\n\
                    [[server.match]]\nforward = \"b:2\"\n";
        assert_eq!(findings(text), (vec![], vec![]));
    }

    #[test]
    fn a_server_behind_another_one_is_a_warning() {
        let server = |listen: &str, host: &str| {
            format!("[[server]]\nlisten = {listen}\n{host}\nserve = \"/srv\"\n")
        };
        let (one, two) = ("\"127.0.0.1:1\"", "[\"127.0.0.1:1\", \"127.0.0.1:2\"]");
        let (a, b) = ("host = \"a.test\"", "host = \"b.test\"");
        for (first, second) in [(a, a), ("", a), ("", "")] {
            assert_only(
                &(server(one, first) + &server(one, second)),
                Severity::Warning,
                "server[1]: never gets a request, server[0] on 127.0.0.1:1 comes first",
            );
        }
        for text in [
            server(one, a) + &server(one, b),
            // The usual order: the site for every other host is last.
            server(one, a) + &server(one, ""),
            // It still answers on the other address.
            server(one, a) + &server(two, a),
        ] {
            assert_eq!(findings(&text), (vec![], vec![]), "{text}");
        }
    }

    #[test]
    fn required_files_are_listed_with_their_key() {
        let config = Config::from_toml(
            "[admin]\ntls = { cert = \"admin.pem\", key = \"admin.key\" }\n\
             [upstream.a]\nbackends = [\"https://b\"]\ntls = { ca = \"ca.pem\" }\n\
             [[server]]\nname = \"web\"\nlisten = \"127.0.0.1:1\"\n\
             tls = { cert = \"web.pem\", key = \"web.key\" }\n\
             client_auth = { mode = \"require_and_verify\", ca = [\"clients.pem\"] }\n\
             [[server.match]]\nuri = \"/a\"\nforward = \"@a\"\n\
             [[server.match]]\nserve = \"www\"\n",
        )
        .expect("valid");
        let files: Vec<String> = required_files(&config)
            .iter()
            .map(|file| format!("{} = {} {:?}", file.key, file.path, file.kind))
            .collect();
        assert_eq!(
            files,
            [
                "admin.tls.cert = admin.pem File",
                "admin.tls.key = admin.key File",
                "upstream.a: tls.ca = ca.pem File",
                "server[0] (web): tls.cert = web.pem File",
                "server[0] (web): tls.key = web.key File",
                "server[0] (web): client_auth.ca = clients.pem File",
                "server[0] (web): match[1]: serve = www Directory",
            ]
        );
    }
}
