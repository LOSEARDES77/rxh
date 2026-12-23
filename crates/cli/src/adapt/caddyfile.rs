//! Caddyfile to RXH: global options, site addresses, `reverse_proxy`,
//! `file_server`, `redir`, `handle`, `handle_path`, `route`, `root`,
//! `encode`, `header`, `basic_auth`, `forward_auth`, refused requests
//! (`respond 403`), `tls`, `bind` and named matchers.
//!
//! Caddy runs a request through a chain of handlers; rxh picks one route.
//! [`Adapter::chain`] walks the chain and makes one route for each way
//! through it, so that a route has every guard Caddy runs before it.

use std::collections::HashMap;
use std::net::IpAddr;
use std::rc::Rc;

use rxh_core::matcher::PathPattern;
use rxh_core::template::HeaderTemplate;
use toml_edit::{Array, InlineTable, Item, Table, Value};

use crate::adapt::directive::{self, Directive, Syntax};
use crate::adapt::guard::{self, Meet};
use crate::adapt::output::{self, Headers, Output, Server};

/// Load balancing policies with the same name in Caddy and RXH.
const POLICIES: [&str; 12] = [
    "random",
    "random_choose",
    "first",
    "round_robin",
    "weighted_round_robin",
    "least_conn",
    "ip_hash",
    "client_ip_hash",
    "uri_hash",
    "query",
    "header",
    "cookie",
];

/// Caddy's `private_ranges` shorthand for `remote_ip` and `client_ip`.
const PRIVATE_RANGES: [&str; 7] = [
    "192.168.0.0/16",
    "172.16.0.0/12",
    "10.0.0.0/8",
    "127.0.0.1/8",
    "fd00::/8",
    "::1/128",
    "fc00::/7",
];

/// The directives converted here, in the order Caddy runs them.
const ORDER: [&str; 16] = [
    "root",
    "header",
    "redir",
    "basic_auth",
    "forward_auth",
    "request_header",
    "encode",
    "handle",
    "route",
    "abort",
    "error",
    "respond",
    "metrics",
    "reverse_proxy",
    "php_fastcgi",
    "file_server",
];

/// Directives that are left out and restrict no access. Any other unknown
/// one (a plugin) may do so.
const HARMLESS: [&str; 19] = [
    "tracing",
    "map",
    "vars",
    "fs",
    "log_append",
    "skip_log",
    "log_skip",
    "log_name",
    "copy_response_headers",
    "request_body",
    "method",
    "rewrite",
    "uri",
    "try_files",
    "push",
    "intercept",
    "templates",
    "handle_errors",
    "acme_server",
];

/// Steps walked at most for a site: nested `route` blocks multiply them.
const MAX_WORK: usize = 2000;

/// Adds the sites of a Caddyfile to `out`.
pub(crate) fn convert(text: &str, out: &mut Output) -> Result<(), String> {
    let mut directives: Vec<Directive> = directive::parse(text, Syntax::Caddyfile)?;
    env_placeholders(&mut directives, out);
    let mut adapter = Adapter {
        out,
        http_port: 80,
        https_port: 443,
        auto_https: AutoHttps::On,
        has_trusted_proxies: false,
        default_bind: Vec::new(),
        snippets: HashMap::new(),
        work: 0,
        is_too_complex: false,
        address_matchers: Vec::new(),
    };
    for snippet in directives.iter().filter(|d| d.name.starts_with('(')) {
        let protects: bool = snippet
            .children()
            .iter()
            .any(|child| adapter.protects(child));
        let name: &str = snippet.name.trim_matches(['(', ')']);
        adapter.snippets.insert(name.to_owned(), protects);
    }
    if directives
        .first()
        .is_some_and(|first| first.name.is_empty())
    {
        let global: Directive = directives.remove(0);
        adapter.global(global.children());
    }

    // A file with one site may leave out the braces around it.
    if directives
        .first()
        .is_some_and(|first| first.block.is_none())
    {
        let mut directives = directives.into_iter();
        let addresses: Directive = directives.next().expect("checked above");
        let body: Vec<Directive> = directives.collect();
        adapter.site(&addresses, &body);
        return adapter.result();
    }
    for site in &directives {
        match &site.block {
            _ if site.name.starts_with(['(', '&']) => {
                adapter
                    .out
                    .warn(site.line, format!("snippet {} (inline it)", site.name));
            }
            Some(body) => adapter.site(site, body),
            None => adapter
                .out
                .warn(site.line, format!("{} outside of a site block", site.name)),
        }
    }
    adapter.result()
}

