//! Messages for TOML that does not parse or does not match the schema: the
//! place, the key and the reason, never the text of the file.
//!
//! These messages reach logs and answers of the admin API, and the line they
//! would quote can hold a token or a password.

use std::ops::Range;

use toml_edit::{Document, DocumentMut, Item, Key, TableLike, Value};

use crate::config::Config;

/// Lines looked at for the key of an error, so that a hostile document
/// cannot make its error message expensive.
const MAX_KEY_CANDIDATES: usize = 50;

/// Valid keys an error about an unknown one lists; of more, only the
/// closest is named.
const MAX_LISTED_KEYS: usize = 6;

/// Describes the error `message` at `span` of the TOML document `text`:
///
/// ```text
/// TOML parse error at line 3, column 9
/// admin.token: the reason
/// ```
///
/// The dashboard reads this format, see `explain` in `ui/src/lib/api.ts`.
#[must_use]
pub fn describe(text: &str, span: Option<Range<usize>>, message: &str) -> String {
    let mut message = without_values(message);
    let Some(span) = span else {
        return format!("TOML parse error: {message}");
    };
    let before = text.get(..span.start).unwrap_or(text);
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line = before.matches('\n').count() + 1;
    let column = before[line_start..].chars().count() + 1;
    let key = match Document::parse(text) {
        Ok(document) => {
            let mut path: Vec<&str> = Vec::new();
            find_in_table(document.as_table(), span.start, &mut path).then(|| path.join("."))
        }
        Err(_) => key_of(text, line_start),
    };
    // A key on a line of its own, not one of a header or an inline table.
    if before[line_start..].trim().is_empty()
        && let Some(path) = &key
        && let Some((unknown, _)) = unknown_key(&message)
        && path != unknown
        && is_top_level(unknown)
    {
        message = format!(
            "`{unknown}` is a top-level key of the main file: it must go before the first table"
        );
    }
    let key = match key {
        Some(key) => format!("{key}: "),
        None => String::new(),
    };
    format!("TOML parse error at line {line}, column {column}\n{key}{message}")
}

/// Whether the byte at `offset` belongs to an entry of `table`. Its keys are
/// added to `path`.
fn find_in_table<'d>(table: &'d dyn TableLike, offset: usize, path: &mut Vec<&'d str>) -> bool {
    let holds = |span: Option<Range<usize>>| span.is_some_and(|span| span.contains(&offset));
    for (key, item) in table.iter() {
        path.push(key);
        let is_inside = match item {
            Item::ArrayOfTables(tables) => tables
                .iter()
                .any(|table| find_in_table(table, offset, path)),
            Item::Value(Value::Array(array)) => array
                .iter()
                .filter_map(Value::as_inline_table)
                .any(|table| find_in_table(table, offset, path)),
            _ => item
                .as_table_like()
                .is_some_and(|table| find_in_table(table, offset, path)),
        };
        if is_inside || holds(item.span()) || holds(table.key(key).and_then(Key::span)) {
            return true;
        }
        path.pop();
    }
    false
}

/// For text that is not TOML: the key whose value holds the line that starts at `line_start`, `None`
/// for a table header or when no key can be told from the text around it.
fn key_of(text: &str, line_start: usize) -> Option<String> {
    let end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |length| line_start + length);
    let mut start = end;
    let mut candidates = 0;
    for line in text[..end].rsplit('\n') {
        start -= line.len();
        if line.trim_start().starts_with('[') && start == line_start {
            return None;
        }
        if let Some((key, _)) = line.split_once('=')
            && Key::parse(key).is_ok()
        {
            // Only where a statement can start: inside a multi-line string
            // the text before an equals sign is part of the value.
            if text[..start].parse::<DocumentMut>().is_ok() {
                return Some(key.trim().to_owned());
            }
            candidates += 1;
            if candidates == MAX_KEY_CANDIDATES {
                return None;
            }
        }
        // The newline before this line.
        start = start.saturating_sub(1);
    }
    None
}

/// The key an `unknown field` error is about, and the text after it.
fn unknown_key(message: &str) -> Option<(&str, &str)> {
    message.strip_prefix("unknown field `")?.split_once('`')
}

/// Whether the main file may have `key` outside every table.
fn is_top_level(key: &str) -> bool {
    Config::json_schema()
        .get("properties")
        .is_some_and(|properties| properties.get(key).is_some())
}

/// An `unknown field` error with the closest valid key instead of all of
/// them, when they are many. `None` for any other message.
fn with_closest_key(message: &str) -> Option<String> {
    let (unknown, rest) = unknown_key(message)?;
    let (_, list) = rest.split_once("expected one of `")?;
    let (list, end) = list.rsplit_once('`')?;
    let valid: Vec<&str> = list.split("`, `").collect();
    if valid.len() <= MAX_LISTED_KEYS {
        return None;
    }
    let closest = valid
        .into_iter()
        .map(|key| (distance(unknown, key), key))
        .min()
        .filter(|(distance, _)| *distance <= (unknown.chars().count() / 3).max(1));
    let hint = match closest {
        Some((_, key)) => format!("did you mean `{key}`?"),
        None => String::from("`rxh schema` prints the valid keys"),
    };
    Some(format!("unknown field `{unknown}`, {hint}{end}"))
}

/// Characters to insert, delete or replace to turn `from` into `to`.
fn distance(from: &str, to: &str) -> usize {
    let mut row: Vec<usize> = (0..=to.chars().count()).collect();
    for (i, a) in from.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, b) in to.chars().enumerate() {
            let replaced = diagonal + usize::from(a != b);
            diagonal = row[j + 1];
            row[j + 1] = replaced.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[to.chars().count()]
}

