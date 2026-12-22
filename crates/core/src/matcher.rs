//! Request matchers: which `match` entry handles an HTTP request.
//!
//! All matchers of an entry must match (AND). Inside one list (`host`, `path`,
//! `method`) any item may match (OR). An empty matcher matches everything.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

use http::{HeaderMap, HeaderName, Method, Uri};
use regex::{Captures, Regex, RegexBuilder};

use crate::config::Pattern;
use crate::net::IpNet;
use crate::path::{self, Case, Reading};

/// A host name pattern: exact (`example.com`) or leading wildcard
/// (`*.example.com`, one or more labels, never the bare domain).
///
/// Matching ignores case, a final dot (`example.com.` is the same host) and
/// the port of the candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPattern {
    /// Lowercase name, or the lowercase suffix including the dot for wildcards.
    name: String,
    wildcard: bool,
}

impl HostPattern {
    /// Parses and validates a host pattern. A name that is not ASCII
    /// (`bücher.example`) is kept in its ASCII form (`xn--bcher-kva.example`),
    /// the one clients send in `Host` and SNI.
    ///
    /// # Errors
    ///
    /// Fails if the pattern is empty, uses `*` anywhere but as a leading `*.`,
    /// or is not ASCII and not a valid internationalized domain name.
    pub fn new(pattern: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "invalid host {pattern:?}, expected a name or a leading wildcard like *.example.com"
            )
        };
        let wildcard = pattern.starts_with("*.");
        let body = if wildcard { &pattern[2..] } else { pattern };
        let body = body.strip_suffix('.').unwrap_or(body);
        if body.is_empty() || body.contains('*') {
            return Err(invalid());
        }
        let body = if body.is_ascii() {
            body.to_ascii_lowercase()
        } else {
            idna::domain_to_ascii_strict(body).map_err(|_| invalid())?
        };
        // Wildcards keep the dot: `.example.com`.
        let name = if wildcard { format!(".{body}") } else { body };
        Ok(Self { name, wildcard })
    }

    /// Returns true for a leading wildcard pattern like `*.example.com`.
    #[must_use]
    pub fn is_wildcard(&self) -> bool {
        self.wildcard
    }

    /// Returns true if `host` (optionally with `:port`) matches.
    #[must_use]
    pub fn matches(&self, host: &str) -> bool {
        let host = strip_port(host);
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if self.wildcard {
            host.len() > self.name.len() && host.ends_with(&self.name)
        } else {
            host == self.name
        }
    }
}

/// Lowercase pattern, like `*.example.com`.
impl fmt::Display for HostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.wildcard {
            write!(f, "*{}", self.name)
        } else {
            f.write_str(&self.name)
        }
    }
}

/// Removes the port of `host:port` and `[::1]:port`.
pub(crate) fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return match host.find(']') {
            Some(end) => &host[..=end],
            None => host,
        };
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    }
}

/// A Caddy style path pattern. Without `*` the path must be equal. Each `*`
/// matches any run of characters (including `/`), so `/api/*` is a prefix,
/// `*.php` a suffix and `/user/*/profile` has a wildcard in the middle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathPattern {
    parts: Vec<String>,
}

impl PathPattern {
    /// Parses and validates a path pattern.
    ///
    /// # Errors
    ///
    /// Fails unless the pattern starts with `/` or `*`.
    pub fn new(pattern: &str) -> Result<Self, String> {
        if !pattern.starts_with('/') && !pattern.starts_with('*') {
            return Err(format!(
                "invalid path {pattern:?}, it must start with / or *, or with ~ for a regular \
                 expression"
            ));
        }
        Ok(Self {
            parts: pattern.split('*').map(str::to_owned).collect(),
        })
    }

    /// Returns true if `path` matches.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        let [first, middle @ .., last] = self.parts.as_slice() else {
            return path == self.parts[0];
        };
        let Some(mut rest) = path.strip_prefix(first.as_str()) else {
            return false;
        };
        for part in middle {
            match rest.find(part.as_str()) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
        rest.ends_with(last.as_str())
    }
}

/// What starts a `path` that is a regular expression.
const REGEXP_MARK: char = '~';

/// Most memory a compiled regular expression of `path` may take, in bytes:
/// people who may only edit their own routes write them too.
const MAX_REGEXP_SIZE: usize = 1 << 20;