/// Replaces `{$NAME}` and `{$NAME:default}` with RXH's `{env.NAME}`.
fn env_placeholders(directives: &mut [Directive], out: &mut Output) {
    for directive in directives {
        for word in std::iter::once(&mut directive.name).chain(directive.args.iter_mut()) {
            let mut result = String::new();
            let mut rest: &str = word;
            while let Some(start) = rest.find("{$") {
                let Some(length) = rest[start..].find('}') else {
                    break;
                };
                let inner: &str = &rest[start + 2..start + length];
                let name: &str = match inner.split_once(':') {
                    Some((name, _)) => {
                        out.warn(directive.line, format!("default value of {{${inner}}}"));
                        name
                    }
                    None => inner,
                };
                result.push_str(&rest[..start]);
                result.push_str(&format!("{{env.{name}}}"));
                rest = &rest[start + length + 1..];
            }
            result.push_str(rest);
            *word = result;
        }
        if let Some(block) = &mut directive.block {
            env_placeholders(block, out);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum AutoHttps {
    On,
    Off,
    DisableRedirects,
}

struct Adapter<'a> {
    out: &'a mut Output,
    http_port: u16,
    https_port: u16,
    auto_https: AutoHttps,
    /// `client_ip` is not the peer.
    has_trusted_proxies: bool,
    default_bind: Vec<String>,
    /// Whether each snippet restricts access.
    snippets: HashMap<String, bool>,
    /// Steps walked so far for a site, see [`MAX_WORK`].
    work: usize,
    is_too_complex: bool,
    /// Named matchers rxh does not have that look at the client address.
    address_matchers: Vec<String>,
}

/// A matcher: the requests of `table`, but not those from `allow`.
#[derive(Clone, Default)]
struct Matcher {
    table: Table,
    allow: Option<Array>,
}

impl Matcher {
    /// The matcher for request paths that still have `prefix`, which an
    /// enclosing `handle_path` removes.
    fn within(&self, prefix: &Option<String>) -> Table {
        let mut table: Table = self.table.clone();
        if let (Some(prefix), Some(paths)) = (prefix, self.table.get("path")) {
            let paths: Array = guard::texts(paths)
                .iter()
                .map(|path| match path.strip_prefix('/') {
                    Some(rest) => format!("{prefix}/{rest}"),
                    None => path.clone(),
                })
                .collect();
            table.insert("path", toml_edit::value(paths));
        }
        table
    }
}

/// Named matchers; `None` for those using an unsupported matcher.
type Named = HashMap<String, Option<Matcher>>;

/// A directive to run, with the matcher and the arguments after it.
#[derive(Clone)]
struct Step<'d> {
    directive: &'d Directive,
    /// `None` for a matcher rxh does not have.
    matcher: Option<Matcher>,
    args: &'d [String],
    /// Matchers of the block it is in.
    named: Rc<Named>,
}

/// A rule for the requests of `matcher` in the routes after it.
#[derive(Clone)]
struct Guard {
    matcher: Table,
    /// The route key it sets.
    key: &'static str,
    value: Value,
}

struct Route {
    table: Table,
    /// Line of the `handle` block that does not answer these requests.
    dead_end: Option<usize>,
}

impl Route {
    fn denied(matcher: &Table) -> Self {
        let mut table: Table = matcher.clone();
        guard::deny(&mut table);
        Self {
            table,
            dead_end: None,
        }
    }
}

/// A `try_files`, which rewrites the path of the requests of `matcher`.
#[derive(Clone)]
struct TryFiles {
    files: Vec<String>,
    /// As text, to tell whether a route gets all of those requests.
    matcher: String,
    line: usize,
}

/// Settings a block passes down to the blocks inside it.
#[derive(Clone, Default)]
struct Context {
    /// Matchers of the enclosing `handle` blocks.
    matcher: Table,
    /// Prefix removed by the enclosing `handle_path` blocks.
    strip: Option<String>,
    root: Option<String>,
    encode: Vec<String>,
    request: Headers,
    response: Headers,
    guards: Vec<Guard>,
    try_files: Option<TryFiles>,
    /// A directive left out changes the path later matchers see.
    is_rewritten: bool,
    /// Base of the names of the pools made for this site.
    pool_base: String,
}

/// A site address such as `example.com`, `http://:8080` or `localhost:3000`.
struct Address {
    listen: Vec<String>,
    host: Option<String>,
    tls: bool,
}

/// What kind of route a directive makes.
#[derive(Clone, Copy, PartialEq)]
enum Action {
    Forward,
    Serve,
    Redirect,
}

impl Adapter<'_> {
    fn result(&self) -> Result<(), String> {
        if self.is_too_complex {
            return Err(String::from(
                "too many nested route and handle blocks to convert",
            ));
        }
        Ok(())
    }

    fn global(&mut self, options: &[Directive]) {
        for option in options {
            let line: usize = option.line;
            match (option.name.as_str(), option.args.as_slice()) {
                ("email", [email]) => {
                    self.out.acme.insert("email", toml_edit::value(email));
                }
                ("acme_ca", [ca]) => {
                    self.out.acme.insert("ca", toml_edit::value(ca));
                }
                ("admin", [off]) if off == "off" => {
                    self.out.admin.insert("enabled", toml_edit::value(false));
                }
                ("admin", [address]) => {
                    if option.block.is_some() {
                        self.out.warn(line, "options of admin");
                    }
                    let listen: String = listen_address(address);
                    self.out.admin.insert("listen", toml_edit::value(listen));
                }
                ("http_port", [port]) => {
                    if let Some(port) = self.port(port, line) {
                        self.http_port = port;
                        self.out
                            .acme
                            .insert("http_port", toml_edit::value(i64::from(port)));
                    }
                }
                ("https_port", [port]) => {
                    if let Some(port) = self.port(port, line) {
                        self.https_port = port;
                    }
                }
                ("auto_https", [mode]) if mode == "off" => self.auto_https = AutoHttps::Off,
                ("auto_https", [mode]) if mode == "disable_redirects" => {
                    self.auto_https = AutoHttps::DisableRedirects;
                }
                ("grace_period", [duration]) => {
                    self.out
                        .top
                        .insert("grace_period", toml_edit::value(duration));
                }
                ("debug", []) => {}
                ("default_bind", addresses) => {
                    self.default_bind = self.bind(addresses, line).unwrap_or_default();
                }
                ("order", _) => {
                    // The routes are made for the standard order.
                    let _ = self.out.refuse(line, "global option order");
                }
                ("servers", _) => {
                    self.has_trusted_proxies |= option
                        .children()
                        .iter()
                        .any(|child| child.name == "trusted_proxies");
                    self.out.warn(line, "global option servers");
                }
                (name, _) => self.out.warn(line, format!("global option {name}")),
            }
        }
    }

    fn port(&mut self, text: &str, line: usize) -> Option<u16> {
        let port: Option<u16> = text.parse().ok();
        if port.is_none() {
            self.out.warn(line, format!("invalid port {text}"));
        }
        port
    }

    fn site(&mut self, head: &Directive, body: &[Directive]) {
        let words: Vec<&str> = std::iter::once(&head.name)
            .chain(&head.args)
            .flat_map(|word| word.split(','))
            .filter(|word| !word.is_empty())
            .collect();
        let mut bind: Vec<String> = self.default_bind.clone();
        for directive in body.iter().filter(|directive| directive.name == "bind") {
            match self.bind(&directive.args, directive.line) {
                Some(addresses) => bind = addresses,
                None => return,
            }
        }
        let addresses: Vec<Address> = words
            .iter()
            .filter_map(|word| self.address(word, &bind, head.line))
            .collect();

        let mut tls_files: Option<InlineTable> = None;
        let mut internal = false;
        let mut client_auth: Option<InlineTable> = None;
        let mut is_tls13 = false;
        let mut is_refused = false;
        for directive in body.iter().filter(|directive| directive.name == "tls") {
            for option in directive.children() {
                match (option.name.as_str(), option.args.as_slice()) {
                    ("client_auth", _) => match self.client_auth(option) {
                        Some(auth) => client_auth = Some(auth),
                        None => {
                            is_refused |= self
                                .out
                                .refuse(option.line, "client_auth cannot be converted");
                        }
                    },
                    ("protocols", [min, max @ ..]) => {
                        is_tls13 = min == "tls1.3";
                        if max.iter().any(|max| max != "tls1.3") {
                            self.out.warn(option.line, "highest version of protocols");
                        }
                    }
                    (name, _) => self.out.warn(option.line, format!("tls option {name}")),
                }
            }
            match directive.args.as_slice() {
                [] if directive.block.is_some() => {}
                [email] if email.contains('@') => {
                    if !self.out.acme.contains_key("email") {
                        self.out.acme.insert("email", toml_edit::value(email));
                    }
                }
                [internal_ca] if internal_ca == "internal" => internal = true,
                [cert, key] => {
                    let files: InlineTable = [("cert", cert), ("key", key)]
                        .into_iter()
                        .map(|(key, path)| (key, Value::from(path.as_str())))
                        .collect();
                    tls_files = Some(files);
                }
                _ => self.out.warn(directive.line, "tls arguments"),
            }
        }

        let context = Context {
            pool_base: addresses
                .iter()
                .find_map(|address| address.host.clone())
                .unwrap_or_else(|| String::from("proxy")),
            ..Context::default()
        };
        self.work = 0;
        let steps: Vec<Step> = self.steps(body, &Rc::default(), /* is_sorted= */ true);
        let (mut routes, _) = self.chain(&steps, &context);
        // Without a route after them, these requests get 404 anyway.
        while routes.last().is_some_and(|route| route.dead_end.is_some()) {
            routes.pop();
        }
        for line in routes.iter().filter_map(|route| route.dead_end) {
            self.out
                .warn(line, "requests this block does not answer: they get 403");
        }
        let mut routes: Vec<Table> = routes.into_iter().map(|route| route.table).collect();
        self.check_paths(&routes, head.line);
        for route in &mut routes {
            let paths = route.get("path").map(guard::texts).unwrap_or_default();
            if paths.concat().contains(char::is_alphabetic) {
                route.insert("ignore_case", toml_edit::value(true));
            }
        }
        if is_refused {
            return;
        }
        if routes.is_empty() {
            self.out.warn(
                head.line,
                format!("site {} has nothing rxh can serve", words.join(" ")),
            );
            return;
        }

        // One server per listen address and TLS setting, like Caddy's.
        let mut servers: Vec<(Vec<String>, bool, Vec<String>)> = Vec::new();
        for address in addresses {
            let mut tls: bool = address.tls;
            if tls && tls_files.is_none() && (internal || address.host.is_none()) {
                self.out.warn(
                    head.line,
                    format!(
                        "HTTPS with Caddy's internal CA on {}: served over plain HTTP",
                        address.listen.join(" ")
                    ),
                );
                tls = false;
            }
            if !tls
                && client_auth.is_some()
                && self
                    .out
                    .refuse(head.line, "client_auth on a site without HTTPS")
            {
                continue;
            }
            let hosts: Vec<String> = address.host.into_iter().collect();
            match servers
                .iter_mut()
                .find(|(listen, server_tls, _)| *listen == address.listen && *server_tls == tls)
            {
                Some((_, _, server_hosts)) => server_hosts.extend(hosts),
                None => servers.push((address.listen, tls, hosts)),
            }
        }
        for (listen, tls, hosts) in servers {
            let mut table = Table::new();
            table.insert("listen", output::one_or_many(&listen));
            if !hosts.is_empty() {
                table.insert("host", output::one_or_many(&hosts));
            }
            if tls {
                match &tls_files {
                    Some(files) => table.insert("tls", toml_edit::value(files.clone())),
                    None => table.insert("tls", toml_edit::value("auto")),
                };
                if self.auto_https == AutoHttps::DisableRedirects {
                    table.insert("https_redirect", toml_edit::value(false));
                }
                if let Some(auth) = &client_auth {
                    table.insert("client_auth", toml_edit::value(auth.clone()));
                }
                if is_tls13 {
                    let mut options = InlineTable::new();
                    options.insert("min_version", Value::from("1.3"));
                    table.insert("tls_options", toml_edit::value(options));
                }
            }
            self.out.servers.push(Server {
                table,
                routes: routes.clone(),
            });
        }
    }

    /// The addresses of a `bind`, `None` (with a warning) for one rxh cannot
    /// listen on: every address instead would be open to more clients.
    fn bind(&mut self, addresses: &[String], line: usize) -> Option<Vec<String>> {
        let mut bind: Vec<String> = Vec::new();
        for address in addresses {
            let ip: &str = match address.as_str() {
                "localhost" => "127.0.0.1",
                address => address.trim_start_matches('[').trim_end_matches(']'),
            };
            match ip.parse::<IpAddr>() {
                Ok(IpAddr::V4(ip)) => bind.push(ip.to_string()),
                Ok(IpAddr::V6(ip)) => bind.push(format!("[{ip}]")),
                Err(_) => {
                    if self.out.refuse(line, format!("bind {address}")) {
                        return None;
                    }
                }
            }
        }
        Some(bind)
    }

    /// The `client_auth` table of a `tls` block, `None` for a check rxh does
    /// not make.
    fn client_auth(&mut self, directive: &Directive) -> Option<InlineTable> {
        let mut mode: Option<&str> = None;
        let mut ca: Vec<String> = Vec::new();
        for option in directive.children() {
            match (option.name.as_str(), option.args.as_slice()) {
                ("mode", [name]) => mode = Some(name),
                ("trusted_ca_cert_file", [file]) => ca.push(file.clone()),
                ("trust_pool", [file, files @ ..]) if file == "file" => {
                    ca.extend_from_slice(files);
                    for child in option.children() {
                        if child.name != "pem_file" {
                            return None;
                        }
                        ca.extend_from_slice(&child.args);
                    }
                }
                _ => return None,
            }
        }
        let default: &str = if ca.is_empty() {
            "require"
        } else {
            "require_and_verify"
        };
        let mode: &str = mode.unwrap_or(default);
        let is_verified: bool = match mode {
            "request" | "require" => false,
            "verify_if_given" | "require_and_verify" if !ca.is_empty() => true,
            _ => return None,
        };
        let mut auth = InlineTable::new();
        auth.insert("mode", Value::from(mode));
        if is_verified {
            auth.insert("ca", Value::Array(output::strings(&ca)));
        }
        Some(auth)
    }

    /// `bind` replaces the address the host stands for, if not empty.
    /// `None` (with a warning) for a site address rxh cannot serve.
    fn address(&mut self, text: &str, bind: &[String], line: usize) -> Option<Address> {
        let (scheme, rest): (Option<&str>, &str) = match text.split_once("://") {
            Some((scheme, rest)) => (Some(scheme), rest),
            None => (None, text),
        };
        let authority: &str = match rest.split_once('/') {
            Some((authority, path)) => {
                let message = format!("path /{path} of site address {text} (whole site used)");
                if !["", "*"].contains(&path) && self.out.refuse(line, message) {
                    return None;
                }
                authority
            }
            None => rest,
        };
        let host_end: usize = authority.rfind(']').unwrap_or(0);
        let (host, port): (&str, Option<u16>) = match authority[host_end..].rfind(':') {
            Some(colon) => {
                let port: u16 = self.port(&authority[host_end + colon + 1..], line)?;
                (&authority[..host_end + colon], Some(port))
            }
            None => (authority, None),
        };
        let tls: bool = match scheme {
            Some("http") => false,
            Some("https") => true,
            Some(other) => {
                self.out
                    .warn(line, format!("scheme {other} of site address {text}"));
                return None;
            }
            None => {
                self.auto_https != AutoHttps::Off
                    && !host.is_empty()
                    && port != Some(self.http_port)
            }
        };
        let port: u16 = port.unwrap_or(if tls { self.https_port } else { self.http_port });
        let ip: &str = host.trim_start_matches('[').trim_end_matches(']');
        let (listen, host): (String, Option<String>) = if host.is_empty() {
            (format!("0.0.0.0:{port}"), None)
        } else if host == "localhost" {
            (format!("127.0.0.1:{port}"), None)
        } else if ip.parse::<IpAddr>().is_ok() {
            (format!("{host}:{port}"), None)
        } else {
            (format!("0.0.0.0:{port}"), Some(host.to_owned()))
        };
        let listen: Vec<String> = if bind.is_empty() {
            vec![listen]
        } else {
            bind.iter().map(|ip| format!("{ip}:{port}")).collect()
        };
        Some(Address { listen, host, tls })
    }

    /// The directives of a block with their matchers. Sorted as Caddy runs
    /// them, except in `route`, which keeps the order of the file.
    fn steps<'d>(
        &mut self,
        body: &'d [Directive],
        named: &Rc<Named>,
        is_sorted: bool,
    ) -> Vec<Step<'d>> {
        let mut named: Rc<Named> = Rc::clone(named);
        // Matchers apply to the whole block, whatever their place in it.
        for directive in body.iter().filter(|d| d.name.starts_with('@')) {
            let matcher: Option<Matcher> = self.define(directive);
            Rc::make_mut(&mut named).insert(directive.name.clone(), matcher);
        }
        let mut steps: Vec<Step> = Vec::new();
        for directive in body {
            if directive.name.starts_with('@')
                || ["tls", "log", "bind"].contains(&directive.name.as_str())
            {
                continue;
            }
            if directive.name == "php_fastcgi" {
                // Here because a `reverse_proxy` before it may answer it all.
                self.out.warn(directive.line, "directive php_fastcgi");
            }
            let (matcher, args) = self.matcher(directive, &named);
            steps.push(Step {
                directive,
                matcher,
                args,
                named: Rc::clone(&named),
            });
        }
        if is_sorted {
            // Insertion sort, as Go does for these sizes: `runs_before` is
            // no total order, so the algorithm shows in the result.
            for end in 1..steps.len() {
                for index in (1..=end).rev() {
                    if !runs_before(&steps[index], &steps[index - 1]) {
                        break;
                    }
                    steps.swap(index, index - 1);
                }
            }
        }
        steps
    }

    /// The routes for the requests of `context` that go through `steps`, in
    /// order, and whether one of the steps answers all of them.
    fn chain(&mut self, steps: &[Step], context: &Context) -> (Vec<Route>, bool) {
        let mut context: Context = context.clone();
        let mut routes: Vec<Route> = Vec::new();
        for (index, step) in steps.iter().enumerate() {
            self.work += 1;
            if self.work > MAX_WORK {
                self.is_too_complex = true;
                return (routes, true);
            }
            let rest: &[Step] = &steps[index + 1..];
            let directive: &Directive = step.directive;
            let line: usize = directive.line;
            let name: &str = ordered_name(&directive.name);

            let scope: Meet = match &step.matcher {
                Some(matcher)
                    if !(context.is_rewritten
                        && matcher.table.contains_key("path")
                        && self.protects(directive)) =>
                {
                    guard::meet(&context.matcher, &matcher.within(&context.strip))
                }
                _ => Meet::Unknown,
            };
            let (scope, allow): (Table, Option<Array>) = match scope {
                Meet::Some(scope) => (scope, step.matcher.as_ref().and_then(|m| m.allow.clone())),
                Meet::None => continue,
                Meet::Unknown if ["basic_auth", "forward_auth"].contains(&name) => {
                    self.out.warn(
                        line,
                        format!("matcher of {name}: it applies to every request instead"),
                    );
                    (context.matcher.clone(), None)
                }
                Meet::Unknown => {
                    let message = format!("{} with a matcher rxh does not have", directive.name);
                    // Without a route for them, the clients the matcher
                    // tells apart would get the next one.
                    let is_by_address: bool = directive
                        .args
                        .first()
                        .is_some_and(|name| self.address_matchers.contains(name));
                    if is_by_address || removes_header(directive) || self.protects(directive) {
                        if self.out.refuse(line, message) {
                            routes.push(Route::denied(&context.matcher));
                            return (routes, true);
                        }
                    } else {
                        self.out.warn(line, message);
                    }
                    continue;
                }
            };
            let is_whole: bool = scope.to_string() == context.matcher.to_string();
            let is_everything: bool = allow.is_none() && is_whole;

            if let Some(allow) = allow {
                // `not remote_ip`: refusing those requests is an allow list
                // for the rest of the block. Nothing else can be converted.
                if refuses(directive) {
                    self.refusal(only_child(directive).unwrap_or(directive));
                    context.guards.push(Guard {
                        matcher: scope,
                        key: "ip_allow",
                        value: Value::Array(allow),
                    });
                } else if ["basic_auth", "forward_auth"].contains(&name) {
                    self.out.warn(
                        line,
                        format!("matcher of {name}: it applies to every address instead"),
                    );
                    if !self.authentication(step, scope.clone(), &mut context)
                        && self.out.refuse(line, format!("{name} cannot be converted"))
                    {
                        routes.push(Route::denied(&scope));
                        if is_whole {
                            return (routes, true);
                        }
                    }
                } else {
                    let message = format!("{} with a not matcher", directive.name);
                    if self.out.refuse(line, message) {
                        routes.push(Route::denied(&scope));
                        if is_whole {
                            return (routes, true);
                        }
                    }
                }
                continue;
            }

            match name {
                "root" | "encode" | "header" | "request_header" => {
                    self.setting(step, &mut context);
                }
                "basic_auth" | "forward_auth" => {
                    if !self.authentication(step, scope.clone(), &mut context)
                        && self.out.refuse(line, format!("{name} cannot be converted"))
                    {
                        routes.push(Route::denied(&scope));
                        if is_everything {
                            return (routes, true);
                        }
                    }
                }
                "redir" | "reverse_proxy" | "file_server" => {
                    let action: Option<(Table, Action)> = match name {
                        "redir" => self.redirect(step).map(|route| (route, Action::Redirect)),
                        "reverse_proxy" => self
                            .reverse_proxy(step, &context)
                            .map(|route| (route, Action::Forward)),
                        _ => {
                            let table = self.file_server(step, &scope, &context);
                            Some((table, Action::Serve))
                        }
                    };
                    match action {
                        Some((route, action)) => {
                            routes.extend(self.guarded(&route, &scope, &context, action, line));
                        }
                        // Caddy would not have gone on to the next one.
                        None => routes.push(Route::denied(&scope)),
                    }
                    if is_everything {
                        return (routes, true);
                    }
                }
                "abort" | "error" | "respond" | "metrics" => {
                    self.refusal(directive);
                    routes.push(Route::denied(&scope));
                    if is_everything {
                        return (routes, true);
                    }
                }
                "php_fastcgi" => {
                    // A file server after it must not hand out the sources.
                    let mut scripts = Table::new();
                    let patterns = Array::from_iter(["*.php", "*.php/*"]);
                    scripts.insert("path", toml_edit::value(patterns));
                    match guard::meet(&scope, &scripts) {
                        Meet::Some(scripts) => routes.push(Route::denied(&scripts)),
                        Meet::None => {}
                        Meet::Unknown => routes.push(Route::denied(&scope)),
                    }
                }
                "handle" => {
                    if !step.args.is_empty() {
                        self.out
                            .warn(line, format!("arguments of {}", directive.name));
                    }
                    let mut inner: Context = context.clone();
                    inner.matcher = scope.clone();
                    if directive.name == "handle_path" {
                        self.strip(directive, &mut inner);
                    }
                    let mut body: Vec<Step> = self.steps(
                        directive.children(),
                        &step.named,
                        /* is_sorted= */ true,
                    );
                    // Only one `handle` of a block runs; what follows them
                    // still does when it does not answer.
                    body.extend(
                        rest.iter()
                            .filter(|step| ordered_name(&step.directive.name) != "handle")
                            .cloned(),
                    );
                    let (inner_routes, is_answered) = self.chain(&body, &inner);
                    routes.extend(inner_routes);
                    if !is_answered {
                        // The requests of this block must not reach the next.
                        routes.push(Route {
                            dead_end: Some(line),
                            ..Route::denied(&scope)
                        });
                    }
                    if is_everything {
                        return (routes, true);
                    }
                }
                "route" => {
                    let mut inner: Context = context.clone();
                    inner.matcher = scope;
                    let mut body: Vec<Step> = self.steps(
                        directive.children(),
                        &step.named,
                        /* is_sorted= */ false,
                    );
                    body.extend_from_slice(rest);
                    let (inner_routes, is_answered) = self.chain(&body, &inner);
                    routes.extend(inner_routes);
                    if is_everything {
                        return (routes, is_answered);
                    }
                }
                "try_files"
                    if is_whole
                        && directive.block.is_none()
                        && let Some(files) = try_files(step.args)
                        && !rest.iter().any(|step| self.guards_any(step, &files)) =>
                {
                    context.try_files = Some(TryFiles {
                        files,
                        matcher: scope.to_string(),
                        line,
                    });
                }
                name => {
                    let message = format!("directive {name}");
                    if !self.protects(directive) {
                        self.out.warn(line, message);
                        // Later matchers see the new path in Caddy, not in rxh.
                        context.is_rewritten |= ["rewrite", "uri"].contains(&name)
                            || name == "try_files"
                                && step
                                    .args
                                    .iter()
                                    .any(|arg| arg.contains('{') && !arg.starts_with("{path}"));
                    } else if self.out.refuse(line, message) {
                        routes.push(Route::denied(&scope));
                        if is_everything {
                            return (routes, true);
                        }
                    }
                }
            }
        }
        (routes, false)
    }

    /// Returns true if a directive restricts access, or may do so.
    fn protects(&self, directive: &Directive) -> bool {
        match ordered_name(&directive.name) {
            "basic_auth" | "forward_auth" | "respond" | "abort" | "error" => true,
            "handle" | "route" => directive
                .children()
                .iter()
                .any(|child| self.protects(child)),
            "import" => {
                let snippet: Option<&bool> = directive
                    .args
                    .first()
                    .and_then(|name| self.snippets.get(name));
                *snippet.unwrap_or(&true)
            }
            name => {
                !(name.starts_with('@')
                    || ORDER.contains(&name)
                    || HARMLESS.contains(&name)
                    || ["tls", "log", "bind"].contains(&name))
            }
        }
    }

    /// Whether a directive after `try_files` may restrict access to one of
    /// `files`: it does for every request that ends up there, which rxh
    /// checks under its own path.
    fn guards_any(&self, step: &Step, files: &[String]) -> bool {
        if !self.protects(step.directive) {
            return false;
        }
        let is_block = ["handle", "route", "import"].contains(&ordered_name(&step.directive.name));
        let Some(matcher) = step.matcher.as_ref().filter(|_| !is_block) else {
            return true;
        };
        if matcher.table.contains_key("regexp") {
            return true;
        }
        let Some(paths) = matcher.table.get("path") else {
            return false;
        };
        guard::texts(paths).iter().any(|pattern| {
            // Caddy ignores the case.
            let pattern = PathPattern::new(&pattern.to_lowercase());
            files.iter().any(|file| match file.strip_prefix("{path}") {
                Some(suffix) => !["", "/"].contains(&suffix),
                None => pattern
                    .as_ref()
                    .is_ok_and(|pattern| pattern.matches(&file.to_lowercase())),
            })
        })
    }

    /// Reports what a refused request gets in Caddy, if not a plain `403`.
    fn refusal(&mut self, directive: &Directive) {
        let args: &[String] = match directive.args.split_first() {
            Some((first, rest)) if first.starts_with(['/', '@', '*']) => rest,
            _ => &directive.args,
        };
        if args.len() != 1 || args[0] != "403" || directive.block.is_some() {
            let words: Vec<&str> = std::iter::once(&directive.name)
                .chain(&directive.args)
                .map(String::as_str)
                .collect();
            self.out.warn(
                directive.line,
                format!("{}: answered with a plain 403", words.join(" ")),
            );
        }
    }

    /// The routes of one action: a request gets the first one, so those with
    /// the guards of a narrower matcher come before the plain one.
    fn guarded(
        &mut self,
        action: &Table,
        scope: &Table,
        context: &Context,
        kind: Action,
        line: usize,
    ) -> Vec<Route> {
        let mut variants: Vec<(Table, Vec<&Guard>)> = Vec::new();
        if !variants_of(scope, &context.guards, &mut Vec::new(), &mut variants) {
            if self.out.refuse(
                line,
                "rules for the same requests that rxh cannot combine, such as two basic_auth",
            ) {
                return vec![Route::denied(scope)];
            }
            variants = vec![(scope.clone(), Vec::new())];
        }
        // Another action, or a route for some of the requests only, sees the
        // new path in Caddy.
        if let Some(try_files) = &context.try_files
            && !action
                .get("serve")
                .and_then(Item::as_inline_table)
                .is_some_and(|serve| serve.contains_key("try_files"))
        {
            self.out.warn(try_files.line, "directive try_files");
        }
        // Paths such as `/static.html` in a `handle_path /static*`.
        let is_split: bool = context
            .strip
            .as_ref()
            .is_some_and(|prefix| guard::splits_segments(scope, prefix));
        let mut routes: Vec<Route> = Vec::new();
        for (mut table, guards) in variants {
            if let Some(prefix) = &context.strip {
                match kind {
                    Action::Serve => {
                        table.insert("uri", toml_edit::value(prefix));
                    }
                    _ if guard::is_plain_prefix(prefix) => {
                        table.insert("strip_prefix", toml_edit::value(prefix));
                    }
                    Action::Forward => self.out.warn(
                        line,
                        format!("prefix of handle_path {prefix}: requests are forwarded unchanged"),
                    ),
                    Action::Redirect => {}
                }
            }
            for (key, item) in action {
                table.insert(key, item.clone());
            }
            for guard in guards {
                table.insert(guard.key, toml_edit::value(guard.value.clone()));
            }
            let table: Table = finish(table, context, kind);
            routes.push(Route {
                table,
                dead_end: None,
            });
        }
        if is_split && kind != Action::Redirect {
            self.out.warn(
                line,
                "handle_path with a * that is not after a slash: the prefix is only removed as \
                 whole path segments",
            );
            if kind == Action::Serve {
                // They must not reach the next route.
                routes.push(Route::denied(scope));
            }
        }
        routes
    }

    /// Reports the routes whose path rxh compares in another way than Caddy,
    /// when that leads to a route with less protection.
    fn check_paths(&mut self, routes: &[Table], line: usize) {
        for (index, route) in routes.iter().enumerate() {
            let Some(paths) = route.get("path").map(guard::texts) else {
                continue;
            };
            let paths_text: String = paths.join(" ");
            // Inside a path, `*` stops at a slash in Caddy.
            let is_wider: bool = paths.iter().any(|path| {
                let inner: &str = path.strip_prefix('*').unwrap_or(path);
                inner.strip_suffix('*').unwrap_or(inner).contains('*')
            });
            let is_open: bool = is_wider
                && routes[index + 1..].iter().any(|later| {
                    !matches!(guard::meet(&matchers(route), &matchers(later)), Meet::None)
                        && !guard::is_as_strict(route, later)
                });
            if is_open {
                // Nothing to refuse: rxh cannot match those requests.
                let _ = self.out.refuse(
                    line,
                    format!("path {paths_text} has a * that matches slashes in rxh only"),
                );
            }
        }
    }

    /// Directives that change the routes after them instead of making one.
    fn setting(&mut self, step: &Step, context: &mut Context) {
        let directive: &Directive = step.directive;
        let line: usize = directive.line;
        let args: &[String] = step.args;
        if step.matcher.as_ref().is_some_and(|m| !m.table.is_empty()) {
            if !removes_header(directive) {
                let message = format!(
                    "{} with a matcher (only site wide is supported)",
                    directive.name
                );
                self.out.warn(line, message);
                return;
            }
            self.out.warn(
                line,
                "matcher of request_header: it applies to every request instead",
            );
        }
        match directive.name.as_str() {
            "root" => match args {
                [root] => context.root = Some(root.clone()),
                _ => self.out.warn(line, "root arguments"),
            },
            "encode" => {
                let formats = args
                    .iter()
                    .chain(directive.children().iter().map(|child| &child.name));
                let mut encode: Vec<String> = Vec::new();
                for format in formats {
                    match format.as_str() {
                        "zstd" | "gzip" | "br" => encode.push(format.clone()),
                        other => self.out.warn(line, format!("encode {other}")),
                    }
                }
                if encode.is_empty() {
                    encode = vec![String::from("zstd"), String::from("gzip")];
                }
                context.encode = encode;
            }
            name => {
                let mut headers: Headers = if name == "header" {
                    context.response.clone()
                } else {
                    context.request.clone()
                };
                if !args.is_empty() {
                    self.header_rule(&mut headers, args, line);
                }
                for child in directive.children() {
                    let args: Vec<String> = std::iter::once(&child.name)
                        .chain(&child.args)
                        .cloned()
                        .collect();
                    self.header_rule(&mut headers, &args, child.line);
                }
                if name == "header" {
                    context.response = headers;
                } else {
                    context.request = headers;
                }
            }
        }
    }

    /// Adds the guard of `basic_auth` or `forward_auth` for the requests of
    /// `matcher`; false if it cannot be converted.
    fn authentication(&mut self, step: &Step, matcher: Table, context: &mut Context) -> bool {
        let (key, value): (&'static str, InlineTable) =
            if ordered_name(&step.directive.name) == "basic_auth" {
                ("basic_auth", self.basic_auth(step))
            } else {
                match self.forward_auth(step) {
                    Some(value) => ("forward_auth", value),
                    None => return false,
                }
            };
        context.guards.push(Guard {
            matcher,
            key,
            value: Value::InlineTable(value),
        });
        true
    }

    fn basic_auth(&mut self, step: &Step) -> InlineTable {
        let args: &[String] = match step.args {
            [algorithm, rest @ ..] if algorithm == "bcrypt" => rest,
            args => args,
        };
        let mut users = InlineTable::new();
        for user in step.directive.children() {
            match user.args.as_slice() {
                [hash] => {
                    if !hash.starts_with("$2") {
                        self.out.warn(
                            user.line,
                            format!("password of {} is not a $2 bcrypt hash", user.name),
                        );
                    }
                    users.insert(&user.name, Value::from(hash.as_str()));
                }
                _ => self.out.warn(user.line, "basic_auth user line"),
            }
        }
        let mut auth = InlineTable::new();
        if let [realm] = args {
            auth.insert("realm", Value::from(realm.as_str()));
        }
        auth.insert("users", Value::InlineTable(users));
        auth
    }

    /// `None` (with a warning) with an option rxh does not have: what the
    /// service sees, or the backend trusts, would change.
    fn forward_auth(&mut self, step: &Step) -> Option<InlineTable> {
        let line: usize = step.directive.line;
        let [upstream, others @ ..] = step.args else {
            self.out.warn(line, "forward_auth without an upstream");
            return None;
        };
        if !others.is_empty() {
            self.out
                .warn(line, format!("forward_auth: only {upstream} is asked"));
        }
        let base: String = match upstream.split_once("://") {
            Some(("http" | "https", _)) => upstream.clone(),
            None if !upstream.starts_with("unix/") => match upstream.strip_prefix(':') {
                Some(port) => format!("http://127.0.0.1:{port}"),
                None => format!("http://{upstream}"),
            },
            _ => {
                self.out.warn(line, format!("forward_auth to {upstream}"));
                return None;
            }
        };
        let mut uri: Option<&String> = None;
        let mut headers: Vec<String> = Vec::new();
        for option in step.directive.children() {
            match (option.name.as_str(), option.args.as_slice()) {
                ("uri", [target]) => uri = Some(target),
                ("copy_headers", names) => {
                    let names = names
                        .iter()
                        .chain(option.children().iter().map(|child| &child.name));
                    for name in names {
                        if name.contains('>') {
                            self.out
                                .warn(option.line, format!("copy_headers {name} (a new name)"));
                            return None;
                        }
                        headers.push(name.clone());
                    }
                }
                (name, _) => {
                    self.out
                        .warn(option.line, format!("forward_auth option {name}"));
                    return None;
                }
            }
        }
        let Some(uri) = uri else {
            self.out.warn(line, "forward_auth without uri");
            return None;
        };
        let mut auth = InlineTable::new();
        auth.insert("url", Value::from(format!("{base}{uri}")));
        if !headers.is_empty() {
            auth.insert("copy_headers", Value::Array(output::strings(&headers)));
        }
        Some(auth)
    }

    /// A named matcher definition such as `@api path /api/*` or a block;
    /// `None` (with a warning) for one rxh cannot express.
    fn define(&mut self, directive: &Directive) -> Option<Matcher> {
        let lines: Vec<(&str, &[String], usize)> = match directive.args.split_first() {
            Some((kind, values)) => vec![(kind.as_str(), values, directive.line)],
            None => directive
                .children()
                .iter()
                .map(|child| (child.name.as_str(), child.args.as_slice(), child.line))
                .collect(),
        };
        let mut matcher = Table::new();
        let mut allow: Option<Array> = None;
        let mut supported = true;
        for (kind, values, line) in lines {
            match (kind, values) {
                ("path" | "method" | "host", values) => {
                    let values: Vec<String> = values
                        .iter()
                        .map(|value| match kind {
                            "method" => value.to_ascii_uppercase(),
                            _ => value.clone(),
                        })
                        .collect();
                    extend(&mut matcher, kind, &values);
                }
                ("remote_ip" | "client_ip", values) if self.is_peer(kind) => {
                    extend(&mut matcher, "remote_ip", &ranges(values));
                }
                ("not", [kind, values @ ..])
                    if ["remote_ip", "client_ip"].contains(&kind.as_str())
                        && self.is_peer(kind)
                        && !values.is_empty()
                        && allow.is_none() =>
                {
                    allow = Some(output::strings(&ranges(values)));
                }
                ("header" | "query", values) => {
                    let pairs: Vec<(String, String)> = match (kind, values) {
                        ("header", [name]) => vec![(name.clone(), String::from("*"))],
                        ("header", [name, value]) => vec![(name.clone(), value.clone())],
                        ("query", pairs) => pairs
                            .iter()
                            .map(|pair| match pair.split_once('=') {
                                Some((key, value)) => (key.to_owned(), value.to_owned()),
                                None => (pair.clone(), String::from("*")),
                            })
                            .collect(),
                        _ => {
                            self.out
                                .warn(line, format!("header matcher of {}", directive.name));
                            supported = false;
                            continue;
                        }
                    };
                    let table = matcher
                        .entry(kind)
                        .or_insert(toml_edit::value(InlineTable::new()))
                        .as_inline_table_mut()
                        .expect("header and query are inline tables");
                    for (key, value) in pairs {
                        // rxh compares whole values, and wants all of them.
                        let is_pattern: bool = value != "*" && value.contains(['*', '{']);
                        if is_pattern || key.starts_with('!') || table.contains_key(&key) {
                            self.out.warn(
                                line,
                                format!("{kind} matcher of {}: {key} {value}", directive.name),
                            );
                            supported = false;
                        }
                        table.insert(&key, Value::from(value));
                    }
                }
                (kind, _) => {
                    self.out.warn(
                        line,
                        format!(
                            "{kind} matcher of {}: the directives using it are left out",
                            directive.name
                        ),
                    );
                    supported = false;
                }
            }
        }
        let is_by_address: bool =
            std::iter::once(directive)
                .chain(directive.children())
                .any(|line| {
                    line.name.contains("_ip") || line.args.iter().any(|arg| arg.contains("_ip"))
                });
        if !supported && is_by_address {
            self.address_matchers.push(directive.name.clone());
        }
        supported.then_some(Matcher {
            table: matcher,
            allow,
        })
    }

    /// Whether an address matcher sees the peer, as those of rxh do.
    fn is_peer(&self, kind: &str) -> bool {
        kind == "remote_ip" || !self.has_trusted_proxies
    }

    /// The matcher in front of a directive's arguments, `None` (with a
    /// warning) for an unusable named one, and the arguments after it.
    fn matcher<'d>(
        &mut self,
        directive: &'d Directive,
        named: &Named,
    ) -> (Option<Matcher>, &'d [String]) {
        let args: &[String] = &directive.args;
        let mut matcher = Matcher::default();
        match args.first() {
            // An import has no matcher, and its file can be an absolute path.
            _ if directive.name == "import" => return (Some(matcher), args),
            Some(first) if first == "*" || first == "/*" => {}
            Some(first) if first.starts_with('/') => {
                let path = Array::from_iter([first.as_str()]);
                matcher.table.insert("path", toml_edit::value(path));
            }
            Some(first) if first.starts_with('@') => match named.get(first) {
                Some(Some(named)) => matcher = named.clone(),
                Some(None) => return (None, &args[1..]),
                None => {
                    self.out
                        .warn(directive.line, format!("undefined matcher {first}"));
                    return (None, &args[1..]);
                }
            },
            _ => return (Some(matcher), args),
        }
        (Some(matcher), &args[1..])
    }

    /// The prefix `handle_path` removes from the path of its requests.
    fn strip(&mut self, directive: &Directive, context: &mut Context) {
        match directive.args.first() {
            Some(pattern) if pattern.starts_with('/') => {
                let prefix: String = strip_prefix(pattern);
                if prefix != "/" {
                    let outer: String = context.strip.take().unwrap_or_default();
                    context.strip = Some(outer + &prefix);
                }
            }
            _ => self.out.warn(
                directive.line,
                "handle_path without one path pattern: the prefix is not stripped",
            ),
        }
    }

    fn redirect(&mut self, step: &Step) -> Option<Table> {
        let directive: &Directive = step.directive;
        let (to, code): (&String, Option<&str>) = match step.args {
            [to] => (to, None),
            [to, code] => (to, Some(code.as_str())),
            _ => {
                self.out.warn(directive.line, "redir arguments");
                return None;
            }
        };
        let status: i64 = match code {
            None | Some("temporary") => 302,
            Some("permanent") => 301,
            Some(code) => match code.parse::<i64>() {
                Ok(status @ (301 | 302 | 303 | 307 | 308)) => status,
                _ => {
                    self.out
                        .warn(directive.line, format!("redirect status {code}"));
                    return None;
                }
            },
        };
        let to: String = request_placeholders(to);
        let target: Value = if status == 302 {
            Value::from(to)
        } else {
            let mut target = InlineTable::new();
            target.insert("to", Value::from(to));
            target.insert("status", Value::from(status));
            Value::InlineTable(target)
        };
        let mut route = Table::new();
        route.insert("redirect", Item::Value(target));
        Some(route)
    }

    fn file_server(&mut self, step: &Step, scope: &Table, context: &Context) -> Table {
        let directive: &Directive = step.directive;
        let mut browse: bool = match step.args {
            [] => false,
            [browse] if browse == "browse" => true,
            _ => {
                self.out.warn(directive.line, "file_server arguments");
                false
            }
        };
        let mut serve = InlineTable::new();
        let mut root: String = context.root.clone().unwrap_or_else(|| String::from("."));
        let mut lists: Vec<(&str, Array)> = Vec::new();
        for option in directive.children() {
            match (option.name.as_str(), option.args.as_slice()) {
                ("root", [path]) => root = path.clone(),
                ("browse", _) => browse = true,
                ("index" | "hide" | "precompressed", values) => {
                    lists.push((option.name.as_str(), output::strings(values)));
                }
                (name, _) => self
                    .out
                    .warn(option.line, format!("file_server option {name}")),
            }
        }
        let has_same_root: bool = context.root.as_deref().unwrap_or(".") == root;
        if let Some(try_files) = &context.try_files
            && has_same_root
            && try_files.matcher == scope.to_string()
        {
            lists.push(("try_files", output::strings(&try_files.files)));
        }
        serve.insert("root", Value::from(root));
        serve.insert("browse", Value::from(browse));
        // Caddy serves them. `hide` is there for the ones it was told of.
        serve.insert("dotfiles", Value::from(true));
        for (key, list) in lists {
            serve.insert(key, Value::Array(list));
        }
        let mut route = Table::new();
        route.insert("serve", toml_edit::value(serve));
        route
    }

    fn reverse_proxy(&mut self, step: &Step, context: &Context) -> Option<Table> {
        let directive: &Directive = step.directive;
        let mut pool = Table::new();
        let mut upstreams: Vec<String> = Vec::new();
        let mut weights: Vec<i64> = Vec::new();
        let mut health = Table::new();
        let mut passive = Table::new();
        let mut request: Headers = context.request.clone();
        let mut response: Headers = context.response.clone();

        self.upstreams(step.args, &mut upstreams, &mut pool);
        for option in directive.children() {
            let line: usize = option.line;
            let args: &[String] = &option.args;
            match (option.name.as_str(), args) {
                ("to", args) => self.upstreams(args, &mut upstreams, &mut pool),
                ("lb_policy", [policy, rest @ ..]) => {
                    self.policy(policy, rest, option, &mut pool, &mut weights);
                }
                ("lb_retries" | "health_port" | "max_fails", [number]) => {
                    let Ok(number) = number.parse::<i64>() else {
                        self.out.warn(line, format!("{} {number}", option.name));
                        continue;
                    };
                    let (table, key) = match option.name.as_str() {
                        "lb_retries" => (&mut pool, "retries"),
                        "health_port" => (&mut health, "port"),
                        _ => (&mut passive, "max_fails"),
                    };
                    table.insert(key, toml_edit::value(number));
                }
                ("lb_try_duration" | "lb_try_interval", [duration]) => {
                    let key: &str = option.name.trim_start_matches("lb_");
                    pool.insert(key, toml_edit::value(duration));
                }
                ("flush_interval", [duration]) => {
                    if duration != "-1" {
                        pool.insert("flush_interval", toml_edit::value(duration));
                    }
                }
                ("health_uri" | "health_interval" | "health_timeout" | "health_body", [text]) => {
                    let key: &str = option.name.trim_start_matches("health_");
                    health.insert(key, toml_edit::value(text));
                }
                ("health_status", [status]) => {
                    let status: Item = match status.parse::<i64>() {
                        Ok(code) => toml_edit::value(code),
                        Err(_) => toml_edit::value(status),
                    };
                    health.insert("status", status);
                }
                ("fail_duration" | "unhealthy_latency", [duration]) => {
                    passive.insert(&option.name, toml_edit::value(duration));
                }
                ("unhealthy_status", codes) => {
                    passive.insert("unhealthy_status", toml_edit::value(output::strings(codes)));
                }
                ("header_up", args) => self.header_rule(&mut request, args, line),
                ("header_down", args) => self.header_rule(&mut response, args, line),
                ("transport", [http]) if http == "http" => self.transport(option, &mut pool),
                (name, _) => self.out.warn(line, format!("reverse_proxy option {name}")),
            }
        }
        if upstreams.is_empty() {
            self.out
                .warn(directive.line, "reverse_proxy without upstreams");
            return None;
        }
        if !health.is_empty() {
            pool.insert("health", Item::Table(health));
        }
        if !passive.is_empty() {
            pool.insert("passive", Item::Table(passive));
        }

        let forward: Item = if pool.is_empty() {
            output::one_or_many(&upstreams)
        } else {
            let backends: Array = if weights.len() == upstreams.len() {
                upstreams
                    .iter()
                    .zip(&weights)
                    .map(|(address, weight)| {
                        let mut backend = InlineTable::new();
                        backend.insert("address", Value::from(address.as_str()));
                        backend.insert("weight", Value::from(*weight));
                        Value::InlineTable(backend)
                    })
                    .collect()
            } else {
                if !weights.is_empty() {
                    self.out
                        .warn(directive.line, "weights not matching the upstreams");
                }
                output::strings(&upstreams)
            };
            pool.insert("backends", toml_edit::value(backends));
            pool.sort_values_by(|left, _, right, _| key_rank(left).cmp(&key_rank(right)));
            // The same directive can be on several ways through a site.
            let same: Option<&(String, Table)> = self
                .out
                .pools
                .iter()
                .find(|(_, known)| known.to_string() == pool.to_string());
            let name: String = match same {
                Some((name, _)) => name.clone(),
                None => {
                    let name: String = self.out.pool_name(&context.pool_base);
                    self.out.pools.push((name.clone(), pool));
                    name
                }
            };
            toml_edit::value(format!("@{name}"))
        };
        let mut route = Table::new();
        route.insert("forward", forward);
        request.apply(&mut route, "request");
        response.apply(&mut route, "response");
        Some(route)
    }

    fn upstreams(&mut self, args: &[String], upstreams: &mut Vec<String>, pool: &mut Table) {
        for address in args {
            let address: &str = match address.strip_prefix("h2c://") {
                Some(rest) => {
                    pool.insert("h2c", toml_edit::value(true));
                    rest
                }
                None => address,
            };
            let address: String = match address.strip_prefix(':') {
                Some(port) => format!("127.0.0.1:{port}"),
                None => output::with_port(address, 80),
            };
            upstreams.push(address);
        }
    }

    fn policy(
        &mut self,
        policy: &str,
        args: &[String],
        option: &Directive,
        pool: &mut Table,
        weights: &mut Vec<i64>,
    ) {
        if !POLICIES.contains(&policy) {
            self.out.warn(option.line, format!("lb_policy {policy}"));
            return;
        }
        pool.insert("policy", toml_edit::value(policy));
        match (policy, args) {
            (_, []) => {}
            ("random_choose", [choose]) => match choose.parse::<i64>() {
                Ok(choose) => {
                    pool.insert("choose", toml_edit::value(choose));
                }
                Err(_) => self.out.warn(option.line, "random_choose size"),
            },
            ("query" | "header" | "cookie", [key]) => {
                pool.insert("key", toml_edit::value(key));
            }
            ("cookie", [key, secret]) => {
                pool.insert("key", toml_edit::value(key));
                pool.insert("secret", toml_edit::value(secret));
            }
            ("weighted_round_robin", values) => {
                for weight in values {
                    match weight.parse::<i64>() {
                        Ok(weight) => weights.push(weight),
                        Err(_) => self.out.warn(option.line, format!("weight {weight}")),
                    }
                }
            }
            _ => self
                .out
                .warn(option.line, format!("arguments of lb_policy {policy}")),
        }
        for child in option.children() {
            match (child.name.as_str(), child.args.as_slice()) {
                ("fallback", [fallback]) if POLICIES.contains(&fallback.as_str()) => {
                    pool.insert("fallback", toml_edit::value(fallback));
                }
                (name, _) => self
                    .out
                    .warn(child.line, format!("lb_policy option {name}")),
            }
        }
    }

    fn transport(&mut self, transport: &Directive, pool: &mut Table) {
        for option in transport.children() {
            match (option.name.as_str(), option.args.as_slice()) {
                (
                    "dial_timeout"
                    | "read_timeout"
                    | "write_timeout"
                    | "response_header_timeout"
                    | "keepalive",
                    [duration],
                ) => {
                    pool.insert(&option.name, toml_edit::value(duration));
                }
                ("tls", []) => {
                    pool.entry("tls").or_insert(Item::Table(Table::new()));
                }
                ("tls_insecure_skip_verify", []) => {
                    let tls = pool
                        .entry("tls")
                        .or_insert(Item::Table(Table::new()))
                        .as_table_mut()
                        .expect("tls is a table");
                    tls.insert("insecure_skip_verify", toml_edit::value(true));
                }
                ("versions", versions) if versions.iter().any(|version| version == "h2c") => {
                    pool.insert("h2c", toml_edit::value(true));
                }
                (name, _) => self
                    .out
                    .warn(option.line, format!("transport option {name}")),
            }
        }
    }

    /// `Name value` (set), `+Name value` (add), `-Name` (remove) or
    /// `Name search replace`.
    fn header_rule(&mut self, headers: &mut Headers, args: &[String], line: usize) {
        let args: Vec<String> = args
            .iter()
            .enumerate()
            .map(|(index, arg)| match index {
                0 => arg.clone(),
                _ => request_placeholders(arg),
            })
            .collect();
        // `{env.NAME}` is replaced before rxh looks for its placeholders.
        if let [_, value] = args.as_slice()
            && let Err(err) = value.replace("{env.", "{ env.").parse::<HeaderTemplate>()
        {
            self.out.warn(line, format!("header left out: {err}"));
            return;
        }
        if args.len() == 3 && args[2].contains('{') && !args[2].contains("{env.") {
            self.out.warn(
                line,
                "placeholder in a header replacement (rxh sends it as written)",
            );
        }
        match args.as_slice() {
            [name] if name.starts_with('-') => headers.remove.push(name[1..].to_owned()),
            [name, value] => match name.strip_prefix('+') {
                Some(name) => headers.add.push((name.to_owned(), value.clone())),
                None => headers.set.push((name.clone(), value.clone())),
            },
            [name, search, replace] => {
                headers
                    .replace
                    .push((name.clone(), search.clone(), replace.clone()));
            }
            _ => self.out.warn(line, "header arguments"),
        }
    }
}

