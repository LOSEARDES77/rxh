//! Implementation of the client side commands (everything except `run` and
//! `start`).

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hyper::StatusCode;
use rxh_core::config::{
    Action, Admin, AdminListen, Backend, Config, Forward, Policy, Protocol, UpstreamGroup,
};
use rxh_core::deprecation;
use rxh_core::lint::{self, FileKind, Finding, RequiredFile, Severity};
use rxh_core::pool::BackendState;
use rxh_server::edit::{Edit, PoolSpec, SaveError, ServiceSpec};
use serde_json::{Value, json};

use crate::cli::{
    CertCommand, Cli, Command, ConfigCommand, Member, PoolCommand, ServiceCommand, ServiceProtocol,
    UpstreamCommand,
};
use crate::client::{AdminAddress, AdminClient, ClientError};
use crate::process::{self, DaemonSignal};

/// Default configuration file.
pub(crate) const DEFAULT_CONFIG: &str = "rxh.toml";

/// Configuration file of the service the packages install, used when the
/// current directory has no [`DEFAULT_CONFIG`].
#[cfg(unix)]
const SYSTEM_CONFIG: &str = "/etc/rxh/rxh.toml";

/// The configuration file: `--config`, else `rxh.toml` of the current
/// directory, else the one of the installed service when it exists.
pub(crate) fn config_path(cli: &Cli) -> PathBuf {
    config_choice(cli).used
}

/// The configuration file picked, and the one of the service when it exists
/// but the one of the current directory wins over it.
pub(crate) struct ConfigChoice {
    pub(crate) used: PathBuf,
    pub(crate) ignored: Option<PathBuf>,
}

/// [`config_path`], with the file it leaves aside.
pub(crate) fn config_choice(cli: &Cli) -> ConfigChoice {
    #[cfg(unix)]
    let system = Some(Path::new(SYSTEM_CONFIG));
    #[cfg(not(unix))]
    let system = None;
    config_path_in(cli.config.as_deref(), Path::new(DEFAULT_CONFIG), system)
}

/// [`config_choice`] with the file of the current directory, `local`, and
/// the one of the service, `system`, given.
fn config_path_in(config: Option<&Path>, local: &Path, system: Option<&Path>) -> ConfigChoice {
    let choice = |used: &Path, ignored: Option<&Path>| ConfigChoice {
        used: used.to_owned(),
        ignored: ignored.map(Path::to_owned),
    };
    if let Some(path) = config {
        return choice(path, None);
    }
    match system {
        Some(system) if system.exists() && local.exists() => choice(local, Some(system)),
        Some(system) if system.exists() => choice(system, None),
        Some(_) | None => choice(local, None),
    }
}

/// The `[admin]` table of the configuration file at `path`, the default
/// one when the file does not exist.
///
/// # Errors
///
/// Fails when the file exists but cannot be read or parsed: the defaults
/// would reach another daemon, or none.
fn admin_settings(path: &Path) -> Result<Admin, String> {
    let err = match rxh_server::load_config(path) {
        Ok(config) => return Ok(config.admin),
        Err(err) => err,
    };
    if matches!(path.try_exists(), Ok(false)) {
        return Ok(Admin::default());
    }
    // Placeholders may name secrets that only the environment of the daemon
    // holds, and a file the daemon refuses is for the daemon to report: the
    // file as written still says where the daemon listens.
    let text = std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut admin = Config::parse(&text)
        .map_err(|_| format!("{}: {err}", path.display()))?
        .admin;
    if admin
        .token
        .as_deref()
        .is_some_and(|token| token.contains("{env.") || token.contains("{file."))
    {
        admin.token = None;
    }
    Ok(admin)
}

/// Client of the daemon. Address: `--admin`, else `[admin] socket` of the
/// config file when the socket exists, else `[admin] listen`, else the
/// default. Token: `--admin-token`, else `[admin] token` of the config file,
/// which is never sent to another daemon.
///
/// # Errors
///
/// Fails when the configuration file exists but cannot be read or parsed,
/// unless `--admin` names the daemon: it reports what is wrong with the file.
pub(crate) fn admin_client(cli: &Cli) -> Result<AdminClient, String> {
    match admin_settings(&config_path(cli)) {
        Ok(admin) => Ok(client_of(cli, admin)),
        Err(_) if cli.admin.is_some() => Ok(client_of(cli, Admin::default())),
        Err(err) => Err(err),
    }
}

/// [`admin_client`] that falls back to the defaults when the file is
/// broken, for commands that only use a daemon that runs that very file
/// ([`runs_on`]) and report the errors of the file themselves.
pub(crate) fn lenient_admin_client(cli: &Cli) -> AdminClient {
    client_of(cli, admin_settings(&config_path(cli)).unwrap_or_default())
}

/// The client of the daemon whose `[admin]` table is `admin`, see
/// [`admin_client`].
fn client_of(cli: &Cli, admin: Admin) -> AdminClient {
    let socket = admin
        .socket
        .as_ref()
        // A socket in a directory this user may not search, `/run/rxh` of
        // the group `rxh`, cannot be told to exist: it is tried, so that its
        // refusal says how to get access instead of a failed write of the
        // files.
        .filter(|socket| !matches!(socket.try_exists(), Ok(false)))
        .map(|socket| AdminListen::Unix(socket.clone()));
    let socket = socket.map(AdminAddress::Local);
    let listen = AdminAddress::Local(admin.listen);
    let own = socket.clone().unwrap_or_else(|| listen.clone());
    let address = cli.admin.clone().unwrap_or(own);
    let path = config_path(cli);
    let origin = if cli.admin.is_some() {
        None
    } else if matches!(path.try_exists(), Ok(false)) {
        Some(format!("the default: {} does not exist", path.display()))
    } else {
        Some(format!("from {}", path.display()))
    };
    let token = cli.admin_token.clone().or_else(|| {
        let same_daemon = address == listen || Some(&address) == socket.as_ref();
        admin.token.filter(|_| same_daemon)
    });
    let client = AdminClient::new(address, token, cli.admin_ca.clone());
    match origin {
        Some(origin) => client.with_origin(origin),
        None => client,
    }
}

