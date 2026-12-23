//! Command line definition.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};

use rxh_core::address;

use crate::client::AdminAddress;

/// RXH: reverse proxy and layer 4 load balancer (HTTP, TCP, UDP) with a
/// daemon and live upstream management.
#[derive(Debug, Parser)]
#[command(name = "rxh", version = rxh_server::VERSION, about, long_about = None)]
pub(crate) struct Cli {
    /// Configuration file. Commands that edit the configuration use the file
    /// of the running daemon when this is not given.
    #[arg(short, long, global = true, value_name = "FILE", env = "RXH_CONFIG")]
    pub(crate) config: Option<PathBuf>,

    /// Admin API address of the running daemon: `ip:port` or
    /// `unix//path/to/admin.sock` on this machine, `https://host:port` on
    /// another one. Defaults to `[admin] listen` from the configuration
    /// file, or 127.0.0.1:2019.
    #[arg(long, global = true, value_name = "ADDR", env = "RXH_ADMIN")]
    pub(crate) admin: Option<AdminAddress>,

    /// PEM file with the certificate authorities to trust for an
    /// `https://` admin address, instead of the public ones: a private CA,
    /// or the self-signed certificate of the daemon.
    #[arg(long, global = true, value_name = "FILE", env = "RXH_ADMIN_CA")]
    pub(crate) admin_ca: Option<PathBuf>,