/// The name Caddy sorts and groups a directive by.
fn ordered_name(name: &str) -> &str {
    match name {
        "basicauth" => "basic_auth",
        "handle_path" => "handle",
        name => name,
    }
}

/// Whether Caddy runs `a` before `b` when `b` comes first in the file: by
/// directive, then the longest path, then those with a matcher.
fn runs_before(a: &Step, b: &Step) -> bool {
    let rank = |step: &Step| {
        let name: &str = ordered_name(&step.directive.name);
        // Those left out go first: they may be a check.
        ORDER
            .iter()
            .position(|known| *known == name)
            .map_or(0, |rank| rank + 1)
    };
    if rank(a) != rank(b) {
        return rank(a) < rank(b);
    }
    // The path of an unusable matcher is not known: before the others is
    // the safe place.
    if a.matcher.is_none() || b.matcher.is_none() {
        return a.matcher.is_none() && b.matcher.is_some();
    }
    let path = |step: &Step| -> Option<String> {
        if let Some(first) = step.directive.args.first()
            && first.starts_with('/')
        {
            return Some(first.clone());
        }
        let paths: Vec<String> = guard::texts(step.matcher.as_ref()?.table.get("path")?);
        <[String; 1]>::try_from(paths).ok().map(|[path]| path)
    };
    if let (Some(a), Some(b)) = (path(a), path(b)) {
        return if a.trim_end_matches('*') == b.trim_end_matches('*') {
            a.len() < b.len()
        } else {
            a.len() > b.len()
        };
    }
    let has_matcher = |step: &Step| step.args.len() < step.directive.args.len();
    let is_any = |step: &Step| step.directive.args.first().is_some_and(|arg| arg == "*");
    (has_matcher(a) && !is_any(a)) && !(has_matcher(b) && !is_any(b))
}

