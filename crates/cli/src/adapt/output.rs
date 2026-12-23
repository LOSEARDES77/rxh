//! The RXH configuration an adapter builds, and its TOML text.

use std::cmp::Reverse;

use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value};

use crate::adapt::guard;

/// Pools, servers and warnings collected while reading a foreign file.
#[derive(Default)]
pub(crate) struct Output {
    /// Top level keys, such as `grace_period`.
    pub top: Table,
    pub admin: Table,
    pub acme: Table,
    /// Named pools, `[upstream.NAME]`, in file order.
    pub pools: Vec<(String, Table)>,
    pub servers: Vec<Server>,
    /// What could not be converted, with the line it comes from.
    pub warnings: Vec<(usize, String)>,
    /// Leave open what loses its access control, instead of refusing it.
    pub allow_open: bool,
    /// Access control was lost: the conversion must not count as a success.
    pub is_unsafe: bool,
}

/// One `[[server]]` with its `[[server.match]]` routes.
#[derive(Clone, Default)]
pub(crate) struct Server {
    pub table: Table,
    pub routes: Vec<Table>,
}

impl Output {
    pub fn warn(&mut self, line: usize, message: impl AsRef<str>) {
        let warning: (usize, String) = (line, message.as_ref().to_owned());
        // A directive that ends up in several routes is reported once.
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    /// Reports access control that has no equivalent. Returns true if the
    /// caller has to refuse the requests it protects.
    #[must_use]
    pub fn refuse(&mut self, line: usize, message: impl AsRef<str>) -> bool {
        self.warn(line, format!("access control: {}", message.as_ref()));
        self.is_unsafe |= !self.allow_open;
        !self.allow_open
    }

    /// Orders the servers for rxh, which tries those of one address in file
    /// order: Caddy and nginx prefer exact names, then wildcards, longest
    /// first, then the servers without a name.
    pub fn sort_servers(&mut self) {
        let hosts = |server: &Server| -> Vec<String> {
            server
                .table
                .get("host")
                .map(guard::texts)
                .unwrap_or_default()
        };
        if self.servers.len() > 1 {
            // An exact name must also win over the wildcards of a server
            // that comes first for another of its names.
            let servers: Vec<Server> = std::mem::take(&mut self.servers);
            for server in servers {
                let (wild, exact): (Vec<String>, Vec<String>) = hosts(&server)
                    .into_iter()
                    .partition(|host| host.starts_with("*."));
                if wild.is_empty() || exact.is_empty() {
                    self.servers.push(server);
                    continue;
                }
                for names in [exact, wild] {
                    let mut part: Server = server.clone();
                    part.table.insert("host", one_or_many(&names));
                    self.servers.push(part);
                }
            }
        }
        self.servers.sort_by_key(|server| {
            let hosts: Vec<String> = hosts(server);
            let longest: usize = hosts.iter().map(String::len).max().unwrap_or(0);
            let is_wild: bool = hosts.iter().any(|host| host.starts_with("*."));
            // Exact names cannot shadow each other: they keep their order.
            let length: usize = if is_wild { longest } else { 0 };
            (hosts.is_empty(), is_wild, Reverse(length))
        });
        // A default server that only refuses requests is what rxh does for
        // unknown names anyway, and with TLS it could not come last.
        let addresses = |server: &Server| guard::texts(&server.table["listen"]);
        let named: Vec<String> = self
            .servers
            .iter()
            .filter(|server| !hosts(server).is_empty())
            .flat_map(addresses)
            .collect();
        self.servers.retain(|server| {
            !hosts(server).is_empty()
                || server.routes.is_empty()
                || !server.routes.iter().all(guard::is_denied)
                || !addresses(server)
                    .iter()
                    .all(|address| named.contains(address))
        });
    }

    /// `base`, or `base_2`, `base_3`... when a pool already has that name.
    pub fn pool_name(&self, base: &str) -> String {
        let base: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let taken = |name: &str| self.pools.iter().any(|(pool, _)| pool == name);
        if !taken(&base) {
            return base;
        }
        let mut index: usize = 2;
        while taken(&format!("{base}_{index}")) {
            index += 1;
        }
        format!("{base}_{index}")
    }

    /// The TOML document, with the warnings as comments at the top.
    pub fn to_toml(&self, source: &str) -> String {
        let mut document = DocumentMut::new();
        for (key, item) in self.top.iter() {
            document.insert(key, item.clone());
        }
        for (key, table) in [("admin", &self.admin), ("acme", &self.acme)] {
            if !table.is_empty() {
                document.insert(key, Item::Table(table.clone()));
            }
        }
        if !self.pools.is_empty() {
            let mut upstream = Table::new();
            upstream.set_implicit(true);
            for (name, pool) in &self.pools {
                upstream.insert(name, Item::Table(pool.clone()));
            }
            document.insert("upstream", Item::Table(upstream));
        }
        let mut servers = ArrayOfTables::new();
        for server in &self.servers {
            let mut table: Table = server.table.clone();
            if !server.routes.is_empty() {
                let routes: ArrayOfTables = server.routes.iter().cloned().collect();
                table.insert("match", Item::ArrayOfTables(routes));
            }
            servers.push(table);
        }
        if !servers.is_empty() {
            document.insert("server", Item::ArrayOfTables(servers));
        }

        let mut text = format!("# Converted from {source} by rxh adapt.\n");
        for (line, warning) in &self.warnings {
            text.push_str(&format!("# Not converted: line {line}: {warning}\n"));
        }
        text.push('\n');
        text.push_str(&document.to_string());
        crate::fmt::format(&text).expect("toml_edit writes valid TOML")
    }
}

/// Header rules of one side of a route (`request.headers` or
/// `response.headers`).
#[derive(Clone, Default)]
pub(crate) struct Headers {
    pub set: Vec<(String, String)>,
    pub add: Vec<(String, String)>,
    pub remove: Vec<String>,
    pub replace: Vec<(String, String, String)>,
}

impl Headers {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
            && self.add.is_empty()
            && self.remove.is_empty()
            && self.replace.is_empty()
    }

