//! nginx.conf to RXH: `http` and `stream` servers, `upstream` blocks,
//! `listen`, `server_name`, certificates, `location`s with `proxy_pass`,
//! `root`, `alias`, `return`, headers, `gzip`, `client_max_body_size` and
//! access control (`allow`, `deny`, `auth_basic`, `ssl_verify_client`).

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rxh_core::matcher::PathPattern;
use toml_edit::{Array, InlineTable, Item, Table, Value};

use crate::adapt::directive::{self, Directive, Syntax};
use crate::adapt::guard::{self, Meet};
use crate::adapt::output::{self, Headers, Output, Server};

/// Directives that tune nginx itself (workers, logs, buffers, TLS sessions)
/// and change nothing clients or backends see.
const IGNORED: [&str; 27] = [
    "user",
    "worker_processes",
    "worker_rlimit_nofile",
    "worker_connections",
    "pid",
    "events",
    "load_module",
    "daemon",
    "pcre_jit",
    "error_log",
    "access_log",
    "log_format",
    "sendfile",
    "tcp_nopush",
    "tcp_nodelay",
    "keepalive_timeout",
    "types_hash_max_size",
    "server_names_hash_bucket_size",
    "server_tokens",
    "default_type",
    "types",
    "ssl_session_cache",
    "ssl_session_timeout",
    "ssl_session_tickets",
    "ssl_stapling",
    "ssl_stapling_verify",
    "proxy_http_version",
];

/// Headers RXH already sends to backends (`X-Forwarded-*`, the original
/// `Host`) or handles itself (upgrades), so their `proxy_set_header` lines
/// are dropped.
const AUTOMATIC_HEADERS: [&str; 6] = [
    "host",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "upgrade",
    "connection",
];

/// Settings whose value is what rxh does anyway.
const SAME_IN_RXH: [(&str, &str); 7] = [
    ("http2", "on"),
    ("proxy_redirect", "off"),
    ("proxy_redirect", "default"),
    ("ssl_prefer_server_ciphers", "off"),
    ("charset", "off"),
    ("ssl_verify_client", "off"),
    ("auth_request", "off"),
];

/// Settings read by [`Adapter::settings`].
const SETTINGS: [&str; 18] = [
    "root",
    "index",
    "autoindex",
    "gzip",
    "client_max_body_size",
    "add_header",
    "proxy_set_header",
    "allow",
    "deny",
    "auth_basic",
    "auth_basic_user_file",
    "satisfy",
    "ssl_client_certificate",
    "ssl_trusted_certificate",
    "ssl_verify_client",
    "ssl_protocols",
    "try_files",
    "set_real_ip_from",
];

/// Directives that hand a request to a backend rxh does not speak to.
const OTHER_BACKENDS: [&str; 5] = [
    "fastcgi_pass",
    "uwsgi_pass",
    "scgi_pass",
    "grpc_pass",
    "memcached_pass",
];

/// Files that come with nginx or certbot and hold no access control.
const KNOWN_INCLUDES: [&str; 9] = [
    "mime.types",
    "fastcgi_params",
    "fastcgi.conf",
    "fastcgi-php.conf",
    "uwsgi_params",
    "scgi_params",
    "proxy_params",
    "options-ssl-nginx.conf",
    "snakeoil.conf",
];

/// Adds the servers of an nginx configuration to `out`. The files it names
/// are relative to the directory of `source`.
pub(crate) fn convert(text: &str, source: &Path, out: &mut Output) -> Result<(), String> {
    let directives: Vec<Directive> = directive::parse(text, Syntax::Nginx)?;
    let mut adapter = Adapter {
        out,
        pools: HashMap::new(),
        directory: source.parent().unwrap_or(Path::new("")).to_owned(),
        has_real_ip: contains(&directives, "set_real_ip_from"),
        locations: Vec::new(),
    };
    // Files of `sites-available` hold bare `server` and `upstream` blocks.
    adapter.http(&directives, &Context::default(), /* top_level= */ true);
    Ok(())
}

struct Adapter<'a> {
    out: &'a mut Output,
    /// RXH pool names of the `upstream` blocks.
    pools: HashMap<String, String>,
    /// Where relative file names start.
    directory: PathBuf,
    /// `allow` and `deny` see the address in a header, not the peer.
    has_real_ip: bool,
    /// The locations of the server being converted.
    locations: Vec<(Kind, String)>,
}

/// How a `location` is chosen.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Exact,
    Prefix,
    /// `^~`: regular expressions are not tried.
    OnlyPrefix,
    Regex,
}

struct Location {
    kind: Kind,
    path: String,
    route: Table,
}

/// Settings inherited from `http` by `server` and from `server` by
/// `location`.
#[derive(Clone, Default)]
struct Context {
    root: Option<String>,
    index: Vec<String>,
    /// `try_files` with a fallback, and its line.
    try_files: Option<(Vec<String>, usize)>,
    browse: bool,
    gzip: bool,
    max_body_size: Option<String>,
    request: Headers,
    response: Headers,
    /// `allow` (true) and `deny` (false) with their address, in order.
    rules: Vec<(bool, String)>,
    /// Realm of `auth_basic`, `None` when off.
    realm: Option<String>,
    user_file: Option<String>,
    client_ca: Option<String>,
    trusted_ca: Option<String>,
    verify_client: Option<String>,
    is_tls13: bool,
    /// Access control that has no equivalent applies: refuse everything.
    is_refused: bool,
}