/// The directive of a block with only one, for all its requests.
fn only_child(directive: &Directive) -> Option<&Directive> {
    match directive.children() {
        [child] if ["handle", "route"].contains(&directive.name.as_str()) => Some(child),
        _ => None,
    }
}

/// Returns true if a directive only refuses its requests.
fn refuses(directive: &Directive) -> bool {
    let child: Option<&Directive> = only_child(directive);
    let has_matcher: bool = child.is_some_and(|child| {
        child
            .args
            .first()
            .is_some_and(|arg| arg.starts_with(['/', '@']))
    });
    let name: &str = &child.unwrap_or(directive).name;
    !has_matcher && ["respond", "abort", "error"].contains(&name)
}

/// Returns true for a `request_header -Name`: backends may trust the header,
/// so clients must not get to send it.
fn removes_header(directive: &Directive) -> bool {
    directive.name == "request_header"
        && (directive.args.iter().any(|arg| arg.starts_with('-'))
            || directive
                .children()
                .iter()
                .any(|child| child.name.starts_with('-')))
}

/// The matcher keys of a route.
fn matchers(route: &Table) -> Table {
    let mut table = Table::new();
    for key in ["path", "method", "host", "header", "query", "remote_ip"] {
        if let Some(item) = route.get(key) {
            table.insert(key, item.clone());
        }
    }
    table
}

