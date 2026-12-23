//! Long running process: loads the configuration, runs it, serves the admin
//! API and reloads without dropping connections.
//!
//! A reload builds a complete new generation (pools, listeners, health
//! checks) next to the running one. The new generation duplicates the TCP and
//! UDP sockets of the addresses that stay and binds the new ones, then the
//! old one stops accepting and drains its connections in the background. If
//! the configuration is invalid or an address cannot be bound, the old
//! generation keeps running untouched.

use std::collections::{BTreeMap, BTreeSet};
use std::env::VarError;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};

use rxh_core::config::{
    Admin, AdminListen, Catalog, CatalogKind, Config, ConfigError, Docker, IncludedConfig,
    Protocol, Runtime, Server, Tls,
};
use rxh_core::placeholder::{self, Lookup};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::access::{self, Store};
use crate::acme;
use crate::admin::{self, AdminState, Control, Current};
use crate::admin_guard::AdminGuard;
use crate::catalog;
use crate::cluster::{self, Cluster};
use crate::descriptors;
use crate::docker::{self, Container, Provider, Route};
use crate::error::Error;
use crate::http3::{self, Endpoints};
use crate::include;
use crate::log::{self, LogLevel, Logger};
use crate::master::{Listeners, Master, ServerInfo};
use crate::oidc;
use crate::per_core;
use crate::registry::Registry;
use crate::server;
use crate::session::Sessions;
use crate::systemd;
use crate::tls::{self, AdminTls};
use crate::tunnels;
use crate::upgrade::{self, Lease};

fn read_file(path: &Path) -> Result<String, Error> {
    Ok(std::fs::read_to_string(path)
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?)
}

/// Reads a configuration file and, when `expand` is true, replaces its
/// `{env.NAME}` and `{file.PATH}` placeholders. Relative secret file paths
/// start at the directory of `path`. `edited` is the text of a file that is
/// not written yet.
fn read_config(path: &Path, expand: bool, edited: Option<(&Path, &str)>) -> Result<String, Error> {
    let text = match edited {
        Some((file, text)) if file == path => text.to_owned(),
        _ => read_file(path)?,
    };
    if !expand {
        return Ok(text);
    }
    let base = path.parent().unwrap_or(Path::new(""));
    let expanded = placeholder::expand(&text, |lookup| match lookup {
        Lookup::Env(name) => std::env::var(name).map_err(|err| match err {
            VarError::NotPresent => format!("environment variable {name} is not set"),
            VarError::NotUnicode(_) => format!("environment variable {name} is not UTF-8"),
        }),
        Lookup::File(file) => {
            let file = base.join(file);
            // `echo secret > file` and most secret stores end the value with a newline.
            std::fs::read_to_string(&file)
                .map(|contents| contents.trim_end_matches(['\r', '\n']).to_owned())
                .map_err(|err| format!("{}: {err}", file.display()))
        }
    })
    .map_err(|err| ConfigError::Invalid(format!("{}: {err}", path.display())))?;
    Ok(expanded.into_owned())
}

/// Reads the main file and every file it includes, merged but not validated.
fn read_merged(
    path: &Path,
    expand: bool,
    edited: Option<(&Path, &str)>,
) -> Result<(Config, Vec<PathBuf>), Error> {
    let mut config = Config::parse(&read_config(path, expand, edited)?)?;
    let included = include::expand(path, &config.include)?;
    for file in &included {
        let part = IncludedConfig::from_toml(&read_config(file, expand, edited)?)
            .map_err(|err| ConfigError::Invalid(format!("{}: {err}", file.display())))?;
        config.merge(part, &file.display().to_string())?;
    }
    config.include.clear();
    let mut files = vec![path.to_owned()];
    files.extend(included);
    Ok((config, files))
}

/// Reads and validates a configuration file, following its `include` list.
/// Servers keep the order of the main file first, then the included files
/// sorted by path. The returned `include` list is empty, it is merged.
pub fn load_config(path: &Path) -> Result<Config, Error> {
    let (config, _) = read_merged(path, /* expand= */ true, None)?;
    config.validate()?;
    Ok(config)
}

/// The configuration at `path` as it would be with the text of one file
/// replaced, `edited`, which is not written. Merged but not validated.
pub(crate) fn preview_config(
    path: &Path,
    expand: bool,
    edited: Option<(&Path, &str)>,
) -> Result<Config, Error> {
    Ok(read_merged(path, expand, edited)?.0)
}

/// The main configuration file followed by the files it includes, sorted by
/// path. The files are parsed but the result is not validated, and
/// placeholders are not replaced, so the CLI can edit the files without the
/// secrets of the daemon.
pub fn config_files(path: &Path) -> Result<Vec<PathBuf>, Error> {
    Ok(read_merged(path, /* expand= */ false, None)?.1)
}

/// [`config_files`] of a configuration that does not load: the main file and
/// the files its `include` names, as far as that can be read.
pub(crate) fn files_to_repair(path: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut files = vec![path.to_owned()];
    let document: toml_edit::DocumentMut = read_file(path)?.parse().unwrap_or_default();
    let include: Vec<String> = document
        .get("include")
        .and_then(toml_edit::Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_owned))
        .collect();
    files.extend(include::expand(path, &include).unwrap_or_default());
    Ok(files)
}

/// Whether the `[admin]` table `next` of a reload differs in any key from
/// `in_force`, the one the admin API started with. None of its keys changes
/// in a running daemon.
pub(crate) fn admin_differs(next: &Admin, in_force: &Admin) -> bool {
    // As JSON, which holds every key of the table, the ones added later too.
    serde_json::to_value(next).ok() != serde_json::to_value(in_force).ok()
}

/// Daemon bound to a configuration file, or to a configuration without one.
#[derive(Debug, Clone)]
pub struct Daemon {
    source: Source,
    /// Gets one byte once every listener is bound, see
    /// [`Daemon::notify_ready`].
    ready: Option<Arc<std::fs::File>>,
}

#[derive(Debug, Clone)]
enum Source {
    File(PathBuf),
    Memory(Box<Config>),
}