/// Compiles the regular expressions among `paths`, in order.
///
/// # Errors
///
/// Fails if one is invalid, larger than [`MAX_REGEXP_SIZE`] once compiled, or
/// has characters that no canonical path has.
pub(crate) fn path_regexps(paths: &[String], case: Case) -> Result<Vec<Regex>, String> {
    let mut regexps = Vec::new();
    for path in paths {
        let Some(text) = path.strip_prefix(REGEXP_MARK) else {
            continue;
        };
        if let Some(character) = text.chars().find(|c| !c.is_ascii() || *c == ' ') {
            let mut encoded = String::new();
            for byte in character.to_string().bytes() {
                encoded.push_str(&format!("%{byte:02X}"));
            }
            return Err(format!(
                "path {path:?}: a regular expression sees the path encoded, write {encoded} for \
                 {character:?}"
            ));
        }
        let compiled = RegexBuilder::new(text)
            .case_insensitive(case == Case::Ignored)
            .size_limit(MAX_REGEXP_SIZE)
            .build();
        regexps.push(compiled.map_err(|err| format!("path {path:?}: {err}"))?);
    }
    Ok(regexps)
}

/// The parts of a request that matchers look at.
#[derive(Debug, Clone, Copy)]
pub struct MatchInput<'a> {
    /// Request method.
    pub method: &'a Method,

    /// Request URI. Its authority is the host for HTTP/2.
    pub uri: &'a Uri,

    /// Request headers.
    pub headers: &'a HeaderMap,

    /// Address of the directly connected peer.
    pub peer: IpAddr,
}

impl MatchInput<'_> {
    /// Host of the request: the URI authority (an absolute-form target, or
    /// HTTP/2 `:authority`), which wins over `Host` (RFC 9112 section
    /// 3.2.2), else the `Host` header.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        self.uri
            .authority()
            .map(|authority| authority.as_str())
            .or_else(|| {
                self.headers
                    .get(http::header::HOST)
                    .and_then(|value| value.to_str().ok())
            })
    }
}

/// `uri` and `path` of a `match` entry, in the canonical form of
/// [`path::canonical_path`], without the regular expressions.
#[derive(Debug, Clone)]
struct PathRules {
    uri: String,
    paths: Vec<PathPattern>,
}

impl PathRules {
    fn new(pattern: &Pattern, slashes: bool) -> Result<Self, String> {
        let case = Case::from_ignore(pattern.ignore_case);
        let paths = pattern
            .path
            .iter()
            .filter(|text| !text.starts_with(REGEXP_MARK))
            .map(|text| {
                // Errors show the pattern as it was written.
                PathPattern::new(text)?;
                PathPattern::new(&case.apply(&path::pattern_for(text, slashes)))
            });
        Ok(Self {
            uri: case
                .apply(&path::prefix_for(&pattern.uri, slashes))
                .into_owned(),
            paths: paths.collect::<Result<_, _>>()?,
        })
    }
}

/// The path of a request in one [`Reading`].
struct ReadPath<'a> {
    text: Cow<'a, str>,
    /// `text` for the rules that ignore case, computed once for all routes.
    lowercase: OnceCell<Cow<'a, str>>,
    slashes: bool,
}

impl<'a> ReadPath<'a> {
    fn new(path: &'a str, reading: Reading) -> Self {
        Self {
            text: reading.apply(path),
            lowercase: OnceCell::new(),
            slashes: reading.slashes,
        }
    }

    fn in_case(&self, case: Case) -> &str {
        match case {
            Case::Sensitive => &self.text,
            Case::Ignored => self
                .lowercase
                .get_or_init(|| Cow::Owned(case.apply(&self.text).into_owned())),
        }
    }
}

/// Backends may read the path of a request in several ways, and those lead
/// to different routes. See [`find_route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmbiguousPath;

/// Returns the first of `routes` whose matcher, given by `matcher`, accepts
/// `request`.
///
/// # Errors
///
/// Fails if the path has a `..` segment, an encoded slash or a backslash, and
/// a backend that treats them in another way could serve something that
/// belongs to another route: the request would get around its rules.
pub fn find_route<'r, R>(
    routes: &'r [R],
    matcher: impl Fn(&R) -> &RequestMatcher,
    request: &MatchInput<'_>,
) -> Result<Option<&'r R>, AmbiguousPath> {
    let path = request.uri.path();
    let find = |reading: Reading| {
        let path = ReadPath::new(path, reading);
        routes
            .iter()
            .position(|route| matcher(route).matches_path(request, &path))
    };
    let Some(index) = find(Reading::CANONICAL) else {
        return Ok(None);
    };
    if path::ambiguous(path) && Reading::OTHERS.into_iter().any(|r| find(r) != Some(index)) {
        return Err(AmbiguousPath);
    }
    Ok(Some(&routes[index]))
}