/// `message` of a deserializer without the value it complains about:
/// `invalid type: string "hunter2", expected u32` loses `"hunter2"`. An
/// error about an unknown key names the closest valid one, not every one.
#[must_use]
pub fn without_values(message: &str) -> String {
    if let Some(message) = with_closest_key(message) {
        return message;
    }
    let start = ["invalid type: ", "invalid value: "]
        .iter()
        .filter_map(|prefix| Some(message.find(prefix)? + prefix.len()))
        .min();
    // The last one: the value can have the same words in it.
    let end = message.rfind(", expected ");
    match (start, end) {
        (Some(start), Some(end)) if start <= end => {
            let kind = message[start..end].split(['"', '`']).next();
            format!(
                "{}{}{}",
                &message[..start],
                kind.unwrap_or_default().trim_end(),
                &message[end..]
            )
        }
        _ => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cret";

    fn error_of(text: &str) -> String {
        let error = Config::parse(text).expect_err(text).to_string();
        assert!(!error.contains(SECRET), "{error}");
        error
    }

    #[test]
    fn errors_tell_line_column_and_key_but_not_the_value() {
        for (text, place, reason) in [
            // Syntax.
            (
                "[admin]\ntoken = \"s3cret\n",
                "line 2, column 16\ntoken: ",
                "invalid basic string",
            ),
            (
                "[admin]\ntoken = \"s3cret\", x = 1\n",
                "line 2, column 17\ntoken: ",
                "unexpected key or value",
            ),
            // Schema.
            (
                "[admin]\nlisten = \"127.0.0.1:1\"\ntoken = [\"s3cret\"]\n",
                "line 3, column 9\nadmin.token: ",
                "invalid type: sequence, expected a string",
            ),
            (
                "[[server]]\nbasic_auth = \"s3cret, expected x\"\n",
                "line 2, column 14\nserver.basic_auth: ",
                "invalid type: string, expected struct BasicAuth",
            ),
            (
                "upstream.api = { secret = \"s3cret\", polcy = 1 }\n",
                "line 1, column 37\nupstream.api.polcy: ",
                "unknown field `polcy`",
            ),
            // The key is on a line above.
            (
                "[upstream.api]\nbackends = [\n  \"s3cret:1\",\n  5,\n]\n",
                "line ",
                "\nupstream.api.backends: ",
            ),
            // Not a key: a line of the value.
            (
                "[admin]\ntoken = \"\"\"\ns3cret=x\n\"\"\"\npolcy = 1\n",
                "line 5, column 1\nadmin.polcy: ",
                "unknown field `polcy`",
            ),
            (
                "[upstream.api]\nbackends = [\n  \"s3cret:1\"\n  \"b:2\",\n]\n",
                "line 4, column 3\nbackends: ",
                "",
            ),
            (
                "[admin]\ntoken = \"\"\"\ns3cret=x\n",
                "\ntoken: ",
                "invalid multi-line basic string",
            ),
        ] {
            let error = error_of(text);
            assert!(error.contains(place), "{text}: {error}");
            assert!(error.contains(reason), "{text}: {error}");
            assert_eq!(error.lines().count(), 2, "{error}");
        }
    }

    #[test]
    fn a_missing_key_names_its_table() {
        let error = error_of("[[server]]\nserve = \"s3cret\"\n");
        assert!(
            error.contains("line 1, column 1\nserver: missing field"),
            "{error}"
        );
    }

    #[test]
    fn numbers_are_values_too() {
        assert_eq!(
            without_values("invalid type: integer `12345678`, expected a string"),
            "invalid type: integer, expected a string"
        );
        assert_eq!(
            without_values("missing field `listen`"),
            "missing field `listen`"
        );
    }

    #[test]
    fn an_unknown_key_gets_the_closest_one_not_all() {
        for (text, reason) in [
            (
                "[[server]]\nforwrd = \"s3cret\"\n",
                "server.forwrd: unknown field `forwrd`, did you mean `forward`?",
            ),
            (
                "grace-period = \"s3cret\"\n",
                "grace-period: unknown field `grace-period`, did you mean `grace_period`?",
            ),
            (
                "[[server]]\nzzzzzzzz = \"s3cret\"\n",
                "server.zzzzzzzz: unknown field `zzzzzzzz`, `rxh schema` prints the valid keys",
            ),
        ] {
            let error = error_of(text);
            assert_eq!(error.lines().nth(1), Some(reason), "{text}");
        }
        // JSON errors go on after the list.
        assert_eq!(
            without_values(
                "unknown field `lisen`, expected one of `a`, `b`, `c`, `d`, `e`, `f`, `listen` \
                 at line 1 column 9"
            ),
            "unknown field `lisen`, did you mean `listen`? at line 1 column 9"
        );
        // A short list says more than one key.
        let short = "unknown field `x`, expected one of `cert`, `key`, `ca`";
        assert_eq!(without_values(short), short);
    }

    #[test]
    fn a_top_level_key_after_a_table_is_told_where_it_goes() {
        let wanted = |path: &str, key: &str| {
            format!(
                "{path}: `{key}` is a top-level key of the main file: it must go before the \
                 first table"
            )
        };
        for (text, path, key) in [
            (
                "[admin]\ntoken = \"s3cret\"\ngrace_period = \"5s\"\n",
                "admin.grace_period",
                "grace_period",
            ),
            (
                "[[server]]\nlisten = \":1\"\n  include = [\"s3cret\"]\n",
                "server.include",
                "include",
            ),
            ("[log]\nadmin.token = \"s3cret\"\n", "log.admin", "admin"),
        ] {
            let error = error_of(text);
            assert_eq!(error.lines().nth(1), Some(wanted(path, key).as_str()));
        }
        // A header is not moved by moving a line.
        let error = error_of("[admin]\n[admin.watch]\n");
        assert!(!error.contains("top-level"), "{error}");
    }
}