/// One running configuration.
struct Generation {
    listeners: Vec<Listeners>,
    config: Arc<Config>,
    registry: Arc<Registry>,
    servers: Vec<ServerInfo>,
    /// The servers made from `routes`.
    provided: Arc<[Server]>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<(), Error>>,
    /// Health checks, DNS refreshes and the ACME manager.
    health_checks: JoinSet<()>,
    /// For the renewals the admin API asks for.
    acme: Option<acme::Manager>,
    /// Docker containers and catalog instances the pools were last
    /// synchronized with, sorted by source.
    containers: Vec<Container>,
    /// Docker routes the listeners were built for.
    routes: Vec<Route>,
    /// Containers, instances and pools that are not routed, already logged.
    ignored: Vec<String>,
    /// Whether provider routes are missing that may work later, without a
    /// change of the containers: an address is taken, for example.
    blocked: bool,
    /// The `[admin]` table the admin API started with, which the upstream
    /// connections are guarded against: a reload does not change it.
    admin: Admin,
    /// The cluster started with the first configuration: a reload does not
    /// change it either.
    cluster: Option<Arc<Cluster>>,
    /// Ends the DNS-01 orders of every generation, see [`acme::finish`].
    stopping: watch::Sender<bool>,
    /// Logger for operational JSON events.
    logger: Arc<Logger>,
}

/// UDP sockets of the running generation that the next one has no use for,
/// open to be bound next to (`SO_REUSEPORT`) until this is dropped: another
/// server, or HTTP/3, may take over their port on an address that overlaps.
/// Without `SO_REUSEPORT` (Windows) such a change needs a restart.
struct SharedUdp(Vec<Arc<UdpSocket>>);

impl SharedUdp {
    fn open(running: &[Listeners], next: &Config) -> Self {
        // A socket that stays must still conflict: two servers on
        // overlapping addresses would not start again after a restart.
        let kept: BTreeSet<&SocketAddr> = next
            .servers
            .iter()
            .filter(|server| server.protocol == Protocol::Udp)
            .flat_map(|server| &server.listen)
            .collect();
        let sockets = running
            .iter()
            .flat_map(|listeners| &listeners.udp)
            .filter(|(address, _)| !kept.contains(address))
            .filter_map(|(_, socket)| socket.upgrade())
            .collect();
        let shared = Self(sockets);
        shared.set(/* reuse_port= */ true);
        shared
    }

    fn set(&self, reuse_port: bool) {
        #[cfg(unix)]
        for socket in &self.0 {
            if let Err(err) = socket2::SockRef::from(&**socket).set_reuse_port(reuse_port) {
                warn!("Main => SO_REUSEPORT of a UDP socket not changed: {err}");
            }
        }
        #[cfg(not(unix))]
        let _ = reuse_port;
    }

    fn ports(&self) -> impl Iterator<Item = u16> {
        self.0
            .iter()
            .filter_map(|socket| Some(socket.local_addr().ok()?.port()))
    }
}

impl Drop for SharedUdp {
    fn drop(&mut self) {
        self.set(/* reuse_port= */ false);
    }
}

impl Generation {
    /// Starts `config` with routes to the Docker `containers`, and hands the
    /// new HTTP/3 connections of `endpoints` to it. Relative `[acme]` and
    /// `[geoip]` paths are joined to `base`. `admin` is the `[admin]` table in
    /// force, `cluster` the cluster the state is shared with, and `stopping`
    /// what ends the DNS-01 orders of the daemon.
    ///
    /// The generation that owns `running`, if any, is left as it was when
    /// this fails: every address is bound before anything is taken from it.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        config: Config,
        previous: Option<&Registry>,
        base: &Path,
        containers: Vec<Container>,
        endpoints: &Endpoints,
        admin: &Admin,
        cluster: Option<&Arc<Cluster>>,
        stopping: &watch::Sender<bool>,
        running: &[Listeners],
    ) -> Result<Self, Error> {
        // What runs has the implicit HTTP to HTTPS redirect servers and the
        // Docker routes; what the admin API shows and edits is the
        // configuration as written.
        let (mut effective, plan) = plan_free(&config, &containers, running);
        // The admin API that listens is the one of the first configuration,
        // whatever `[admin]` a reload brings: that is the one to keep the
        // upstream connections away from.
        effective.admin = admin.clone();
        if let Some(geoip) = &mut effective.geoip {
            geoip.database = base.join(&geoip.database);
        }
        // After the servers of the files, one for each route, and before the
        // redirects.
        let provided: Arc<[Server]> = effective
            .servers
            .iter()
            .skip(config.servers.len())
            .take(plan.routes.len())
            .cloned()
            .collect();
        let registry = Arc::new(Registry::build(&effective)?.with_cluster(cluster.cloned()));
        if let Some(cluster) = cluster {
            cluster.follow(&registry);
        }
        // Docker members first, so they keep their drain state too.
        plan.sync(&registry);
        if let Some(previous) = previous {
            registry.inherit(previous);
        }
        let mut running = running.to_vec();
        let shared_udp = SharedUdp::open(&running, &effective);
        if let Some(first) = running.first_mut() {
            first.shared_udp_ports = endpoints.ports();
            first.shared_udp_ports.extend(shared_udp.ports());
        }
        // The last step that can fail, before the listeners serve: a
        // generation that does not start leaves the QUIC endpoints to the
        // running one.
        let install = |servers: &[ServerInfo]| endpoints.install(&http3_listeners(servers));
        let (stop, stopped) = oneshot::channel::<()>();
        let (servers, listeners, acme, task) = match effective.runtime {
            Runtime::Shared => {
                let master =
                    Master::init_with_previous(&effective, Arc::clone(&registry), &running)?
                        .shutdown_on(async move {
                            let _ = stopped.await;
                        });
                let acme = acme::Manager::new(&effective, &master, base);
                let servers = master.servers();
                let listeners = master.live_listeners();
                install(&servers)?;
                (servers, listeners, acme, tokio::task::spawn(master.run()))
            }
            Runtime::PerCore => {
                // Its listeners already serve; on error, dropping `stop`
                // stops them.
                let started =
                    per_core::start(effective.clone(), &registry, base, stopped, &running).await?;
                install(&started.servers)?;
                (
                    started.servers,
                    started.tcp_listeners,
                    started.acme,
                    started.task,
                )
            }
        };
        drop(shared_udp);
        // The `udp` servers are bound: HTTP/3 leaves their ports to them.
        endpoints.release(&effective).await;
        // Health checks, the admin API and ACME stay on the calling runtime.
        let mut health_checks = registry.start_background_tasks();
        let acme = acme.map(|acme| acme.stopped_by(stopping.clone()));
        if let Some(acme) = acme.clone() {
            health_checks.spawn(acme.run());
        }
        let logger =
            Arc::new(Logger::new(&config.log).unwrap_or_else(|_| {
                Logger::new(&rxh_core::config::Log::default()).expect("stdout")
            }));

        Ok(Self {
            listeners,
            config: Arc::new(config),
            registry,
            servers,
            provided,
            stop: Some(stop),
            task,
            health_checks,
            acme,
            containers,
            routes: plan.routes,
            ignored: plan.ignored,
            blocked: plan.blocked,
            admin: admin.clone(),
            cluster: cluster.cloned(),
            stopping: stopping.clone(),
            logger,
        })
    }

    fn current(&self) -> Current {
        Current {
            config: Arc::clone(&self.config),
            registry: Arc::clone(&self.registry),
            servers: self.servers.clone(),
            provided: Arc::clone(&self.provided),
            acme: self.acme.clone(),
        }
    }

    /// Graceful stop, waiting for every connection.
    async fn stop(mut self) -> Result<(), Error> {
        self.health_checks.abort_all();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        match self.task.await {
            Ok(result) => result,
            Err(join_error) => Err(Error::Io(io::Error::other(join_error))),
        }
    }

    /// [`Generation::stop`] before the process exits: gives the tunnels of
    /// this and of earlier generations time too, and the DNS-01 orders to
    /// delete their records.
    async fn finish(self) -> Result<(), Error> {
        let grace = self.config.grace_period;
        let deadline = grace.and_then(|grace| tokio::time::Instant::now().checked_add(grace));
        let stopping = self.stopping.clone();
        let (stopped, ()) = tokio::join!(self.stop(), acme::finish(&stopping, deadline));
        tunnels::finish(deadline).await;
        stopped
    }
}