/// Splits the requests of `scope` by the guards that apply to them, those
/// with more guards first. False if a request needs a combination of them
/// rxh cannot express.
fn variants_of<'g>(
    scope: &Table,
    guards: &'g [Guard],
    applied: &mut Vec<&'g Guard>,
    variants: &mut Vec<(Table, Vec<&'g Guard>)>,
) -> bool {
    let Some((guard, rest)) = guards.split_first() else {
        variants.push((scope.clone(), applied.clone()));
        return variants.len() <= 64;
    };
    match guard::meet(scope, &guard.matcher) {
        Meet::None => variants_of(scope, rest, applied, variants),
        Meet::Unknown => false,
        Meet::Some(common) => {
            let clashes: bool = applied.iter().any(|other| {
                other.key == guard.key && other.value.to_string() != guard.value.to_string()
            });
            if clashes {
                return false;
            }
            applied.push(guard);
            let is_converted: bool = variants_of(&common, rest, applied, variants);
            applied.pop();
            let is_everything: bool = common.to_string() == scope.to_string();
            is_converted && (is_everything || variants_of(scope, rest, applied, variants))
        }
    }
}

/// `private_ranges` as the ranges it stands for.
fn ranges(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| match value.as_str() {
            "private_ranges" => PRIVATE_RANGES.map(String::from).to_vec(),
            _ => vec![value.clone()],
        })
        .collect()
}

