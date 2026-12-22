//! Access control in converted routes: refused requests, and the requests two
//! matchers have in common.

use rxh_core::matcher::PathPattern;
use toml_edit::{Array, InlineTable, Item, Table, Value};

/// Keys of a route that restrict who may use it.
const PROTECTION: [&str; 4] = ["basic_auth", "forward_auth", "ip_allow", "ip_deny"];

/// Turns `route`, which holds only matchers, into one that answers `403`.
pub(crate) fn deny(route: &mut Table) {
    route.insert(
        "ip_deny",
        toml_edit::value(Array::from_iter(["0.0.0.0/0", "::/0"])),
    );
    // Every route needs an action; no client gets this far.
    route.insert("redirect", toml_edit::value("/"));
}

/// Returns true if `route` refuses everybody.
pub(crate) fn is_denied(route: &Table) -> bool {
    let mut denied = Table::new();
    deny(&mut denied);
    route
        .get("ip_deny")
        .is_some_and(|list| list.to_string() == denied["ip_deny"].to_string())
}

/// Returns true if `route` asks for everything `other` does, or refuses
/// everybody.
pub(crate) fn is_as_strict(route: &Table, other: &Table) -> bool {
    let text = |table: &Table, key: &str| table.get(key).map(ToString::to_string);
    is_denied(route)
        || PROTECTION
            .iter()
            .all(|key| !other.contains_key(key) || text(route, key) == text(other, key))
}

/// Returns true if a pattern of `route` takes paths that only start with the
/// text of `prefix`: `/a*` takes `/ab`, which is not inside `/a`.
pub(crate) fn splits_segments(route: &Table, prefix: &str) -> bool {
    let paths = route.get("path").map(texts).unwrap_or_default();
    paths.contains(&format!("{prefix}*"))
}

/// Returns true if rxh can take `prefix` off a path.
pub(crate) fn is_plain_prefix(prefix: &str) -> bool {
    prefix.len() > 1 && !prefix.contains(['*', '?', '#', '{', '}'])
}

/// The requests two matchers have in common.
pub(crate) enum Meet {
    /// Those of this matcher.
    Some(Table),
    /// None at all.
    None,
    /// rxh has no matcher for them.
    Unknown,
}

/// The strings of an array, or the only one.
pub(crate) fn texts(item: &Item) -> Vec<String> {
    match item.as_array() {
        Some(array) => array
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        None => item.as_str().map(str::to_owned).into_iter().collect(),
    }
}

/// Combines two matcher tables. The result has the text of `a` when `b`
/// accepts every request `a` does.
pub(crate) fn meet(a: &Table, b: &Table) -> Meet {
    let mut both: Table = a.clone();
    for (key, theirs) in b {
        let Some(ours) = both.get(key) else {
            both.insert(key, theirs.clone());
            continue;
        };
        if ours.to_string() == theirs.to_string() {
            continue;
        }
        let common: Option<Item> = match key {
            "path" => common(&texts(ours), &texts(theirs), meet_paths),
            "host" => common(&texts(ours), &texts(theirs), meet_hosts),
            "method" => common(&texts(ours), &texts(theirs), |a, b| {
                Some(if a == b {
                    vec![a.to_owned()]
                } else {
                    Vec::new()
                })
            }),
            "header" | "query" => meet_values(ours, theirs),
            _ => None,
        };
        match common {
            None => return Meet::Unknown,
            Some(common) if common.as_array().is_some_and(Array::is_empty) => return Meet::None,
            Some(common) => both.insert(key, common),
        };
    }
    Meet::Some(both)
}

/// What the patterns of `a` and those of `b` have in common, `None` if a pair
/// of them cannot be combined.
fn common(
    a: &[String],
    b: &[String],
    meet: impl Fn(&str, &str) -> Option<Vec<String>>,
) -> Option<Item> {
    let mut result: Vec<String> = Vec::new();
    for ours in a {
        for theirs in b {
            for pattern in meet(ours, theirs)? {
                if !result.contains(&pattern) {
                    result.push(pattern);
                }
            }
        }
    }
    let result: Array = result.iter().map(String::as_str).collect();
    Some(toml_edit::value(result))
}

/// Header or query tables: every name of both, unless they want two values
/// of the same one.
fn meet_values(a: &Item, b: &Item) -> Option<Item> {
    let mut both: InlineTable = a.as_inline_table()?.clone();
    for (name, theirs) in b.as_inline_table()? {
        match both.get(name).and_then(Value::as_str) {
            None | Some("*") => {
                both.insert(name, theirs.clone());
            }
            Some(ours) if theirs.as_str() == Some("*") || theirs.as_str() == Some(ours) => {}
            Some(_) => return None,
        }
    }
    Some(toml_edit::value(both))
}

fn meet_hosts(a: &str, b: &str) -> Option<Vec<String>> {
    let within = |host: &str, pattern: &str| {
        let host: String = host.to_ascii_lowercase();
        let pattern: String = pattern.to_ascii_lowercase();
        host == pattern
            || pattern
                .strip_prefix('*')
                .is_some_and(|suffix| host.trim_start_matches('*').ends_with(suffix))
    };
    Some(if within(a, b) {
        vec![a.to_owned()]
    } else if within(b, a) {
        vec![b.to_owned()]
    } else {
        Vec::new()
    })
}

