//! Request paths as route matchers compare them.
//!
//! `/admin`, `/%61dmin`, `//admin` and `/./admin` name the same resource for
//! nearly every backend, so rules must not tell them apart. Backends do not
//! agree on what an encoded slash (`%2F`), a backslash or a `..` segment
//! means, though: those paths have several [readings](Reading), and a request
//! only has a route when all of them lead to the same one.

use std::borrow::Cow;

/// How a backend may treat `..` segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parents {
    /// Merges slashes and removes a `..` with the segment before it, like
    /// Nginx and most file systems.
    Resolve,
    /// Removes a `..` with the segment before it, also when that is an empty
    /// one, like RFC 3986 and URL libraries.
    ResolveUnmerged,
    /// Looks at the start of the path as it came, like prefix routers.
    Keep,
}

/// One way a backend may read a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    /// `%2F` and backslashes separate segments.
    pub(crate) slashes: bool,
    parents: Parents,
}

impl Reading {
    /// The reading rules are written for: see [`canonical_path`].
    pub(crate) const CANONICAL: Self = Self {
        slashes: false,
        parents: Parents::Resolve,
    };

    /// The other ones, for paths that are [`ambiguous`].
    pub(crate) const OTHERS: [Self; 5] = [
        Self {
            slashes: false,
            parents: Parents::ResolveUnmerged,
        },
        Self {
            slashes: false,
            parents: Parents::Keep,
        },
        Self {
            slashes: true,
            parents: Parents::Resolve,
        },
        Self {
            slashes: true,
            parents: Parents::ResolveUnmerged,
        },
        Self {
            slashes: true,
            parents: Parents::Keep,
        },
    ];

    /// `path` as this reading sees it. Borrows, whatever the reading, a path
    /// that can only be read one way and is already spelled canonically.
    pub(crate) fn apply(self, path: &str) -> Cow<'_, str> {
        // `*` of `OPTIONS *` and the empty path of `CONNECT` stay as they are.
        if !path.starts_with('/') || is_canonical(path) {
            return Cow::Borrowed(path);
        }
        let spelled = spell(path, self.slashes);
        let mut kept: Vec<&str> = Vec::new();
        let mut is_directory = false;
        for segment in spelled[1..].split('/') {
            is_directory = true;
            match segment {
                "" if self.parents == Parents::ResolveUnmerged => kept.push(segment),
                "" | "." => {}
                ".." if self.parents != Parents::Keep => {
                    kept.pop();
                }
                _ => {
                    kept.push(segment);
                    is_directory = false;
                }
            }
        }

        let mut read = String::with_capacity(spelled.len());
        for segment in kept.into_iter().filter(|segment| !segment.is_empty()) {
            read.push('/');
            read.push_str(segment);
        }
        if is_directory || read.is_empty() {
            read.push('/');
        }
        Cow::Owned(read)
    }
}

/// The canonical form of a request path, the one matchers compare: every
/// character spelled one way (`%61` is `a`, `%2f` is `%2F`, a space is
/// `%20`), repeated slashes merged and `.` and `..` segments resolved. An
/// encoded slash stays encoded. The result is still a valid path of a URI,
/// and a path already in this form is not copied.
#[must_use]
pub fn canonical_path(path: &str) -> Cow<'_, str> {
    Reading::CANONICAL.apply(path)
}

/// The canonical form of a path prefix or pattern of the configuration. Dot
/// segments stay: `/.` is a prefix of every dotfile, not the root.
#[must_use]
pub fn canonical_prefix(prefix: &str) -> String {
    prefix_for(prefix, /* slashes= */ false)
}

/// [`canonical_prefix`], or its form for the readings in which encoded
/// slashes separate segments.
pub(crate) fn prefix_for(prefix: &str, slashes: bool) -> String {
    merge_slashes(&spell(prefix, slashes))
}

/// [`prefix_for`] for a pattern, whose `*` are wildcards.
pub(crate) fn pattern_for(pattern: &str, slashes: bool) -> String {
    let parts: Vec<String> = pattern
        .split('*')
        .map(|part| spell(part, slashes))
        .collect();
    merge_slashes(&parts.join("*"))
}