enum Event {
    Reload,
    /// `watch = true` noticed an edit; the watcher already took it in.
    Watch,
    /// Hot binary upgrade, from `SIGUSR2` or from the admin API, which gets
    /// the outcome.
    Upgrade(Option<oneshot::Sender<Result<(), String>>>),
    Stop,
}

/// Longest wait for a stopped generation to close its UDP sockets.
const UDP_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest wait of a starting daemon for the containers of its providers.
const FIRST_LISTING_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a provider route left out for a busy address is tried again.
const BLOCKED_INTERVAL: Duration = Duration::from_secs(5);

/// How often `watch = true` reads the configuration files.
const WATCH_INTERVAL: Duration = Duration::from_millis(500);

/// Contents of the configuration file and of the files it includes. `None`
/// for a file that cannot be read.
#[derive(Clone, PartialEq)]
struct Snapshot(Vec<(PathBuf, Option<Vec<u8>>)>);

impl Snapshot {
    fn take(path: &Path) -> Self {
        // A file that does not parse hides its includes; the list grows back
        // once it is fixed, which is a change too.
        let files: Vec<PathBuf> = config_files(path).unwrap_or_else(|_| vec![path.to_owned()]);
        Self(
            files
                .into_iter()
                .map(|file| {
                    let contents: Option<Vec<u8>> = std::fs::read(&file).ok();
                    (file, contents)
                })
                .collect(),
        )
    }
}

/// Polls the configuration files for `watch = true`. Contents are compared
/// rather than modification times, which can be coarse or restored by tools.
struct Watcher {
    path: PathBuf,
    /// Contents of the last reload attempt, successful or not: a rejected
    /// edit is not retried until the files change again.
    loaded: Snapshot,
    /// Contents at the previous poll. A change is reloaded once it stayed the
    /// same for a whole interval, so a file still being written is not read.
    last: Snapshot,
}

impl Watcher {
    fn new(path: &Path) -> Self {
        let loaded = Snapshot::take(path);
        Self {
            path: path.to_owned(),
            last: loaded.clone(),
            loaded,
        }
    }

    /// Records the files a reload requested elsewhere is about to read.
    fn loading(&mut self) {
        self.loaded = Snapshot::take(&self.path);
        self.last = self.loaded.clone();
    }

    /// Whether the files changed and settled since the last reload.
    fn poll(&mut self) -> bool {
        let now = Snapshot::take(&self.path);
        let settled = now == self.last && now != self.loaded;
        if settled {
            self.loaded = now.clone();
        }
        self.last = now;
        settled
    }
}

impl Daemon {
    /// Daemon for the configuration file at `config_path`.
    #[must_use]
    pub fn new(config_path: impl Into<PathBuf>) -> Self {
        Self {
            source: Source::File(config_path.into()),
            ready: None,
        }
    }

    /// Daemon for a configuration that has no file. Reload requests fail
    /// with "no configuration file to reload".
    #[must_use]
    pub fn from_config(config: Config) -> Self {
        Self {
            source: Source::Memory(Box::new(config)),
            ready: None,
        }
    }

    /// Writes one byte to `pipe` once every listener is bound, as systemd
    /// gets `READY=1`. A process waiting on the other end that reads end of
    /// file instead knows that the daemon failed to start.
    #[must_use]
    pub fn notify_ready(mut self, pipe: impl Into<std::fs::File>) -> Self {
        self.ready = Some(Arc::new(pipe.into()));
        self
    }

