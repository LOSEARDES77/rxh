//! Text with request placeholders, used by `rewrite`, `redirect` and header
//! rules.

use std::net::IpAddr;
use std::str::FromStr;

use http::{HeaderMap, Uri};
use regex::Captures;

use crate::matcher;

/// A string such as `https://{host}{uri}` whose placeholders are replaced
/// with parts of a request:
///
/// - `{host}`: host of the request, without the port.
/// - `{path}`: path of the URI.
/// - `{query}`: query string without `?`, empty when there is none.
/// - `{uri}`: path, plus `?query` when there is one.
///
/// Templates built with [`Template::for_route`] also take `{re.1}` and
/// `{re.NAME}`: what a group of the regular expression in `path` matched,
/// empty when it did not.
///
/// Templates built with [`Template::for_response`] also take parts of an
/// upstream response:
///
/// - `{status}`: status code of the response.
/// - `{header.NAME}`: first value of the response header `NAME`, empty when
///   it is missing or not text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    parts: Vec<Part>,
}

/// What browsers take for a slash at the start of a location.
const SLASHES: [char; 2] = ['/', '\\'];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Text(String),
    Host,
    Path,
    Query,
    Uri,
    Status,
    Header(String),
    /// Number or name of a group.
    Capture(String),
}

/// What a template is for, which decides the placeholders it may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Request,
    Route,
    Response,
}

impl FromStr for Template {
    type Err = String;

    /// Fails on unknown placeholders, on a `{` that is never closed and on
    /// control characters.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text, Scope::Request)
    }
}

impl Template {
    /// Parses a template that may also use `{status}` and `{header.NAME}`.
    /// Fails like [`Template::from_str`], and on invalid header names.
    pub fn for_response(text: &str) -> Result<Self, String> {
        Self::parse(text, Scope::Response)
    }

    /// Parses a template that may also use `{re.1}` and `{re.NAME}`. Fails
    /// like [`Template::from_str`].
    pub fn for_route(text: &str) -> Result<Self, String> {
        Self::parse(text, Scope::Route)
    }