    /// Token of the admin API. Defaults to `[admin] token` from the
    /// configuration file when the address is the one of that file. Never
    /// sent to another machine without HTTPS.
    #[arg(
        long,
        global = true,
        value_name = "TOKEN",
        env = "RXH_ADMIN_TOKEN",
        hide_env_values = true
    )]
    pub(crate) admin_token: Option<String>,

    /// Admin address of the configuration `rxh run` writes when the file
    /// does not exist: the admin API over HTTPS with a self-signed
    /// certificate, and no server. Without it a missing file is an error.
    #[arg(
        long,
        global = true,
        value_name = "ADDR",
        env = "RXH_INIT_ADMIN",
        value_parser = address::parse_listen
    )]
    pub(crate) init_admin: Option<SocketAddr>,

    /// PID file of a daemon started with `rxh start`, which locks it while it
    /// runs and removes it on exit. `stop`, `reload` and `upgrade` use it
    /// without the admin API, and refuse a file no daemon holds. Defaults to
    /// `/run/rxh/rxh.pid` for root and `$XDG_RUNTIME_DIR/rxh/rxh.pid` for
    /// other users (`/tmp/rxh-UID/rxh.pid` without a session).
    #[arg(long, global = true, value_name = "FILE")]
    pub(crate) pid_file: Option<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Run in the foreground (default).
    Run,

    /// Start as a background daemon. Returns once it serves, or fails with
    /// the error it logged.
    Start {
        /// Log file. Defaults to the PID file with a `.log` extension.
        #[arg(long, value_name = "FILE")]
        log_file: Option<PathBuf>,
    },

    /// Stop the daemon gracefully.
    Stop,

    /// Reload the configuration file without dropping connections.
    Reload,

    /// Replace the running daemon with the binary now on disk without
    /// closing the listening sockets (Linux).
    Upgrade,

    /// Show listeners, pools and backend health.
    Status {
        /// Print the raw JSON from the admin API.
        #[arg(long)]
        json: bool,
    },

    /// Check whether the daemon is running and ready to serve. Exits 0 when
    /// `GET /healthz` answers 200, 1 otherwise. Designed for container
    /// `HEALTHCHECK` instructions.
    Health,

    /// Live requests per second, error rate, latency, requests in flight
    /// and healthy backends of every pool, refreshed from `GET /metrics`.
    /// Errors are failed connections plus 5xx responses; latency is the
    /// mean time to the response headers.
    Top {
        /// Time between refreshes, like `1s` or `500ms`.
        #[arg(short, long, default_value = "1s", value_parser = positive_duration)]
        interval: Duration,

        /// Stop after this many refreshes instead of running until
        /// interrupted.
        #[arg(short = 'n', long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        count: Option<u32>,
    },

    /// Check the configuration file and exit. What can never work is an
    /// error, what is probably a mistake a warning. The daemon starts with
    /// both: only what it refuses to load stops it.
    Validate {
        /// Do not look for the certificates, keys and directories the file
        /// names, for a check on another machine.
        #[arg(long)]
        skip_files: bool,
    },

    /// Rewrite configuration files in canonical layout: no indentation, one
    /// space around `=`, one blank line before each table, comments kept.
    /// Formats the configuration file when no FILE is given.
    Fmt {
        /// Files to format.
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,

        /// Change nothing; list the files that are not formatted and fail
        /// if there is any.
        #[arg(long)]
        check: bool,
    },

    /// Convert a Caddyfile or an nginx configuration into RXH TOML, printed
    /// on standard output. What has no RXH equivalent is left out, listed
    /// on standard error and as comments at the top of the output. When that
    /// is access control, the requests it protects are refused with 403 and
    /// the command fails.
    Adapt {
        /// File to convert.
        #[arg(value_name = "FILE")]
        file: PathBuf,

        /// Format of FILE. By default from its name (`Caddyfile`, `*.conf`,
        /// `nginx*`), else nginx when a line ends with `;`.
        #[arg(long, value_enum)]
        adapter: Option<Adapter>,

        /// Leave open the requests whose access control cannot be
        /// converted, and succeed.
        #[arg(long)]
        allow_open: bool,
    },

    /// Print the JSON schema of the configuration file, for completion and
    /// validation in editors (`#:schema` in Taplo, Even Better TOML).
    Schema,

    /// Manage backends of a load balancing pool.
    #[command(subcommand, visible_alias = "peer")]
    Upstream(UpstreamCommand),

    /// Manage load balancing pools (`[upstream.NAME]` tables).
    #[command(subcommand, visible_alias = "group")]
    Pool(PoolCommand),

    /// Manage services (`[[server]]` listeners).
    #[command(subcommand)]
    Service(ServiceCommand),

    /// Certificates served by the running daemon.
    #[command(subcommand, visible_alias = "certs")]
    Cert(CertCommand),

    /// List load balancing policies.
    Policies,

    /// Hash the password read from standard input, for `basic_auth` users.
    HashPassword,

    /// Manage the accounts of the admin API in the users file, with or
    /// without a running daemon.
    #[command(subcommand)]
    User(UserCommand),

    /// Print the shell completion script for SHELL to standard output.
    Completions {
        /// Shell to complete for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },

    /// Print the rxh(1) man page, or write one page per command to a
    /// directory.
    Man {
        /// Write `rxh.1` and `rxh-COMMAND.1` pages into this directory
        /// instead of printing `rxh.1` to standard output.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },

    /// Show the effective configuration, with includes merged.
    #[command(subcommand)]
    Config(ConfigCommand),

    /// Serve a directory over HTTP right now, without a configuration file.
    FileServer {
        /// Address to listen on, `:port` for every IPv4 address.
        #[arg(
            short,
            long,
            default_value = "127.0.0.1:8080",
            value_name = "ADDR",
            value_parser = address::parse_listen
        )]
        listen: SocketAddr,

        /// Directory to serve.
        #[arg(short, long, default_value = ".", value_name = "DIR")]
        root: PathBuf,

        /// Do not list directories that have no index file.
        #[arg(long)]
        no_browse: bool,

        /// Answer 404 for file names that match, such as `*.key`, and leave
        /// them out of the lists. Repeatable.
        #[arg(long, value_name = "PATTERN")]
        hide: Vec<String>,

        /// Serve the files and directories whose name starts with a dot too.
        #[arg(long)]
        dotfiles: bool,

        /// Compress responses with zstd and gzip on the fly.
        #[arg(long)]
        encode: bool,
    },

    /// Proxy an address to backends right now, without a configuration file.
    ReverseProxy {
        /// Address to listen on, `:port` for every IPv4 address.
        #[arg(
            short,
            long,
            default_value = "127.0.0.1:8080",
            value_name = "ADDR",
            value_parser = address::parse_listen
        )]
        from: SocketAddr,

        /// Backend `host:port`, `:port` for this machine. Repeatable, or
        /// several after one `--to`.
        #[arg(
            short,
            long,
            required = true,
            num_args = 1..,
            value_name = "BACKEND",
            value_parser = target
        )]
        to: Vec<String>,

        /// Load balancing policy (see `rxh policies`).
        #[arg(short, long, default_value = "weighted_round_robin")]
        policy: String,

        /// Protocol.
        #[arg(long, value_enum, default_value = "http")]
        protocol: ServiceProtocol,

        /// Only answer requests for this host name (http only).
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
    },
}

