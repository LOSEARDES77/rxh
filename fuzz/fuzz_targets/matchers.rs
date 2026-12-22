//! Host and path matchers: compiling and matching never panic, a pattern
//! matches every name or path it describes, and a request path has the same
//! route however it is spelled.

#![no_main]

use arbitrary::Arbitrary;
use http::{HeaderMap, Method, Uri};
use libfuzzer_sys::fuzz_target;
use rxh_core::config::Config;
use rxh_core::matcher::{self, HostPattern, MatchInput, PathPattern, RequestMatcher};
use rxh_core::path;

#[derive(Arbitrary, Debug)]
struct Input<'a> {
    host_pattern: &'a str,
    host: &'a str,
    /// Literal pieces of a path pattern, joined with `*`.
    path_parts: Vec<&'a str>,
    /// What each `*` stands for in a path the pattern must match.
    fillers: Vec<&'a str>,
    path: &'a str,
    /// Which bytes of `path` the other spelling escapes, repeated.
    escaped: Vec<bool>,
}

fuzz_target!(|input: Input<'_>| {
    host(input.host_pattern, input.host);
    path(&input.path_parts, &input.fillers, input.path);
    spelling(&format!("/{}", input.path), &input.escaped);
});

/// `path` and the same path with some of its bytes escaped are one path.
fn spelling(path: &str, escaped: &[bool]) {
    let canonical = path::canonical_path(path);
    assert_eq!(
        path::canonical_path(&canonical),
        canonical,
        "canonical twice"
    );
    assert!(canonical.parse::<Uri>().is_ok(), "{canonical:?} is a path");
    let inner = canonical[1..].strip_suffix('/').unwrap_or(&canonical[1..]);
    assert!(
        inner.is_empty() || !inner.split('/').any(|part| ["", ".", ".."].contains(&part)),
        "{canonical:?} has an empty or dot segment"
    );

    let mut other = String::from("/");
    let mut choices = escaped.iter().copied().cycle();
    for byte in path[1..].bytes() {
        // `%` starts an escape, and an escaped slash is another path.
        let keep = matches!(byte, b'/' | b'%') || !choices.next().unwrap_or(false);
        if keep && byte.is_ascii() {
            other.push(char::from(byte));
        } else {
            other.push_str(&format!("%{byte:02x}"));
        }
    }
    // Escaping a digit after a `%` breaks the escape it belongs to.
    if path.contains('%') {
        return;
    }
    assert_eq!(
        path::canonical_path(&other),
        canonical,
        "{path:?} {other:?}"
    );
    // Unescaped, these end the path.
    if path.contains(['?', '#']) {
        return;
    }
    if let (Some(a), Some(b)) = (route(path), route(&other)) {
        assert_eq!(a, b, "{path:?} {other:?}");
    }
}

/// Route of `target` between a protected prefix and the rest: its index, or
/// an error for an ambiguous path. `None` if it is not a URI.
fn route(target: &str) -> Option<Result<Option<usize>, matcher::AmbiguousPath>> {
    thread_local! {
        static ROUTES: Vec<(usize, RequestMatcher)> = {
            let config = Config::from_toml(
                "[[server]]\nlisten = \"127.0.0.1:1\"\nmatch = [\n\
                 { uri = \"/a\", forward = \"a:1\" },\n{ uri = \"/\", forward = \"b:1\" },\n]\n",
            )
            .expect("valid configuration");
            let patterns = config.servers[0].patterns.iter();
            patterns
                .map(|pattern| RequestMatcher::new(pattern, &[]).expect("valid matcher"))
                .enumerate()
                .collect()
        };
    }
    let uri: Uri = target.parse().ok()?;
    // `//host/path` is not read as a path by every parser.
    if uri.authority().is_some() {
        return None;
    }
    let request = MatchInput {
        method: &Method::GET,
        uri: &uri,
        headers: &HeaderMap::new(),
        peer: [127, 0, 0, 1].into(),
    };
    Some(ROUTES.with(|routes| {
        matcher::find_route(routes, |(_, matcher)| matcher, &request)
            .map(|found| found.map(|(index, _)| *index))
    }))
}

fn host(pattern: &str, host: &str) {
    let Ok(matcher) = HostPattern::new(pattern) else {
        return;
    };
    let _ = matcher.matches(host);
    // A `:` or `[` in the pattern reads as a port or an IPv6 literal, and a
    // name that is not ASCII is kept, and sent by clients, as `xn--`.
    if pattern.contains([':', '[']) || !pattern.is_ascii() {
        return;
    }
    if matcher.is_wildcard() {
        let domain = &pattern[2..];
        assert!(
            matcher.matches(&format!("sub.{domain}")),
            "a wildcard must match a subdomain"
        );
        assert!(
            !matcher.matches(domain),
            "a wildcard must not match the bare domain"
        );
    } else {
        assert!(
            matcher.matches(&format!("{}:8080", pattern.to_ascii_uppercase())),
            "an exact name must match itself in any case and with a port"
        );
    }
}

fn path(parts: &[&str], fillers: &[&str], path: &str) {
    if parts.is_empty() || parts.iter().any(|part| part.contains('*')) {
        return;
    }
    let pattern = parts.join("*");
    let Ok(matcher) = PathPattern::new(&pattern) else {
        return;
    };
    if parts.len() == 1 {
        assert_eq!(
            matcher.matches(path),
            path == pattern,
            "a pattern without `*` matches only itself"
        );
    } else {
        let _ = matcher.matches(path);
    }

    let mut expanded = String::from(parts[0]);
    for (index, part) in parts[1..].iter().enumerate() {
        expanded.push_str(fillers.get(index).copied().unwrap_or_default());
        expanded.push_str(part);
    }
    assert!(
        matcher.matches(&expanded),
        "{pattern:?} must match {expanded:?}"
    );
}