    fn parse(text: &str, scope: Scope) -> Result<Self, String> {
        if text.is_empty() || text.contains(|c: char| c.is_control() || c == ' ') {
            return Err(format!(
                "{text:?} must not be empty nor contain spaces or control characters"
            ));
        }
        let mut parts = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                return Err(format!("unclosed placeholder in {text:?}"));
            };
            if start > 0 {
                parts.push(Part::Text(rest[..start].to_owned()));
            }
            parts.push(match &rest[start + 1..start + len] {
                "host" => Part::Host,
                "path" => Part::Path,
                "query" => Part::Query,
                "uri" => Part::Uri,
                "status" if scope == Scope::Response => Part::Status,
                other if scope == Scope::Route && other.starts_with("re.") => {
                    Part::Capture(other["re.".len()..].to_owned())
                }
                other => match other.strip_prefix("header.") {
                    Some(name) if scope == Scope::Response => {
                        if http::HeaderName::from_bytes(name.as_bytes()).is_err() {
                            return Err(format!("invalid header name {name:?} in {text:?}"));
                        }
                        Part::Header(name.to_owned())
                    }
                    _ => {
                        return Err(format!(
                            "unknown placeholder {{{other}}} in {text:?}, expected {{host}}, \
                             {{path}}, {{query}} or {{uri}}"
                        ));
                    }
                },
            });
            rest = &rest[start + len + 1..];
        }
        if !rest.is_empty() {
            parts.push(Part::Text(rest.to_owned()));
        }
        Ok(Self { parts })
    }

    /// Returns true if the text depends on the path or the query of the
    /// request, which the client chooses.
    #[must_use]
    pub fn uses_target(&self) -> bool {
        self.parts.iter().any(|part| {
            matches!(
                part,
                Part::Path | Part::Query | Part::Uri | Part::Capture(_)
            )
        })
    }

    /// The groups named by `{re.1}` and `{re.NAME}`.
    pub fn captures(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter_map(|part| match part {
            Part::Capture(group) => Some(group.as_str()),
            _ => None,
        })
    }

    /// Fills the placeholders from a request to `host` (with or without
    /// port) for `uri`. Response placeholders and groups are left empty.
    #[must_use]
    pub fn render(&self, host: &str, uri: &Uri) -> String {
        self.render_captured(host, uri, None)
    }

    /// Same as [`Template::render`], with the groups of `captures`.
    #[must_use]
    pub fn render_captured(
        &self,
        host: &str,
        uri: &Uri,
        captures: Option<&Captures<'_>>,
    ) -> String {
        self.fill(host, uri, captures, None).0
    }

    /// Same as [`Template::render_captured`], or
    /// [`Template::render_response`] with the status and headers of a
    /// `response`, for a `Location` header.
    ///
    /// Browsers follow a location that starts with two slashes, or
    /// backslashes, to the host after them. Only the text of the template
    /// or an upstream header can name a host that way: slashes that come
    /// together because of the request become one.
    #[must_use]
    pub fn render_location(
        &self,
        host: &str,
        uri: &Uri,
        captures: Option<&Captures<'_>>,
        response: Option<(u16, &HeaderMap)>,
    ) -> String {
        let (text, names_host) = self.fill(host, uri, captures, response);
        let rest = text.trim_start_matches(SLASHES);
        if names_host || (text.len() - rest.len() < 2 && !text.starts_with('\\')) {
            return text;
        }
        format!("/{rest}")
    }

    /// Same as [`Template::render`], with `{status}` and `{header.NAME}`
    /// taken from the upstream response.
    #[must_use]
    pub fn render_response(
        &self,
        host: &str,
        uri: &Uri,
        status: u16,
        headers: &HeaderMap,
    ) -> String {
        self.fill(host, uri, None, Some((status, headers))).0
    }

    /// The text, and whether it starts with two slashes that come from the
    /// template itself or from an upstream header.
    fn fill(
        &self,
        host: &str,
        uri: &Uri,
        captures: Option<&Captures<'_>>,
        response: Option<(u16, &HeaderMap)>,
    ) -> (String, bool) {
        let mut text = String::new();
        let mut names_host = false;
        for part in &self.parts {
            let first = text.is_empty();
            match part {
                Part::Text(literal) => text.push_str(literal),
                Part::Host => text.push_str(matcher::strip_port(host)),
                Part::Path => text.push_str(uri.path()),
                Part::Query => text.push_str(uri.query().unwrap_or_default()),
                Part::Uri => text.push_str(
                    uri.path_and_query()
                        .map_or(uri.path(), |path_and_query| path_and_query.as_str()),
                ),
                Part::Status => {
                    if let Some((status, _)) = response {
                        text.push_str(&status.to_string());
                    }
                }
                Part::Header(name) => {
                    let value = response
                        .and_then(|(_, headers)| headers.get(name))
                        .and_then(|value| value.to_str().ok());
                    text.push_str(value.unwrap_or_default());
                }
                Part::Capture(group) => {
                    let group = captures.and_then(|captures| match group.parse() {
                        Ok(index) => captures.get(index),
                        Err(_) => captures.name(group),
                    });
                    text.push_str(group.map_or("", |group| group.as_str()));
                }
            }
            if first && matches!(part, Part::Text(_) | Part::Header(_)) {
                names_host = text.len() - text.trim_start_matches(SLASHES).len() >= 2;
            }
        }
        (text, names_host)
    }
}

/// Value of a header rule, such as `{client_ip}`, whose placeholders are
/// replaced with parts of a request: `{client_ip}`, `{remote_ip}`, `{host}`,
/// `{path}`, `{uri}`, `{query}`, `{scheme}` and `{request_id}`, the fields of
/// [`HeaderValues`].
///
/// Only a name between braces is a placeholder, so JSON values are plain
/// text. `{{name}}` stands for the text `{name}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderTemplate {
    parts: Vec<HeaderPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HeaderPart {
    Text(String),
    ClientIp,
    RemoteIp,
    Host,
    Path,
    Uri,
    Query,
    Scheme,
    RequestId,
}

/// Parts of a request a [`HeaderTemplate`] is filled with.
#[derive(Debug, Clone)]
pub struct HeaderValues {
    /// The client, found through `trusted_proxies`.
    pub client_ip: IpAddr,
    /// The directly connected peer.
    pub remote_ip: IpAddr,
    /// Host of the request, with or without port.
    pub host: String,
    /// URI the client sent.
    pub uri: Uri,
    /// `http` or `https`.
    pub scheme: &'static str,
    /// The `request_id` of the access log.
    pub request_id: String,
}

/// The name in the `{name}` that `text` starts with.
fn placeholder_name(text: &str) -> Option<&str> {
    let (name, _) = text.strip_prefix('{')?.split_once('}')?;
    let is_name = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte));
    is_name.then_some(name)
}

impl FromStr for HeaderTemplate {
    type Err = String;