/// Commands on `[admin] users`. A password is asked twice on a terminal,
/// or read as one line from standard input.
#[derive(Debug, Subcommand)]
pub(crate) enum UserCommand {
    /// List the users with their roles.
    #[command(visible_alias = "ls")]
    List,

    /// Add a user. The first user of the file is an administrator.
    Add {
        /// User name.
        name: String,

        /// Role, repeatable. Defaults to `admin` for the first user, else
        /// none.
        #[arg(short, long = "role", value_name = "ROLE")]
        roles: Vec<String>,
    },

    /// Set the password of a user. Ends its sessions in a running daemon.
    Passwd {
        /// User name.
        name: String,
    },

    /// Remove a user. The last administrator cannot be removed.
    #[command(visible_alias = "rm")]
    Remove {
        /// User name.
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Print the effective configuration: the running daemon's when it is
    /// reachable, else the files.
    Show {
        /// Print JSON instead of TOML.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum CertCommand {
    /// List the certificates of every TLS listener, soonest expiry first.
    #[command(visible_alias = "ls")]
    List {
        /// Print the raw JSON from the admin API.
        #[arg(long)]
        json: bool,
    },

    /// Read every certificate file again now. The daemon also does it by
    /// itself within seconds of a change.
    Reload,

    /// Order the certificate of a `tls = "auto"` host now and wait for it,
    /// whatever its expiry and the wait after a failed order.
    ///
    /// Orders once and never tries again by itself. Authorities limit the
    /// orders and the failures of a name: solve what `rxh status` or the
    /// error says before another one.
    Renew {
        /// Host name, as in `host` of the server.
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum UpstreamCommand {
    /// List backends with their live health.
    #[command(visible_alias = "ls")]
    List {
        /// Only this pool.
        pool: Option<String>,
    },

    /// Add a backend to a pool, live and in the configuration file.
    Add {
        /// Pool name.
        pool: String,

        /// Backend `host:port`. Port ranges like `10.0.0.1:8001-8004` work.
        address: String,

        /// Weight for `weighted_round_robin`.
        #[arg(short, long, default_value_t = 1)]
        weight: u32,

        /// Only use the backend while no other one of the pool can be.
        #[arg(long)]
        backup: bool,

        #[command(flatten)]
        persistence: Persistence,
    },

    /// Remove a backend from a pool. Open connections are not interrupted.
    #[command(visible_alias = "rm")]
    Remove {
        /// Pool name.
        pool: String,

        /// Backend `host:port`.
        address: String,

        #[command(flatten)]
        persistence: Persistence,
    },

    /// Send no new requests to a backend. Requests in flight and `cookie`
    /// sticky sessions finish. Runtime only, kept across reloads.
    Drain(Member),

    /// Send no requests at all to a backend, sticky sessions included.
    /// Requests in flight finish. Runtime only, kept across reloads.
    #[command(visible_alias = "maint")]
    Maintenance(Member),

    /// Put a drained or maintenance backend back into rotation.
    #[command(visible_alias = "enable")]
    Ready(Member),
}

/// One backend of a pool.
#[derive(Debug, Args)]
pub(crate) struct Member {
    /// Pool name.
    pub(crate) pool: String,

    /// Backend address, as listed by `rxh upstream list`.
    pub(crate) address: String,
}

#[derive(Debug, Clone, Copy, Args)]
pub(crate) struct Persistence {
    /// Only change the running daemon, not the configuration file. The
    /// change is lost on the next reload.
    #[arg(long)]
    pub(crate) no_save: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum PoolCommand {
    /// List pools.
    #[command(visible_alias = "ls")]
    List,

    /// Create a pool and reload the daemon.
    Add {
        /// Pool name, referenced from services as `@NAME`.
        name: String,

        /// Load balancing policy (see `rxh policies`).
        #[arg(short, long, default_value = "weighted_round_robin")]
        policy: String,

        /// Backend `host:port`, repeatable.
        #[arg(short, long = "backend", value_name = "ADDR")]
        backends: Vec<String>,

        /// Header, query parameter or cookie name for hash policies.
        #[arg(long)]
        key: Option<String>,

        /// Retries after a failed connection.
        #[arg(long)]
        retries: Option<u32>,

        /// Path for active HTTP health checks. Without it, `--health-interval`
        /// enables TCP connect checks.
        #[arg(long, value_name = "URI")]
        health_uri: Option<String>,

        /// Interval of active health checks, like `10s`.
        #[arg(long, value_name = "DURATION")]
        health_interval: Option<String>,

        /// Enable passive health checks remembering failures this long, like `30s`.
        #[arg(long, value_name = "DURATION")]
        fail_duration: Option<String>,

        /// File to write to instead of the main configuration file. Created
        /// if missing and added to `include` of the main file. A relative
        /// path is relative to the directory of the main file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Delete a pool and reload the daemon.
    #[command(visible_alias = "rm")]
    Remove {
        /// Pool name.
        name: String,
    },
}

/// Format of a file for `rxh adapt`.
#[derive(Debug, Clone, Copy, PartialEq, ValueEnum)]
pub(crate) enum Adapter {
    Caddyfile,
    Nginx,
}

/// Protocol of a new service.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ServiceProtocol {
    Http,
    Tcp,
    Udp,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ServiceCommand {
    /// List services from the configuration file.
    #[command(visible_alias = "ls")]
    List,

    /// Add a listener and reload the daemon.
    Add {
        /// Address to listen on, like `127.0.0.1:8080`, or `:8080` for every
        /// IPv4 address. Repeatable.
        #[arg(
            short,
            long,
            required = true,
            value_name = "ADDR",
            value_parser = address::parse_listen
        )]
        listen: Vec<SocketAddr>,

        /// Protocol.
        #[arg(short, long, value_enum, default_value = "http")]
        protocol: ServiceProtocol,

        /// Forward target: `@pool` or backend addresses, `:port` for this
        /// machine. Repeatable.
        #[arg(
            short,
            long,
            value_name = "TARGET",
            conflicts_with = "serve",
            value_parser = target
        )]
        to: Vec<String>,

        /// Serve static files from this directory (http only).
        #[arg(short, long, value_name = "DIR")]
        serve: Option<PathBuf>,

        /// Service name, shown in logs and used by `service remove`.
        #[arg(short, long)]
        name: Option<String>,

        /// Path prefix (http only).
        #[arg(short, long)]
        uri: Option<String>,

        /// Host name or `*.domain` to answer to (http only). Repeatable.
        #[arg(long, value_name = "NAME")]
        host: Vec<String>,

        /// File to write to instead of the main configuration file. Created
        /// if missing and added to `include` of the main file. A relative
        /// path is relative to the directory of the main file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Remove a service by name or listen address and reload the daemon.
    /// When several services match, as the virtual hosts of one address do,
    /// they are listed and nothing is removed unless `--name` or `--host`
    /// picks one, or `--all` is given.
    #[command(visible_alias = "rm")]
    Remove {
        /// Service name or one of its listen addresses.
        service: String,

        /// Of the services that match, the one with this name.
        #[arg(short, long)]
        name: Option<String>,

        /// Of the services that match, the one that answers to this host
        /// name.
        #[arg(long, value_name = "NAME")]
        host: Option<String>,

        /// Remove every service that matches.
        #[arg(long)]
        all: bool,
    },
}

/// A forward target. `:port` is the port of this machine: there is no
/// connecting to every address, as there is listening on them.
#[expect(clippy::unnecessary_wraps, reason = "the signature clap takes")]
fn target(input: &str) -> Result<String, Infallible> {
    Ok(match input.strip_prefix(':') {
        Some(port) => format!("127.0.0.1:{port}"),
        None => input.to_owned(),
    })
}

/// A duration like `500ms`, rejecting zero.
fn positive_duration(input: &str) -> Result<Duration, String> {
    match rxh_core::duration::parse(input) {
        Ok(Duration::ZERO) => Err(String::from("must be more than zero")),
        Ok(duration) => Ok(duration),
        Err(err) => Err(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_upstream_add() {
        let cli = Cli::parse_from(["rxh", "upstream", "add", "api", "10.0.0.1:80", "-w", "3"]);
        let Some(Command::Upstream(UpstreamCommand::Add { pool, weight, .. })) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!(pool, "api");
        assert_eq!(weight, 3);
    }

    #[test]
    fn parses_upstream_states() {
        let cli = Cli::parse_from(["rxh", "upstream", "drain", "web", "10.0.0.1:80"]);
        let Some(Command::Upstream(UpstreamCommand::Drain(member))) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!(
            (member.pool.as_str(), member.address.as_str()),
            ("web", "10.0.0.1:80")
        );
        let cli = Cli::parse_from(["rxh", "upstream", "maint", "web", "10.0.0.1:80"]);
        assert!(matches!(
            cli.command,
            Some(Command::Upstream(UpstreamCommand::Maintenance(_)))
        ));
        let cli = Cli::parse_from(["rxh", "upstream", "enable", "web", "10.0.0.1:80"]);
        assert!(matches!(
            cli.command,
            Some(Command::Upstream(UpstreamCommand::Ready(_)))
        ));
        assert!(Cli::try_parse_from(["rxh", "upstream", "drain", "web"]).is_err());
    }

    #[test]
    fn parses_quick_commands() {
        let cli = Cli::parse_from([
            "rxh",
            "file-server",
            "--encode",
            "-r",
            "/srv",
            "--hide",
            "*.key",
            "--hide",
            "tmp",
        ]);
        let Some(Command::FileServer {
            listen,
            root,
            encode,
            hide,
            dotfiles,
            ..
        }) = cli.command
        else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!(listen.to_string(), "127.0.0.1:8080");
        assert_eq!(root, PathBuf::from("/srv"));
        assert!(encode && !dotfiles);
        assert_eq!(hide, ["*.key", "tmp"]);

        let cli = Cli::parse_from([
            "rxh",
            "reverse-proxy",
            "--from",
            "0.0.0.0:80",
            "--to",
            "a:1",
            "b:2",
        ]);
        let Some(Command::ReverseProxy { to, .. }) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!(to, ["a:1", "b:2"]);

        // Without `--from`, the address of `file-server`.
        let cli = Cli::parse_from(["rxh", "reverse-proxy", "--to", ":9000"]);
        let Some(Command::ReverseProxy { from, .. }) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!(from, listen);

        let cli = Cli::parse_from(["rxh", "reverse-proxy", "--from", ":80", "--to", ":9000"]);
        let Some(Command::ReverseProxy { from, to, .. }) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!(from.to_string(), "0.0.0.0:80");
        assert_eq!(to, ["127.0.0.1:9000"]);

        for listen in ["8080", "localhost:8080"] {
            let err = Cli::try_parse_from(["rxh", "file-server", "--listen", listen])
                .expect_err(listen)
                .to_string();
            assert!(err.contains("or :8080 for every IPv4 address"), "{err}");
        }
    }

    #[test]
    fn parses_cert_commands() {
        let cli = Cli::parse_from(["rxh", "cert", "ls", "--json"]);
        assert!(matches!(
            cli.command,
            Some(Command::Cert(CertCommand::List { json: true }))
        ));
        let cli = Cli::parse_from(["rxh", "certs", "reload"]);
        assert!(matches!(
            cli.command,
            Some(Command::Cert(CertCommand::Reload))
        ));
        let cli = Cli::parse_from(["rxh", "cert", "renew", "*.example.com"]);
        assert!(matches!(
            cli.command,
            Some(Command::Cert(CertCommand::Renew { name })) if name == "*.example.com"
        ));
        assert!(Cli::try_parse_from(["rxh", "cert", "renew"]).is_err());
    }

    #[test]
    fn parses_top() {
        let cli = Cli::parse_from(["rxh", "top"]);
        let Some(Command::Top { interval, count }) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!((interval, count), (Duration::from_secs(1), None));
        let cli = Cli::parse_from(["rxh", "top", "-i", "250ms", "-n", "3"]);
        let Some(Command::Top { interval, count }) = cli.command else {
            panic!("unexpected parse: {cli:?}");
        };
        assert_eq!((interval, count), (Duration::from_millis(250), Some(3)));
        for bad in [["-i", "0s"], ["-i", "soon"], ["-n", "0"]] {
            assert!(
                Cli::try_parse_from(["rxh", "top", bad[0], bad[1]]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn no_command_means_run() {
        let cli = Cli::parse_from(["rxh", "-c", "custom.toml"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.config, Some(PathBuf::from("custom.toml")));
    }
}