    /// Runs until `SIGTERM`, `SIGINT` or `POST /stop`. `SIGHUP` and
    /// `POST /reload` reload the configuration file; `SIGUSR2` and
    /// `POST /upgrade` hand the listening sockets to a new process.
    pub async fn run(self) -> Result<(), Error> {
        descriptors::raise_limit();
        // Taken before loading, so an edit made while starting is noticed.
        let mut watcher = self.config_path().map(Watcher::new);
        let config = match &self.source {
            Source::Memory(config) => {
                config.validate()?;
                Config::clone(config)
            }
            Source::File(path) => load_config(path)?,
        };
        log::use_log_format(&config.log);
        let admin_settings = config.admin.clone();
        // Before anything listens: a certificate that cannot be read stops
        // the start.
        let admin_tls = match &admin_settings.tls {
            Some(Tls::Files { cert, key }) if admin_settings.enabled => {
                let tls = AdminTls::from_files(cert, key)
                    .map_err(|err| io::Error::new(err.kind(), format!("[admin] tls: {err}")))?;
                Some(tls)
            }
            // Validation refuses `"auto"` in `[admin]`.
            Some(_) | None => None,
        };
        // Before the listeners too: the first random bytes of a process take
        // tens of milliseconds, in which the servers would answer and the
        // admin API would not.
        let sessions = Sessions::new();
        let access = Store::open(access::users_file(
            self.config_path(),
            &admin_settings.users,
        ));
        let oidc = match (&admin_settings.oidc, &admin_settings.public_url) {
            (Some(settings), Some(public_url)) if admin_settings.enabled => {
                let guard = AdminGuard::new(&admin_settings);
                Some(oidc::Client::new(settings, public_url, guard)?)
            }
            // Validation refuses `oidc` without `public_url`.
            _ => None,
        };
        // QUIC sockets outlive generations, see `http3`.
        let endpoints = Endpoints::default();
        // Read once, like `[admin]`. Before the listeners, so the first
        // requests already count for the cluster.
        let (cluster, _cluster_task) = match &config.cluster {
            Some(settings) => {
                let socket = cluster::bind(settings.listen).map_err(|err| {
                    io::Error::new(err.kind(), format!("cluster on {}: {err}", settings.listen))
                })?;
                info!("Cluster => Listening on udp://{}", settings.listen);
                let cluster = Arc::new(Cluster::new(settings));
                let task = tokio::task::spawn(Arc::clone(&cluster).run(socket));
                (Some(cluster), Some(AbortOnDrop(task)))
            }
            None => (None, None),
        };
        // Before anything listens: a signal sent as soon as the daemon serves
        // must stop it in order, not kill it.
        let mut signals = Signals::new()?;
        let mut generation = Generation::start(
            config,
            None,
            self.base_dir(),
            Vec::new(),
            &endpoints,
            &admin_settings,
            cluster.as_ref(),
            &watch::Sender::new(false),
            &[],
        )
        .await?;

        let (control, mut controls) = mpsc::channel(8);
        let admin_state = Arc::new(AdminState {
            started: Instant::now(),
            config_path: self
                .config_path()
                // Links are kept: a reload follows them again, so where they
                // point now is not where a later save belongs.
                .and_then(|path| std::path::absolute(path).ok()),
            listen: admin_settings.listen.clone(),
            socket: admin_settings.socket.clone(),
            token: admin_settings.token.clone(),
            tls: admin_tls,
            current: RwLock::new(generation.current()),
            started_with: Arc::clone(&generation.config),
            control,
            saving: tokio::sync::Mutex::new(()),
            hashing: admin::hashing_permits(),
            access,
            sessions,
            oidc,
        });

        // The certificate files of `[admin] tls` are followed like those of
        // the servers.
        let _admin_certificates = admin_state.tls.as_ref().map(|tls| {
            AbortOnDrop(tokio::task::spawn(tls::watch_files(Arc::clone(
                &tls.resolver,
            ))))
        });

        // Before the admin API answers `/healthz` and the previous process
        // of an upgrade is told to stop: the routes of the providers are
        // part of being ready.
        let (updates, mut containers) = mpsc::channel(1);
        let mut providers = Providers::new(updates);
        providers.follow(&generation.config);
        let mut early = self
            .await_providers(
                &mut containers,
                providers.followed(),
                &mut signals,
                &mut generation,
                &admin_state,
                &endpoints,
            )
            .await;

        let admin_listener: Option<(AbortOnDrop, Lease)> = if admin_settings.enabled {
            let listener = admin::Listener::bind(&admin_settings.listen)
                .await
                .map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!(
                            "admin API on {}: {err} ({})",
                            admin_settings.listen,
                            bind_hint(err.kind())
                        ),
                    )
                })?;
            match &admin_settings.listen {
                AdminListen::Tcp(address) => {
                    let scheme = if admin_state.tls.is_some() {
                        "https"
                    } else {
                        "http"
                    };
                    info!("Admin => API listening on {scheme}://{address}");
                    info!("Admin => Dashboard on {scheme}://{address}/dashboard");
                }
                AdminListen::Unix(path) => {
                    info!("Admin => API listening on unix socket {}", path.display());
                }
            }
            if admin::announces_setup_code(
                admin_state.tls.is_some(),
                admin_state.token.is_some(),
                admin_state.socket.is_some(),
                !admin_state.access.read().user.is_empty(),
            ) {
                let over = if admin_state.tls.is_some() {
                    "HTTPS"
                } else {
                    "the dashboard"
                };
                info!(
                    "Admin => no user exists yet; to create the first one over {over} use the \
                     setup code {}",
                    admin_state.sessions.setup_code()
                );
            }
            let lease = listener.lease()?;
            let task = admin::serve(listener, Arc::clone(&admin_state));
            Some((AbortOnDrop(tokio::task::spawn(task)), lease))
        } else {
            None
        };

        // Served by the same state: only who may open the file connects.
        let admin_socket: Option<(AbortOnDrop, Lease)> = match &admin_settings.socket {
            Some(path) if admin_settings.enabled => {
                let listener = admin::Listener::bind_socket(path).await.map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!("admin socket {}: {err}", path.display()),
                    )
                })?;
                info!("Admin => API listening on unix socket {}", path.display());
                let lease = listener.lease()?;
                let task = admin::serve(listener, Arc::clone(&admin_state));
                Some((AbortOnDrop(tokio::task::spawn(task)), lease))
            }
            Some(_) | None => None,
        };

        systemd::warn_unused();
        systemd::notify("READY=1\nSTATUS=Running");
        upgrade::ready();
        {
            let addrs: Vec<String> = generation
                .servers
                .iter()
                .map(|s| s.address.to_string())
                .collect();
            let msg = format!("Listening on {}", addrs.join(", "));
            generation.logger.event(LogLevel::Info, "started", &msg);
        }
        if let Some(pipe) = &self.ready {
            use std::io::Write;
            if let Err(err) = (&**pipe).write_all(b"1") {
                error!("Main => Cannot tell `rxh start` that the daemon runs: {err}");
            }
        }
        // Outcome of the hot binary upgrade in progress.
        let mut upgrading: Option<JoinHandle<Result<(), String>>> = None;
        let mut successor: u32 = 0;
        let mut upgrade_reply: Option<oneshot::Sender<Result<(), String>>> = None;

        let mut polls = tokio::time::interval(WATCH_INTERVAL);
        polls.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut retries = tokio::time::interval(BLOCKED_INTERVAL);
        retries.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            // After every change of configuration: `[docker]` may be new,
            // gone or point somewhere else.
            providers.follow(&generation.config);

            let event = tokio::select! {
                Some(event) = async { early.take() } => event,
                event = signals.next() => event,
                Some((source, update)) = containers.recv() => {
                    if let Some(update) = update {
                        self.follow_docker(
                            source,
                            update,
                            &mut generation,
                            &admin_state,
                            &endpoints,
                        )
                        .await;
                    }
                    continue;
                }
                _ = retries.tick(), if generation.blocked => {
                    self.update_routes(
                        generation.containers.clone(),
                        "A provider address may be free",
                        &mut generation,
                        &admin_state,
                        &endpoints,
                    )
                    .await;
                    continue;
                }
                Some(control) = controls.recv() => match control {
                    Control::Stop => Event::Stop,
                    Control::Upgrade(reply) => Event::Upgrade(Some(reply)),
                    Control::Reload(reply) => {
                        if let Some(watcher) = &mut watcher {
                            watcher.loading();
                        }
                        let outcome = self.reload(&mut generation, &admin_state, &endpoints).await;
                        let _ = reply.send(outcome);
                        continue;
                    }
                    Control::Apply(change, reply) => {
                        info!("Main => Applying a configuration change from the admin API");
                        // Patched on top of the live members, so backends
                        // added at runtime survive the swap.
                        let outcome = match change.apply(&generation.current().live_config()) {
                            Ok(config) => {
                                let containers = generation.containers.clone();
                                self.apply(
                                    config,
                                    containers,
                                    &mut generation,
                                    &admin_state,
                                    &endpoints,
                                )
                                .await
                            }
                            Err(message) => Err(message),
                        };
                        if let Err(message) = &outcome {
                            generation.logger.event(LogLevel::Error, "reload_failed", message);
                        }
                        let _ = reply.send(outcome);
                        continue;
                    }
                },
                _ = polls.tick(), if generation.config.watch => {
                    if !watcher.as_mut().is_some_and(Watcher::poll) {
                        continue;
                    }
                    info!("Main => Configuration file changed");
                    Event::Watch
                }
                outcome = async { upgrading.as_mut().expect("guarded by the condition").await },
                    if upgrading.is_some() =>
                {
                    upgrading = None;
                    let outcome = outcome.map_err(|err| err.to_string()).flatten();
                    if let Some(reply) = upgrade_reply.take() {
                        let _ = reply.send(outcome.clone());
                    }
                    match outcome {
                        Ok(()) => {
                            info!("Main => Process {successor} took over the listening sockets");
                            // systemd follows the new process from here on,
                            // so this one must not report that it stops.
                            systemd::notify(&format!("MAINPID={successor}"));
                            // The admin socket is shared too: requests go
                            // to the new process alone while this one
                            // drains. Requests in flight still get answers.
                            drop(admin_listener);
                            drop(admin_socket);
                            // The UDP sockets are not handed over: requests
                            // in flight over HTTP/3 fail and clients retry.
                            endpoints.close();
                            return generation.finish().await;
                        }
                        Err(message) => {
                            error!("Main => Upgrade failed, this process keeps serving: {message}");
                        }
                    }
                    continue;
                }
                result = &mut generation.task => {
                    return match result {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(err)) => Err(err),
                        Err(join_error) => Err(Error::Io(io::Error::other(join_error))),
                    };
                }
            };

            match event {
                Event::Stop => break,
                Event::Upgrade(reply) => {
                    let started = if upgrading.is_some() {
                        Err(String::from("an upgrade is already in progress"))
                    } else {
                        upgrade::spawn()
                            .map_err(|err| format!("cannot start the new process: {err}"))
                    };
                    match started {
                        Ok((pid, wait)) => {
                            info!("Main => Upgrading: starting process {pid}");
                            successor = pid;
                            upgrading = Some(tokio::task::spawn_blocking(wait));
                            upgrade_reply = reply;
                        }
                        Err(message) => {
                            error!("Main => {message}");
                            if let Some(reply) = reply {
                                let _ = reply.send(Err(message));
                            }
                        }
                    }
                }
                Event::Reload | Event::Watch => {
                    if let (Event::Reload, Some(watcher)) = (&event, &mut watcher) {
                        watcher.loading();
                    }
                    if let Err(message) =
                        self.reload(&mut generation, &admin_state, &endpoints).await
                        // JSON has the event.
                        && !log::is_json()
                    {
                        error!(
                            "Main => Reload failed, keeping the running configuration: {message}"
                        );
                    }
                }
            }
        }

        info!("Main => Shutting down");
        systemd::notify("STOPPING=1");
        let logger = Arc::clone(&generation.logger);
        let stopped = generation.finish().await;
        endpoints.close();
        match &stopped {
            Ok(()) => logger.event(LogLevel::Info, "stopped", "Shutdown complete"),
            Err(err) => logger.event(LogLevel::Error, "stopped", &err.to_string()),
        }
        stopped
    }

    /// Directory relative `[acme]` and `[geoip]` paths are resolved against: the one of
    /// the configuration file, else the current directory.
    fn base_dir(&self) -> &Path {
        self.config_path()
            .and_then(Path::parent)
            .unwrap_or(Path::new(""))
    }

    fn config_path(&self) -> Option<&Path> {
        match &self.source {
            Source::File(path) => Some(path),
            Source::Memory(_) => None,
        }
    }

    /// Reloads the configuration file, reporting the reload to systemd.
    async fn reload(
        &self,
        generation: &mut Generation,
        admin: &AdminState,
        endpoints: &Endpoints,
    ) -> Result<(), String> {
        systemd::reloading();
        let outcome = self.reload_file(generation, admin, endpoints).await;
        if let Err(message) = &outcome {
            generation
                .logger
                .event(LogLevel::Error, "reload_failed", message);
        }
        // The previous configuration keeps running after a failure, so the
        // service is ready either way.
        systemd::notify(&match &outcome {
            Ok(()) => "READY=1\nSTATUS=Running".to_owned(),
            Err(message) => format!(
                "READY=1\nSTATUS=Reload failed: {}",
                message.replace('\n', " ")
            ),
        });
        outcome
    }

    async fn reload_file(
        &self,
        generation: &mut Generation,
        admin: &AdminState,
        endpoints: &Endpoints,
    ) -> Result<(), String> {
        let path = self
            .config_path()
            .ok_or("no configuration file to reload")?;
        info!("Main => Reloading {}", path.display());
        let config = load_config(path).map_err(|err| err.to_string())?;
        let containers = generation.containers.clone();
        self.apply(config, containers, generation, admin, endpoints)
            .await
    }

    /// Waits until each provider of `pending` has listed its containers once,
    /// and routes to them. Gives up after [`FIRST_LISTING_TIMEOUT`], and on
    /// a provider that cannot be reached: the daemon starts without it. In a
    /// hot binary upgrade it is tried until the end of the wait, as the
    /// previous process has its routes. Returns the signal that ended the
    /// wait, if one did.
    async fn await_providers(
        &self,
        containers: &mut mpsc::Receiver<(Provider, Option<Vec<Container>>)>,
        mut pending: BTreeSet<Provider>,
        signals: &mut Signals,
        generation: &mut Generation,
        admin: &AdminState,
        endpoints: &Endpoints,
    ) -> Option<Event> {
        let deadline = tokio::time::Instant::now() + FIRST_LISTING_TIMEOUT;
        while !pending.is_empty() {
            tokio::select! {
                event = signals.next() => return Some(event),
                Some((source, update)) = containers.recv() => match update {
                    Some(update) => {
                        self.follow_docker(source, update, generation, admin, endpoints)
                            .await;
                        pending.remove(&source);
                    }
                    None if upgrade::is_upgrade() => {}
                    None => {
                        pending.remove(&source);
                    }
                },
                () = tokio::time::sleep_until(deadline) => {
                    for source in &pending {
                        warn!(
                            "{} => no answer in {FIRST_LISTING_TIMEOUT:?}, starting without its routes",
                            source.label()
                        );
                    }
                    break;
                }
            }
        }
        None
    }

    /// Takes in `update`, the containers Docker runs or the instances of a
    /// catalog now.
    async fn follow_docker(
        &self,
        source: Provider,
        update: Vec<Container>,
        generation: &mut Generation,
        admin: &AdminState,
        endpoints: &Endpoints,
    ) {
        let mut containers = generation.containers.clone();
        containers.retain(|container| container.source != source);
        containers.extend(update);
        containers.sort_by_key(|container| container.source);
        if containers == generation.containers {
            return;
        }
        let what = format!("{} {}s changed", source.label(), source.noun());
        self.update_routes(containers, &what, generation, admin, endpoints)
            .await;
    }

    /// Routes to `containers`. Replicas that come and go only change the
    /// members of the running pools; a change of routes swaps the generation,
    /// as a reload does. `what` happened, for the log.
    async fn update_routes(
        &self,
        containers: Vec<Container>,
        what: &str,
        generation: &mut Generation,
        admin: &AdminState,
        endpoints: &Endpoints,
    ) {
        // Else a route on the port of the challenge-only listener looks
        // blocked.
        let released =
            acme::release_challenge_port(&docker::plan(&generation.config, &containers).0).await;
        let (_, plan) = plan_free(&generation.config, &containers, &generation.listeners);
        docker::log_ignored(&plan.ignored, &generation.ignored);
        generation.ignored.clone_from(&plan.ignored);
        generation.blocked = plan.blocked;
        if plan.routes == generation.routes {
            plan.sync(&generation.registry);
            generation.containers = containers;
            acme::reopen_challenge_port(released).await;
            return;
        }
        info!("Main => {what}, updating the routes");
        // On top of the live members, like a change from the admin API.
        let config = generation.current().live_config();
        if let Err(message) = self
            .apply(config, containers.clone(), generation, admin, endpoints)
            .await
        {
            // The pools that run still follow their containers.
            plan.sync(&generation.registry);
            generation.containers = containers;
            generation.blocked = true;
            acme::reopen_challenge_port(released).await;
            error!("Main => Provider routes not updated, keeping the running ones: {message}");
        }
    }

    /// Swaps the running generation for one of `config`, which is valid,
    /// routing to the Docker `containers`.
    async fn apply(
        &self,
        config: Config,
        containers: Vec<Container>,
        generation: &mut Generation,
        admin: &AdminState,
        endpoints: &Endpoints,
    ) -> Result<(), String> {
        // A server taking over the port of the challenge-only listener must
        // be able to bind it.
        let released = acme::release_challenge_port(&docker::plan(&config, &containers).0).await;

        let in_force = generation.admin.clone();
        if admin_differs(&config.admin, &in_force) {
            warn!("Main => [admin] changes take effect after a restart");
        }
        let cluster = generation.cluster.clone();
        if config.cluster.as_ref() != cluster.as_deref().map(Cluster::settings) {
            warn!("Main => [cluster] changes take effect after a restart");
        }

        let started = Generation::start(
            config,
            Some(&generation.registry),
            self.base_dir(),
            containers,
            endpoints,
            &in_force,
            cluster.as_ref(),
            &generation.stopping,
            &generation.listeners,
        )
        .await;
        let next = match started {
            Ok(next) => next,
            Err(err) => {
                acme::reopen_challenge_port(released).await;
                return Err(err.to_string());
            }
        };
        // A new configuration can clash with other containers.
        docker::log_ignored(&next.ignored, &generation.ignored);
        log::use_log_format(&next.config.log);
        let old = std::mem::replace(generation, next);
        let udp: Vec<Weak<UdpSocket>> = old
            .listeners
            .iter()
            .flat_map(|listeners| listeners.udp.values().cloned())
            .collect();
        *admin
            .current
            .write()
            .unwrap_or_else(PoisonError::into_inner) = generation.current();
        tokio::task::spawn(async move {
            if let Err(err) = old.stop().await {
                error!("Main => Previous configuration stopped with error: {err}");
            }
        });
        wait_until_closed(&udp).await;

        // JSON has the event.
        if !log::is_json() {
            info!("Main => Reload complete");
        }
        generation
            .logger
            .event(LogLevel::Info, "reloaded", "Reload complete");
        Ok(())
    }
}