/// Order of the keys of a pool table: policy and backends first.
fn key_rank(key: &toml_edit::Key) -> usize {
    ["policy", "backends"]
        .iter()
        .position(|first| *first == key.get())
        .unwrap_or(2)
}

/// Appends `values` to the array `key` of a matcher table.
fn extend(matcher: &mut Table, key: &str, values: &[String]) {
    let array = matcher
        .entry(key)
        .or_insert(toml_edit::value(Array::new()))
        .as_array_mut()
        .expect("matcher lists are arrays");
    array.extend(values.iter().map(String::as_str));
}

/// Settings of the block that apply to every route.
fn finish(mut route: Table, context: &Context, action: Action) -> Table {
    if action != Action::Redirect && !context.encode.is_empty() {
        route.insert("encode", toml_edit::value(output::strings(&context.encode)));
    }
    // `reverse_proxy` has rules of its own to add.
    if action != Action::Forward {
        context.response.apply(&mut route, "response");
    }
    route
}

/// The paths of a `try_files` rxh looks for in the same way.
fn try_files(args: &[String]) -> Option<Vec<String>> {
    let args: Vec<String> = args.iter().map(|arg| request_placeholders(arg)).collect();
    output::try_files(&args, "{path}")
}

/// `/static` for the `handle_path /static/*` pattern.
fn strip_prefix(pattern: &str) -> String {
    let prefix: &str = pattern.trim_end_matches('*').trim_end_matches('/');
    if prefix.is_empty() {
        String::from("/")
    } else {
        prefix.to_owned()
    }
}

/// Caddy's long request placeholders as the short ones RXH knows.
fn request_placeholders(text: &str) -> String {
    [
        ("{http.request.uri.path}", "{path}"),
        ("{http.request.uri.query}", "{query}"),
        ("{http.request.uri}", "{uri}"),
        ("{http.request.host}", "{host}"),
        ("{http.request.scheme}", "{scheme}"),
        ("{http.request.remote.host}", "{remote_ip}"),
        ("{remote_host}", "{remote_ip}"),
        ("{http.vars.client_ip}", "{client_ip}"),
    ]
    .iter()
    .fold(text.to_owned(), |text, (long, short)| {
        text.replace(long, short)
    })
}

/// An admin address: `localhost` is loopback, a missing host is every
/// interface.
fn listen_address(address: &str) -> String {
    if let Some(port) = address.strip_prefix("localhost:") {
        format!("127.0.0.1:{port}")
    } else if let Some(port) = address.strip_prefix(':') {
        format!("0.0.0.0:{port}")
    } else {
        address.to_owned()
    }
}