/// Whether the canonical `path` is `prefix` or lies inside it, by whole
/// segments: `/old` takes `/old` and `/old/a`, not `/oldfoo`. What follows a
/// `;` in a segment are its parameters (RFC 3986 section 3.3), so `/old;v=1`
/// is `/old` too. A final slash in `prefix` leaves out the path without it.
#[must_use]
pub(crate) fn is_within(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| {
        rest.is_empty()
            || prefix.is_empty()
            || prefix.ends_with('/')
            || rest.starts_with(['/', ';'])
    })
}

/// `path` without the segments of `prefix`, a [`canonical_prefix`] without a
/// final slash, or `None` if it does not start with them. What is left
/// starts with exactly one slash, so it never reads as `//host`, and stays as
/// it is written in `path` unless `path` has `..` segments.
#[must_use]
pub fn strip_prefix(path: &str, prefix: &str, case: Case) -> Option<String> {
    let canonical = canonical_path(path);
    if !is_within(&case.apply(&canonical), &case.apply(prefix)) {
        return None;
    }
    let count = prefix.matches('/').count();
    let (head, rest) = split_segments(&canonical, count);
    let (written_head, written) = split_segments(path, count);
    let is_same = !has_parent_segment(path) && spell(written_head, /* slashes= */ false) == head;
    let rest = if is_same { written } else { rest };
    Some(format!("/{}", rest.trim_start_matches(['/', '\\'])))
}

/// The first `count` segments of `path`, and the rest with its slash.
fn split_segments(path: &str, count: usize) -> (&str, &str) {
    let end = path.match_indices('/').nth(count).map(|(at, _)| at);
    path.split_at(end.unwrap_or(path.len()))
}

/// Whether rules tell `/Admin` from `/admin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Case {
    /// They are two paths.
    Sensitive,
    /// They are the same one.
    Ignored,
}

impl Case {
    /// The `ignore_case` key of a `match` entry.
    #[must_use]
    pub fn from_ignore(is_ignored: bool) -> Self {
        if is_ignored {
            Self::Ignored
        } else {
            Self::Sensitive
        }
    }

    /// The canonical path or rule `text` in the form that is compared.
    pub(crate) fn apply(self, text: &str) -> Cow<'_, str> {
        match self {
            Self::Sensitive => Cow::Borrowed(text),
            Self::Ignored => lowercase(text),
        }
    }
}

/// The canonical `text` with its letters in lower case, those that are
/// escaped too (`%C3%89` is `%C3%A9`). Other escapes stay.
fn lowercase(text: &str) -> Cow<'_, str> {
    /// Appends the bytes of characters beyond ASCII, and forgets them.
    fn flush(wide: &mut Vec<u8>, lower: &mut String) {
        match std::str::from_utf8(wide) {
            // One by one: a final sigma is the same letter as any other.
            Ok(text) => {
                let text: String = text.chars().flat_map(char::to_lowercase).collect();
                lower.push_str(&spell(&text, /* slashes= */ false));
            }
            Err(_) => wide.iter().for_each(|byte| push_escaped(lower, *byte)),
        }
        wide.clear();
    }

    if !text.contains('%') {
        return if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(text.to_ascii_lowercase())
        } else {
            Cow::Borrowed(text)
        };
    }
    let mut lower = String::with_capacity(text.len());
    let mut wide: Vec<u8> = Vec::new();
    for (byte, escaped) in unescape(text) {
        if !byte.is_ascii() {
            wide.push(byte);
            continue;
        }
        flush(&mut wide, &mut lower);
        if escaped {
            push_escaped(&mut lower, byte);
        } else {
            lower.push(char::from(byte.to_ascii_lowercase()));
        }
    }
    flush(&mut wide, &mut lower);
    Cow::Owned(lower)
}

/// Returns true if backends may disagree on the resource `path` names: it has
/// a `..` segment, an encoded slash or a backslash.
pub(crate) fn ambiguous(path: &str) -> bool {
    !is_canonical(path)
        && (has_parent_segment(path) || spell(path, /* slashes= */ true) != spell(path, false))
}

/// Returns true if `path` has a `..` segment, in clear or encoded, for a
/// backend that takes encoded slashes and backslashes as slashes or for one
/// that does not. Such a path can leave a directory it is appended to.
#[must_use]
pub fn has_parent_segment(path: &str) -> bool {
    // Segments split at more places are the same ones or parts of them, so
    // a `..` of the other reading shows up here too.
    !is_canonical(path)
        && spell(path, /* slashes= */ true)
            .split('/')
            .any(|segment| segment == "..")
}