impl Adapter<'_> {
    /// The `http` block, or the top level of the file.
    fn http(&mut self, directives: &[Directive], parent: &Context, top_level: bool) {
        for upstream in directives.iter().filter(|d| d.name == "upstream") {
            self.upstream(upstream);
        }
        let mut context: Context = parent.clone();
        self.settings(directives, &mut context);
        // The files included here hold servers as a rule: the command fails,
        // but the servers of this file are not refused for them.
        context.is_refused = parent.is_refused
            || !self.out.allow_open
                && directives
                    .iter()
                    .any(|d| d.name != "include" && is_unknown_check(d));
        for directive in directives {
            match directive.name.as_str() {
                "server" => self.http_server(directive, &context),
                "http" if top_level => self.http(directive.children(), &context, false),
                "stream" if top_level => self.stream(directive.children()),
                "upstream" => {}
                _ if is_setting(directive) => {}
                "include" => self
                    .out
                    .warn(directive.line, "include (convert the file it names)"),
                name => self.out.warn(directive.line, format!("directive {name}")),
            }
        }
    }

    /// Applies the inheritable settings among `directives` to `context`.
    /// Like nginx, `add_header` and `proxy_set_header` of a block replace
    /// all of the enclosing block's.
    /// The same goes for `allow` and `deny`.
    fn settings(&mut self, directives: &[Directive], context: &mut Context) {
        if directives
            .iter()
            .any(|d| ["allow", "deny"].contains(&d.name.as_str()))
        {
            context.rules.clear();
        }
        // Not inherited either.
        context.try_files = None;
        let mut request = Headers::default();
        let mut response = Headers::default();
        for directive in directives {
            let line: usize = directive.line;
            match (directive.name.as_str(), directive.args.as_slice()) {
                ("root", [root]) => context.root = Some(root.clone()),
                ("index", files) => context.index = files.to_vec(),
                ("autoindex", [on]) => context.browse = on == "on",
                ("gzip", [on]) => context.gzip = on == "on",
                ("client_max_body_size", [size]) => context.max_body_size = self.size(size, line),
                ("add_header", [name, value, ..]) => {
                    if let Some(value) = self.variables(value, line, None) {
                        response.set.push((name.clone(), value));
                    }
                }
                ("proxy_set_header", [name, value]) => {
                    if AUTOMATIC_HEADERS.contains(&name.to_ascii_lowercase().as_str())
                        && value.contains('$')
                    {
                        continue;
                    }
                    if value.is_empty() {
                        request.remove.push(name.clone());
                    } else if let Some(value) = self.variables(value, line, None) {
                        request.set.push((name.clone(), value));
                    }
                }
                ("allow" | "deny", [address]) => {
                    context
                        .rules
                        .push((directive.name == "allow", address.clone()));
                }
                ("auth_basic", [realm]) => {
                    context.realm = (realm != "off").then(|| realm.clone());
                }
                ("auth_basic_user_file", [file]) => context.user_file = Some(file.clone()),
                ("satisfy", [any]) if any == "any" => {
                    self.out
                        .warn(line, "satisfy any: the address and the password are needed");
                }
                ("ssl_client_certificate", [file]) => context.client_ca = Some(file.clone()),
                ("ssl_trusted_certificate", [file]) => context.trusted_ca = Some(file.clone()),
                ("ssl_verify_client", [mode]) => context.verify_client = Some(mode.clone()),
                ("ssl_protocols", versions) => {
                    let has_tls13: bool = versions.iter().any(|version| version == "TLSv1.3");
                    context.is_tls13 = has_tls13 && versions.len() == 1;
                    if !has_tls13 {
                        self.out
                            .warn(line, "ssl_protocols without TLSv1.3: rxh accepts it too");
                    }
                }
                ("try_files", files) => {
                    // These are what serving the files does anyway.
                    let is_plain: bool = files
                        .iter()
                        .all(|file| ["$uri", "$uri/", "=404"].contains(&file.as_str()));
                    if !is_plain {
                        context.try_files = Some((files.to_vec(), line));
                    }
                }
                ("set_real_ip_from", _) => self.out.warn(line, "set_real_ip_from"),
                _ if is_unknown_check(directive) => {
                    let mut message = format!("{} {}", directive.name, directive.args.join(" "));
                    if directive.name == "include" {
                        message.push_str(" (its content is not known)");
                    }
                    context.is_refused |= self.out.refuse(line, message.trim_end());
                }
                _ => {}
            }
        }
        if directives.iter().any(|d| d.name == "add_header") {
            context.response = response;
        }
        if directives.iter().any(|d| d.name == "proxy_set_header") {
            context.request = request;
        }
    }

    fn upstream(&mut self, upstream: &Directive) {
        let [name] = upstream.args.as_slice() else {
            self.out.warn(upstream.line, "upstream without a name");
            return;
        };
        let mut pool = Table::new();
        let mut backends = Array::new();
        let mut passive = Table::new();
        for option in upstream.children() {
            let line: usize = option.line;
            match (option.name.as_str(), option.args.as_slice()) {
                ("server", [address, parameters @ ..]) => {
                    let address: String = match address.strip_prefix("unix:") {
                        Some(path) => format!("unix/{path}"),
                        None => output::with_port(address, 80),
                    };
                    let mut weight: Option<i64> = None;
                    let mut backup = false;
                    let mut skip = false;
                    for parameter in parameters {
                        match parameter.split_once('=') {
                            Some(("weight", value)) => weight = value.parse().ok(),
                            Some(("max_fails", value)) => {
                                if let Ok(fails) = value.parse::<i64>() {
                                    passive.insert("max_fails", toml_edit::value(fails));
                                }
                            }
                            Some(("fail_timeout", value)) => {
                                passive.insert("fail_duration", toml_edit::value(duration(value)));
                            }
                            None if parameter == "backup" => backup = true,
                            None if parameter == "down" => {
                                self.out.warn(line, format!("{parameter} server {address}"));
                                skip = true;
                            }
                            _ => self.out.warn(line, format!("server parameter {parameter}")),
                        }
                    }
                    if skip {
                        continue;
                    }
                    if weight.is_none() && !backup {
                        backends.push(address);
                        continue;
                    }
                    let mut backend = InlineTable::new();
                    backend.insert("address", Value::from(address));
                    if let Some(weight) = weight {
                        backend.insert("weight", Value::from(weight));
                    }
                    if backup {
                        backend.insert("backup", Value::from(true));
                    }
                    backends.push(backend);
                }
                ("least_conn", []) => {
                    pool.insert("policy", toml_edit::value("least_conn"));
                }
                ("ip_hash", []) => {
                    pool.insert("policy", toml_edit::value("ip_hash"));
                }
                ("random", []) => {
                    pool.insert("policy", toml_edit::value("random"));
                }
                ("random", [two, ..]) if two == "two" => {
                    pool.insert("policy", toml_edit::value("random_choose"));
                    pool.insert("choose", toml_edit::value(2));
                }
                ("hash", [key, ..]) => self.hash(key, line, &mut pool),
                ("keepalive", [connections]) => match connections.parse::<i64>() {
                    Ok(connections) => {
                        pool.insert(
                            "keepalive_idle_conns_per_host",
                            toml_edit::value(connections),
                        );
                    }
                    Err(_) => self.out.warn(line, "keepalive"),
                },
                ("keepalive_timeout", [timeout]) => {
                    pool.insert("keepalive", toml_edit::value(duration(timeout)));
                }
                ("zone", _) => {}
                (name, _) => self.out.warn(line, format!("upstream directive {name}")),
            }
        }
        if backends.is_empty() {
            self.out
                .warn(upstream.line, format!("upstream {name} has no server"));
            return;
        }
        pool.insert("backends", toml_edit::value(backends));
        if !passive.is_empty() {
            pool.insert("passive", Item::Table(passive));
        }
        let pool_name: String = self.out.pool_name(name);
        self.pools.insert(name.clone(), pool_name.clone());
        self.out.pools.push((pool_name, pool));
    }

    fn hash(&mut self, key: &str, line: usize, pool: &mut Table) {
        let (policy, policy_key): (&str, Option<String>) = match key {
            "$request_uri" | "$uri" => ("uri_hash", None),
            "$remote_addr" | "$binary_remote_addr" => ("ip_hash", None),
            key => match (key.strip_prefix("$http_"), key.strip_prefix("$arg_")) {
                (Some(header), _) => ("header", Some(header.replace('_', "-"))),
                (_, Some(argument)) => ("query", Some(argument.to_owned())),
                _ => {
                    self.out.warn(line, format!("hash {key}"));
                    return;
                }
            },
        };
        pool.insert("policy", toml_edit::value(policy));
        if let Some(policy_key) = policy_key {
            pool.insert("key", toml_edit::value(policy_key));
        }
    }

    fn http_server(&mut self, server: &Directive, parent: &Context) {
        let mut context: Context = parent.clone();
        self.settings(server.children(), &mut context);
        let mut listens: Vec<(String, bool)> = Vec::new();
        let mut hosts: Vec<String> = Vec::new();
        // `$server_name` in a `return` may come before `server_name`.
        for directive in server.children().iter().filter(|d| d.name == "server_name") {
            self.server_names(directive, &mut hosts);
        }
        let lost_name: Option<&Directive> = server.children().iter().find(|directive| {
            directive.name == "server_name"
                && directive
                    .args
                    .iter()
                    .any(|name| !["", "_"].contains(&name.as_str()))
        });
        if hosts.is_empty()
            && let Some(directive) = lost_name
            && self.out.refuse(
                directive.line,
                "without its names, the server answers to any",
            )
        {
            return;
        }
        let mut certificate: Option<&String> = None;
        let mut key: Option<&String> = None;
        let mut answer: Option<Table> = None;
        let mut locations: Vec<Location> = Vec::new();

        self.locations = server
            .children()
            .iter()
            .filter(|directive| directive.name == "location")
            .filter_map(|location| kind(&location.args))
            .map(|(kind, path)| (kind, path.clone()))
            .collect();
        for directive in server.children() {
            let line: usize = directive.line;
            let args: &[String] = &directive.args;
            match (directive.name.as_str(), args) {
                ("listen", [address, flags @ ..]) => {
                    let tls: bool = flags.iter().any(|flag| flag == "ssl");
                    if let Some(listen) = self.listen(address, flags, line) {
                        listens.push((listen, tls));
                    }
                }
                ("server_name", _) => {}
                ("ssl_certificate", [path]) => certificate = Some(path),
                ("ssl_certificate_key", [path]) => key = Some(path),
                ("return", args) => {
                    let mut route = Table::new();
                    self.return_action(args, line, hosts.first(), &mut route);
                    answer.get_or_insert(route);
                }
                ("location", _) => {
                    let is_known: bool =
                        self.location(directive, &context, hosts.first(), &mut locations);
                    context.is_refused |= !is_known;
                }
                _ if is_setting(directive) => {}
                (name, _) => self.out.warn(line, format!("directive {name}")),
            }
        }

        let mut routes: Vec<Table> = match answer {
            // A `return` outside of locations answers every request.
            Some(route) => vec![route],
            None if context.is_refused => {
                let mut route = Table::new();
                guard::deny(&mut route);
                vec![route]
            }
            None => ordered(locations),
        };
        let has_catch_all: bool = routes
            .iter()
            .any(|route| ["path", "uri"].iter().all(|key| !route.contains_key(key)));
        if !has_catch_all && let Some(root) = &context.root {
            let mut route = Table::new();
            let mut serve: InlineTable = serve(root, &context);
            self.try_files(&context, (Kind::Prefix, ""), &mut serve);
            route.insert("serve", toml_edit::value(serve));
            let route: Table = self.finish(route, &context, /* proxied= */ false, server.line);
            routes.push(route);
        }
        if routes.is_empty() {
            self.out
                .warn(server.line, "server with nothing rxh can serve");
            return;
        }
        if listens.is_empty() {
            listens.push((String::from("0.0.0.0:80"), false));
        }

        let tls: Option<Item> = match (certificate, key) {
            (Some(cert), Some(key)) => {
                let mut files = InlineTable::new();
                files.insert("cert", Value::from(cert.as_str()));
                files.insert("key", Value::from(key.as_str()));
                Some(toml_edit::value(files))
            }
            _ if !hosts.is_empty() => Some(toml_edit::value("auto")),
            _ => None,
        };
        for tls_listen in [false, true] {
            let addresses: Vec<String> = listens
                .iter()
                .filter(|(_, tls)| *tls == tls_listen)
                .map(|(address, _)| address.clone())
                .collect();
            if addresses.is_empty() {
                continue;
            }
            let mut table = Table::new();
            table.insert("listen", output::one_or_many(&addresses));
            if !hosts.is_empty() {
                table.insert("host", output::one_or_many(&hosts));
            }
            if tls_listen {
                match &tls {
                    Some(tls) => {
                        if tls.as_str() == Some("auto") {
                            self.out.warn(
                                server.line,
                                "ssl without ssl_certificate: certificates from [acme] instead",
                            );
                        }
                        table.insert("tls", tls.clone());
                    }
                    None => {
                        self.out
                            .warn(server.line, "ssl without certificates or server_name");
                        continue;
                    }
                }
                // nginx redirects only when told to, with its own server.
                table.insert("https_redirect", toml_edit::value(false));
            }
            if tls_listen {
                match self.client_auth(&context, server.line) {
                    Some(Some(auth)) => {
                        table.insert("client_auth", toml_edit::value(auth));
                    }
                    Some(None) => {}
                    None => continue,
                }
                if context.is_tls13 {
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

    /// The `client_auth` table of a server, if it asks for certificates;
    /// `None` (with a warning) for a server to leave out.
    fn client_auth(&mut self, context: &Context, line: usize) -> Option<Option<InlineTable>> {
        let ca: Option<&String> = context.client_ca.as_ref().or(context.trusted_ca.as_ref());
        let (mode, ca): (&str, Option<&String>) = match (context.verify_client.as_deref(), ca) {
            (None | Some("off"), _) => return Some(None),
            (Some("on"), Some(ca)) => ("require_and_verify", Some(ca)),
            (Some("optional"), Some(ca)) => ("verify_if_given", Some(ca)),
            (Some("optional_no_ca"), _) => ("request", None),
            (Some(mode), _) => {
                let message = format!("ssl_verify_client {mode} without ssl_client_certificate");
                return if self.out.refuse(line, message) {
                    None
                } else {
                    Some(None)
                };
            }
        };
        let mut auth = InlineTable::new();
        auth.insert("mode", Value::from(mode));
        if let Some(ca) = ca {
            auth.insert("ca", Value::from(ca.as_str()));
        }
        Some(Some(auth))
    }

    /// Adds the names of a `server_name` directive to `hosts`.
    fn server_names(&mut self, directive: &Directive, hosts: &mut Vec<String>) {
        for name in &directive.args {
            match name.as_str() {
                "" | "_" => {}
                name if name.starts_with('~') || name.ends_with(".*") => {
                    self.out.warn(directive.line, format!("server_name {name}"));
                }
                name => match name.strip_prefix('.') {
                    Some(domain) => {
                        hosts.push(domain.to_owned());
                        hosts.push(format!("*.{domain}"));
                    }
                    None => hosts.push(name.to_owned()),
                },
            }
        }
    }

    /// The `listen` address, `None` (with a warning) for unix sockets and
    /// QUIC.
    fn listen(&mut self, address: &str, flags: &[String], line: usize) -> Option<String> {
        for flag in flags {
            match flag.as_str() {
                "ssl" | "http2" | "default_server" | "default" | "reuseport" | "udp" => {}
                flag if flag.starts_with("backlog=") || flag.starts_with("ipv6only=") => {}
                flag => self.out.warn(line, format!("listen parameter {flag}")),
            }
        }
        if address.starts_with("unix:") || flags.iter().any(|flag| flag == "quic") {
            self.out.warn(line, format!("listen {address}"));
            return None;
        }
        let address: &str = address.strip_prefix("*:").unwrap_or(address);
        let address: String = match address.strip_prefix("localhost:") {
            Some(port) => format!("127.0.0.1:{port}"),
            None if address.parse::<u16>().is_ok() => format!("0.0.0.0:{address}"),
            None => output::with_port(address, 80),
        };
        Some(address)
    }

    /// Adds the routes of a `location` and those nested in it. False if it
    /// has access control and rxh cannot tell its requests from others.
    fn location(
        &mut self,
        location: &Directive,
        parent: &Context,
        server_name: Option<&String>,
        locations: &mut Vec<Location>,
    ) -> bool {
        let line: usize = location.line;
        let (kind, path): (Kind, &String) = match (kind(&location.args), &*location.args) {
            (Some(known), _) => known,
            // `~pattern` without a space.
            (None, [path]) if path.starts_with('~') => {
                return self.unknown_location(location);
            }
            // Named locations only get requests from other directives.
            (None, args) => {
                self.out.warn(
                    line,
                    format!("location {} (named location)", args.join(" ")),
                );
                return true;
            }
        };
        let paths: Vec<String> = match kind {
            Kind::Exact => vec![path.clone()],
            Kind::Prefix | Kind::OnlyPrefix => vec![format!("{path}*")],
            Kind::Regex => match regex_paths(path) {
                Some(paths) => paths,
                None => return self.unknown_location(location),
            },
        };
        let mut context: Context = parent.clone();
        self.settings(location.children(), &mut context);

        let mut route = Table::new();
        if path != "/" || kind == Kind::Exact {
            route.insert("path", output::one_or_many(&paths));
        }
        if location.args[0] == "~*" {
            route.insert("ignore_case", toml_edit::value(true));
        }
        let mut action: Option<&str> = None;
        for directive in location.children() {
            let line: usize = directive.line;
            let name: &str = &directive.name;
            if action.is_some()
                && (["proxy_pass", "return", "alias"].contains(&name)
                    || OTHER_BACKENDS.contains(&name))
            {
                // A `return` runs first, wherever it is.
                if name != "return" || action == Some("return") {
                    self.out.warn(line, format!("{name} after another action"));
                    continue;
                }
                let kept = ["path", "ignore_case"];
                route.retain(|key, _| kept.contains(&key));
            }
            match (name, directive.args.as_slice()) {
                ("proxy_pass", [url]) => {
                    match self.proxy_pass(url, kind, path, line, &mut route) {
                        Some(forward) => {
                            route.insert("forward", forward);
                        }
                        // nginx would not have looked at another location.
                        None => guard::deny(&mut route),
                    }
                    action = Some("proxy_pass");
                }
                ("return", args) => {
                    self.return_action(args, line, server_name, &mut route);
                    action = Some("return");
                }
                ("alias", _) if kind == Kind::Regex => {
                    self.out.warn(line, "alias in a regex location");
                    guard::deny(&mut route);
                    action = Some("alias");
                }
                ("alias", [root]) => {
                    if kind != Kind::Exact {
                        let mount: &str = path.trim_end_matches('/');
                        route.insert("uri", toml_edit::value(mount));
                    }
                    route.insert("serve", toml_edit::value(serve(root, &context)));
                    action = Some("alias");
                }
                ("internal", _) => {
                    // Not for clients, whatever else is in the block.
                    route.retain(|key, _| ["path", "ignore_case"].contains(&key));
                    guard::deny(&mut route);
                    action = Some("internal");
                    break;
                }
                (name, _) if OTHER_BACKENDS.contains(&name) => {
                    self.out
                        .warn(line, format!("{name}: answered with a plain 403"));
                    guard::deny(&mut route);
                    action = Some("other");
                }
                ("location", _) => {
                    if kind == Kind::Regex || directive.args[0].starts_with('~') {
                        if !self.unknown_location(directive) {
                            return false;
                        }
                    } else if !self.location(directive, &context, server_name, locations) {
                        return false;
                    }
                }
                ("proxy_connect_timeout" | "proxy_read_timeout" | "proxy_send_timeout", _) => {
                    self.out.warn(
                        line,
                        format!("{} (set timeouts on the pool)", directive.name),
                    );
                }
                _ if is_setting(directive) => {}
                (name, _) => self.out.warn(line, format!("directive {name}")),
            }
        }
        // Something else than the files under `root` answers.
        if (action.is_some() || context.root.is_none())
            && let Some((files, line)) = &context.try_files
        {
            self.out
                .warn(*line, format!("try_files {}", files.join(" ")));
        }
        if action.is_none() {
            match &context.root {
                Some(root) => {
                    let mut serve: InlineTable = serve(root, &context);
                    self.try_files(&context, (kind, path), &mut serve);
                    route.insert("serve", toml_edit::value(serve));
                }
                None => {
                    let is_denied: bool =
                        context.is_refused || context.rules.first() == Some(&(false, "all".into()));
                    if !is_denied {
                        self.out
                            .warn(line, format!("location {path} has nothing rxh can serve"));
                    }
                    guard::deny(&mut route);
                }
            }
        }
        let proxied: bool = action == Some("proxy_pass");
        // Files are looked up by whole segments below the mount.
        let is_split: bool = action == Some("alias")
            && route.contains_key("serve")
            && guard::splits_segments(&route, path)
            && !path.ends_with('/');
        let route: Table = self.finish(route, &context, proxied, line);
        locations.push(Location {
            kind,
            path: path.clone(),
            route,
        });
        if is_split {
            self.out.warn(
                line,
                format!("alias of paths that only start with {path}: answered with a plain 403"),
            );
            let mut route = Table::new();
            route.insert("path", output::one_or_many(&paths));
            guard::deny(&mut route);
            locations.push(Location {
                kind,
                path: path.clone(),
                route,
            });
        }
        true
    }

    /// Adds the `try_files` of the location `own` to its `serve` table, or
    /// reports one that leads to another location.
    fn try_files(&mut self, context: &Context, own: (Kind, &str), serve: &mut InlineTable) {
        let Some((files, line)) = &context.try_files else {
            return;
        };
        let last: &str = files.last().map_or("", String::as_str);
        // nginx looks for the location of the last one again.
        let converted = output::try_files(files, "$uri")
            .filter(|_| last == "=404" || self.leads_back(last, own));
        let Some(converted) = converted else {
            self.out
                .warn(*line, format!("try_files {}", files.join(" ")));
            return;
        };
        if files.iter().any(|file| file == "$uri") && !files.iter().any(|file| file == "$uri/") {
            self.out.warn(
                *line,
                format!(
                    "try_files {}: without $uri/ rxh also serves the index file of a directory \
                     asked for with its slash",
                    files.join(" ")
                ),
            );
        }
        serve.insert("try_files", Value::Array(output::strings(&converted)));
    }

    /// Whether nginx picks the location `own` of the server for `path`.
    fn leads_back(&self, path: &str, own: (Kind, &str)) -> bool {
        let (kind, own_path) = own;
        let is_listed = own_path.is_empty()
            || self
                .locations
                .iter()
                .any(|(other, text)| (*other, text.as_str()) == own);
        // A nested one, or one for other paths than its fallback.
        if !is_listed || kind == Kind::Regex || kind == Kind::Exact || !path.starts_with(own_path) {
            return false;
        }
        self.locations
            .iter()
            .filter(|(kind, text)| (*kind, text.as_str()) != own)
            .all(|(kind, text)| match kind {
                Kind::Exact => text != path,
                Kind::Prefix | Kind::OnlyPrefix => {
                    !path.starts_with(text) || text.len() < own_path.len()
                }
                // An unknown expression could match it.
                Kind::Regex => regex_paths(text).is_some_and(|patterns| {
                    !patterns.iter().any(|pattern| {
                        PathPattern::new(pattern).is_ok_and(|pattern| pattern.matches(path))
                    })
                }),
            })
    }

    /// Reports a `location` with a pattern rxh does not have. False if its
    /// requests must not reach another one.
    fn unknown_location(&mut self, location: &Directive) -> bool {
        let message = format!("location {} (regex)", location.args.join(" "));
        if protects(location) {
            return !self.out.refuse(location.line, message);
        }
        self.out.warn(location.line, message);
        true
    }

    /// The `forward` value of `proxy_pass`. What its URI does to the path
    /// goes in `route`.
    fn proxy_pass(
        &mut self,
        url: &str,
        kind: Kind,
        location: &str,
        line: usize,
        route: &mut Table,
    ) -> Option<Item> {
        if url.contains('$') {
            self.out
                .warn(line, format!("proxy_pass {url} with variables"));
            return None;
        }
        let Some((scheme, rest)) = url.split_once("://") else {
            self.out.warn(line, format!("proxy_pass {url}"));
            return None;
        };
        // `unix:/path.sock`, with `:/uri` after it or not.
        if let Some(socket) = rest.strip_prefix("unix:") {
            let (path, uri): (&str, Option<&str>) = match socket.split_once(':') {
                Some((path, uri)) => (path, Some(uri)),
                None => (socket, None),
            };
            if scheme == "https" {
                self.out.warn(line, format!("proxy_pass {url}"));
                return None;
            }
            self.forwarded_uri(uri, kind, location, line, route);
            return Some(toml_edit::value(format!("unix/{path}")));
        }
        let (authority, uri): (&str, Option<&str>) = match rest.find('/') {
            Some(slash) => (&rest[..slash], Some(&rest[slash..])),
            None => (rest, None),
        };
        self.forwarded_uri(uri, kind, location, line, route);
        if let Some(pool) = self.pools.get(authority) {
            if scheme == "https" {
                self.out.warn(
                    line,
                    format!("https to upstream {authority}: use https:// backends"),
                );
            }
            return Some(toml_edit::value(format!("@{pool}")));
        }
        let address: String = match scheme {
            "https" => format!("https://{authority}"),
            _ => output::with_port(authority, 80),
        };
        Some(toml_edit::value(address))
    }

    /// nginx puts the URI of `proxy_pass` in place of the text of `location`.
    /// That is the same as whole segments when both end with a slash.
    fn forwarded_uri(
        &mut self,
        uri: Option<&str>,
        kind: Kind,
        location: &str,
        line: usize,
        route: &mut Table,
    ) {
        let Some(uri) = uri else {
            return;
        };
        let is_plain = !uri.contains(['?', '#', '{', '}']);
        if kind == Kind::Exact && is_plain {
            route.insert("rewrite", toml_edit::value(uri));
            return;
        }
        let (prefix, target) = (location.strip_suffix('/'), uri.strip_suffix('/'));
        if let (Some(prefix), Some(target)) = (prefix, target)
            && is_plain
            && (prefix.is_empty() || guard::is_plain_prefix(prefix))
        {
            if !prefix.is_empty() {
                route.insert("strip_prefix", toml_edit::value(prefix));
            }
            if !target.is_empty() {
                route.insert("rewrite", toml_edit::value(format!("{target}{{path}}")));
            }
            return;
        }
        self.out.warn(
            line,
            format!("URI {uri} of proxy_pass: rxh forwards the request path unchanged"),
        );
    }

    /// `return CODE URL` or `return URL` as a redirect. Other responses
    /// become a `403`, so that no other route answers.
    fn return_action(
        &mut self,
        args: &[String],
        line: usize,
        server_name: Option<&String>,
        route: &mut Table,
    ) {
        let redirect: Option<(i64, &String)> = match args {
            [code, target] => match code.parse::<i64>() {
                Ok(status @ (301 | 302 | 303 | 307 | 308)) => Some((status, target)),
                _ => None,
            },
            [target] if target.starts_with("http://") || target.starts_with("https://") => {
                Some((302, target))
            }
            _ => None,
        };
        let Some((status, target)) = redirect else {
            if args != ["403"] {
                self.out.warn(
                    line,
                    format!("return {}: answered with a plain 403", args.join(" ")),
                );
            }
            guard::deny(route);
            return;
        };
        let Some(target) = self.variables(target, line, server_name) else {
            guard::deny(route);
            return;
        };
        let value: Value = if status == 302 {
            Value::from(target)
        } else {
            let mut redirect = InlineTable::new();
            redirect.insert("to", Value::from(target));
            redirect.insert("status", Value::from(status));
            Value::InlineTable(redirect)
        };
        route.insert("redirect", Item::Value(value));
    }

    /// `text` with nginx variables as RXH placeholders, `None` (with a
    /// warning) when one has no equivalent.
    fn variables(
        &mut self,
        text: &str,
        line: usize,
        server_name: Option<&String>,
    ) -> Option<String> {
        let mut result = String::new();
        let mut rest: &str = text;
        while let Some(dollar) = rest.find('$') {
            result.push_str(&rest[..dollar]);
            let after: &str = &rest[dollar + 1..];
            let (name, length): (&str, usize) = match after.strip_prefix('{') {
                Some(braced) => match braced.find('}') {
                    Some(end) => (&braced[..end], end + 2),
                    None => (braced, braced.len() + 1),
                },
                None => {
                    let end: usize = after
                        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .unwrap_or(after.len());
                    (&after[..end], end)
                }
            };
            let replacement: String = match (name, server_name) {
                ("host" | "http_host", _) => String::from("{host}"),
                ("request_uri", _) => String::from("{uri}"),
                ("uri" | "document_uri", _) => String::from("{path}"),
                ("args" | "query_string", _) => String::from("{query}"),
                ("server_name", Some(server_name)) => server_name.clone(),
                _ => {
                    self.out.warn(line, format!("variable ${name} in {text}"));
                    return None;
                }
            };
            result.push_str(&replacement);
            rest = &after[length..];
        }
        result.push_str(rest);
        Some(result)
    }

    /// nginx sizes (`10m`, `512k`) as RXH sizes; `None` for `0`, unlimited.
    fn size(&mut self, size: &str, line: usize) -> Option<String> {
        let (number, unit): (&str, &str) = match size.char_indices().last() {
            Some((index, unit)) if unit.is_ascii_alphabetic() => (&size[..index], &size[index..]),
            _ => (size, ""),
        };
        let unit: &str = match unit.to_ascii_lowercase().as_str() {
            "" => "",
            "k" => "KiB",
            "m" => "MiB",
            "g" => "GiB",
            _ => {
                self.out.warn(line, format!("size {size}"));
                return None;
            }
        };
        match number.parse::<u64>() {
            Ok(0) => None,
            Ok(number) => Some(format!("{number}{unit}")),
            Err(_) => {
                self.out.warn(line, format!("size {size}"));
                None
            }
        }
    }

    /// Settings of the enclosing blocks that apply to every route.
    fn finish(&mut self, mut route: Table, context: &Context, proxied: bool, line: usize) -> Table {
        // Already refused for everybody.
        if route.contains_key("ip_deny") {
            return route;
        }
        if !self.protect(&mut route, context, line) {
            for key in [
                "forward",
                "serve",
                "uri",
                "strip_prefix",
                "rewrite",
                "basic_auth",
            ] {
                route.remove(key);
            }
            guard::deny(&mut route);
            return route;
        }
        if context.gzip && !route.contains_key("redirect") {
            route.insert("encode", toml_edit::value(Array::from_iter(["gzip"])));
        }
        if let Some(size) = &context.max_body_size {
            let mut request = InlineTable::new();
            request.insert("max_body_size", Value::from(size.as_str()));
            route.insert("request", toml_edit::value(request));
        }
        if proxied {
            context.request.apply(&mut route, "request");
        }
        context.response.apply(&mut route, "response");
        route
    }

    /// Adds the access control of `context` to `route`; false if the route
    /// has to be refused instead.
    fn protect(&mut self, route: &mut Table, context: &Context, line: usize) -> bool {
        if context.is_refused {
            return false;
        }
        if !self.addresses(route, context, line) {
            return false;
        }
        let Some(realm) = &context.realm else {
            return true;
        };
        let Some(users) = self.users(context.user_file.as_deref(), line) else {
            return !self.out.refuse(line, "auth_basic without users for rxh");
        };
        let mut auth = InlineTable::new();
        auth.insert("realm", Value::from(realm.as_str()));
        auth.insert("users", Value::InlineTable(users));
        route.insert("basic_auth", toml_edit::value(auth));
        true
    }

    /// Adds `allow` and `deny` to a route or a server; false if they cannot
    /// be converted. In nginx the first rule for an address decides, in rxh
    /// a deny always wins: that refuses more, never less.
    fn addresses(&mut self, table: &mut Table, context: &Context, line: usize) -> bool {
        if context.rules.is_empty() {
            return true;
        }
        if self.has_real_ip {
            return !self
                .out
                .refuse(line, "allow and deny with the address of set_real_ip_from");
        }
        let end: Option<usize> = context
            .rules
            .iter()
            .position(|(_, address)| address == "all");
        let is_open: bool = end.is_none_or(|end| context.rules[end].0);
        let rules: &[(bool, String)] = &context.rules[..end.unwrap_or(context.rules.len())];
        // Nobody connects from a unix socket here.
        let rules: Vec<&(bool, String)> = rules
            .iter()
            .filter(|(_, address)| address != "unix:")
            .collect();
        let mut allow: Vec<String> = Vec::new();
        let mut deny: Vec<String> = Vec::new();
        for (index, (is_allowed, address)) in rules.iter().enumerate() {
            // An allow before the default allow, or a deny before the
            // default deny, changes nothing without another rule after it.
            if rules[index..].iter().all(|(other, _)| *other == is_open) {
                break;
            }
            if *is_allowed {
                allow.push(address.clone());
            } else {
                deny.push(address.clone());
            }
        }
        let is_mixed: bool = rules
            .iter()
            .position(|(is_allowed, _)| *is_allowed)
            .is_some_and(|first| rules[first..].iter().any(|(is_allowed, _)| !is_allowed));
        if is_mixed && !deny.is_empty() {
            self.out.warn(
                line,
                "allow before deny: rxh refuses an address that is in both",
            );
        }
        if is_open {
            allow.clear();
        } else if allow.is_empty() {
            deny = vec![String::from("0.0.0.0/0"), String::from("::/0")];
        }
        for (key, list) in [("ip_allow", &allow), ("ip_deny", &deny)] {
            if !list.is_empty() {
                table.insert(key, toml_edit::value(output::strings(list)));
            }
        }
        true
    }

    /// The users of an `auth_basic_user_file` whose password has a hash rxh
    /// knows, `None` (with a warning) without any.
    fn users(&mut self, file: Option<&str>, line: usize) -> Option<InlineTable> {
        let Some(file) = file else {
            self.out
                .warn(line, "auth_basic without auth_basic_user_file");
            return None;
        };
        let text: String = match fs::read_to_string(self.directory.join(file)) {
            Ok(text) => text,
            Err(err) => {
                self.out
                    .warn(line, format!("auth_basic_user_file {file}: {err}"));
                return None;
            }
        };
        let mut users = InlineTable::new();
        for entry in text.lines().map(str::trim) {
            if entry.is_empty() || entry.starts_with('#') {
                continue;
            }
            let mut fields = entry.split(':');
            let name: &str = fields.next().unwrap_or_default();
            match fields.next() {
                Some(hash) if hash.starts_with("$2") => {
                    users.insert(name, Value::from(hash));
                }
                _ => self.out.warn(
                    line,
                    format!("user {name} of {file}: only bcrypt hashes (htpasswd -B)"),
                ),
            }
        }
        (!users.is_empty()).then_some(users)
    }

    /// The `stream` block: TCP and UDP servers.
    fn stream(&mut self, directives: &[Directive]) {
        let mut context = Context::default();
        self.settings(directives, &mut context);
        for upstream in directives.iter().filter(|d| d.name == "upstream") {
            self.upstream(upstream);
        }
        for directive in directives {
            match directive.name.as_str() {
                "server" => self.stream_server(directive, &context),
                "upstream" => {}
                _ if is_setting(directive) => {}
                name => self
                    .out
                    .warn(directive.line, format!("stream directive {name}")),
            }
        }
    }

    fn stream_server(&mut self, server: &Directive, parent: &Context) {
        let mut context: Context = parent.clone();
        self.settings(server.children(), &mut context);
        let mut listens: Vec<(String, &str)> = Vec::new();
        let mut common = Table::new();
        let mut idle_timeout: Option<String> = None;
        let mut proxy_protocol_in = false;
        for directive in server.children() {
            let line: usize = directive.line;
            match (directive.name.as_str(), directive.args.as_slice()) {
                ("listen", [address, flags @ ..]) => {
                    let protocol: &str = if flags.iter().any(|flag| flag == "udp") {
                        "udp"
                    } else {
                        "tcp"
                    };
                    let flags: Vec<String> = flags
                        .iter()
                        .filter(|flag| {
                            let proxy_protocol: bool = *flag == "proxy_protocol";
                            proxy_protocol_in |= proxy_protocol;
                            !proxy_protocol
                        })
                        .cloned()
                        .collect();
                    if flags.iter().any(|flag| flag == "ssl") {
                        self.out
                            .warn(line, "listen ssl in stream (TLS is passed through)");
                    }
                    if let Some(listen) = self.listen(address, &flags, line) {
                        listens.push((listen, protocol));
                    }
                }
                ("proxy_pass", [target]) => {
                    let forward: String = match self.pools.get(target) {
                        Some(pool) => format!("@{pool}"),
                        None => match target.strip_prefix("unix:") {
                            Some(path) => format!("unix/{path}"),
                            None => output::with_port(target, 80),
                        },
                    };
                    common.insert("forward", toml_edit::value(forward));
                }
                ("proxy_protocol", [on]) if on == "on" => {
                    common.insert("proxy_protocol", toml_edit::value("v1"));
                }
                ("proxy_timeout", [timeout]) => idle_timeout = Some(duration(timeout)),
                _ if is_setting(directive) => {}
                (name, _) => self.out.warn(line, format!("stream directive {name}")),
            }
        }
        // rxh would pass the handshake through without looking at it.
        let asks: bool = context.verify_client.is_some_and(|mode| mode != "off");
        context.verify_client = None;
        if context.is_refused
            || asks && self.out.refuse(server.line, "ssl_verify_client in stream")
            || !self.addresses(&mut common, &context, server.line)
        {
            return;
        }
        if !common.contains_key("forward") || listens.is_empty() {
            self.out
                .warn(server.line, "stream server without listen or proxy_pass");
            return;
        }
        for protocol in ["tcp", "udp"] {
            let addresses: Vec<String> = listens
                .iter()
                .filter(|(_, listen_protocol)| *listen_protocol == protocol)
                .map(|(address, _)| address.clone())
                .collect();
            if addresses.is_empty() {
                continue;
            }
            let mut table = Table::new();
            table.insert("listen", output::one_or_many(&addresses));
            table.insert("protocol", toml_edit::value(protocol));
            for (key, item) in common.iter() {
                if protocol == "tcp" || key != "proxy_protocol" {
                    table.insert(key, item.clone());
                }
            }
            if proxy_protocol_in && protocol == "tcp" {
                table.insert("proxy_protocol_in", toml_edit::value(true));
            }
            if let Some(timeout) = &idle_timeout {
                let key: &str = if protocol == "udp" {
                    "udp_idle_timeout"
                } else {
                    "idle_timeout"
                };
                table.insert(key, toml_edit::value(timeout));
            }
            self.out.servers.push(Server {
                table,
                routes: Vec::new(),
            });
        }
    }
}

/// Whether a directive is one [`Adapter::settings`] reads or reports, or one
/// that needs no report.
fn is_setting(directive: &Directive) -> bool {
    let name: &str = &directive.name;
    let is_same: bool = directive
        .args
        .first()
        .is_some_and(|value| SAME_IN_RXH.contains(&(name, value.as_str())));
    IGNORED.contains(&name)
        || SETTINGS.contains(&name)
        || name.starts_with("gzip_")
        || is_same
        || is_unknown_check(directive)
}

/// Returns true for access control without an equivalent, or a directive
/// that may hold some.
fn is_unknown_check(directive: &Directive) -> bool {
    let name: &str = &directive.name;
    match name {
        "auth_basic" | "auth_basic_user_file" => false,
        "auth_request" => directive.args.first().is_some_and(|uri| uri != "off"),
        "if" => directive.children().iter().any(protects),
        "limit_except" | "valid_referers" | "ssl_crl" | "ssl_ocsp" | "js_access" => true,
        "include" => {
            let path: &str = directive.args.first().map_or("", String::as_str);
            let file: &str = path.rsplit('/').next().unwrap_or_default();
            !KNOWN_INCLUDES.contains(&file) && !path.contains("modules-enabled")
        }
        name => ["auth_", "access_by_", "secure_link", "modsecurity"]
            .iter()
            .any(|prefix| name.starts_with(prefix)),
    }
}

/// Returns true if a directive keeps requests from what another `location`
/// would answer.
fn protects(directive: &Directive) -> bool {
    match (directive.name.as_str(), directive.args.as_slice()) {
        ("deny" | "auth_basic" | "internal", _) => true,
        ("return", [code, ..]) => code.parse::<u16>().is_ok_and(|code| code >= 400),
        ("location", _) => directive.children().iter().any(protects),
        (name, _) => OTHER_BACKENDS.contains(&name) || is_unknown_check(directive),
    }
}

/// Returns true if a directive called `name` is anywhere in `directives`.
fn contains(directives: &[Directive], name: &str) -> bool {
    directives
        .iter()
        .any(|directive| directive.name == name || contains(directive.children(), name))
}

/// The routes in the order nginx chooses: exact names, then the longest
/// prefix if it is a `^~` one, then the regular expressions in file order,
/// then the longest prefix.
fn ordered(locations: Vec<Location>) -> Vec<Table> {
    let (regexes, mut others): (Vec<Location>, Vec<Location>) = locations
        .into_iter()
        .partition(|location| location.kind == Kind::Regex);
    others.sort_by_key(|location| (location.kind != Kind::Exact, Reverse(location.path.len())));
    let only_prefixes: Vec<String> = others
        .iter()
        .filter(|location| location.kind == Kind::OnlyPrefix)
        .map(|location| location.path.clone())
        .collect();
    let mut routes: Vec<Table> = Vec::new();
    let mut last: Vec<Table> = Vec::new();
    for location in others {
        let is_early: bool = location.kind != Kind::Prefix
            || only_prefixes
                .iter()
                .any(|path| location.path.starts_with(path));
        if !is_early {
            last.push(location.route);
            continue;
        }
        if location.kind == Kind::Prefix {
            // It goes before a shorter `^~`, but after its own regexes.
            let mut prefix = Table::new();
            let paths = Array::from_iter([format!("{}*", location.path)]);
            prefix.insert("path", toml_edit::value(paths));
            for regex in &regexes {
                let mut route: Table = regex.route.clone();
                let mut paths = Table::new();
                paths.insert("path", route["path"].clone());
                match guard::meet(&paths, &prefix) {
                    Meet::Some(both) => {
                        route.insert("path", both["path"].clone());
                        routes.push(route);
                    }
                    Meet::None => {}
                    Meet::Unknown => {
                        guard::deny(&mut prefix);
                        routes.push(prefix.clone());
                    }
                }
            }
        }
        routes.push(location.route);
    }
    routes.extend(regexes.into_iter().map(|location| location.route));
    routes.extend(last);
    routes
}

/// The path patterns for the regular expressions people use to pick paths by
/// their start, a part or the extension. `None` for any other.
fn regex_paths(regex: &str) -> Option<Vec<String>> {
    let (is_anchored, mut rest): (bool, &str) = match regex.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, regex),
    };
    let mut ends: &[&str] = &["*"];
    for end in ["(/|$)", "($|/)", "(?:/|$)", "(?:$|/)"] {
        if let Some(start) = rest.strip_suffix(end) {
            rest = start;
            ends = &["", "/*"];
        }
    }
    if let Some(start) = rest.strip_suffix('$')
        && !start.ends_with('\\')
    {
        rest = start;
        ends = &[""];
    }
    let mut paths: Vec<String> = vec![String::from(if is_anchored { "" } else { "*" })];
    // The alternatives of the group being read, and what came before it.
    let mut group: Option<(Vec<String>, Vec<String>)> = None;
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        let text: char = match c {
            '\\' => chars.next().filter(char::is_ascii_punctuation)?,
            '.' if chars.next_if_eq(&'*').is_some() => '*',
            '(' if group.is_none() => {
                if chars.next_if_eq(&'?').is_some() {
                    chars.next_if_eq(&':')?;
                }
                group = Some((paths.clone(), Vec::new()));
                continue;
            }
            '|' => {
                let (before, done) = group.as_mut()?;
                done.append(&mut paths);
                paths.clone_from(before);
                continue;
            }
            ')' => {
                let (_, mut done) = group.take()?;
                done.append(&mut paths);
                paths = done;
                // A group that repeats is not a list of names.
                if chars.peek().is_some_and(|next| "?*+{".contains(*next)) {
                    return None;
                }
                continue;
            }
            c if ".[]{}*+?^$(".contains(c) => return None,
            c => c,
        };
        if chars.peek().is_some_and(|next| "?*+{".contains(*next)) {
            return None;
        }
        // rxh has no pattern for a `*` in a path.
        if text == '*' && c != '.' {
            return None;
        }
        for path in &mut paths {
            path.push(text);
        }
    }
    if group.is_some() {
        return None;
    }
    let paths: Vec<String> = paths
        .iter()
        .flat_map(|path| ends.iter().map(move |end| format!("{path}{end}")))
        .map(|path| path.replace("**", "*"))
        .collect();
    paths
        .iter()
        .all(|path| path.starts_with(['/', '*']))
        .then_some(paths)
}