/// [`docker::plan`] without the routes on an address that is taken, neither
/// by `running` nor free.
fn plan_free(
    config: &Config,
    containers: &[Container],
    running: &[Listeners],
) -> (Config, docker::Plan) {
    docker::plan_checked(config, containers, |address| {
        if running
            .iter()
            .any(|listeners| listeners.tcp.contains_key(&address))
        {
            return Ok(());
        }
        server::can_listen(address)
    })
}

/// The tasks that follow `[docker]` and the service catalogs, with the
/// settings each one was started with.
struct Providers {
    updates: docker::Updates,
    docker: Option<(Docker, AbortOnDrop)>,
    catalogs: BTreeMap<CatalogKind, (Catalog, AbortOnDrop)>,
}

impl Providers {
    fn new(updates: docker::Updates) -> Self {
        Self {
            updates,
            docker: None,
            catalogs: BTreeMap::new(),
        }
    }

    /// Follows the providers of `config`, and no other.
    fn follow(&mut self, config: &Config) {
        let settings = config.docker.as_ref();
        if settings != self.docker.as_ref().map(|(settings, _)| settings) {
            self.docker = settings.map(|settings| {
                info!(
                    "Docker => Following the {:?} containers of {}",
                    settings.provider,
                    settings.endpoint()
                );
                let task = docker::watch(settings.clone(), self.updates.clone());
                (settings.clone(), AbortOnDrop(tokio::task::spawn(task)))
            });
        }
        for kind in CatalogKind::ALL {
            let settings = config.catalog(kind);
            if settings == self.catalogs.get(&kind).map(|(settings, _)| settings) {
                continue;
            }
            match settings {
                Some(settings) => {
                    info!(
                        "{} => Following the services of {}",
                        Provider::Catalog(kind).label(),
                        settings.endpoint(kind)
                    );
                    let task = catalog::watch(kind, settings.clone(), self.updates.clone());
                    let task = AbortOnDrop(tokio::task::spawn(task));
                    self.catalogs.insert(kind, (settings.clone(), task));
                }
                None => {
                    self.catalogs.remove(&kind);
                }
            }
        }
    }