/// Returns true for a path that [`Reading::apply`] would return unchanged,
/// without allocating. Paths with escapes are not looked into.
fn is_canonical(path: &str) -> bool {
    path.bytes().all(|byte| byte == b'/' || is_plain(byte))
        && !path
            .strip_prefix('/')
            .unwrap_or(path)
            .split('/')
            .rev()
            .enumerate()
            .any(|(from_end, segment)| match segment {
                // An empty last segment is a trailing slash.
                "" => from_end > 0,
                "." | ".." => true,
                _ => false,
            })
}

/// Bytes a canonical path has unescaped: those a path segment may contain
/// (RFC 3986 `pchar`), except `*`, which would read as a wildcard in a
/// pattern.
fn is_plain(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()+,;=:@".contains(&byte)
}

/// `text` with every byte but `/` in its only canonical spelling: plain or
/// `%XX` in upper case. A `%` that starts no escape is spelled `%25`. With
/// `slashes`, encoded slashes and backslashes become `/`.
fn spell(text: &str, slashes: bool) -> String {
    let mut spelled = String::with_capacity(text.len());
    for (byte, escaped) in unescape(text) {
        match byte {
            b'/' if !escaped || slashes => spelled.push('/'),
            b'\\' if slashes => spelled.push('/'),
            _ if is_plain(byte) => spelled.push(char::from(byte)),
            _ => push_escaped(&mut spelled, byte),
        }
    }
    spelled
}

/// Appends `byte` as `%XX`.
fn push_escaped(text: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    text.push('%');
    text.push(char::from(HEX[usize::from(byte >> 4)]));
    text.push(char::from(HEX[usize::from(byte & 0xf)]));
}

/// Bytes of `text` with its `%XX` escapes decoded, and whether each was
/// escaped. A `%` that starts no escape is itself.
pub(crate) fn unescape(text: &str) -> impl Iterator<Item = (u8, bool)> {
    let bytes = text.as_bytes();
    let hex = |at: usize| char::from(*bytes.get(at)?).to_digit(16);
    let mut at = 0;
    std::iter::from_fn(move || {
        let byte = *bytes.get(at)?;
        if byte == b'%'
            && let (Some(high), Some(low)) = (hex(at + 1), hex(at + 2))
        {
            at += 3;
            return Some(((high * 16 + low) as u8, true));
        }
        at += 1;
        Some((byte, false))
    })
}

