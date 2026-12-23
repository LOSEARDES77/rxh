//! Edits the configuration file in place, keeping comments and formatting.
//! Every change is validated as a whole before it is written.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use rxh_core::address;
use rxh_core::config::{Backend, Config, Policy};
use rxh_core::toml_error;
use serde::{Deserialize, Serialize};
use toml_edit::{
    Array, ArrayOfTables, DocumentMut, InlineTable, Item, RawString, Table, TableLike, TomlError,
    Value, value,
};

/// New pool definition.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolSpec {
    /// Load balancing policy, as written in `policy`.
    pub policy: String,
    /// Backend addresses.
    pub backends: Vec<String>,
    /// Hash key of the policies that take one.
    pub key: Option<String>,
    /// Attempts on other backends after a failure.
    pub retries: Option<u32>,
    /// URI of the active health check.
    pub health_uri: Option<String>,
    /// Interval of the active health check, as a duration.
    pub health_interval: Option<String>,
    /// How long passive health checks keep a failed backend out.
    pub fail_duration: Option<String>,
}

/// New service definition.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSpec {
    /// Listen addresses.
    pub listen: Vec<SocketAddr>,
    /// `http`, `tcp` or `udp`; `http` is left implicit.
    pub protocol: String,
    /// Forward targets: addresses or `@pool`.
    pub to: Vec<String>,
    /// Directory served as static files instead of forwarding.
    pub serve: Option<String>,
    /// Name of the service.
    pub name: Option<String>,
    /// Path the service matches.
    pub uri: Option<String>,
    /// Host names the service matches.
    pub host: Vec<String>,
}

/// A configuration file loaded for editing.
pub struct ConfigFile {
    path: PathBuf,
    /// The file `path` led to when it was opened, links followed: the one
    /// that is written.
    target: PathBuf,
    document: DocumentMut,
    /// Text on disk when opened, `None` if the file did not exist.
    original: Option<String>,
}

impl ConfigFile {
    /// Loads `path`. A missing file starts as an empty document.
    pub fn open(path: &Path) -> Result<Self, String> {
        let target = link_target(path)?;
        let original = match fs::read_to_string(&target) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        let document = parse(path, original.as_deref().unwrap_or_default())?;
        Ok(Self {
            path: path.to_owned(),
            target,
            document,
            original,
        })
    }

    /// Loads `path` for its whole text to be replaced: the document is empty
    /// when the file is not valid TOML.
    pub(crate) fn open_to_replace(path: &Path) -> Result<Self, String> {
        let target = link_target(path)?;
        let text =
            fs::read_to_string(&target).map_err(|err| format!("{}: {err}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            target,
            document: text.parse().unwrap_or_default(),
            original: Some(text),
        })
    }

    /// Whether the text on disk is not valid TOML.
    pub(crate) fn is_broken(&self) -> bool {
        let original = self.original.as_deref().unwrap_or_default();
        original.parse::<DocumentMut>().is_err()
    }

    #[cfg(test)]
    fn from_text(text: &str) -> Self {
        Self {
            path: PathBuf::from("test.toml"),
            target: PathBuf::from("test.toml"),
            document: text.parse().expect("valid TOML"),
            original: Some(text.to_owned()),
        }
    }

    /// Path of the file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The edited document as TOML text.
    pub fn text(&self) -> String {
        self.document.to_string()
    }

    /// Text on disk when the file was opened, `None` if it did not exist.
    pub fn original(&self) -> Option<&str> {
        self.original.as_deref()
    }

    /// The edited document.
    pub fn document(&self) -> &DocumentMut {
        &self.document
    }

    /// The edited document, for changes the methods of this type do not cover.
    pub fn document_mut(&mut self) -> &mut DocumentMut {
        &mut self.document
    }

    /// Replaces the whole document with `text`. On a parse error the document
    /// is left unchanged and the error names the file.
    pub fn set_text(&mut self, text: &str) -> Result<(), String> {
        self.document = parse(&self.path, text)?;
        Ok(())
    }

    /// True if `[upstream.NAME]` is defined in this file.
    pub fn defines_pool(&self, name: &str) -> bool {
        self.document
            .get("upstream")
            .and_then(|upstreams| upstreams.get(name))
            .is_some_and(Item::is_table_like)
    }