/// Runs a client command.
pub(crate) async fn execute(cli: &Cli, command: Command) -> Result<(), String> {
    // Commands that only read the file report its errors themselves.
    match command {
        Command::Validate { skip_files } => return validate(&config_path(cli), skip_files),
        Command::Policies => {
            policies();
            return Ok(());
        }
        _ => {}
    }
    let client = match admin_client(cli) {
        Ok(client) => client,
        // The file need not be right to stop a daemon that already read it.
        Err(err) if matches!(command, Command::Stop) => return stop_by_pid_file(cli, &err),
        Err(err) => return Err(format!("{err}\n{WITHOUT_FILE}")),
    };

    match command {
        Command::Run
        | Command::Start { .. }
        | Command::FileServer { .. }
        | Command::ReverseProxy { .. }
        | Command::HashPassword
        | Command::User(_)
        | Command::Fmt { .. }
        | Command::Adapt { .. }
        | Command::Schema
        | Command::Completions { .. }
        | Command::Man { .. } => unreachable!("handled in main"),
        Command::Config(ConfigCommand::Show { json }) => config_show(cli, &client, json).await,
        Command::Stop => stop(cli, &client).await,
        Command::Reload => reload(cli, &client).await,
        Command::Upgrade => upgrade(cli, &client).await,
        Command::Status { json } => status(&client, json).await,
        Command::Health => health(&client).await,
        Command::Top { interval, count } => crate::top::run(&client, interval, count).await,
        Command::Validate { .. } | Command::Policies => unreachable!("handled above"),
        Command::Cert(CertCommand::List { json }) => cert_list(&client, json).await,
        Command::Cert(CertCommand::Reload) => cert_reload(&client).await,
        Command::Cert(CertCommand::Renew { name }) => cert_renew(&client, &name).await,
        Command::Upstream(command) => upstream(cli, &client, command).await,
        Command::Pool(command) => pool(cli, &client, command).await,
        Command::Service(command) => service(cli, &client, command).await,
    }
}

/// What to do about a broken configuration file.
const WITHOUT_FILE: &str = "The file says where the daemon listens: fix it, or give the address \
                            with --admin (and --admin-token)";

/// Stops the daemon of the PID file: the configuration file, broken as
/// `broken` says, does not tell where its admin API is.
fn stop_by_pid_file(cli: &Cli, broken: &str) -> Result<(), String> {
    let pid = process::signal_daemon(cli.pid_file.as_deref(), DaemonSignal::Terminate)
        .map_err(|err| format!("{broken}\nNo usable PID file either: {err}\n{WITHOUT_FILE}"))?;
    eprintln!("rxh: warning: {broken}");
    println!("Sent SIGTERM to {pid}, the daemon of the PID file");
    Ok(())
}

/// Connections the listeners of a stopping daemon wait for, from `/status`.
fn pending_connections(status: &Value) -> u64 {
    let servers = status["servers"].as_array().into_iter().flatten();
    servers
        .filter_map(|server| {
            let pending = server["state"].as_str()?.strip_prefix("shutting_down (")?;
            pending.split(' ').next()?.parse::<u64>().ok()
        })
        .sum()
}

/// What a stopping daemon with `pending` open connections waits for.
async fn draining(client: &AdminClient, pending: u64) -> String {
    let limit = match client.get("/config").await {
        Ok(config) => match config["grace_period"].as_str() {
            Some(grace) => format!("for up to {grace} (grace_period)"),
            None => String::from(
                "without a time limit: set grace_period in the configuration to have one",
            ),
        },
        Err(_) => String::from("to finish"),
    };
    format!("waiting for {pending} open connection(s), {limit}")
}