    /// Fails on unknown placeholders. The message does not show the rest of
    /// the text, which can hold a secret.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut rest = text;
        while let Some(start) = rest.find('{') {
            literal.push_str(&rest[..start]);
            rest = &rest[start..];
            let escaped =
                placeholder_name(&rest[1..]).filter(|name| rest[name.len() + 3..].starts_with('}'));
            if let Some(name) = escaped {
                literal.push_str(&rest[1..name.len() + 3]);
                rest = &rest[name.len() + 4..];
                continue;
            }
            let Some(name) = placeholder_name(rest) else {
                literal.push('{');
                rest = &rest[1..];
                continue;
            };
            let part = match name {
                "client_ip" => HeaderPart::ClientIp,
                "remote_ip" => HeaderPart::RemoteIp,
                "host" => HeaderPart::Host,
                "path" => HeaderPart::Path,
                "uri" => HeaderPart::Uri,
                "query" => HeaderPart::Query,
                "scheme" => HeaderPart::Scheme,
                "request_id" => HeaderPart::RequestId,
                _ => {
                    return Err(format!(
                        "unknown placeholder {{{name}}}, expected {{client_ip}}, {{remote_ip}}, \
                         {{host}}, {{path}}, {{uri}}, {{query}}, {{scheme}} or {{request_id}}; \
                         write {{{{{name}}}}} for the text {{{name}}}"
                    ));
                }
            };
            if !literal.is_empty() {
                parts.push(HeaderPart::Text(std::mem::take(&mut literal)));
            }
            parts.push(part);
            rest = &rest[name.len() + 2..];
        }
        literal.push_str(rest);
        if !literal.is_empty() {
            parts.push(HeaderPart::Text(literal));
        }
        Ok(Self { parts })
    }
}