    fn followed(&self) -> BTreeSet<Provider> {
        let docker = self.docker.iter().map(|_| Provider::Docker);
        let catalogs = self.catalogs.keys().map(|kind| Provider::Catalog(*kind));
        docker.chain(catalogs).collect()
    }
}

/// What `servers` serve over HTTP/3.
fn http3_listeners(servers: &[ServerInfo]) -> Vec<Arc<http3::Listener>> {
    servers
        .iter()
        .filter_map(|server| server.http3.clone())
        .collect()
}

/// Waits, for a moment, until the stopped generation has closed `sockets`, so
/// that the next datagrams go to the new one and the next reload can bind
/// the addresses this one gave up.
async fn wait_until_closed(sockets: &[Weak<UdpSocket>]) {
    // ponytail: polls every 5 ms, a socket has no close event.
    let closed = async {
        while sockets.iter().any(|socket| socket.strong_count() > 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    if tokio::time::timeout(UDP_CLOSE_TIMEOUT, closed)
        .await
        .is_err()
    {
        warn!("Main => The UDP sockets of the previous configuration are still open");
    }
}

struct AbortOnDrop(JoinHandle<()>);

/// What to check when the admin API cannot bind, by the error `kind`.
fn bind_hint(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::AddrInUse => "is another rxh running? set [admin] listen or enabled = false",
        io::ErrorKind::PermissionDenied => {
            "ports below 1024 need the capability CAP_NET_BIND_SERVICE or a lower \
             net.ipv4.ip_unprivileged_port_start; else set [admin] listen to another port"
        }
        _ => "set [admin] listen or enabled = false",
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(unix)]
struct Signals {
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    upgrade: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            upgrade: signal(SignalKind::user_defined2())?,
        })
    }

    async fn next(&mut self) -> Event {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Event::Stop,
            _ = self.terminate.recv() => Event::Stop,
            _ = self.hangup.recv() => Event::Reload,
            _ = self.upgrade.recv() => Event::Upgrade(None),
        }
    }
}