/// Returns true if `a` and `b`, parts of a query, are equal once decoded:
/// `%XX` escapes, and `+` for a space.
fn query_eq(a: &str, b: &str) -> bool {
    let decoded = |text| {
        path::unescape(text).map(|decoded| match decoded {
            (b'+', false) => b' ',
            (byte, _) => byte,
        })
    };
    decoded(a).eq(decoded(b))
}

/// Compiled matchers of one `match` entry.
#[derive(Debug, Clone)]
pub struct RequestMatcher {
    path: PathRules,
    /// `path` for a request path whose encoded slashes were decoded.
    path_slashes: PathRules,
    path_regexps: Vec<Regex>,
    case: Case,
    hosts: Vec<HostPattern>,
    methods: Vec<Method>,
    headers: Vec<(HeaderName, String)>,
    query: Vec<(String, String)>,
    remote_ip: Vec<IpNet>,
}

impl RequestMatcher {
    /// Compiles the matchers of `pattern`. `server_host` applies when the
    /// pattern has no `host` of its own.
    ///
    /// # Errors
    ///
    /// Fails with a message if a host, path, method or header name is invalid.
    pub fn new(pattern: &Pattern, server_host: &[String]) -> Result<Self, String> {
        let hosts = if pattern.host.is_empty() {
            server_host
        } else {
            &pattern.host
        };
        let methods = pattern
            .method
            .iter()
            .map(|method| {
                Method::from_str(&method.to_ascii_uppercase())
                    .map_err(|_| format!("invalid method {method:?}"))
            })
            .collect::<Result<_, _>>()?;
        let headers = pattern
            .header
            .iter()
            .map(|(name, value)| {
                let name = HeaderName::from_str(name)
                    .map_err(|_| format!("invalid header name {name:?}"))?;
                Ok((name, value.clone()))
            })
            .collect::<Result<_, String>>()?;

        Ok(Self {
            path: PathRules::new(pattern, /* slashes= */ false)?,
            path_slashes: PathRules::new(pattern, /* slashes= */ true)?,
            path_regexps: path_regexps(&pattern.path, Case::from_ignore(pattern.ignore_case))?,
            case: Case::from_ignore(pattern.ignore_case),
            hosts: hosts
                .iter()
                .map(|host| HostPattern::new(host))
                .collect::<Result<_, _>>()?,
            methods,
            headers,
            query: pattern
                .query
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            remote_ip: pattern.remote_ip.clone(),
        })
    }

    /// Returns true if every configured matcher accepts the request. The path
    /// is compared in its [canonical form](path::canonical_path). To choose a
    /// route use [`find_route`], which also refuses ambiguous paths.
    #[must_use]
    pub fn matches(&self, request: &MatchInput<'_>) -> bool {
        let path = ReadPath::new(request.uri.path(), Reading::CANONICAL);
        self.matches_path(request, &path)
    }

    /// Whether paths match in any case (`ignore_case`).
    #[must_use]
    pub fn case(&self) -> Case {
        self.case
    }