    /// Entries of the top level `include` list.
    pub fn includes(&self) -> Vec<String> {
        self.document
            .get("include")
            .and_then(Item::as_array)
            .map(|include| {
                include
                    .iter()
                    .filter_map(|entry| entry.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Appends `path` to the top level `include` list unless it is there.
    pub fn add_include(&mut self, path: &str) -> Result<(), String> {
        let include = self
            .document
            .entry("include")
            .or_insert_with(|| value(Array::new()))
            .as_array_mut()
            .ok_or("`include` is not an array")?;
        if !include.iter().any(|entry| entry.as_str() == Some(path)) {
            include.push(path);
        }
        Ok(())
    }

    fn pool_mut(&mut self, pool: &str) -> Result<&mut dyn TableLike, String> {
        self.document
            .get_mut("upstream")
            .and_then(|upstreams| upstreams.get_mut(pool))
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| {
                format!(
                    "pool {pool} is not defined in {}; create it with `rxh pool add {pool}`",
                    self.path.display()
                )
            })
    }

    /// Appends a backend to `[upstream.POOL].backends`.
    pub fn add_backend(&mut self, pool: &str, backend: &Backend) -> Result<(), String> {
        let Backend {
            address,
            weight,
            backup,
        } = backend;
        let table = self.pool_mut(pool)?;
        let key = if table.contains_key("to") {
            "to"
        } else {
            "backends"
        };
        let backends = table
            .entry(key)
            .or_insert_with(|| value(Array::new()))
            .as_array_mut()
            .ok_or_else(|| format!("upstream.{pool}.{key} is not an array"))?;

        if backends
            .iter()
            .any(|backend| backend_address(backend) == Some(address.as_str()))
        {
            return Err(format!("{address} is already in pool {pool}"));
        }

        if *weight == 1 && !backup {
            backends.push(address.as_str());
        } else {
            let mut entry = InlineTable::new();
            entry.insert("address", address.as_str().into());
            if *weight != 1 {
                entry.insert("weight", i64::from(*weight).into());
            }
            if *backup {
                entry.insert("backup", true.into());
            }
            backends.push(entry);
        }
        Ok(())
    }

    /// Removes a backend from `[upstream.POOL].backends`.
    pub fn remove_backend(&mut self, pool: &str, address: &str) -> Result<(), String> {
        let table = self.pool_mut(pool)?;
        for key in ["backends", "to"] {
            let Some(backends) = table.get_mut(key).and_then(Item::as_array_mut) else {
                continue;
            };
            let found = backends
                .iter()
                .position(|backend| backend_address(backend) == Some(address));
            if let Some(index) = found {
                remove_line(backends, index);
                return Ok(());
            }
        }
        Err(format!("{address} is not in pool {pool}"))
    }

    /// Adds an `[upstream.NAME]` table.
    pub fn add_pool(&mut self, name: &str, spec: &PoolSpec) -> Result<(), String> {
        spec.policy.parse::<Policy>()?;

        let upstreams = self
            .document
            .entry("upstream")
            .or_insert_with(|| {
                let mut table = Table::new();
                table.set_implicit(true);
                Item::Table(table)
            })
            .as_table_mut()
            .ok_or("`upstream` is not a table")?;

        if upstreams.contains_key(name) {
            return Err(format!("pool {name} already exists"));
        }

        let mut pool = Table::new();
        pool.insert("policy", value(spec.policy.as_str()));
        if let Some(key) = &spec.key {
            pool.insert("key", value(key.as_str()));
        }
        if let Some(retries) = spec.retries {
            pool.insert("retries", value(i64::from(retries)));
        }
        let backends: Array = spec.backends.iter().map(String::as_str).collect();
        pool.insert("backends", value(backends));

        if spec.health_uri.is_some() || spec.health_interval.is_some() {
            let mut health = Table::new();
            if let Some(uri) = &spec.health_uri {
                health.insert("uri", value(uri.as_str()));
            }
            if let Some(interval) = &spec.health_interval {
                health.insert("interval", value(interval.as_str()));
            }
            pool.insert("health", Item::Table(health));
        }
        if let Some(fail_duration) = &spec.fail_duration {
            let mut passive = Table::new();
            passive.insert("fail_duration", value(fail_duration.as_str()));
            pool.insert("passive", Item::Table(passive));
        }

        upstreams.insert(name, Item::Table(pool));
        Ok(())
    }

    /// Deletes an `[upstream.NAME]` table.
    pub fn remove_pool(&mut self, name: &str) -> Result<(), String> {
        let upstreams = self
            .document
            .get_mut("upstream")
            .and_then(Item::as_table_mut)
            .ok_or("no pools defined")?;
        upstreams
            .remove(name)
            .ok_or_else(|| format!("pool {name} is not defined"))?;
        Ok(())
    }

    /// Appends a `[[server]]`.
    pub fn add_service(&mut self, spec: &ServiceSpec) -> Result<(), String> {
        let mut server = Table::new();

        if let Some(name) = &spec.name {
            server.insert("name", value(name.as_str()));
        }
        let listen: Vec<String> = spec.listen.iter().map(ToString::to_string).collect();
        server.insert("listen", strings(&listen));
        if spec.protocol != "http" {
            server.insert("protocol", value(&spec.protocol));
        }
        match spec.host.as_slice() {
            [] => {}
            [host] => {
                server.insert("host", value(host.as_str()));
            }
            hosts => {
                server.insert("host", strings(hosts));
            }
        }
        if let Some(uri) = &spec.uri {
            server.insert("uri", value(uri.as_str()));
        }
        match (&spec.serve, spec.to.as_slice()) {
            (Some(root), []) => {
                server.insert("serve", value(root.as_str()));
            }
            (None, []) => return Err(String::from("a service needs --to or --serve")),
            (None, targets) => {
                server.insert("forward", strings(targets));
            }
            (Some(_), _) => return Err(String::from("use either --to or --serve")),
        }

        let servers = self
            .document
            .entry("server")
            .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .ok_or("`server` is not an array of tables")?;
        servers.push(server);
        Ok(())
    }

    /// Removes the services `wanted` takes and returns what each is called.
    fn remove_services(&mut self, wanted: &ServiceFilter<'_>) -> Vec<String> {
        let servers = self.document.get_mut("server");
        let Some(servers) = servers.and_then(Item::as_array_of_tables_mut) else {
            return Vec::new();
        };
        let mut removed: Vec<String> = Vec::new();
        servers.retain(|server| {
            let is_wanted = wanted.takes(server);
            if is_wanted {
                removed.push(service_label(server));
            }
            !is_wanted
        });
        removed
    }
}

/// `text`, of the file at `path`. The error names both the file and the
/// place, and never quotes the text: it can hold secrets.
pub(crate) fn parse(path: &Path, text: &str) -> Result<DocumentMut, String> {
    text.parse().map_err(|err: TomlError| {
        let reason = toml_error::describe(text, err.span(), err.message());
        format!("{}: {reason}", path.display())
    })
}

/// Why [`try_save_all`] did not save.
#[derive(Debug)]
#[must_use]
pub enum SaveError {
    /// The configuration would not be valid with the change. Every file is
    /// as it was.
    Invalid(String),
    /// A file could not be written, or could not be put back.
    Io(String),
}

/// Writes the edited `files`, then loads the whole configuration starting at
/// `main` (includes merged) to validate it. If that fails every file goes
/// back to what it was and the error is returned. A file that cannot be
/// written stops the save before validation; the error names it.
pub fn save_all(files: &[&ConfigFile], main: &Path) -> Result<Config, String> {
    try_save_all(files, main).map_err(|err| match err {
        SaveError::Invalid(message) | SaveError::Io(message) => message,
    })
}

/// [`save_all`] with an error that tells an invalid configuration from a
/// file system failure.
pub fn try_save_all(files: &[&ConfigFile], main: &Path) -> Result<Config, SaveError> {
    // Topmost directory each new file needs, removed again on rollback.
    let created_directories: Vec<PathBuf> = files
        .iter()
        .filter(|file| file.original.is_none())
        .filter_map(|file| {
            let mut missing = None;
            for ancestor in file.path.ancestors().skip(1) {
                if ancestor.as_os_str().is_empty() || ancestor.exists() {
                    break;
                }
                missing = Some(ancestor.to_owned());
            }
            missing
        })
        .collect();

    // The text was read from one file and must not replace another.
    for file in files {
        if link_target(&file.path).as_ref() != Ok(&file.target) {
            return Err(SaveError::Io(format!(
                "{} points to another file since it was read, nothing was changed: try again",
                file.path.display()
            )));
        }
    }

    // Files before this index were replaced and are the ones to put back.
    let mut written: usize = 0;
    let mut unwritable: Option<String> = None;
    for file in files {
        if let Err(err) = write_atomically(&file.target, &file.document.to_string()) {
            unwritable = Some(format!(
                "the configuration file {} cannot be written, nothing was changed: {err}",
                file.path.display()
            ));
            break;
        }
        written += 1;
    }
    let (mut message, is_invalid) = match unwritable {
        Some(message) => (message, false),
        None => match crate::load_config(main) {
            Ok(config) => return Ok(config),
            Err(err) => (
                format!("the change would break the configuration: {err}"),
                true,
            ),
        },
    };

    let mut failures: Vec<String> = Vec::new();
    if let Err(err) = restore(&files[..written]) {
        failures.push(err);
    }
    for directory in created_directories {
        if let Err(err) = fs::remove_dir_all(&directory)
            && err.kind() != io::ErrorKind::NotFound
        {
            failures.push(format!("{}: {err}", directory.display()));
        }
    }

    if !failures.is_empty() {
        message.push_str(&format!(
            "\nrollback failed, check these files by hand: {}",
            failures.join("; ")
        ));
    }
    Err(if is_invalid && failures.is_empty() {
        SaveError::Invalid(message)
    } else {
        SaveError::Io(message)
    })
}

/// Writes every file back to the text it had when opened, and removes the
/// files that did not exist then. Tries every file even after a failure; the
/// error lists each file that could not be restored.
pub fn restore(files: &[&ConfigFile]) -> Result<(), String> {
    let mut failures: Vec<String> = Vec::new();
    for file in files {
        let restored = match &file.original {
            Some(text) => write_atomically(&file.target, text),
            None => match fs::remove_file(&file.target) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => {
                    Err(format!("{}: {err}", file.path.display()))
                }
                _ => Ok(()),
            },
        };
        if let Err(err) = restored {
            failures.push(err);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// The file `path` leads to, `path` itself when nothing is there. Fails for
/// a link to nothing: a file renamed to `path` would replace the link.
fn link_target(path: &Path) -> Result<PathBuf, String> {
    match fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(_) if !path.is_symlink() => Ok(path.to_owned()),
        Err(err) => Err(format!("the link {}: {err}", path.display())),
    }
}

/// Replaces `path` with `text` through a temporary file and a rename, so a
/// reader sees the old text or the new one. The text is on disk before the
/// rename: a power loss cannot leave an empty file under the name.
pub(crate) fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    // A link stays a link: the file it points to is the one replaced.
    let path = &link_target(path)?;
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory).map_err(|err| format!("{}: {err}", directory.display()))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    write_like(&temporary, path, text).map_err(|err| format!("{}: {err}", temporary.display()))?;
    fs::rename(&temporary, path).map_err(|err| format!("{}: {err}", path.display()))?;
    // The rename is durable once the directory is; the file is already in
    // place, so a failure here is not a failed save.
    #[cfg(unix)]
    if let Some(directory) = path.parent()
        && let Ok(directory) = fs::File::open(directory)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Writes `text` to the new file `temporary`, which gets the mode and, when
/// the process may give it, the owner of `like`. Without `like` only the
/// owner can read it: a configuration file can hold secrets. The file is
/// private before anything is written to it.
#[cfg(unix)]
fn write_like(temporary: &Path, like: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{self as unix_fs, MetadataExt, OpenOptionsExt, PermissionsExt};

    // One left by a process that died would keep its own mode.
    match fs::remove_file(temporary) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temporary)?;
    if let Ok(metadata) = fs::metadata(like) {
        // Only root can give a file away; the mode is what protects it.
        let _ = unix_fs::fchown(&file, Some(metadata.uid()), Some(metadata.gid()));
        file.set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o7777))?;
    }
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(not(unix))]
fn write_like(temporary: &Path, _like: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;

    let mut file = fs::File::create(temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Value as a string when there is one entry, as an array otherwise.
fn strings(values: &[String]) -> Item {
    match values {
        [single] => value(single.as_str()),
        many => value(many.iter().map(String::as_str).collect::<Array>()),
    }
}

/// Removes element `index` of `array` with the comment at the end of its
/// line, which toml_edit keeps in the prefix of the next element, or in the
/// trailing text of the array after the last one.
fn remove_line(array: &mut Array, index: usize) {
    let text = |raw: Option<&RawString>| {
        raw.and_then(RawString::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let removed = text(array.remove(index).decor().prefix());
    // An element that shares its line with the previous one leaves the
    // layout alone.
    let Some(line_start) = removed.rfind('\n') else {
        return;
    };
    match array.get_mut(index) {
        Some(next) => {
            let prefix = text(next.decor().prefix());
            let joined = match prefix.find('\n') {
                Some(line_end) => format!("{}{}", &removed[..=line_start], &prefix[line_end + 1..]),
                // The next element was on the line of the removed one: it
                // takes its place.
                None => removed,
            };
            next.decor_mut().set_prefix(joined);
        }
        None => {
            let trailing = text(Some(array.trailing()));
            if let Some(line_end) = trailing.find('\n') {
                let joined = format!("{}{}", &removed[..=line_start], &trailing[line_end + 1..]);
                array.set_trailing(joined);
            }
        }
    }
}

fn backend_address(backend: &Value) -> Option<&str> {
    match backend {
        Value::String(address) => Some(address.value()),
        Value::InlineTable(table) => table.get("address").and_then(Value::as_str),
        _ => None,
    }
}

/// Which services [`Edit::RemoveService`] is about.
struct ServiceFilter<'a> {
    service: &'a str,
    name: Option<&'a str>,
    host: Option<&'a str>,
}

impl ServiceFilter<'_> {
    fn takes(&self, server: &Table) -> bool {
        service_matches(server, self.service)
            && self
                .name
                .is_none_or(|name| server.get("name").and_then(Item::as_str) == Some(name))
            && self.host.is_none_or(|host| {
                let mut hosts = hosts_of(server).into_iter();
                hosts.any(|other| other.eq_ignore_ascii_case(host))
            })
    }
}

/// The names in the `host` of `server`.
fn hosts_of(server: &Table) -> Vec<&str> {
    match server.get("host").and_then(Item::as_value) {
        Some(Value::String(host)) => vec![host.value()],
        Some(Value::Array(hosts)) => hosts.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// What to call `server` in a list: its name and its hosts.
fn service_label(server: &Table) -> String {
    let hosts = hosts_of(server).join(", ");
    match server.get("name").and_then(Item::as_str) {
        Some(name) if hosts.is_empty() => name.to_owned(),
        Some(name) => format!("{name} (host {hosts})"),
        None if hosts.is_empty() => String::from("one without name or host"),
        None => format!("host {hosts}"),
    }
}

fn service_matches(server: &Table, service: &str) -> bool {
    if server.get("name").and_then(Item::as_str) == Some(service) {
        return true;
    }
    // `:8080` and `0.0.0.0:8080` are the same address.
    let wanted = address::parse_listen(service).ok();
    let is_service = |listen: &str| {
        listen == service || (wanted.is_some() && address::parse_listen(listen).ok() == wanted)
    };
    match server.get("listen").and_then(Item::as_value) {
        Some(Value::String(listen)) => is_service(listen.value()),
        Some(Value::Array(listen)) => listen.iter().filter_map(Value::as_str).any(is_service),
        _ => false,
    }
}

/// A change of `rxh pool`, `rxh service` or `rxh upstream`. The CLI sends it
/// to the daemon (`POST /config/edit`), which may write files the user of
/// the CLI cannot, or applies it itself when no daemon runs.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    /// Adds a backend to the pool, in the file that defines it.
    AddBackend {
        /// Name of the pool.
        pool: String,
        /// Address of the backend.
        address: String,
        /// Weight of the backend.
        weight: u32,
        /// Whether the backend is only used while no other one can be. Left
        /// out when it is not, for daemons that do not know the key.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        backup: bool,
    },
    /// Removes a backend from the pool, in the file that defines it.
    RemoveBackend {
        /// Name of the pool.
        pool: String,
        /// Address of the backend.
        address: String,
    },
    /// Adds a pool to the main file, or to `file`.
    AddPool {
        /// Name of the pool.
        name: String,
        /// The pool.
        spec: PoolSpec,
        /// File to write instead of the main one, see [`WriteTarget`].
        #[serde(default)]
        file: Option<PathBuf>,
    },
    /// Removes a pool from the file that defines it.
    RemovePool {
        /// Name of the pool.
        name: String,
    },
    /// Adds a service to the main file, or to `file`.
    AddService {
        /// The service.
        spec: ServiceSpec,
        /// File to write instead of the main one, see [`WriteTarget`].
        #[serde(default)]
        file: Option<PathBuf>,
    },
    /// Removes the service named or listening on `service`, whatever file it
    /// is in. When there are several nothing is removed, unless `all`.
    RemoveService {
        /// Name or listen address.
        service: String,
        /// Only the one with this name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Only the one with this name in its `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        /// Every service that matches.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
    },
}

impl Edit {
    /// Applies the change to the configuration that starts at `main` and
    /// saves it, validated as a whole. Answers what was done, for the user.
    pub fn apply(&self, main: &Path) -> Result<String, SaveError> {
        self.save(main).map(|(message, _)| message)
    }

    /// [`Edit::apply`] that also returns the files written, for [`restore`].
    pub(crate) fn save(&self, main: &Path) -> Result<(String, Vec<ConfigFile>), SaveError> {
        let invalid = SaveError::Invalid;
        match self {
            Self::AddBackend {
                pool,
                address,
                weight,
                backup,
            } => {
                let mut file = file_defining_pool(main, pool).map_err(invalid)?;
                let backend = Backend {
                    address: address.clone(),
                    weight: *weight,
                    backup: *backup,
                };
                file.add_backend(pool, &backend).map_err(invalid)?;
                try_save_all(&[&file], main)?;
                let message = format!(
                    "Saved {address} to pool {pool} in {}",
                    file.path().display()
                );
                Ok((message, vec![file]))
            }
            Self::RemoveBackend { pool, address } => {
                let mut file = file_defining_pool(main, pool).map_err(invalid)?;
                file.remove_backend(pool, address).map_err(invalid)?;
                try_save_all(&[&file], main)?;
                let message = format!(
                    "Removed {address} from pool {pool} in {}",
                    file.path().display()
                );
                Ok((message, vec![file]))
            }
            Self::AddPool { name, spec, file } => {
                let mut write = WriteTarget::open(main, file.as_deref()).map_err(invalid)?;
                write.target.add_pool(name, spec).map_err(invalid)?;
                write.save()?;
                let message = format!(
                    "Created pool {name} in {}. Use it with `forward = \"@{name}\"`",
                    write.target.path().display()
                );
                Ok((message, write.into_files()))
            }
            Self::RemovePool { name } => {
                let mut file = file_defining_pool(main, name).map_err(invalid)?;
                file.remove_pool(name).map_err(invalid)?;
                try_save_all(&[&file], main)?;
                let message = format!("Deleted pool {name} from {}", file.path().display());
                Ok((message, vec![file]))
            }
            Self::AddService { spec, file } => {
                let mut write = WriteTarget::open(main, file.as_deref()).map_err(invalid)?;
                write.target.add_service(spec).map_err(invalid)?;
                write.save()?;
                let message = format!("Added service to {}", write.target.path().display());
                Ok((message, write.into_files()))
            }
            Self::RemoveService {
                service,
                name,
                host,
                all,
            } => {
                let wanted = ServiceFilter {
                    service,
                    name: name.as_deref(),
                    host: host.as_deref(),
                };
                let mut files: Vec<ConfigFile> = Vec::new();
                let mut removed: Vec<String> = Vec::new();
                for path in config_files(main).map_err(invalid)? {
                    let mut file = ConfigFile::open(&path).map_err(invalid)?;
                    let found = file.remove_services(&wanted);
                    if !found.is_empty() {
                        removed.extend(found);
                        files.push(file);
                    }
                }
                if removed.is_empty() {
                    let narrowed = if name.is_some() || host.is_some() {
                        " has that name and host"
                    } else {
                        ""
                    };
                    return Err(invalid(format!(
                        "no service named or listening on {service}{narrowed}"
                    )));
                }
                let count = removed.len();
                if count > 1 && !all {
                    return Err(invalid(format!(
                        "{count} services match {service}, nothing was removed:\n  {}\nPick one \
                         with --name NAME or --host NAME, or remove them all with --all",
                        removed.join("\n  ")
                    )));
                }
                let edited: Vec<&ConfigFile> = files.iter().collect();
                try_save_all(&edited, main)?;
                let paths: Vec<String> = files
                    .iter()
                    .map(|file| file.path().display().to_string())
                    .collect();
                let message = format!(
                    "Removed {count} service(s) from {}: {}",
                    paths.join(", "),
                    removed.join("; ")
                );
                Ok((message, files))
            }
        }
    }
}

/// The main file followed by the files it includes. Just the main file when
/// it does not exist yet.
pub fn config_files(main: &Path) -> Result<Vec<PathBuf>, String> {
    if !main.exists() {
        return Ok(vec![main.to_owned()]);
    }
    crate::config_files(main).map_err(|err| err.to_string())
}

/// The file that defines pool `name`.
fn file_defining_pool(main: &Path, name: &str) -> Result<ConfigFile, String> {
    for path in config_files(main)? {
        let file = ConfigFile::open(&path)?;
        if file.defines_pool(name) {
            return Ok(file);
        }
    }
    Err(format!(
        "pool {name} is not defined in {} or its included files; create it with `rxh pool add {name}`",
        main.display()
    ))
}

/// Where a new pool or service is written: the main file, or another file
/// (`--file`), relative to the directory of the main one, which is added to
/// its `include` when no entry covers it yet.
struct WriteTarget {
    main: PathBuf,
    target: ConfigFile,
    /// The main file with a new `include` entry, when `file` is not
    /// covered by it yet.
    main_file: Option<ConfigFile>,
}

impl WriteTarget {
    fn open(main: &Path, file: Option<&Path>) -> Result<Self, String> {
        let Some(file) = file else {
            return Ok(Self {
                main: main.to_owned(),
                target: ConfigFile::open(main)?,
                main_file: None,
            });
        };
        let directory = main.parent().unwrap_or(Path::new(""));
        let path = directory.join(file);
        let canonical = |path: &Path| fs::canonicalize(path).unwrap_or(path.to_owned());
        let target = canonical(&path);
        if target == canonical(main) {
            return Self::open(main, None);
        }

        let mut main_file = None;
        let patterns = ConfigFile::open(main)?.includes();
        let covered = crate::include_covers(main, &patterns, &path)
            || config_files(main)?
                .iter()
                .any(|existing| canonical(existing) == target);
        if !covered {
            let base = canonical(if directory.as_os_str().is_empty() {
                Path::new(".")
            } else {
                directory
            });
            let entry = if file.is_absolute() {
                target.strip_prefix(&base).unwrap_or(file)
            } else {
                file
            };
            let mut main_edit = ConfigFile::open(main)?;
            main_edit.add_include(&entry.to_string_lossy())?;
            main_file = Some(main_edit);
        }
        Ok(Self {
            main: main.to_owned(),
            target: ConfigFile::open(&path)?,
            main_file,
        })
    }

    fn save(&self) -> Result<(), SaveError> {
        let mut files = vec![&self.target];
        files.extend(self.main_file.as_ref());
        try_save_all(&files, &self.main).map(|_| ())
    }

    fn into_files(self) -> Vec<ConfigFile> {
        std::iter::once(self.target).chain(self.main_file).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
# Main API pool. This comment must survive edits.
[upstream.api]
policy = "least_conn"
backends = ["127.0.0.1:8080"]

[[server]]
name = "web"
listen = "127.0.0.1:8000"
forward = "@api"
"#;

    #[test]
    fn backends_are_added_and_removed_keeping_comments() {
        let mut file = ConfigFile::from_text(BASE);
        file.add_backend("api", &Backend::new("127.0.0.1:8081"))
            .unwrap();
        file.add_backend(
            "api",
            &Backend {
                weight: 3,
                ..Backend::new("127.0.0.1:8082")
            },
        )
        .unwrap();
        assert!(
            file.add_backend("api", &Backend::new("127.0.0.1:8081"))
                .is_err()
        );
        assert!(
            file.add_backend("missing", &Backend::new("127.0.0.1:1"))
                .is_err()
        );

        let text = file.document.to_string();
        assert!(text.contains("This comment must survive edits."));
        let config = Config::from_toml(&text).unwrap();
        let backends = &config.upstreams["api"].backends;
        assert_eq!(backends.len(), 3);
        assert_eq!(backends[2].weight, 3);

        file.remove_backend("api", "127.0.0.1:8082").unwrap();
        assert!(file.remove_backend("api", "127.0.0.1:8082").is_err());
        let config = Config::from_toml(&file.document.to_string()).unwrap();
        assert_eq!(config.upstreams["api"].backends.len(), 2);
    }

    #[test]
    fn removed_backends_take_their_comment_along() {
        let mut file = ConfigFile::from_text(
            "[upstream.api]\n\
             backends = [\n  \"127.0.0.1:39011\", # first\n  # spare: \"127.0.0.1:39019\",\n  \
             \"127.0.0.1:39012\", # second\n  \"127.0.0.1:39013\", # last\n]\n\
             [upstream.flat]\nbackends = [\"a:1\", \"b:1\", \"c:1\"]\n",
        );
        file.remove_backend("api", "127.0.0.1:39011").unwrap();
        file.remove_backend("api", "127.0.0.1:39013").unwrap();
        file.remove_backend("flat", "b:1").unwrap();
        assert_eq!(
            file.document.to_string(),
            "[upstream.api]\n\
             backends = [\n  # spare: \"127.0.0.1:39019\",\n  \"127.0.0.1:39012\", # second\n]\n\
             [upstream.flat]\nbackends = [\"a:1\", \"c:1\"]\n"
        );
        file.remove_backend("api", "127.0.0.1:39012").unwrap();
        assert_eq!(
            file.document.to_string(),
            "[upstream.api]\n\
             backends = [\n  # spare: \"127.0.0.1:39019\",\n]\n\
             [upstream.flat]\nbackends = [\"a:1\", \"c:1\"]\n"
        );
    }

    #[test]
    fn inline_table_pools_are_edited_in_place() {
        let mut file = ConfigFile::from_text(
            "upstream.inl = { backends = [\"127.0.0.1:1\"] }\n\
             upstream.dot.backends = [\"127.0.0.1:2\"]\n",
        );
        assert!(file.defines_pool("inl") && file.defines_pool("dot"));
        file.add_backend(
            "inl",
            &Backend {
                weight: 2,
                ..Backend::new("127.0.0.1:3")
            },
        )
        .unwrap();
        file.add_backend("dot", &Backend::new("127.0.0.1:4"))
            .unwrap();
        file.remove_backend("inl", "127.0.0.1:1").unwrap();
        assert_eq!(
            file.document.to_string(),
            "upstream.inl = { backends = [{ address = \"127.0.0.1:3\", weight = 2 }] }\n\
             upstream.dot.backends = [\"127.0.0.1:2\", \"127.0.0.1:4\"]\n"
        );
        assert!(file.add_pool("inl", &pool_spec("127.0.0.1:5")).is_err());
    }

    #[test]
    fn pools_and_services_round_trip() {
        let mut file = ConfigFile::from_text(BASE);
        file.add_pool(
            "db",
            &PoolSpec {
                policy: String::from("ip_hash"),
                backends: vec![String::from("10.0.0.1:5432")],
                health_interval: Some(String::from("5s")),
                fail_duration: Some(String::from("30s")),
                ..PoolSpec::default()
            },
        )
        .unwrap();
        assert!(
            file.add_pool(
                "db",
                &PoolSpec {
                    policy: "random".into(),
                    ..PoolSpec::default()
                }
            )
            .is_err()
        );
        assert!(
            file.add_pool(
                "x",
                &PoolSpec {
                    policy: "nope".into(),
                    ..PoolSpec::default()
                }
            )
            .is_err()
        );

        file.add_service(&ServiceSpec {
            listen: vec!["127.0.0.1:5432".parse().unwrap()],
            protocol: String::from("tcp"),
            to: vec![String::from("@db")],
            name: Some(String::from("postgres")),
            ..ServiceSpec::default()
        })
        .unwrap();

        let text = file.document.to_string();
        let config = Config::from_toml(&text).unwrap_or_else(|err| panic!("{err}\n{text}"));
        assert_eq!(config.servers.len(), 2);
        assert!(config.upstreams["db"].health.is_some());
        assert!(
            !text.contains("[upstream]\n"),
            "parent table must stay implicit:\n{text}"
        );

        assert_eq!(remove_service(&mut file, "postgres"), ["postgres"]);
        assert_eq!(remove_service(&mut file, "127.0.0.1:8000"), ["web"]);
        file.remove_pool("db").unwrap();
        assert!(file.remove_pool("db").is_err());
    }

    fn remove_service(file: &mut ConfigFile, service: &str) -> Vec<String> {
        file.remove_services(&ServiceFilter {
            service,
            name: None,
            host: None,
        })
    }

    fn removal(service: &str) -> Edit {
        Edit::RemoveService {
            service: service.to_owned(),
            name: None,
            host: None,
            all: false,
        }
    }

    #[test]
    fn several_virtual_hosts_are_only_removed_when_told_which() {
        let directory = tempfile::tempdir().unwrap();
        let main = directory.path().join("rxh.toml");
        let other = directory.path().join("more.toml");
        let server = |rest: &str| {
            format!("[[server]]\nlisten = \"127.0.0.1:8000\"\nserve = \"/srv\"\n{rest}\n")
        };
        let text = format!(
            "include = [\"more.toml\"]\n{}{}",
            server("name = \"web\"\nhost = \"web.test\""),
            server("host = [\"a.test\", \"b.test\"]"),
        );
        let included = server("name = \"api\"\nhost = \"api.test\"");
        fs::write(&main, &text).unwrap();
        fs::write(&other, &included).unwrap();
        let read = |path: &Path| fs::read_to_string(path).unwrap();

        let err = removal("127.0.0.1:8000").apply(&main).expect_err("three");
        assert_eq!(
            saved_message(err),
            "3 services match 127.0.0.1:8000, nothing was removed:\n  web (host web.test)\n  \
             host a.test, b.test\n  api (host api.test)\nPick one with --name NAME or --host NAME, \
             or remove them all with --all"
        );
        assert_eq!((read(&main), read(&other)), (text, included));

        let picked = |name: Option<&str>, host: Option<&str>, all: bool| Edit::RemoveService {
            service: String::from("127.0.0.1:8000"),
            name: name.map(str::to_owned),
            host: host.map(str::to_owned),
            all,
        };
        let err = picked(Some("nope"), None, false)
            .apply(&main)
            .expect_err("no such name");
        assert!(saved_message(err).contains("has that name and host"));
        let by_host = picked(None, Some("B.test"), false).apply(&main);
        let message = by_host.map_err(saved_message).expect("one host");
        assert!(message.ends_with(": host a.test, b.test"), "{message}");
        let all = picked(None, None, true).apply(&main);
        let message = all.map_err(saved_message).expect("the rest, of both files");
        assert!(
            message.starts_with("Removed 2 service(s) from "),
            "{message}"
        );
        assert!(!read(&main).contains("server") && !read(&other).contains("server"));
    }

    #[test]
    fn a_service_is_found_by_any_spelling_of_its_address() {
        let service = |listen: &str| format!("[[server]]\nlisten = {listen}\nserve = \"/srv\"\n");
        for (listen, wanted) in [
            ("\":8080\"", "0.0.0.0:8080"),
            ("[\"127.0.0.1:1\", \"0.0.0.0:8080\"]", ":8080"),
            ("\":8080\"", ":8080"),
        ] {
            let mut file = ConfigFile::from_text(&service(listen));
            assert_eq!(
                remove_service(&mut file, wanted).len(),
                1,
                "{listen} {wanted}"
            );
        }
        let mut file = ConfigFile::from_text(&service("\":8080\""));
        assert!(remove_service(&mut file, "127.0.0.1:8080").is_empty());
    }

    #[test]
    fn empty_file_gets_tables_created() {
        let mut file = ConfigFile::from_text("");
        file.add_pool(
            "api",
            &PoolSpec {
                policy: "random".into(),
                ..PoolSpec::default()
            },
        )
        .unwrap();
        file.add_service(&ServiceSpec {
            listen: vec!["127.0.0.1:9000".parse().unwrap()],
            protocol: String::from("http"),
            to: vec![String::from("@api")],
            ..ServiceSpec::default()
        })
        .unwrap();
        let text = file.document.to_string();
        Config::from_toml(&text).unwrap_or_else(|err| panic!("{err}\n{text}"));
    }

    #[test]
    fn restore_puts_back_the_text_and_removes_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("a.toml");
        fs::write(&existing, "a = 1").unwrap();
        let mut file = ConfigFile::open(&existing).unwrap();
        file.set_text("a = 2").unwrap();
        assert!(file.set_text("a = ").unwrap_err().contains("a.toml"));
        assert_eq!(file.original(), Some("a = 1"));
        fs::write(&existing, file.text()).unwrap();

        let missing = dir.path().join("new.toml");
        let new = ConfigFile::open(&missing).unwrap();
        assert_eq!(new.original(), None);
        fs::write(&missing, "b = 1").unwrap();

        restore(&[&file, &new]).unwrap();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "a = 1");
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_save_keeps_the_mode_of_the_file() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("rxh.toml");
        fs::write(&main, BASE).unwrap();
        // A temporary file left behind, readable by everybody.
        fs::write(dir.path().join("rxh.toml.tmp"), "stale").unwrap();

        for wanted in [0o600, 0o640] {
            fs::set_permissions(&main, fs::Permissions::from_mode(wanted)).unwrap();

            let mut file = ConfigFile::open(&main).unwrap();
            file.add_backend("api", &Backend::new("127.0.0.1:8081"))
                .unwrap();
            save_all(&[&file], &main).unwrap();
            assert_eq!(mode(&main), wanted, "after a save");
            assert!(fs::read_to_string(&main).unwrap().contains("8081"));

            let before = fs::read_to_string(&main).unwrap();
            let mut file = ConfigFile::open(&main).unwrap();
            file.set_text("[upstream.api]\npolicy = \"nope\"\n")
                .unwrap();
            save_all(&[&file], &main).unwrap_err();
            assert_eq!(mode(&main), wanted, "after a rejected save");
            assert_eq!(fs::read_to_string(&main).unwrap(), before);
            file.remove_backend("api", "127.0.0.1:8081").unwrap_err();
            fs::write(&main, BASE).unwrap();
        }

        let new = dir.path().join("new.toml");
        write_atomically(&new, "a = 1").unwrap();
        assert_eq!(mode(&new), 0o600, "a new file is private");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_moves_between_reading_and_saving_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (v1, v2) = (dir.path().join("v1.toml"), dir.path().join("v2.toml"));
        fs::write(&v1, BASE).unwrap();
        fs::write(&v2, "# v2\n").unwrap();
        let main = dir.path().join("rxh.toml");
        let point_to = |name: &str| {
            let _ = fs::remove_file(&main);
            std::os::unix::fs::symlink(name, &main).unwrap();
        };
        point_to("v1.toml");
        let mut file = ConfigFile::open(&main).unwrap();
        file.add_backend("api", &Backend::new("127.0.0.1:8081"))
            .unwrap();

        point_to("v2.toml");
        let err = save_all(&[&file], &main).unwrap_err();
        assert!(err.contains("points to another file"), "{err}");
        // Nor does putting the old text back touch the new file.
        fs::write(&v1, "broken").unwrap();
        restore(&[&file]).unwrap();
        assert_eq!(fs::read_to_string(&v1).unwrap(), BASE);
        assert_eq!(fs::read_to_string(&v2).unwrap(), "# v2\n");

        // A link to nothing is not replaced by a file.
        point_to("missing.toml");
        let err = ConfigFile::open(&main).err().expect("a dangling link");
        assert!(err.contains("the link "), "{err}");
        write_atomically(&main, "").unwrap_err();
        assert!(main.is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_save_through_a_symlink_writes_its_target() {
        use std::os::unix::fs::{self as unix_fs, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let target = real.join("rxh.toml");
        fs::write(&target, BASE).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let main = dir.path().join("rxh.toml");
        unix_fs::symlink("real/rxh.toml", &main).unwrap();
        let check = |when: &str| {
            assert!(
                fs::symlink_metadata(&main).unwrap().is_symlink(),
                "still a link {when}"
            );
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o640, "{when}");
            let names: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .chain(fs::read_dir(&real).unwrap())
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names.len(), 3, "no temporary file left {when}: {names:?}");
        };

        let mut file = ConfigFile::open(&main).unwrap();
        file.add_backend("api", &Backend::new("127.0.0.1:8081"))
            .unwrap();
        save_all(&[&file], &main).unwrap();
        check("after a save");
        let saved = fs::read_to_string(&target).unwrap();
        assert!(saved.contains("8081"), "{saved}");

        let mut file = ConfigFile::open(&main).unwrap();
        file.set_text("[upstream.api]\npolicy = \"nope\"\n")
            .unwrap();
        save_all(&[&file], &main).unwrap_err();
        check("after a rejected save");
        assert_eq!(fs::read_to_string(&target).unwrap(), saved);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_written_is_named_and_the_others_are_put_back() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("rxh.toml");
        let main_text = format!("include = [\"locked/*.toml\"]\n{BASE}");
        fs::write(&main, &main_text).unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let extra = locked.join("extra.toml");
        fs::write(&extra, "").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(locked.join("probe"), "").is_ok() {
            // Root writes anywhere: nothing to check.
            return;
        }

        let mut first = ConfigFile::open(&main).unwrap();
        first
            .add_backend("api", &Backend::new("127.0.0.1:8081"))
            .unwrap();
        let mut second = ConfigFile::open(&extra).unwrap();
        second.set_text("[upstream.other]\n").unwrap();
        let err = save_all(&[&first, &second], &main).unwrap_err();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let expected = format!(
            "the configuration file {} cannot be written, nothing was changed: ",
            extra.display()
        );
        assert!(err.starts_with(&expected), "{err}");
        assert!(err.contains("Permission denied"), "{err}");
        assert!(!err.contains("would break"), "{err}");
        assert!(!err.contains("rollback failed"), "{err}");
        assert_eq!(fs::read_to_string(&main).unwrap(), main_text);
        assert_eq!(fs::read_to_string(&extra).unwrap(), "");
    }

    #[test]
    fn service_hosts_are_written() {
        let mut file = ConfigFile::from_text("");
        file.add_service(&ServiceSpec {
            listen: vec!["127.0.0.1:9000".parse().unwrap()],
            protocol: String::from("http"),
            to: vec![String::from("a:1")],
            host: vec![String::from("a.test"), String::from("*.b.test")],
            ..ServiceSpec::default()
        })
        .unwrap();
        let text = file.document.to_string();
        let config = Config::from_toml(&text).unwrap_or_else(|err| panic!("{err}\n{text}"));
        assert_eq!(config.servers[0].host, ["a.test", "*.b.test"]);
    }

    fn pool_spec(backend: &str) -> PoolSpec {
        PoolSpec {
            policy: String::from("random"),
            backends: vec![backend.to_owned()],
            ..PoolSpec::default()
        }
    }

    fn saved_message(err: SaveError) -> String {
        match err {
            SaveError::Invalid(message) | SaveError::Io(message) => message,
        }
    }

    #[test]
    fn file_covered_by_a_glob_is_not_added_to_include() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        fs::write(&main, "include = [\"conf.d/*.toml\"]\n").expect("write");

        let mut write =
            WriteTarget::open(&main, Some(Path::new("conf.d/new.toml"))).expect("opens");
        assert!(write.main_file.is_none(), "covered by the glob");
        write
            .target
            .add_pool("api", &pool_spec("127.0.0.1:1"))
            .expect("adds");
        write.save().map_err(saved_message).expect("saves");
        assert_eq!(
            fs::read_to_string(&main).expect("read"),
            "include = [\"conf.d/*.toml\"]\n"
        );

        let write = WriteTarget::open(&main, Some(Path::new("other/new.toml"))).expect("opens");
        assert!(write.main_file.is_some(), "not covered");
    }

    #[test]
    fn failed_validation_restores_every_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        let main_text = "# keep me\ninclude = [\"conf.d/*.toml\"]\n";
        let api_text = "[upstream.api]\nbackends = [\"127.0.0.1:1\"]\n";
        fs::write(&main, main_text).expect("write");
        fs::create_dir(dir.path().join("conf.d")).expect("mkdir");
        fs::write(dir.path().join("conf.d/api.toml"), api_text).expect("write");

        // `api` is already defined in conf.d/api.toml, so the merge fails.
        let change = Edit::AddPool {
            name: String::from("api"),
            spec: pool_spec("127.0.0.1:2"),
            file: Some(PathBuf::from("extra/dup.toml")),
        };
        let err = change.apply(&main).expect_err("duplicate pool");
        assert!(matches!(err, SaveError::Invalid(_)), "{err:?}");
        let err = saved_message(err);
        assert!(err.contains("pool api"), "{err}");
        assert!(!err.contains("rollback failed"), "{err}");

        assert_eq!(fs::read_to_string(&main).expect("read"), main_text);
        assert_eq!(
            fs::read_to_string(dir.path().join("conf.d/api.toml")).expect("read"),
            api_text
        );
        assert!(
            !dir.path().join("extra").exists(),
            "created directory removed"
        );
    }

    #[test]
    fn missing_main_file_is_its_own_only_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("absent.toml");
        assert_eq!(config_files(&main).expect("no error"), [main.as_path()]);

        let Err(err) = file_defining_pool(&main, "api") else {
            panic!("no file defines pool api");
        };
        assert!(err.contains("pool api is not defined"), "{err}");
        assert!(err.contains("rxh pool add api"), "{err}");
    }

    #[test]
    fn file_pointing_at_the_main_file_needs_no_include() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        fs::write(&main, "").expect("write");

        let write = WriteTarget::open(&main, Some(Path::new("rxh.toml"))).expect("opens");
        assert!(write.main_file.is_none());
        assert_eq!(write.target.path(), main);
    }

    #[test]
    fn edits_travel_as_json_and_apply_to_the_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        fs::write(&main, "# kept\n").expect("write");

        // What the CLI sends is what the daemon reads.
        let sent = Edit::AddPool {
            name: String::from("api"),
            spec: pool_spec("127.0.0.1:1"),
            file: None,
        };
        let json = serde_json::to_value(&sent).expect("serializes");
        assert_eq!(json["op"], "add_pool");
        let received: Edit = serde_json::from_value(json).expect("deserializes");
        let message = received.apply(&main).map_err(saved_message).expect("saves");
        assert!(message.starts_with("Created pool api in "), "{message}");

        let service = Edit::AddService {
            spec: ServiceSpec {
                listen: vec!["127.0.0.1:8080".parse().unwrap()],
                protocol: String::from("http"),
                to: vec![String::from("@api")],
                name: Some(String::from("web")),
                ..ServiceSpec::default()
            },
            file: None,
        };
        service.apply(&main).map_err(saved_message).expect("saves");
        let backend = Edit::AddBackend {
            pool: String::from("api"),
            address: String::from("127.0.0.1:2"),
            weight: 3,
            backup: true,
        };
        backend.apply(&main).map_err(saved_message).expect("saves");

        let config = crate::load_config(&main).expect("valid");
        assert_eq!(config.upstreams["api"].backends.len(), 2);
        assert_eq!(config.servers[0].name.as_deref(), Some("web"));
        assert!(
            fs::read_to_string(&main).unwrap().contains("# kept\n"),
            "comments are kept"
        );

        let gone = removal("web");
        let message = gone.apply(&main).map_err(saved_message).expect("saves");
        assert!(
            message.starts_with("Removed 1 service(s) from "),
            "{message}"
        );
        let err = gone.apply(&main).expect_err("nothing left to remove");
        assert!(saved_message(err).contains("no service named or listening on web"));

        // An unknown operation or field is refused, not ignored.
        let unknown = serde_json::json!({ "op": "drop_everything" });
        assert!(serde_json::from_value::<Edit>(unknown).is_err());
        let extra = serde_json::json!({ "op": "remove_pool", "name": "api", "force": true });
        assert!(serde_json::from_value::<Edit>(extra).is_err());
    }
}