/// Paths both patterns accept. Case is ignored, as Caddy does, so that no
/// overlap is missed.
fn meet_paths(a: &str, b: &str) -> Option<Vec<String>> {
    if !a.is_ascii() || !b.is_ascii() {
        return None;
    }
    let (low_a, low_b): (String, String) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    if low_a == low_b {
        return Some(vec![a.to_owned()]);
    }
    for (exact, pattern, original) in [(&low_a, &low_b, a), (&low_b, &low_a, b)] {
        if !exact.contains('*') {
            let pattern: PathPattern = PathPattern::new(pattern).ok()?;
            let common = pattern.matches(exact).then(|| original.to_owned());
            return Some(common.into_iter().collect());
        }
    }
    let prefix = |pattern: &str| {
        pattern
            .strip_suffix('*')
            .filter(|prefix| !prefix.contains('*'))
            .map(str::len)
    };
    match (prefix(a), prefix(b)) {
        (Some(ours), Some(theirs)) => Some(if low_a.starts_with(&low_b[..theirs]) {
            vec![a.to_owned()]
        } else if low_b.starts_with(&low_a[..ours]) {
            vec![b.to_owned()]
        } else {
            Vec::new()
        }),
        (Some(length), None) => meet_prefix(&a[..length], b),
        (None, Some(length)) => meet_prefix(&b[..length], a),
        (None, None) => None,
    }
}

/// Paths that start with `prefix` and match `*text` or `*text*`.
fn meet_prefix(prefix: &str, pattern: &str) -> Option<Vec<String>> {
    let rest: &str = pattern.strip_prefix('*')?;
    let (text, tail): (&str, &str) = match rest.strip_suffix('*') {
        Some(text) => (text, "*"),
        None => (rest, ""),
    };
    if text.contains('*') {
        return None;
    }
    let mut paths: Vec<String> = vec![format!("{prefix}*{text}{tail}")];
    // The start of `text` may be the end of `prefix`.
    for shared in 1..=text.len().min(prefix.len()) {
        if prefix[prefix.len() - shared..].eq_ignore_ascii_case(&text[..shared]) {
            paths.push(format!("{prefix}{}{tail}", &text[shared..]));
        }
    }
    let inside: bool = prefix
        .to_ascii_lowercase()
        .contains(&text.to_ascii_lowercase());
    if tail == "*" && inside {
        paths.push(format!("{prefix}*"));
    }
    Some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(a: &str, b: &str) -> Option<Vec<String>> {
        let table = |path: &str| -> Table {
            let mut table = Table::new();
            table.insert("path", toml_edit::value(Array::from_iter([path])));
            table
        };
        match meet(&table(a), &table(b)) {
            Meet::Some(both) => Some(texts(&both["path"])),
            Meet::None => Some(Vec::new()),
            Meet::Unknown => None,
        }
    }

    #[test]
    fn common_paths_of_two_patterns() {
        let some = |paths: &[&str]| Some(paths.iter().map(ToString::to_string).collect());
        assert_eq!(paths("/a/*", "/a/b/*"), some(&["/a/b/*"]));
        assert_eq!(paths("/A/b/*", "/a/*"), some(&["/A/b/*"]));
        assert_eq!(paths("/a/*", "/b/*"), some(&[]));
        assert_eq!(paths("/a/x", "/a/*"), some(&["/a/x"]));
        assert_eq!(paths("/a", "/a/*"), some(&[]));
        assert_eq!(paths("/a/*", "*.php"), some(&["/a/*.php"]));
        assert_eq!(
            paths("/a/*", "*/.ht*"),
            some(&["/a/*/.ht*", "/a/.ht*"]),
            "the slash can be the one of the prefix"
        );
        assert_eq!(paths("*.php", "*admin*"), None);
    }

    #[test]
    fn common_requests_of_two_matchers() {
        let table = |text: &str| -> Table {
            text.parse::<toml_edit::DocumentMut>()
                .unwrap()
                .as_table()
                .clone()
        };
        let a = table("host = [\"*.a.com\"]\nheader = { x = \"*\" }\n");
        let b = table("host = [\"w.a.com\", \"b.com\"]\nheader = { x = \"1\", y = \"2\" }\n");
        let Meet::Some(both) = meet(&a, &b) else {
            panic!("they have requests in common");
        };
        assert_eq!(texts(&both["host"]), ["w.a.com"]);
        assert_eq!(both["header"]["x"].as_str(), Some("1"));
        assert_eq!(both["header"]["y"].as_str(), Some("2"));

        let post = table("method = [\"POST\"]\n");
        assert!(matches!(
            meet(&table("method = [\"GET\"]\n"), &post),
            Meet::None
        ));
        let other = table("header = { x = \"2\" }\n");
        assert!(matches!(meet(&both, &other), Meet::Unknown));
    }
}