impl HeaderTemplate {
    /// The text, if it has no placeholders.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [] => Some(""),
            [HeaderPart::Text(text)] => Some(text),
            _ => None,
        }
    }

    /// Fills the placeholders with `values`.
    #[must_use]
    pub fn render(&self, values: &HeaderValues) -> String {
        let uri = &values.uri;
        let mut text = String::new();
        for part in &self.parts {
            match part {
                HeaderPart::Text(literal) => text.push_str(literal),
                HeaderPart::ClientIp => {
                    text.push_str(&values.client_ip.to_canonical().to_string());
                }
                HeaderPart::RemoteIp => {
                    text.push_str(&values.remote_ip.to_canonical().to_string());
                }
                HeaderPart::Host => text.push_str(matcher::strip_port(&values.host)),
                HeaderPart::Path => text.push_str(uri.path()),
                HeaderPart::Uri => text.push_str(
                    uri.path_and_query()
                        .map_or(uri.path(), |path_and_query| path_and_query.as_str()),
                ),
                HeaderPart::Query => text.push_str(uri.query().unwrap_or_default()),
                HeaderPart::Scheme => text.push_str(values.scheme),
                HeaderPart::RequestId => text.push_str(&values.request_id),
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(template: &str, host: &str, uri: &str) -> String {
        let template: Template = template.parse().unwrap();
        template.render(host, &uri.parse().unwrap())
    }

    fn header(template: &str) -> String {
        let template: HeaderTemplate = template.parse().unwrap();
        template.render(&HeaderValues {
            client_ip: "::ffff:1.2.3.4".parse().unwrap(),
            remote_ip: "10.0.0.2".parse().unwrap(),
            host: "a.test:80".to_owned(),
            uri: "/x/y?q=1&r".parse().unwrap(),
            scheme: "https",
            request_id: "0123".to_owned(),
        })
    }

    #[test]
    fn header_values_are_filled_from_the_request() {
        assert_eq!(header("{client_ip}, {remote_ip}"), "1.2.3.4, 10.0.0.2");
        assert_eq!(
            header("{scheme}://{host}{uri} {path} {query} id={request_id}"),
            "https://a.test/x/y?q=1&r /x/y q=1&r id=0123"
        );
        assert_eq!(header("plain"), "plain");
        assert_eq!(header(""), "");
    }

    #[test]
    fn braces_without_a_name_are_text_in_header_values() {
        for text in [
            r#"{"group":"csp","endpoints":[{"url":"https://a.test/{x y}"}],"o":{"a":{}}}"#,
            "{}",
            "{ host }",
            "{host",
            "host}",
            "a{1}",
            "{é}",
        ] {
            let template: HeaderTemplate = text.parse().unwrap();
            assert_eq!(template.as_text(), Some(text));
        }
        assert_eq!(header("{{host}}"), "{host}");
        assert_eq!(header("a{{nope}}{host}{{path}}"), "a{nope}a.test{path}");
        assert_eq!(header("{{host}"), "{a.test");
        assert_eq!(header(r#"{"id":"{request_id}"}"#), r#"{"id":"0123"}"#);
    }

    #[test]
    fn unknown_placeholders_are_rejected_in_header_values() {
        for (text, name) in [
            ("s3cret {nope}", "{nope}"),
            ("{Host}", "{Host}"),
            ("{env.HOME}", "{env.HOME}"),
            ("{http.request.host}", "{http.request.host}"),
        ] {
            let err = text.parse::<HeaderTemplate>().unwrap_err();
            assert!(err.contains(&format!("placeholder {name},")), "{err}");
            assert!(!err.contains("s3cret"), "{err}");
        }
    }

    #[test]
    fn placeholders_are_filled_from_the_request() {
        assert_eq!(
            render("https://{host}:8443{uri}", "a.test:80", "/x/y?q=1&r"),
            "https://a.test:8443/x/y?q=1&r"
        );
        assert_eq!(render("{path}|{query}|{uri}", "a.test", "/x"), "/x||/x");
        assert_eq!(
            render("/v2{path}?{query}&z=1", "", "/x?q=1"),
            "/v2/x?q=1&z=1"
        );
        assert_eq!(render("/fixed", "a.test", "/x?q=1"), "/fixed");
        assert_eq!(render("{host}", "[::1]:80", "/"), "[::1]");
    }

    #[test]
    fn response_placeholders_are_filled_from_the_response() {
        let template = Template::for_response("/{status}.html|{header.X-File}|{path}").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-file", "/a.txt".parse().unwrap());
        let uri: Uri = "/x".parse().unwrap();
        assert_eq!(
            template.render_response("a.test", &uri, 503, &headers),
            "/503.html|/a.txt|/x"
        );
        assert_eq!(
            template.render_response("a.test", &uri, 404, &HeaderMap::new()),
            "/404.html||/x"
        );
    }

    #[test]
    fn response_placeholders_are_rejected_outside_response_templates() {
        for text in ["/{status}", "/{header.x-file}"] {
            assert!(text.parse::<Template>().is_err(), "{text:?}");
        }
        for text in ["/{header.}", "/{header.bad name}", "/{nope}"] {
            assert!(Template::for_response(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn groups_of_a_regular_expression_fill_a_template() {
        let template = Template::for_route("/{re.name}/{re.1}{re.9}{re.none}").unwrap();
        let groups: Vec<&str> = template.captures().collect();
        assert_eq!(groups, ["name", "1", "9", "none"]);
        let regexp = regex::Regex::new("^/(.)(?P<name>.*)$").unwrap();
        let (uri, captures) = (Uri::from_static("/x"), regexp.captures("/abc"));
        assert_eq!(
            template.render_captured("a.test", &uri, captures.as_ref()),
            "/bc/a"
        );
        assert_eq!(template.render("a.test", &uri), "//");
        // The client chose the second slash.
        assert_eq!(
            Template::for_route("/{re.1}").unwrap().render_location(
                "a.test",
                &uri,
                regexp.captures("//evil.test").as_ref(),
                None
            ),
            "/"
        );
        for parsed in ["/{re.1}".parse(), Template::for_response("/{re.1}")] {
            assert!(parsed.unwrap_err().contains("{re.1}"));
        }
    }

    #[test]
    fn invalid_templates_are_rejected() {
        for text in ["", "/a b", "/a\r\nx: y", "/{nope}", "/{path", "/{}"] {
            assert!(text.parse::<Template>().is_err(), "{text:?}");
        }
    }

    #[test]
    fn a_location_names_a_host_only_on_purpose() {
        let mut headers = HeaderMap::new();
        headers.insert("x-to", "//cdn.test/a".parse().unwrap());
        for (template, uri, expected) in [
            ("{path}", "//evil.test", "/evil.test"),
            ("{path}", "/\\evil.test", "/evil.test"),
            ("{uri}", "/\\/evil.test?q", "/evil.test?q"),
            // Slashes that only come together with the text around them.
            ("/{path}", "/evil.test", "/evil.test"),
            ("/{query}", "/x?/evil.test", "/evil.test"),
            ("{path}/index", "/", "/index"),
            ("{header.x-none}{path}", "//evil.test", "/evil.test"),
            // Written in the template or sent by the backend.
            ("//cdn.test{path}", "/a", "//cdn.test/a"),
            ("{header.x-to}", "/", "//cdn.test/a"),
            ("https://{host}{uri}", "//a", "https://b.test//a"),
            // Nothing to change.
            ("{path}", "/a//b", "/a//b"),
            ("{path}", "/%2fevil.test/%5C", "/%2fevil.test/%5C"),
            ("a{path}", "/b", "a/b"),
        ] {
            let parsed = Template::for_response(template).unwrap();
            let location = parsed.render_location(
                "b.test",
                &uri.parse().unwrap(),
                None,
                Some((200, &headers)),
            );
            assert_eq!(location, expected, "{template} {uri}");
        }
    }
}