    /// Adds these rules to `route` as `side = { headers = { ... } }`.
    pub fn apply(&self, route: &mut Table, side: &str) {
        if self.is_empty() {
            return;
        }
        let mut headers = InlineTable::new();
        let pairs = |pairs: &[(String, String)]| -> InlineTable {
            pairs
                .iter()
                .map(|(name, value)| (name.as_str(), Value::from(value.as_str())))
                .collect()
        };
        if !self.remove.is_empty() {
            headers.insert("remove", Value::Array(strings(&self.remove)));
        }
        if !self.replace.is_empty() {
            let replace: InlineTable = self
                .replace
                .iter()
                .map(|(name, search, replace)| {
                    let rule: InlineTable = [("search", search), ("replace", replace)]
                        .into_iter()
                        .map(|(key, text)| (key, Value::from(text.as_str())))
                        .collect();
                    (name.as_str(), Value::InlineTable(rule))
                })
                .collect();
            headers.insert("replace", Value::InlineTable(replace));
        }
        if !self.set.is_empty() {
            headers.insert("set", Value::InlineTable(pairs(&self.set)));
        }
        if !self.add.is_empty() {
            headers.insert("add", Value::InlineTable(pairs(&self.add)));
        }
        let side = route
            .entry(side)
            .or_insert(toml_edit::value(InlineTable::new()))
            .as_inline_table_mut()
            .expect("request and response are inline tables");
        side.insert("headers", Value::InlineTable(headers));
    }
}

/// `files` of a `try_files` as the paths of `serve.try_files`, with `path` as
/// the placeholder for the path of the request. `None` for one rxh would look
/// for in another way.
pub(crate) fn try_files(files: &[String], path: &str) -> Option<Vec<String>> {
    // It answers 404 without being told.
    let files: &[String] = match files {
        [files @ .., last] if last == "=404" => files,
        files => files,
    };
    let converted = files.iter().map(|file| {
        let suffix: Option<&str> = file.strip_prefix(path);
        let text: &str = suffix.unwrap_or(file);
        let is_plain: bool = (suffix.is_some() || file.starts_with('/'))
            && !text.contains(['{', '}', '$', '?', '#', '*', '[', '\\'])
            && !text.split('/').any(|part| part == "..");
        is_plain.then(|| match suffix {
            Some(suffix) => format!("{{path}}{suffix}"),
            None => file.clone(),
        })
    });
    let converted: Option<Vec<String>> = converted.collect();
    converted.filter(|files| !files.is_empty())
}

/// A string for one item, an array for several.
pub(crate) fn one_or_many(items: &[String]) -> Item {
    match items {
        [item] => toml_edit::value(item.as_str()),
        _ => toml_edit::value(strings(items)),
    }
}

pub(crate) fn strings(items: &[String]) -> Array {
    items.iter().map(String::as_str).collect()
}

/// `address:port` for an upstream address without a port.
pub(crate) fn with_port(address: &str, port: u16) -> String {
    let host_start: usize = address.rfind(']').unwrap_or(0);
    // A placeholder such as `{env.BACKEND}` may hold the port.
    if address.contains("://")
        || address.starts_with("unix/")
        || address.contains('{')
        || address[host_start..].contains(':')
    {
        address.to_owned()
    } else {
        format!("{address}:{port}")
    }
}