/// The kind and the path of a `location` with these arguments. `None` for a
/// named one, or a pattern written without a space after `~`.
fn kind(args: &[String]) -> Option<(Kind, &String)> {
    match args {
        [modifier, path] if modifier == "=" => Some((Kind::Exact, path)),
        [modifier, path] if modifier == "^~" => Some((Kind::OnlyPrefix, path)),
        [modifier, path] if ["~", "~*"].contains(&modifier.as_str()) => Some((Kind::Regex, path)),
        [path] if path.starts_with('/') => Some((Kind::Prefix, path)),
        _ => None,
    }
}

/// The file server table for `root`.
fn serve(root: &str, context: &Context) -> InlineTable {
    let mut serve = InlineTable::new();
    serve.insert("root", Value::from(root));
    serve.insert("browse", Value::from(context.browse));
    // nginx serves them, those a `location ~ /\.` refuses aside.
    serve.insert("dotfiles", Value::from(true));
    if !context.index.is_empty() {
        serve.insert("index", Value::Array(output::strings(&context.index)));
    }
    serve
}

/// nginx durations: a bare number is seconds.
fn duration(text: &str) -> String {
    if text.chars().all(|c| c.is_ascii_digit()) {
        format!("{text}s")
    } else {
        text.to_owned()
    }
}