fn merge_slashes(text: &str) -> String {
    let mut merged = String::with_capacity(text.len());
    for character in text.chars() {
        if character != '/' || !merged.ends_with('/') {
            merged.push(character);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_paths() {
        for (path, expected) in [
            ("/%61dmin", "/admin"),
            ("/%61%64%6D%69%6e", "/admin"),
            ("//admin", "/admin"),
            ("///admin//x", "/admin/x"),
            ("/./admin", "/admin"),
            ("/%2e/admin", "/admin"),
            ("/x/../admin", "/admin"),
            ("/x/%2E%2e/admin", "/admin"),
            ("/../../admin", "/admin"),
            ("/a/", "/a/"),
            ("/a//", "/a/"),
            ("/a/.", "/a/"),
            ("/a/b/..", "/a/"),
            ("/..", "/"),
            ("//", "/"),
            ("/a/...", "/a/..."),
            // One spelling for what has to stay escaped.
            ("/a%2fb", "/a%2Fb"),
            ("/a\\b", "/a%5Cb"),
            ("/caf%c3%a9", "/caf%C3%A9"),
            ("/caf\u{e9}", "/caf%C3%A9"),
            ("/a%20b", "/a%20b"),
            ("/*", "/%2A"),
            ("/%40me%3a", "/@me:"),
            // Decoded once: this is not `/admin` for a backend either.
            ("/%2561dmin", "/%2561dmin"),
            // Not an escape.
            ("/100%", "/100%25"),
            ("/%zz%2", "/%25zz%252"),
            // Not a path.
            ("*", "*"),
            ("", ""),
        ] {
            let canonical = canonical_path(path);
            assert_eq!(canonical, expected, "{path}");
            assert_eq!(canonical_path(&canonical), expected, "{path} twice");
        }
    }

    #[test]
    fn ordinary_paths_are_not_copied() {
        for path in [
            "/",
            "/api/v1/users/42",
            "/assets/",
            "/.well-known/x",
            "/a..b/..c/d..",
            "/@scope/pkg-1.0.tgz;v=1",
        ] {
            assert!(
                matches!(canonical_path(path), Cow::Borrowed(_)),
                "{path} was copied"
            );
            assert!(!ambiguous(path), "{path}");
        }
    }

    #[test]
    fn prefixes_keep_their_dot_segments() {
        assert_eq!(canonical_prefix("/."), "/.");
        assert_eq!(canonical_prefix("/my files//%61"), "/my%20files/a");
        assert_eq!(pattern_for("/%61/*.php", false), "/a/*.php");
        assert_eq!(pattern_for("/a%2Fb/%2a/*", true), "/a/b/%2A/*");
    }

    #[test]
    fn prefixes_are_whole_segments() {
        for (prefix, path, expected) in [
            ("/old", "/old", true),
            ("/old", "/old/", true),
            ("/old", "/old/a", true),
            ("/old", "/old;v=1/a", true),
            ("/old", "/oldfoo", false),
            ("/old", "/old.html", false),
            ("/old", "/old%2Fa", false),
            ("/old", "/ol", false),
            ("/old/", "/old/", true),
            ("/old/", "/old/a", true),
            ("/old/", "/old", false),
            ("/", "/", true),
            ("/", "/a", true),
            ("/", "*", false),
            ("", "/a", true),
            ("", "*", true),
        ] {
            assert_eq!(is_within(path, prefix), expected, "{prefix} {path}");
        }
    }

    #[test]
    fn stripped_prefixes() {
        for (prefix, path, expected) in [
            ("/api", "/api/a", Some("/a")),
            ("/api", "/api", Some("/")),
            ("/api", "/api/", Some("/")),
            ("/api", "/apis", None),
            ("/api", "/API/a", None),
            ("/api/v1", "/api/v1/a/b", Some("/a/b")),
            ("/api/v1", "//api//v1/a", Some("/a")),
            ("/api", "/api;x=/1/a", Some("/1/a")),
            // As written, except for the dots and the slashes at the start.
            ("/api", "/%61pi/%61//b%2fc", Some("/%61//b%2fc")),
            ("/api", "/api///evil.test", Some("/evil.test")),
            ("/api", "/api/\\evil.test", Some("/evil.test")),
            ("/api", "/./api/%61", Some("/a")),
            ("/api", "/api/a/../%62", Some("/b")),
            ("/api", "/api/../a", None),
            ("", "/a", Some("/a")),
        ] {
            let stripped = strip_prefix(path, prefix, Case::Sensitive);
            assert_eq!(stripped.as_deref(), expected, "{prefix} {path}");
        }
        assert_eq!(
            strip_prefix("/CAF%C3%89/A", "/caf%C3%A9", Case::Ignored).as_deref(),
            Some("/A")
        );
    }

    #[test]
    fn case_is_ignored_in_every_alphabet() {
        for (path, expected) in [
            ("/admin", "/admin"),
            ("/ADMIN/X", "/admin/x"),
            ("/CAF%C3%89%2FA", "/caf%C3%A9%2Fa"),
            ("/%CE%A3", "/%CF%83"),
            // The Kelvin sign.
            ("/%E2%84%AAey", "/key"),
            // Not UTF-8.
            ("/%C3/%FFA", "/%C3/%FFa"),
        ] {
            assert_eq!(Case::Ignored.apply(path), expected, "{path}");
            assert_eq!(Case::Sensitive.apply(path), path);
        }
        assert!(matches!(Case::Ignored.apply("/a/b"), Cow::Borrowed(_)));
    }

    #[test]
    fn parent_segments() {
        for path in ["/..", "/a/../b", "/a/%2e./b", "/a%2F..%2fb", "/a\\..\\b"] {
            assert!(has_parent_segment(path), "{path}");
            assert!(ambiguous(path), "{path}");
        }
        for path in ["/", "/a..b", "/...", "/a/./b", "/%252e%252e/"] {
            assert!(!has_parent_segment(path), "{path}");
            assert!(!ambiguous(path), "{path}");
        }
        assert!(!has_parent_segment("/a%2Fb"));
        assert!(ambiguous("/a%2Fb"));
    }
}