#[cfg(not(unix))]
struct Signals;

#[cfg(not(unix))]
impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self)
    }

    async fn next(&mut self) -> Event {
        let _ = tokio::signal::ctrl_c().await;
        Event::Stop
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn bind_errors_hint_at_their_cause() {
        assert!(bind_hint(io::ErrorKind::AddrInUse).contains("another rxh"));
        let denied = bind_hint(io::ErrorKind::PermissionDenied);
        assert!(denied.contains("CAP_NET_BIND_SERVICE"), "{denied}");
        assert!(!denied.contains("another rxh"), "{denied}");
    }

    fn write(dir: &Path, name: &str, text: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    const MAIN: &str = r#"
include = ["conf.d/*.toml", "extra.toml"]

[[server]]
name = "main"
listen = "127.0.0.1:0"
forward = "@api"
"#;

    fn server(name: &str) -> String {
        format!("[[server]]\nname = \"{name}\"\nlisten = \"127.0.0.1:0\"\nforward = \"@api\"\n")
    }

    #[test]
    fn a_reload_that_changes_any_admin_key_asks_for_a_restart() {
        let admin = |table: &str| {
            Config::from_toml(&format!("[admin]\n{table}\n"))
                .expect("valid configuration")
                .admin
        };
        let in_force = admin("tls = { cert = \"admin.pem\", key = \"admin.key\" }");
        assert!(!admin_differs(&in_force.clone(), &in_force));
        for changed in [
            "",
            "tls = { cert = \"other.pem\", key = \"admin.key\" }",
            "tls = { cert = \"admin.pem\", key = \"admin.key\" }\nusers = \"other.toml\"",
            "tls = { cert = \"admin.pem\", key = \"admin.key\" }\nlisten = \"127.0.0.1:2020\"",
            "tls = { cert = \"admin.pem\", key = \"admin.key\" }\ntoken = \"0123456789abcdef\"",
            "tls = { cert = \"admin.pem\", key = \"admin.key\" }\nenabled = false",
            "tls = { cert = \"admin.pem\", key = \"admin.key\" }\n\
             public_url = \"https://rxh.example\"",
            "tls = { cert = \"admin.pem\", key = \"admin.key\" }\n\
             public_url = \"https://rxh.example\"\n\
             oidc = { issuer = \"https://id.example\", client_id = \"rxh\", \
             client_secret = \"secret\" }",
        ] {
            assert!(admin_differs(&admin(changed), &in_force), "{changed}");
        }
        let with_oidc = admin(
            "public_url = \"https://rxh.example\"\n\
             oidc = { issuer = \"https://id.example\", client_id = \"rxh\", \
             client_secret = \"secret\" }",
        );
        let other_client = admin(
            "public_url = \"https://rxh.example\"\n\
             oidc = { issuer = \"https://id.example\", client_id = \"other\", \
             client_secret = \"secret\" }",
        );
        assert!(admin_differs(&other_client, &with_oidc));
    }

    #[test]
    fn watcher_reloads_settled_changes_of_every_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        write(dir.path(), "rxh.toml", "include = [\"conf.d/*.toml\"]\n");
        let mut watcher = Watcher::new(&main);
        assert!(!watcher.poll(), "nothing changed");

        // Reloaded on the poll after the one that saw the change.
        write(dir.path(), "conf.d/a.toml", &server("a"));
        assert!(!watcher.poll(), "not settled yet");
        assert!(watcher.poll(), "new included file");
        assert!(!watcher.poll(), "reloaded once");

        write(dir.path(), "conf.d/a.toml", &server("b"));
        assert!(!watcher.poll());
        write(dir.path(), "conf.d/a.toml", &server("c"));
        assert!(!watcher.poll(), "still being written");
        assert!(watcher.poll(), "edited included file");

        // A broken main file is tried once, then fixing it is a change.
        write(dir.path(), "rxh.toml", "include = [");
        assert!(!watcher.poll());
        assert!(watcher.poll(), "broken file is tried");
        assert!(!watcher.poll(), "and not retried");
        write(dir.path(), "rxh.toml", "include = [\"conf.d/*.toml\"]\n");
        assert!(!watcher.poll());
        assert!(watcher.poll(), "fixed file");

        // A reload requested elsewhere already read the edit.
        fs::remove_file(dir.path().join("conf.d/a.toml")).expect("remove");
        watcher.loading();
        assert!(!watcher.poll());
        assert!(!watcher.poll());
    }

    #[test]
    fn includes_merge_in_order_across_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "rxh.toml", MAIN);
        write(
            dir.path(),
            "conf.d/b.toml",
            &format!(
                "[upstream.api]\nbackends = [\"127.0.0.1:1\"]\n{}",
                server("b")
            ),
        );
        write(dir.path(), "conf.d/a.toml", &server("a"));
        write(dir.path(), "extra.toml", &server("extra"));

        let main = dir.path().join("rxh.toml");
        let config = load_config(&main).expect("loads");
        let names: Vec<_> = config
            .servers
            .iter()
            .map(|server| server.name.as_deref().expect("named"))
            .collect();
        assert_eq!(names, ["main", "a", "b", "extra"]);
        assert!(config.upstreams.contains_key("api"));
        assert!(config.include.is_empty());
        assert_eq!(config_files(&main).expect("files").len(), 4);
    }

    #[test]
    fn shipped_include_example_loads() {
        let main = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/includes/rxh.toml");
        let config = load_config(&main).expect("example loads");
        assert!(config.upstreams.contains_key("api"));
        assert_eq!(config.servers.len(), 1);
    }

    #[test]
    fn include_rules_are_enforced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        write(
            dir.path(),
            "rxh.toml",
            "include = [\"x.toml\"]\n[upstream.api]\nbackends = [\"127.0.0.1:1\"]\n",
        );

        write(dir.path(), "x.toml", "[admin]\nenabled = false\n");
        let err = load_config(&main)
            .expect_err("admin not allowed")
            .to_string();
        assert!(err.contains("x.toml") && err.contains("admin"), "{err}");

        write(
            dir.path(),
            "x.toml",
            "[upstream.api]\nbackends = [\"127.0.0.1:2\"]\n",
        );
        let err = load_config(&main).expect_err("duplicate pool").to_string();
        assert!(err.contains("pool api"), "{err}");

        write(dir.path(), "x.toml", "");
        fs::write(&main, "include = [\"missing.toml\"]\n").expect("write");
        assert!(load_config(&main).is_err());
    }

    #[test]
    fn secret_files_are_read_relative_to_the_file_that_names_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("rxh.toml");
        write(dir.path(), "rxh.toml", "include = [\"conf.d/*.toml\"]\n");
        write(
            dir.path(),
            "conf.d/api.toml",
            "[upstream.api]\nbackends = [\"{file.secrets/backend}\"]\n",
        );
        write(dir.path(), "conf.d/secrets/backend", "127.0.0.1:9\r\n");
        let config = load_config(&main).expect("loads");
        assert_eq!(config.upstreams["api"].backends[0].address, "127.0.0.1:9");
        // Listing the files for the CLI does not need the secrets.
        fs::remove_file(dir.path().join("conf.d/secrets/backend")).expect("remove");
        assert_eq!(config_files(&main).expect("files").len(), 2);
        let err = load_config(&main).expect_err("missing secret").to_string();
        assert!(
            err.contains("api.toml") && err.contains("{file.secrets/backend}"),
            "{err}"
        );

        write(
            dir.path(),
            "rxh.toml",
            "[admin]\ntoken = \"{env.RXH_TEST_SURELY_UNSET_VARIABLE}\"\n",
        );
        let err = load_config(&main).expect_err("unset variable").to_string();
        assert!(
            err.contains("environment variable RXH_TEST_SURELY_UNSET_VARIABLE is not set"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn daemon_without_a_file_cannot_reload() {
        let config = Config::from_toml("[admin]\nenabled = false\n").expect("valid");
        let daemon = Daemon::from_config(config);
        assert!(daemon.config_path().is_none());
        let endpoints = Endpoints::default();
        let mut generation = Generation::start(
            Config::default(),
            None,
            Path::new(""),
            Vec::new(),
            &endpoints,
            &Admin::default(),
            None,
            &watch::Sender::new(false),
            &[],
        )
        .await
        .expect("generation");
        let admin = {
            let (control, _) = mpsc::channel(1);
            AdminState {
                started: Instant::now(),
                config_path: None,
                listen: "127.0.0.1:0".parse().expect("address"),
                socket: None,
                token: None,
                tls: None,
                current: RwLock::new(generation.current()),
                started_with: Arc::clone(&generation.config),
                control,
                saving: tokio::sync::Mutex::new(()),
                hashing: admin::hashing_permits(),
                access: Store::open(PathBuf::new()),
                sessions: Sessions::new(),
                oidc: None,
            }
        };
        let err = daemon
            .reload(&mut generation, &admin, &endpoints)
            .await
            .expect_err("no file");
        assert_eq!(err, "no configuration file to reload");
        generation.stop().await.expect("stops");
    }
}