    /// What the groups of the first regular expression of `path` that
    /// matches `path`, a [canonical](path::canonical_path) one, took of it.
    #[must_use]
    pub fn captures<'p>(&self, path: &'p str) -> Option<Captures<'p>> {
        self.path_regexps
            .iter()
            .find_map(|regexp| regexp.captures(path))
    }

    fn path_matches(&self, read: &ReadPath<'_>) -> bool {
        let rules = if read.slashes {
            &self.path_slashes
        } else {
            &self.path
        };
        let path = read.in_case(self.case);
        path::is_within(path, &rules.uri)
            && (rules.paths.is_empty() && self.path_regexps.is_empty()
                || rules.paths.iter().any(|pattern| pattern.matches(path))
                || self.path_regexps.iter().any(|r| r.is_match(&read.text)))
    }

    /// [`RequestMatcher::matches`] with `path` in place of the request path.
    fn matches_path(&self, request: &MatchInput<'_>, path: &ReadPath<'_>) -> bool {
        self.path_matches(path)
            && (self.hosts.is_empty()
                || request
                    .host()
                    .is_some_and(|host| self.hosts.iter().any(|pattern| pattern.matches(host))))
            && (self.methods.is_empty() || self.methods.contains(request.method))
            && self.headers.iter().all(|(name, want)| {
                let mut values = request.headers.get_all(name).iter();
                if want == "*" {
                    values.next().is_some()
                } else {
                    values.any(|value| value.as_bytes() == want.as_bytes())
                }
            })
            && self.query.iter().all(|(key, want)| {
                let mut pairs = request
                    .uri
                    .query()
                    .unwrap_or("")
                    .split('&')
                    .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
                    .filter(|(name, _)| query_eq(name, key));
                if want == "*" {
                    pairs.next().is_some()
                } else {
                    pairs.any(|(_, value)| query_eq(value, want))
                }
            })
            && (self.remote_ip.is_empty()
                || self.remote_ip.iter().any(|net| net.contains(request.peer)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matcher(toml: &str) -> RequestMatcher {
        let text = format!("[[server]]\nlisten = \"127.0.0.1:1\"\nforward = \"a:1\"\n{toml}");
        let config = crate::config::Config::from_toml(&text).expect("valid config");
        let server = &config.servers[0];
        RequestMatcher::new(&server.patterns[0], &server.host).expect("valid matcher")
    }

    fn check(matcher: &RequestMatcher, method: &str, uri: &str, headers: &[(&str, &str)]) -> bool {
        check_peer(matcher, method, uri, headers, "10.1.2.3")
    }

    fn check_peer(
        matcher: &RequestMatcher,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        peer: &str,
    ) -> bool {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(
                HeaderName::from_str(name).expect("name"),
                value.parse().expect("value"),
            );
        }
        matcher.matches(&MatchInput {
            method: &Method::from_str(method).expect("method"),
            uri: &uri.parse().expect("uri"),
            headers: &map,
            peer: peer.parse().expect("ip"),
        })
    }

    #[test]
    fn host_patterns() {
        let exact = HostPattern::new("Example.com").expect("valid");
        assert!(exact.matches("example.COM"));
        assert!(exact.matches("example.com:8080"));
        assert!(!exact.matches("www.example.com"));

        let wild = HostPattern::new("*.example.com").expect("valid");
        assert!(wild.matches("a.example.com"));
        assert!(wild.matches("A.B.example.com:443"));
        assert!(!wild.matches("example.com"));
        assert!(!wild.matches("badexample.com"));
        assert_eq!(exact.to_string(), "example.com");
        assert_eq!(wild.to_string(), "*.example.com");

        assert!(
            HostPattern::new("[::1]")
                .expect("valid")
                .matches("[::1]:80")
        );
        for bad in ["", "*", "*.", "a.*.com", "*example.com"] {
            assert!(HostPattern::new(bad).is_err(), "{bad:?} should be invalid");
        }
    }

    #[test]
    fn internationalized_host_patterns_match_their_ascii_form() {
        let exact = HostPattern::new("Bücher.example").expect("valid");
        assert!(exact.matches("xn--bcher-kva.example"));
        assert!(exact.matches("XN--BCHER-KVA.example:443"));
        assert!(!exact.matches("bucher.example"));
        assert_eq!(exact.to_string(), "xn--bcher-kva.example");

        let wild = HostPattern::new("*.bücher.example").expect("valid");
        assert!(wild.matches("www.xn--bcher-kva.example"));
        assert!(!wild.matches("xn--bcher-kva.example"));
        assert_eq!(wild.to_string(), "*.xn--bcher-kva.example");

        // Already in ASCII form: as it is.
        let ascii = HostPattern::new("xn--bcher-kva.example").expect("valid");
        assert_eq!(ascii, exact);
        assert!(HostPattern::new("bü\u{0}cher.example").is_err());
    }

    #[test]
    fn path_patterns() {
        let cases = [
            ("/health", "/health", true),
            ("/health", "/health/", false),
            ("/api/*", "/api/x/y", true),
            ("/api/*", "/api/", true),
            ("/api/*", "/api", false),
            ("*.php", "/a/index.php", true),
            ("*.php", "/a/index.phps", false),
            ("/user/*/profile", "/user/42/profile", true),
            ("/user/*/profile", "/user/42/settings", false),
            ("/a/*/b/*/c", "/a/1/b/2/c", true),
        ];
        for (pattern, path, expected) in cases {
            let pattern_ = PathPattern::new(pattern).expect("valid");
            assert_eq!(pattern_.matches(path), expected, "{pattern} vs {path}");
        }
        assert!(PathPattern::new("api").is_err());
    }

    #[test]
    fn method_matches_ignoring_case() {
        let m = matcher("method = [\"get\", \"Post\"]");
        assert!(check(&m, "GET", "/", &[]));
        assert!(check(&m, "POST", "/", &[]));
        assert!(!check(&m, "PUT", "/", &[]));
    }

    #[test]
    fn header_matches_value_or_presence() {
        let m = matcher("header = { x-env = \"prod\", x-any = \"*\" }");
        assert!(check(&m, "GET", "/", &[("x-env", "prod"), ("X-Any", "1")]));
        assert!(check(
            &m,
            "GET",
            "/",
            &[("x-env", "dev"), ("x-env", "prod"), ("x-any", "")]
        ));
        assert!(!check(&m, "GET", "/", &[("x-env", "prod")]));
        assert!(!check(&m, "GET", "/", &[("x-env", "dev"), ("x-any", "1")]));
    }

    #[test]
    fn query_matches_value_or_presence() {
        let m = matcher("query = { v = \"2\", debug = \"*\" }");
        assert!(check(&m, "GET", "/?v=2&debug", &[]));
        assert!(check(&m, "GET", "/p?debug=0&v=1&v=2", &[]));
        assert!(!check(&m, "GET", "/?v=1&debug", &[]));
        assert!(!check(&m, "GET", "/", &[]));
    }

    #[test]
    fn query_is_compared_decoded() {
        let m = matcher("query = { admin = \"a b\" }");
        for query in ["admin=a%20b", "%61dmin=a+b", "x=1&admin=%61%20%62"] {
            assert!(check(&m, "GET", &format!("/?{query}"), &[]), "{query}");
        }
        for query in ["admin=a%2Bb", "admin=a%2520b", "admin=ab", "admin"] {
            assert!(!check(&m, "GET", &format!("/?{query}"), &[]), "{query}");
        }
        // Written encoded, as it had to be before.
        let m = matcher("query = { v = \"a%20b\" }");
        assert!(check(&m, "GET", "/?v=a%20b", &[]));
    }

    /// Index of the route of `target` among entries with these matchers.
    fn route(entries: &[&str], target: &str) -> Result<Option<usize>, AmbiguousPath> {
        let routes: Vec<(usize, RequestMatcher)> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (index, matcher(entry)))
            .collect();
        let request = MatchInput {
            method: &Method::GET,
            uri: &target.parse().expect("uri"),
            headers: &HeaderMap::new(),
            peer: "10.1.2.3".parse().expect("ip"),
        };
        find_route(&routes, |(_, matcher)| matcher, &request)
            .map(|found| found.map(|(index, _)| *index))
    }

    #[test]
    fn every_spelling_of_a_path_has_the_same_route() {
        for admin in [
            "uri = \"/admin\"",
            "path = \"/admin*\"",
            "uri = \"/%61dmin\"",
            "path = [\"/x\", \"/%61dmin*\"]",
            "uri = \"//admin\"",
        ] {
            let entries = [admin, "uri = \"/\""];
            for path in [
                "/admin",
                "/admin/users",
                "/%61dmin",
                "/%61%64%6d%69%6E",
                "//admin",
                "/./admin",
                "/%2e/admin",
                "/.//%61dmin/",
                "http://a.test//admin",
            ] {
                assert_eq!(route(&entries, path), Ok(Some(0)), "{admin}: {path}");
            }
            for path in ["/", "/public", "/%2561dmin", "/x/admin"] {
                assert_eq!(route(&entries, path), Ok(Some(1)), "{admin}: {path}");
            }
        }
    }

    #[test]
    fn uri_takes_whole_segments() {
        let entries = ["uri = \"/old\"", "uri = \"/dir/\"", "path = \"/plain*\""];
        for (path, index) in [
            ("/old", Some(0)),
            ("/old/", Some(0)),
            ("/old/a", Some(0)),
            ("/old;v=1", Some(0)),
            ("/old%3Bv=1/a", Some(0)),
            ("/oldfoo", None),
            ("/old.html", None),
            ("/dir", None),
            ("/dir/", Some(1)),
            ("/dir/a", Some(1)),
            ("/plain", Some(2)),
            ("/plainfoo", Some(2)),
        ] {
            assert_eq!(route(&entries, path), Ok(index), "{path}");
        }
        // Backends may take the escaped slash for the end of the segment.
        let entries = ["uri = \"/admin\"", "uri = \"/\""];
        for path in ["/admin%2Fx", "/admin%5Cx", "/admin\\x"] {
            assert_eq!(route(&entries, path), Err(AmbiguousPath), "{path}");
        }
        assert_eq!(route(&["uri = \"/\""], "/any"), Ok(Some(0)));
    }

    #[test]
    fn case_of_paths_is_ignored_when_asked() {
        let entries = [
            "ignore_case = true\nuri = \"/Admin\"",
            "ignore_case = true\npath = [\"*.PHP\", \"~^/x-[a-c]+$\"]",
            "uri = \"/exact\"",
        ];
        for (path, index) in [
            ("/admin", Some(0)),
            ("/ADMIN/x", Some(0)),
            ("/%41dMiN", Some(0)),
            ("/a.php", Some(1)),
            ("/a.pHp", Some(1)),
            ("/X-ABC", Some(1)),
            ("/exact", Some(2)),
            ("/Exact", None),
        ] {
            assert_eq!(route(&entries, path), Ok(index), "{path}");
        }
        assert_eq!(
            route(&[entries[0], "uri = \"/\""], "/ADMIN%2Fx"),
            Err(AmbiguousPath)
        );
    }

    #[test]
    fn regular_expressions_match_and_capture() {
        let m = matcher("path = [\"/plain\", '~^/u/(\\d+)(?:/(?<tab>\\w+))?$']");
        for (path, expected) in [
            ("/plain", true),
            ("/u/12", true),
            ("/%75/12/log", true),
            ("/u/x", false),
            ("/a/u/12", false),
        ] {
            assert_eq!(check(&m, "GET", path, &[]), expected, "{path}");
        }
        let captures = m.captures("/u/12/log").expect("matches");
        assert_eq!((&captures[1], &captures["tab"]), ("12", "log"));
        assert!(m.captures("/plain").is_none());
        // `uri` still has to match.
        let m = matcher("uri = \"/u\"\npath = \"~x$\"");
        assert!(check(&m, "GET", "/u/x", &[]));
        assert!(!check(&m, "GET", "/x", &[]));
    }

    #[test]
    fn a_final_dot_of_a_host_is_ignored() {
        for (pattern, host, expected) in [
            ("a.test", "a.test.", true),
            ("a.test", "A.test.:8080", true),
            ("a.test.", "a.test", true),
            ("*.a.test", "b.a.test.", true),
            ("a.test", "a.test..", false),
            ("a.test", "b.test.", false),
        ] {
            let parsed = HostPattern::new(pattern).expect("valid");
            assert_eq!(parsed.matches(host), expected, "{pattern} {host}");
        }
    }

    #[test]
    fn paths_that_backends_read_as_another_route_are_refused() {
        // Whichever of the two is protected, and in either order.
        let orders = [
            ["uri = \"/admin\"", "uri = \"/\""],
            ["uri = \"/public\"", "uri = \"/\""],
            ["path = \"/admin/*\"", "uri = \"/\""],
        ];
        for (order, path) in [
            (0, "/x/../admin"),
            (0, "/x/%2e%2e/admin"),
            (0, "/../admin"),
            (0, "/admin/../public"),
            (0, "/admin/x%2F..%2F..%2Fpublic"),
            (0, "/x%2F..%2Fadmin"),
            (0, "/x%2f%2e%2e%2fadmin"),
            (0, "/%2Fadmin"),
            (0, "/x\\..\\admin"),
            (0, "/x%5C..%5Cadmin"),
            (1, "/public/../admin"),
            (1, "/public%2F..%2Fadmin"),
            (1, "/public/..%2Fadmin"),
            (2, "/admin%2Fusers"),
            (2, "/admin%5cusers"),
        ] {
            let entries = &orders[order];
            assert_eq!(route(entries, path), Err(AmbiguousPath), "{path}");
        }
        // RFC 3986 removes the empty segment and leaves `/a/admin`.
        let entries = ["uri = \"/a/admin\"", "uri = \"/\""];
        assert_eq!(route(&entries, "/x/../a//../admin"), Err(AmbiguousPath));
    }

    #[test]
    fn ambiguous_paths_with_one_possible_route_are_accepted() {
        let entries = ["uri = \"/api\"", "uri = \"/\""];
        for (path, index) in [
            ("/api/projects/group%2Fname", 0),
            ("/api/a/../b", 0),
            ("/@scope%2Fpkg", 1),
            ("/a/../b", 1),
        ] {
            assert_eq!(route(&entries, path), Ok(Some(index)), "{path}");
        }
        // A pattern can name an encoded slash.
        let entries = ["path = \"/@scope%2F*\"", "uri = \"/\""];
        assert_eq!(route(&entries, "/@scope%2fpkg"), Ok(Some(0)));
        // Without a route there is nothing to protect.
        assert_eq!(route(&["uri = \"/api\""], "/x%2Fy"), Ok(None));
        assert_eq!(
            route(&["uri = \"/api\""], "/api/..%2Fsecret"),
            Err(AmbiguousPath)
        );
    }

    #[test]
    fn remote_ip_matches_peer_network() {
        let m = matcher("remote_ip = [\"10.0.0.0/8\", \"::1\"]");
        assert!(check_peer(&m, "GET", "/", &[], "10.9.9.9"));
        assert!(check_peer(&m, "GET", "/", &[], "::1"));
        assert!(!check_peer(&m, "GET", "/", &[], "192.168.1.1"));
    }

    #[test]
    fn host_header_or_authority_without_port() {
        let m = matcher("host = \"a.test\"");
        assert!(check(&m, "GET", "/", &[("host", "A.test:8080")]));
        assert!(check(&m, "GET", "http://a.test/", &[]));
        assert!(!check(&m, "GET", "/", &[("host", "b.test")]));
        assert!(!check(&m, "GET", "/", &[]));
    }

    #[test]
    fn absolute_form_authority_wins_over_host() {
        let m = matcher("host = \"a.test\"");
        assert!(check(&m, "GET", "http://a.test/x", &[("host", "b.test")]));
        assert!(!check(&m, "GET", "http://b.test/x", &[("host", "a.test")]));
    }

    #[test]
    fn matchers_are_anded_with_uri() {
        let m = matcher("host = \"a.test\"\npath = \"/x/*\"\nmethod = \"GET\"");
        assert!(check(&m, "GET", "/x/1", &[("host", "a.test")]));
        assert!(!check(&m, "POST", "/x/1", &[("host", "a.test")]));
        assert!(!check(&m, "GET", "/y", &[("host", "a.test")]));
    }

    #[test]
    fn server_host_is_the_default() {
        let config = crate::config::Config::from_toml(
            "[[server]]\nlisten = \"127.0.0.1:1\"\nhost = \"s.test\"\n\
             [[server.match]]\nforward = \"a:1\"\n\
             [[server.match]]\nhost = \"o.test\"\nforward = \"a:1\"\n",
        )
        .expect("valid");
        let server = &config.servers[0];
        let first = RequestMatcher::new(&server.patterns[0], &server.host).expect("ok");
        let second = RequestMatcher::new(&server.patterns[1], &server.host).expect("ok");
        assert!(check(&first, "GET", "/", &[("host", "s.test")]));
        assert!(!check(&first, "GET", "/", &[("host", "o.test")]));
        assert!(check(&second, "GET", "/", &[("host", "o.test")]));
    }

    #[test]
    fn config_rejects_bad_matchers() {
        for extra in [
            "path = \"api\"",
            "host = \"a.*.com\"",
            "method = \"GE T\"",
            "header = { \"bad name\" = \"x\" }",
            "colour = \"red\"",
        ] {
            let text = format!("[[server]]\nlisten = \"127.0.0.1:1\"\nforward = \"a:1\"\n{extra}");
            assert!(crate::config::Config::from_toml(&text).is_err(), "{extra}");
            let text = format!(
                "[[server]]\nlisten = \"127.0.0.1:1\"\n[[server.match]]\nforward = \"a:1\"\n{extra}"
            );
            assert!(crate::config::Config::from_toml(&text).is_err(), "{extra}");
        }
    }
}