async fn stop(cli: &Cli, client: &AdminClient) -> Result<(), String> {
    match client.post("/stop", None).await {
        Ok(_) => {
            let mut is_told = false;
            for _ in 0..300 {
                match client.get("/status").await {
                    Err(ClientError::Unreachable(_)) => {
                        println!("rxh stopped");
                        return Ok(());
                    }
                    Ok(status) if !is_told => {
                        let pending = pending_connections(&status);
                        if pending > 0 {
                            is_told = true;
                            eprintln!("rxh: {}", draining(client, pending).await);
                        }
                    }
                    Ok(_) | Err(_) => {}
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            println!("rxh is stopping, still draining connections");
            Ok(())
        }
        Err(err @ ClientError::Unreachable(_)) => {
            let pid = signal_instead(cli, DaemonSignal::Terminate, &err)?;
            println!("Sent SIGTERM to {pid}");
            Ok(())
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Passes on what the daemon says waits for a restart, if anything does.
fn print_restart(answer: &Value) {
    if let Some(restart) = answer["restart"].as_str() {
        eprintln!("rxh: warning: {restart}");
    }
}

async fn reload(cli: &Cli, client: &AdminClient) -> Result<(), String> {
    match client.post("/reload", None).await {
        Ok(answer) => {
            println!("Configuration reloaded");
            print_restart(&answer);
            Ok(())
        }
        Err(err @ ClientError::Unreachable(_)) => {
            let pid = signal_instead(cli, DaemonSignal::Reload, &err)?;
            println!("Sent SIGHUP to {pid}");
            Ok(())
        }
        Err(err) => Err(err.of_change("reload rejected, the running configuration is unchanged")),
    }
}

/// Signals the daemon of the PID file, for a daemon that does not answer on
/// its admin address. When `--admin` names another machine, only
/// with `--pid-file`: the default one is of a daemon of this machine.
fn signal_instead(
    cli: &Cli,
    signal: DaemonSignal,
    unreachable: &ClientError,
) -> Result<i32, String> {
    let is_elsewhere = match &cli.admin {
        Some(AdminAddress::Https { .. }) => true,
        Some(AdminAddress::Local(AdminListen::Tcp(address))) => {
            !address.ip().is_loopback() && !address.ip().is_unspecified()
        }
        Some(AdminAddress::Local(AdminListen::Unix(_))) | None => false,
    };
    if is_elsewhere && cli.pid_file.is_none() {
        return Err(unreachable.to_string());
    }
    process::signal_daemon(cli.pid_file.as_deref(), signal)
        .map_err(|err| format!("{unreachable}; and no usable PID file: {err}"))
}

/// Asks the daemon to hand its sockets to a new process and waits until
/// that process answers on the admin API.
async fn upgrade(cli: &Cli, client: &AdminClient) -> Result<(), String> {
    let old = match client.get("/status").await {
        Ok(status) => status["pid"].clone(),
        Err(err @ ClientError::Unreachable(_)) => {
            let pid = signal_instead(cli, DaemonSignal::Upgrade, &err)?;
            println!("Sent SIGUSR2 to {pid}");
            return Ok(());
        }
        Err(err) => return Err(err.to_string()),
    };
    // The old process stops as soon as the new one is ready, which can cut
    // its answer short: only an error it reports is a failure.
    if let Err(ClientError::Api { message, .. }) = client.post("/upgrade", None).await {
        return Err(format!(
            "upgrade failed, the running daemon is unchanged: {message}"
        ));
    }
    // Both processes answer on the admin address until the old one stops.
    for _ in 0..300 {
        if let Ok(status) = client.get("/status").await
            && status["pid"] != old
        {
            println!(
                "rxh upgraded: process {} (version {}) took over from {old}",
                status["pid"],
                status["version"].as_str().unwrap_or("?")
            );
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!(
        "the new process did not take over, {old} keeps serving: see its log"
    ))
}

async fn health(client: &AdminClient) -> Result<(), String> {
    match client.get_text("/healthz").await {
        Ok(_) => {
            println!("ok");
            Ok(())
        }
        Err(err @ ClientError::Unreachable(_)) => Err(format!("daemon is not running: {err}")),
        Err(err) => Err(err.to_string()),
    }
}

async fn status(client: &AdminClient, raw: bool) -> Result<(), String> {
    let status = client.get("/status").await.map_err(|err| err.to_string())?;

    if raw {
        println!(
            "{}",
            serde_json::to_string_pretty(&status).map_err(|err| err.to_string())?
        );
        return Ok(());
    }

    println!(
        "rxh {}  pid {}  up {}s  admin {}",
        status["version"].as_str().unwrap_or("?"),
        status["pid"],
        status["uptime_seconds"],
        status["admin"].as_str().unwrap_or("?"),
    );
    if let Some(path) = status["config_path"].as_str() {
        println!("config {path}");
    }
    if let Some(dashboard) = status["dashboard"].as_str() {
        println!("dashboard {dashboard}");
    }

    println!("\n{:<24} {:<6} {:<16} STATE", "LISTEN", "PROTO", "NAME");
    for server in status["servers"].as_array().into_iter().flatten() {
        println!(
            "{:<24} {:<6} {:<16} {}",
            server["listen"].as_str().unwrap_or("?"),
            server["protocol"].as_str().unwrap_or("?"),
            server["name"].as_str().unwrap_or("-"),
            server["state"].as_str().unwrap_or("?"),
        );
    }

    for pool in status["pools"].as_array().into_iter().flatten() {
        println!();
        print_pool(pool);
    }
    Ok(())
}

async fn cert_list(client: &AdminClient, raw: bool) -> Result<(), String> {
    let certificates = client
        .get("/certificates")
        .await
        .map_err(|err| err.to_string())?;
    if raw {
        println!(
            "{}",
            serde_json::to_string_pretty(&certificates).map_err(|err| err.to_string())?
        );
        return Ok(());
    }
    let certificates = certificates.as_array().cloned().unwrap_or_default();
    if certificates.is_empty() {
        println!("No TLS listener");
        return Ok(());
    }
    println!(
        "{:<22} {:<30} {:<20} {:>5} {:<6} SOURCE",
        "LISTEN", "HOSTS", "EXPIRES", "DAYS", "OCSP"
    );
    for certificate in &certificates {
        println!("{}", cert_row(certificate));
    }
    Ok(())
}

/// One line of `rxh cert list`.
fn cert_row(certificate: &Value) -> String {
    let strings = |field: &str| -> Vec<&str> {
        certificate[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let mut hosts = strings("hosts");
    if hosts.is_empty() {
        hosts = strings("names");
    }
    let mut hosts = hosts.join(",");
    if certificate["default"].as_bool() == Some(true) {
        hosts.push_str(" (default)");
    }
    // `2026-11-19T10:00:00.000Z` without the milliseconds.
    let expires = certificate["not_after"].as_str().unwrap_or("?");
    let expires = expires.split('.').next().unwrap_or(expires);
    let days = certificate["days_left"].as_i64().unwrap_or(0);
    let days = if days < 0 {
        String::from("EXPIRED")
    } else {
        days.to_string()
    };
    let source = match certificate["cert_file"].as_str() {
        Some(file) => file,
        None => certificate["source"].as_str().unwrap_or("?"),
    };
    let ocsp = if certificate["ocsp_stapled"].as_bool() == Some(true) {
        "yes"
    } else {
        "no"
    };
    format!(
        "{:<22} {:<30} {:<20} {:>5} {:<6} {source}",
        certificate["listen"].as_str().unwrap_or("?"),
        hosts,
        expires,
        days,
        ocsp,
    )
}

async fn cert_reload(client: &AdminClient) -> Result<(), String> {
    let answer = client
        .post("/certificates/reload", None)
        .await
        .map_err(|err| format!("certificate reload failed: {err}"))?;
    let reloaded = answer["reloaded"].as_array().cloned().unwrap_or_default();
    if reloaded.is_empty() {
        println!("No certificate files to reload");
    }
    for cert in reloaded {
        println!("Reloaded {}", cert.as_str().unwrap_or("?"));
    }
    Ok(())
}

/// How often `rxh cert renew` asks whether its order ended.
const RENEW_POLL: Duration = Duration::from_millis(500);

/// Orders the certificate of `name` once and waits for the outcome. The
/// daemon gives up by itself on an authority that does not answer.
async fn cert_renew(client: &AdminClient, name: &str) -> Result<(), String> {
    let failed = |err: &dyn std::fmt::Display| format!("cannot renew {name}: {err}");
    client
        .post(&format!("/acme/{}/renew", encode(name)), None)
        .await
        .map_err(|err| failed(&err))?;
    println!("Ordering a certificate for {name}...");
    loop {
        tokio::time::sleep(RENEW_POLL).await;
        let names = client.get("/acme").await.map_err(|err| failed(&err))?;
        let status = names.as_array().into_iter().flatten().find(|status| {
            let found = status["name"].as_str().unwrap_or_default();
            found.eq_ignore_ascii_case(name)
        });
        let Some(status) = status else {
            return Err(failed(&"the running configuration no longer has it"));
        };
        if status["state"] == "ordering" {
            continue;
        }
        if let Some(err) = status["error"].as_str() {
            return Err(failed(&err));
        }
        println!("Renewed the certificate of {name}");
        return Ok(());
    }
}

fn print_pool(pool: &Value) {
    println!(
        "pool {} ({})",
        pool["name"].as_str().unwrap_or("?"),
        pool["policy"].as_str().unwrap_or("?")
    );
    let upstreams = pool["upstreams"].as_array().cloned().unwrap_or_default();
    if upstreams.is_empty() {
        println!("  (no backends)");
        return;
    }
    println!(
        "  {:<28} {:>6} {:>9} {:>7} {:>9} {:>5}",
        "ADDRESS", "WEIGHT", "STATE", "ACTIVE", "REQUESTS", "FAILS"
    );
    for upstream in upstreams {
        let health = match (
            upstream["state"].as_str(),
            upstream["healthy"].as_bool(),
            upstream["available"].as_bool(),
        ) {
            (Some("drain"), ..) => "drain",
            (Some("maintenance"), ..) => "maint",
            // Nothing marked it down, and nothing looks. An older daemon
            // does not say whether it looks.
            (_, Some(true), Some(true)) if pool["checked"] == false => "unchecked",
            (_, Some(true), Some(true)) => "yes",
            (_, Some(true), _) => "full",
            (_, Some(false), _) => "NO",
            _ => "?",
        };
        let address = upstream["address"].as_str().unwrap_or("?");
        println!(
            "  {:<28} {:>6} {:>9} {:>7} {:>9} {:>5}",
            mark_backup(address, upstream["backup"] == true),
            // A JSON value ignores the width.
            upstream["weight"].to_string(),
            health,
            upstream["num_requests"].to_string(),
            upstream["total_requests"].to_string(),
            upstream["fails"].to_string(),
        );
        if let Some(error) = upstream["last_error"].as_str() {
            // Escaped: part of it can come from the backend.
            println!("    last connection failed: {}", error.escape_debug());
        }
    }
}

/// `address` for a list of backends, telling whether it is a backup.
fn mark_backup(address: &str, backup: bool) -> String {
    if backup {
        format!("{address} (backup)")
    } else {
        address.to_owned()
    }
}

/// `rxh validate`: loads the file at `path` as the daemon does, then reports
/// what it would not do. The files it names are looked for unless
/// `skip_files`.
fn validate(path: &Path, skip_files: bool) -> Result<(), String> {
    let config = rxh_server::load_config(path).map_err(|err| err.to_string())?;
    let files: Vec<PathBuf> = rxh_server::config_files(path).map_err(|err| err.to_string())?;
    for file in &files {
        let text: String =
            std::fs::read_to_string(file).map_err(|err| format!("{}: {err}", file.display()))?;
        for warning in deprecation::scan(&text) {
            eprintln!("warning: {}: {warning}", file.display());
        }
    }
    let mut errors: usize = 0;
    let mut findings = lint::lint(&config);
    if !skip_files {
        let base = path.parent().unwrap_or(Path::new(""));
        findings.extend(missing_files(&config, base));
    }
    for finding in findings {
        let kind = match finding.severity {
            Severity::Error => {
                errors += 1;
                "error"
            }
            Severity::Warning => "warning",
        };
        eprintln!("{kind}: {}: {}", path.display(), finding.message);
    }
    if errors > 0 {
        return Err(format!(
            "{}: {errors} error(s), part of it can never work",
            path.display()
        ));
    }
    // Those of the redirects to HTTPS too. Servers may share an address.
    let mut listeners: Vec<(bool, SocketAddr)> = Vec::new();
    for server in &config.with_https_redirects().servers {
        for &address in &server.listen {
            let listener = (server.protocol == Protocol::Udp, address);
            if address.port() == 0 || !listeners.contains(&listener) {
                listeners.push(listener);
            }
        }
    }
    let listeners = listeners.len();
    println!(
        "{}: OK ({} services, {listeners} listeners, {} pools)",
        path.display(),
        config.servers.len(),
        config.upstreams.len()
    );
    Ok(())
}

/// The certificates, keys and directories `config` needs that are not there.
/// The daemon looks for relative ones where it runs, which this command
/// cannot know: `base`, the directory of the file, or the current one will
/// do.
fn missing_files(config: &Config, base: &Path) -> Vec<Finding> {
    let mut findings: Vec<Finding> = Vec::new();
    for RequiredFile {
        key, path, kind, ..
    } in lint::required_files(config)
    {
        let mut problem = None;
        for candidate in [base.join(path), PathBuf::from(path)] {
            let (is_right, wanted) = match (std::fs::metadata(&candidate), kind) {
                (Ok(found), FileKind::File) => (!found.is_dir(), "is a directory, not a file"),
                (Ok(found), FileKind::Directory) => (found.is_dir(), "is not a directory"),
                (Err(err), _) if err.kind() == io::ErrorKind::PermissionDenied => {
                    // It may well be there for the user of the daemon.
                    let message = format!("{key}: cannot look for {path}: {err}");
                    problem = Some(Finding::warning(message));
                    break;
                }
                (Err(_), _) => (false, "does not exist"),
            };
            if is_right {
                problem = None;
                break;
            }
            problem.get_or_insert_with(|| {
                Finding::error(format!("{key}: {} {wanted}", candidate.display()))
            });
        }
        findings.extend(problem);
    }
    findings
}

fn policies() {
    let descriptions = [
        (Policy::Random, "random available backend"),
        (
            Policy::RandomChoose,
            "sample `choose` (default 2) at random, take the least loaded",
        ),
        (Policy::First, "first available backend in order (failover)"),
        (Policy::RoundRobin, "rotate through backends"),
        (
            Policy::WeightedRoundRobin,
            "smooth weighted rotation (default)",
        ),
        (
            Policy::LeastConn,
            "fewest requests or connections in flight",
        ),
        (Policy::IpHash, "hash of the peer IP"),
        (
            Policy::ClientIpHash,
            "hash of the real client IP (trusted_proxies)",
        ),
        (Policy::UriHash, "hash of path and query (http)"),
        (Policy::Query, "hash of query parameter `key` (http)"),
        (Policy::Header, "hash of header `key` (http)"),
        (
            Policy::Cookie,
            "sticky sessions via signed cookie `key` (http)",
        ),
    ];
    for (policy, description) in descriptions {
        println!("{:<22} {description}", policy.name());
    }
}

/// File to edit: `--config`, else the daemon's file, else
/// [`config_path`].
async fn editable_config(cli: &Cli, client: &AdminClient) -> PathBuf {
    if let Some(path) = &cli.config {
        return path.clone();
    }
    match daemon_config(client).await {
        Ok(Some(path)) => path,
        Ok(None) | Err(_) => config_path(cli),
    }
}

/// The configuration file of the running daemon, `None` when no daemon
/// answers, it refuses this caller (the files are edited then, the way back
/// in without a password) or it runs without one. An error when the admin
/// socket exists and this user may not open it, or the connection to another
/// machine is not secure.
pub(crate) async fn daemon_config(client: &AdminClient) -> Result<Option<PathBuf>, String> {
    match client.get("/status").await {
        Ok(status) => Ok(status["config_path"].as_str().map(PathBuf::from)),
        Err(err @ (ClientError::Denied(_) | ClientError::Insecure(_))) => Err(err.to_string()),
        Err(_) => Ok(None),
    }
}

/// True if the daemon runs on the configuration the CLI is pointed at: the
/// file of [`config_path`], or any file when no `--config` is given and that
/// file does not exist.
pub(crate) fn runs_on(cli: &Cli, daemon: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or(path.to_owned());
    let ours = config_path(cli);
    canonical(&ours) == canonical(daemon) || (cli.config.is_none() && !ours.exists())
}

/// Saves `change`: through the daemon when it runs on this configuration,
/// so it writes files the user of the CLI may not, else on the files.
/// Prints what was done.
async fn save(cli: &Cli, client: &AdminClient, change: &Edit) -> Result<(), String> {
    save_to(cli, client, change, "/config/edit").await?;
    Ok(())
}

/// [`save`], and reloads the daemon if it runs. A daemon that refuses the
/// new configuration puts its files back.
async fn save_and_reload(cli: &Cli, client: &AdminClient, change: &Edit) -> Result<(), String> {
    if save_to(cli, client, change, "/config/edit?reload=true").await? {
        println!("Daemon reloaded");
        return Ok(());
    }
    apply(client).await
}

/// Saves `change` through `route` of the daemon or on the files, see
/// [`save`]. Whether the daemon reloaded too: an older one does not.
async fn save_to(
    cli: &Cli,
    client: &AdminClient,
    change: &Edit,
    route: &str,
) -> Result<bool, String> {
    let mut reloaded = false;
    let message = match daemon_config(client).await? {
        Some(daemon) if runs_on(cli, &daemon) => {
            let body = serde_json::to_value(change).map_err(|err| err.to_string())?;
            let answer = client
                .post(route, Some(body))
                .await
                .map_err(|err| err.of_change("not saved"))?;
            reloaded = answer["reloaded"] == true;
            print_restart(&answer);
            answer["message"].as_str().unwrap_or("Saved").to_owned()
        }
        Some(_) | None => {
            let main = config_path(cli);
            change.apply(&main).map_err(|err| match err {
                SaveError::Invalid(message) | SaveError::Io(message) => message,
            })?
        }
    };
    println!("{message}");
    Ok(reloaded)
}

/// Prints the effective configuration.
async fn config_show(cli: &Cli, client: &AdminClient, json: bool) -> Result<(), String> {
    let config = match client.get("/config").await {
        Ok(config) => config,
        Err(ClientError::Unreachable(_)) => {
            let path = editable_config(cli, client).await;
            let config = rxh_server::load_config(&path).map_err(|err| err.to_string())?;
            // The secrets the daemon masks in `GET /config`.
            rxh_server::masked_config(&config).map_err(|err| err.to_string())?
        }
        Err(err) => return Err(err.to_string()),
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&config).map_err(|err| err.to_string())?
        );
        return Ok(());
    }
    let table: toml::Value =
        serde_json::from_value(without_nulls(config)).map_err(|err| err.to_string())?;
    print!(
        "{}",
        toml::to_string_pretty(&table).map_err(|err| err.to_string())?
    );
    Ok(())
}

/// TOML has no null: unset options are left out.
fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, without_nulls(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

/// Reloads the daemon after a configuration edit, if it runs.
async fn apply(client: &AdminClient) -> Result<(), String> {
    match client.post("/reload", None).await {
        Ok(_) => {
            println!("Daemon reloaded");
            Ok(())
        }
        Err(ClientError::Unreachable(_)) => {
            println!("Daemon not running, the change applies on the next start");
            Ok(())
        }
        Err(err) => Err(err.of_change("saved, but the daemon rejected the reload")),
    }
}

async fn upstream(cli: &Cli, client: &AdminClient, command: UpstreamCommand) -> Result<(), String> {
    match command {
        UpstreamCommand::List { pool } => {
            let path = match &pool {
                Some(pool) => format!("/pools/{}", encode(pool)),
                None => String::from("/pools"),
            };
            match client.get(&path).await {
                Ok(Value::Array(pools)) => pools.iter().for_each(print_pool),
                Ok(pool) => print_pool(&pool),
                Err(ClientError::Unreachable(_)) => {
                    println!("(daemon not running, showing the configuration file)\n");
                    list_pools_from_file(&editable_config(cli, client).await, pool.as_deref())?;
                }
                Err(err) => return Err(err.to_string()),
            }
            Ok(())
        }
        UpstreamCommand::Add {
            pool,
            address,
            weight,
            backup,
            persistence,
        } => {
            if !persistence.no_save {
                let change = Edit::AddBackend {
                    pool: pool.clone(),
                    address: address.clone(),
                    weight,
                    backup,
                };
                save(cli, client, &change).await?;
            }
            let body = json!({ "address": address, "weight": weight, "backup": backup });
            match client
                .post(&format!("/pools/{}/upstreams", encode(&pool)), Some(body))
                .await
            {
                Ok(_) => println!("Added {address} to pool {pool} on the running daemon"),
                // `--no-save` added it, or a part of its port range, before.
                Err(ClientError::Api {
                    status: StatusCode::CONFLICT,
                    ..
                }) if !persistence.no_save => {
                    add_missing(client, &pool, &address, weight, backup).await?;
                }
                Err(ClientError::Unreachable(_)) if !persistence.no_save => {
                    println!("Daemon not running, the change applies on the next start");
                }
                Err(err) => return Err(err.to_string()),
            }
            Ok(())
        }
        UpstreamCommand::Remove {
            pool,
            address,
            persistence,
        } => {
            if !persistence.no_save {
                let change = Edit::RemoveBackend {
                    pool: pool.clone(),
                    address: address.clone(),
                };
                save(cli, client, &change).await?;
            }
            let body = json!({ "address": address });
            match client
                .delete(&format!("/pools/{}/upstreams", encode(&pool)), body)
                .await
            {
                // `--no-save` removed it before, or it is a port range: the
                // daemon has a backend for each port.
                Err(ClientError::Api {
                    status: StatusCode::NOT_FOUND,
                    ..
                }) if !persistence.no_save => {
                    remove_rest(client, &pool, &address).await?;
                }
                Ok(_) => println!("Removed {address} from pool {pool} on the running daemon"),
                Err(ClientError::Unreachable(_)) if !persistence.no_save => {
                    println!("Daemon not running, the change applies on the next start");
                }
                Err(err) => return Err(err.to_string()),
            }
            Ok(())
        }
        UpstreamCommand::Drain(member) => set_state(client, &member, BackendState::Drain).await,
        UpstreamCommand::Maintenance(member) => {
            set_state(client, &member, BackendState::Maintenance).await
        }
        UpstreamCommand::Ready(member) => set_state(client, &member, BackendState::Ready).await,
    }
}

/// The members `address`, which may be a range of ports, stands for.
fn members_of(address: &str, weight: u32) -> Result<Vec<Backend>, String> {
    UpstreamGroup::with_backends(vec![Backend {
        address: address.to_owned(),
        weight,
        backup: false,
    }])
    .expanded_backends()
}

/// Members of `pool` in the running daemon: address and weight.
async fn running_members(
    client: &AdminClient,
    pool: &str,
) -> Result<Vec<(String, u64)>, ClientError> {
    let status = client.get(&format!("/pools/{}", encode(pool))).await?;
    let upstreams = status["upstreams"].as_array().into_iter().flatten();
    Ok(upstreams
        .filter_map(|upstream| {
            let address = upstream["address"].as_str()?.to_owned();
            Some((address, upstream["weight"].as_u64()?))
        })
        .collect())
}

/// Adds to the running daemon the backends of `address`, which was saved,
/// that it does not have yet.
async fn add_missing(
    client: &AdminClient,
    pool: &str,
    address: &str,
    weight: u32,
    backup: bool,
) -> Result<(), String> {
    let saved = |err: ClientError| err.of_change("saved, but not added to the running daemon");
    let running = running_members(client, pool).await.map_err(saved)?;
    for backend in members_of(address, weight)? {
        let address = &backend.address;
        match running.iter().find(|(member, _)| member == address) {
            Some((_, old)) if *old != u64::from(weight) => eprintln!(
                "rxh: warning: pool {pool} on the running daemon already has {address}, with \
                 weight {old}: `rxh reload` applies the saved weight {weight}"
            ),
            Some(_) => println!("Pool {pool} on the running daemon already has {address}"),
            None => {
                let body = json!({ "address": address, "weight": weight, "backup": backup });
                let path = format!("/pools/{}/upstreams", encode(pool));
                client.post(&path, Some(body)).await.map_err(saved)?;
                println!("Added {address} to pool {pool} on the running daemon");
            }
        }
    }
    Ok(())
}

/// Removes from the running daemon the backends of `address`, which was
/// removed from the file, that it still has.
async fn remove_rest(client: &AdminClient, pool: &str, address: &str) -> Result<(), String> {
    let saved = |err: ClientError| err.of_change("saved, but not removed from the running daemon");
    let running = running_members(client, pool).await.map_err(saved)?;
    let mut removed = false;
    for backend in members_of(address, 1)? {
        let address = &backend.address;
        if running.iter().any(|(member, _)| member == address) {
            let body = json!({ "address": address });
            let path = format!("/pools/{}/upstreams", encode(pool));
            client.delete(&path, body).await.map_err(saved)?;
            println!("Removed {address} from pool {pool} on the running daemon");
            removed = true;
        }
    }
    if !removed {
        println!("Pool {pool} on the running daemon no longer has {address}");
    }
    Ok(())
}

async fn set_state(
    client: &AdminClient,
    member: &Member,
    state: BackendState,
) -> Result<(), String> {
    let Member { pool, address } = member;
    let body = json!({ "address": address, "state": state });
    let status = client
        .post(
            &format!("/pools/{}/upstreams/state", encode(pool)),
            Some(body),
        )
        .await
        .map_err(|err| match err {
            ClientError::Unreachable(_) => {
                format!("{err}; backend states only exist in a running daemon")
            }
            err => err.to_string(),
        })?;
    let in_flight = status["upstreams"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|upstream| upstream["address"] == address.as_str())
        .map_or(0, |upstream| upstream["num_requests"].as_u64().unwrap_or(0));
    println!("{address} of pool {pool} is now {state} ({in_flight} requests in flight)");
    Ok(())
}

fn list_pools_from_file(path: &Path, only: Option<&str>) -> Result<(), String> {
    let config = rxh_server::load_config(path).map_err(|err| err.to_string())?;
    for (name, group) in &config.upstreams {
        if only.is_some_and(|only| only != name) {
            continue;
        }
        println!("pool {name} ({})", group.policy);
        for backend in &group.backends {
            println!(
                "  {:<28} weight {}",
                mark_backup(&backend.address, backend.backup),
                backend.weight
            );
        }
    }
    Ok(())
}

async fn pool(cli: &Cli, client: &AdminClient, command: PoolCommand) -> Result<(), String> {
    match command {
        PoolCommand::List => match client.get("/pools").await {
            Ok(pools) => {
                for pool in pools.as_array().into_iter().flatten() {
                    let count = pool["upstreams"].as_array().map_or(0, Vec::len);
                    println!(
                        "{:<24} {:<22} {count} backends",
                        pool["name"].as_str().unwrap_or("?"),
                        pool["policy"].as_str().unwrap_or("?")
                    );
                }
                Ok(())
            }
            Err(ClientError::Unreachable(_)) => {
                list_pools_from_file(&editable_config(cli, client).await, None)
            }
            Err(err) => Err(err.to_string()),
        },
        PoolCommand::Add {
            name,
            policy,
            backends,
            key,
            retries,
            health_uri,
            health_interval,
            fail_duration,
            file,
        } => {
            let spec = PoolSpec {
                policy,
                backends,
                key,
                retries,
                health_uri,
                health_interval,
                fail_duration,
            };
            save_and_reload(cli, client, &Edit::AddPool { name, spec, file }).await
        }
        PoolCommand::Remove { name } => {
            save_and_reload(cli, client, &Edit::RemovePool { name }).await
        }
    }
}

async fn service(cli: &Cli, client: &AdminClient, command: ServiceCommand) -> Result<(), String> {
    match command {
        ServiceCommand::List => {
            let path = editable_config(cli, client).await;
            let config = rxh_server::load_config(&path).map_err(|err| err.to_string())?;
            println!("{:<16} {:<6} {:<36} TARGET", "NAME", "PROTO", "LISTEN");
            for server in &config.servers {
                let listen: Vec<String> = server.listen.iter().map(ToString::to_string).collect();
                let targets: Vec<String> = server.patterns.iter().map(describe_target).collect();
                println!(
                    "{:<16} {:<6} {:<36} {}",
                    server.name.as_deref().unwrap_or("-"),
                    server.protocol,
                    listen.join(","),
                    targets.join(", ")
                );
            }
            Ok(())
        }
        ServiceCommand::Add {
            listen,
            protocol,
            to,
            serve,
            name,
            uri,
            host,
            file,
        } => {
            let protocol = match protocol {
                ServiceProtocol::Http => "http",
                ServiceProtocol::Tcp => "tcp",
                ServiceProtocol::Udp => "udp",
            };
            let serve = match serve {
                Some(dir) => Some(
                    std::fs::canonicalize(&dir)
                        .map_err(|err| format!("{}: {err}", dir.display()))?
                        .to_string_lossy()
                        .into_owned(),
                ),
                None => None,
            };
            let spec = ServiceSpec {
                listen,
                protocol: protocol.to_owned(),
                to,
                serve,
                name,
                uri,
                host,
            };
            save_and_reload(cli, client, &Edit::AddService { spec, file }).await
        }
        ServiceCommand::Remove {
            service,
            name,
            host,
            all,
        } => {
            let change = Edit::RemoveService {
                service,
                name,
                host,
                all,
            };
            save_and_reload(cli, client, &change).await
        }
    }
}

fn describe_target(pattern: &rxh_core::config::Pattern) -> String {
    let target = match &pattern.action {
        Action::Forward(Forward::Group(name)) => format!("@{name}"),
        Action::Forward(Forward::Inline(group)) => {
            let addresses: Vec<&str> = group.backends.iter().map(|b| b.address.as_str()).collect();
            addresses.join(" ")
        }
        Action::Forward(Forward::Split(split)) => {
            let pools: Vec<String> = split
                .iter()
                .map(|target| format!("@{}={}", target.pool, target.weight))
                .collect();
            pools.join(" ")
        }
        Action::Serve(files) => format!("files {}", files.root),
        Action::Redirect(redirect) => format!("redirect {}", redirect.to),
        Action::Subroute(entries) => {
            let targets: Vec<String> = entries.iter().map(describe_target).collect();
            format!("[{}]", targets.join(", "))
        }
    };
    if pattern.uri == "/" {
        target
    } else {
        format!("{} -> {target}", pattern.uri)
    }
}

/// Percent-encodes a path segment.
pub(crate) fn encode(segment: &str) -> String {
    segment
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_targets_show_pools_and_weights() {
        let config = rxh_core::config::Config::from_toml(
            "[upstream.v1]\nbackends = [\"127.0.0.1:1\"]\n\
             [upstream.v2]\nbackends = [\"127.0.0.1:2\"]\n\
             [[server]]\nlisten = \"127.0.0.1:0\"\n\
             forward = [{ pool = \"v1\", weight = 9 }, { pool = \"v2\" }]\n",
        )
        .unwrap();
        assert_eq!(
            describe_target(&config.servers[0].patterns[0]),
            "@v1=9 @v2=1"
        );
    }

    #[test]
    fn cert_rows_mark_expired_and_fall_back_to_names() {
        let row = cert_row(&json!({
            "listen": "0.0.0.0:443",
            "hosts": [],
            "names": ["a.test", "b.test"],
            "not_after": "2001-01-01T00:00:00.000Z",
            "days_left": -3,
            "default": false,
            "source": "acme",
            "ocsp_stapled": true,
        }));
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            [
                "0.0.0.0:443",
                "a.test,b.test",
                "2001-01-01T00:00:00",
                "EXPIRED",
                "yes",
                "acme"
            ]
        );
    }

    #[test]
    fn describes_subroute_targets() {
        let config = rxh_core::config::Config::from_toml(
            "[[server]]\nlisten = \"127.0.0.1:1\"\nprotocol = \"tcp\"\nmatch = [\n\
             { subroute = [{ forward = \"a:1\" }, { forward = \"@b\" }] }]\n\
             [upstream.b]\nbackends = [\"b:1\"]",
        )
        .expect("valid");
        assert_eq!(describe_target(&config.servers[0].patterns[0]), "[a:1, @b]");
    }

    #[test]
    fn targets_are_described_per_action() {
        let config = rxh_core::config::Config::from_toml(
            r#"
[upstream.api]
backends = ["127.0.0.1:1"]

[[server]]
listen = "127.0.0.1:0"
[[server.match]]
uri = "/api/*"
forward = "@api"
[[server.match]]
uri = "/inline/*"
forward = ["127.0.0.1:2", "127.0.0.1:3"]
[[server.match]]
uri = "/old"
redirect = "/new"
[[server.match]]
serve = "/srv/www"
"#,
        )
        .expect("valid");
        let described: Vec<String> = config.servers[0]
            .patterns
            .iter()
            .map(describe_target)
            .collect();
        assert_eq!(
            described,
            [
                "/api/* -> @api",
                "/inline/* -> 127.0.0.1:2 127.0.0.1:3",
                "/old -> redirect /new",
                "files /srv/www",
            ]
        );
    }

    #[test]
    fn nulls_are_dropped_recursively() {
        let value = json!({
            "a": null,
            "b": { "c": null, "d": 1 },
            "e": [{ "f": null, "g": "x" }, null],
        });
        assert_eq!(
            without_nulls(value),
            json!({ "b": { "d": 1 }, "e": [{ "g": "x" }, null] })
        );
    }

    #[test]
    fn validate_rejects_a_missing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = validate(&dir.path().join("absent.toml"), false).expect_err("missing");
        assert!(err.contains("absent.toml"), "{err}");
    }

    #[test]
    fn the_file_of_the_service_is_used_when_the_directory_has_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let local = dir.path().join("rxh.toml");
        let system = dir.path().join("etc-rxh.toml");
        let given = Path::new("given.toml");
        let path = |config| config_path_in(config, &local, Some(&system)).used;
        let ignored = |config| config_path_in(config, &local, Some(&system)).ignored;

        // Neither exists: the local file, to be created.
        assert_eq!(path(None), local);
        assert_eq!(ignored(None), None);
        std::fs::write(&system, "").expect("write");
        assert_eq!(path(None), system);
        assert_eq!(ignored(None), None);
        std::fs::write(&local, "").expect("write");
        assert_eq!(path(None), local, "the directory wins");
        assert_eq!(
            ignored(None),
            Some(system.clone()),
            "and the service file is named"
        );
        assert_eq!(path(Some(given)), given, "--config wins");
        assert_eq!(ignored(Some(given)), None, "a file given is no surprise");
        std::fs::remove_file(&local).expect("remove");
        assert_eq!(config_path_in(None, &local, None).used, local);
    }

    #[test]
    fn admin_settings_report_a_broken_file_and_default_a_missing_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rxh.toml");
        assert_eq!(
            admin_settings(&path).expect("missing file").listen,
            Admin::default().listen
        );

        std::fs::write(&path, "[admin\nlisten = 1").expect("write");
        let err = admin_settings(&path).expect_err("unparseable file");
        assert!(err.contains("rxh.toml"), "{err}");

        // A secret of the daemon does not keep the CLI from its address.
        std::fs::write(
            &path,
            "[admin]\nlisten = \"127.0.0.1:2999\"\ntoken = \"{env.RXH_TEST_UNSET_TOKEN}\"\n\
             [[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{env.RXH_TEST_UNSET}\"\n",
        )
        .expect("write");
        let admin = admin_settings(&path).expect("placeholders without values");
        assert_eq!(admin.listen.to_string(), "127.0.0.1:2999");
        assert_eq!(admin.token, None, "a placeholder is not a token");
    }

    #[test]
    fn encodes_inline_pool_names() {
        assert_eq!(encode("server[0]#1"), "server%5B0%5D%231");
        assert_eq!(encode("api"), "api");
    }
}
