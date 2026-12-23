# Configuration reference

RXH reads one TOML file (`rxh.toml` by default, `-c` or `RXH_CONFIG` to
change it). `rxh validate` checks a file without starting anything (see
[Checking a file](#checking-a-file)), and [`examples/full.toml`](../examples/full.toml) shows every option at
once. Step by step guides per use case are listed on the
[documentation home](README.md).

Durations are strings like `250ms`, `5s`, `1m30s` or `2h` (units `ns`, `us`,
`ms`, `s`, `m`, `h`, `d`), or plain integers meaning seconds. Durations
longer than 100 years (`36500d`) are read as 100 years. Unknown keys are
errors, so typos do not go unnoticed.

## Checking a file

`rxh validate -c rxh.toml` loads the file and what it includes as the daemon
does, then looks for what the daemon would accept without doing what the
file says. An error makes the command fail; a warning does not.

| Result | Reported |
|---|---|
| error | Everything the daemon refuses to load. |
| error | A certificate, key or CA file that does not exist, a `serve` directory that does not exist or is not a directory. |
| error | A `uri` that does not start with `/`, in a route (it never matches) or in `health` (every check fails). A route's `uri` with a `.` or `..` segment, which never matches either. |
| warning | A `strip_prefix` that no path in `uri` starts with. |
| warning | A route or server that never gets a request, because an earlier one takes everything it matches. |
| warning | A pool without `backends` or `dynamic`, a pool no server uses. Not reported with `[docker]` or a service catalog, which bring their own. |
| warning | `cache` settings without `enabled = true`, `passive` with a `fail_duration` of zero, a `health.timeout` longer than its `interval`. |
| warning | A `cache.max_total_bytes` below `max_body_bytes`, a `serve.try_files` that never looks for the file a request asks for. |
| warning | A file the user of the command may not look for. |
| warning | [Deprecated keys](migration.md). |

- Only this command makes these checks. The daemon, `rxh reload` and the
  admin API load what they loaded before.
- The daemon looks for a relative certificate or `serve` path in its working
  directory. The command cannot know that one, so it accepts a file next to
  the configuration file or in the current directory.
- `--skip-files` leaves the files out, to check a configuration on another
  machine, in CI for instance.
- An error in the TOML names the line, the column and the key, and never
  shows the line itself or the value: it could be a password, and these
  messages end up in logs and in answers of the admin API.

The file has seven parts, and top level keys must come before the first table:

```toml
grace_period = "30s"     # top level options
runtime = "per_core"
watch = true

[admin]                  # admin API
[log]                    # access logs
[tracing]                # OpenTelemetry spans and W3C trace context
[acme]                   # automatic HTTPS (tls = "auto")
[docker]                 # routes to Docker, Podman or Swarm containers from their labels
[consul]                 # routes to Consul catalog services from their tags
[etcd]                   # routes to service instances written in etcd
[nomad]                  # routes to Nomad services from their tags
[kubernetes]             # routes the hosts of Ingresses and HTTPRoutes to their Services
[upstream.NAME]          # named load balancing pools, any number
[[server]]               # listeners, any number
```

## Top level

| Key | Default | Description |
|---|---|---|
| `grace_period` | unset (wait forever) | Time open connections get to finish on stop or reload before they are closed. Idle keep-alive HTTP connections are closed right away. On stop and upgrade, WebSocket tunnels get this time too (or their `stream_close_delay`, if shorter); a reload never waits for them. |
| `runtime` | `"shared"` | Threading model of the listeners: `"shared"` or `"per_core"`, see [Runtime](#runtime). |
| `watch` | `false` | Reload when the file or one of its included files changes, see [Watching the files](#watching-the-files). |
| `include` | `[]` | Files merged into this one, see [Includes](#includes). Must come before the first `[table]`. |

## Runtime

```toml
runtime = "per_core"

[[server]]
listen = "0.0.0.0:80"
forward = "@api"
```

| Value | Meaning |
|---|---|
| `"shared"` | One work-stealing runtime with a thread per CPU. The tasks of a connection may run on any thread. The default. |
| `"per_core"` | One single-threaded runtime per CPU the process may use. Each one has its own `SO_REUSEPORT` listener on every `http` and `tcp` address and its own upstream connections, so a request stays on one thread from accept to response. |

`per_core` served 3% to 96% more requests per second than `shared` in the
`throughput` benchmark, with less CPU per request: see
[profiling.md](profiling.md#after-one-runtime-per-core). It is not the default
because of what it gives up:

- The kernel picks the listener of a new connection from a hash of the client
  address and port. A runtime never hands work to another one, so a few busy
  connections that land on the same runtime share one CPU while others idle.
  `per_core` fits many connections; `shared` fits a few heavy ones.
- It needs a kernel that spreads connections over `SO_REUSEPORT` listeners:
  Linux. Elsewhere keep `shared`.

What is counted per runtime and what stays global:

- `keepalive_idle_conns_per_host` and `http2_conns_per_host` apply to each
  runtime: with 8 CPUs and `http2_conns_per_host = 2`, a backend gets up to
  16 HTTP/2 connections.
- `max_connections`, `max_conns_per_host`, rate limits, the cache, health,
  load balancing state and metrics are shared by all runtimes, as with
  `shared`.
- `udp` servers keep one socket, on the first runtime.
- The admin API, health checks and certificate management run on the main
  runtime. `rxh status` shows each listener once, with the state of the
  first runtime.

The number of runtimes is the number of CPUs the process may run on
(`taskset` and container CPU limits count). The key is not allowed in
included files, and a reload may change it. Switching to `shared` keeps
any existing per-core TCP sockets on the shared runtime so their queues
can still be served.

## Includes

`include` splits a configuration into several files, like Nginx `include`:

```toml
include = ["conf.d/*.toml", "extra.toml"]
```

- Paths are relative to the directory of the main file. `*` and `?` work only in
  the last path component, and a glob may match nothing. A path without a
  wildcard must exist.
- An included file may contain only `[upstream.NAME]` and `[[server]]`. Any
  other table, including `include`, is an error.
- The files are merged before validation, so a server can reference a pool
  defined in another file. A pool name defined in two files is an error.
- Servers keep the order main file first, then the included files sorted by
  path. Reloads (`rxh reload`, `SIGHUP`, `POST /reload`) read the files again.
- `rxh upstream add|rm`, `rxh pool rm` and `rxh service rm` edit the file that
  defines the pool or service. `rxh pool add` and `rxh service add` write to
  the main file, or to `--file PATH` (relative to the main file directory),
  which is created if missing and added to `include` if not already covered.
- `rxh upstream add|rm` succeeds when the running daemon already has the
  change, for example after the same command with `--no-save`: the file is
  saved, and what the daemon misses of a port range is applied.
- `rxh service rm SERVICE` takes a name or a listen address. When several
  servers match, as virtual hosts of one address do, it lists them and
  removes nothing: pick one with `--name NAME` or `--host NAME`, or remove
  every one with `--all`.
- `rxh config show [--json]` prints the effective merged configuration, from
  the running daemon when reachable, else from the files. Either way
  `[admin] token`, the `client_secret` of `[admin.oidc]` and the DNS
  provider credentials are printed as `***`.

## Watching the files

```toml
watch = true
include = ["conf.d/*.toml"]
```

With `watch = true` the daemon reads the configuration file and the files
its `include` list matches every 500 ms and reloads when their contents
change, exactly as `rxh reload` or `SIGHUP` would: zero downtime, and a file
that does not parse or validate is reported on standard error while the
running configuration keeps serving. A change is applied once the files
stayed the same for one interval, so a file still being written is not read
halfway; in practice a reload follows an edit within about a second. A new
file matching an `include` pattern, or a deleted one, counts as a change.

A rejected edit is not tried again until the files change once more. Setting
`watch = false` in the file stops the watching after that reload; turning it
on takes a manual `rxh reload`, since nothing watches the file yet. Files
are polled rather than followed with inotify or kqueue, which works the
same on every platform and on network file systems. Certificate files of
`tls = { cert, key }` are watched on their own and need no `watch`.

## Environment variables and secret files

Any string value can take part of its text from an environment variable or
a file, so secrets and per-host addresses stay out of the configuration:

```toml
[admin]
listen = "0.0.0.0:2019"
token = "{file./run/secrets/rxh-admin-token}"

[upstream.api]
backends = ["{env.API_HOST}:8080", "{env.API_HOST}:8081"]

[upstream.api.health]
uri = "/health"
headers = { Authorization = "Bearer {file.secrets/health-token}" }

[[server]]
listen = "0.0.0.0:{env.PORT}"
forward = "@api"
```

| Placeholder | Replaced with |
|---|---|
| `{env.NAME}` | The environment variable `NAME` of the daemon (letters, digits and `_`). Set but empty is allowed. |
| `{file.PATH}` | The contents of the file, without trailing newlines (`\n`, `\r`). A relative `PATH` starts at the directory of the file that contains the placeholder, which can be an included file. Fits Docker and Kubernetes secrets mounted as files. |

- Placeholders are replaced when the configuration loads: at startup, on
  `rxh validate`, and on every reload (`rxh reload`, `SIGHUP`, `watch`). A
  reload reads the variables of the running daemon, which do not change, and
  the secret files again. `watch` follows the configuration files, not the
  secret files: run `rxh reload` after rotating a secret.
- An unset variable, an unreadable file or a `{env.` / `{file.` without its
  closing `}` is a configuration error, so the daemon does not start, or a
  reload keeps the running configuration.
- Only string values are replaced, in the main file and the included files.
  Keys, numbers and booleans are not: write the whole value as a string
  where the key accepts one (`listen`, durations, sizes). The value is
  inserted as text, so quotes or newlines in it cannot change the structure
  of the file.
- Other braces, like `{host}` or `{uri}` in `rewrite`, `redirect` and header
  rules, are request placeholders and stay as they are.
- `POST /load` and `PATCH` bodies are taken as sent, without placeholders.
- `GET /config` and `rxh config show` print the replaced values, except
  the secrets, which are shown as `***` whether they are written in the
  file or come from a placeholder, also when `rxh config show` reads the
  files because no daemon answers: `[admin] token`, the `client_secret` of
  `[admin.oidc]`, the DNS provider credentials, the `token` of the
  catalogs, the `[cluster]` secret, the `secret` of every pool (`policy =
  "cookie"` and the like, fallbacks and inline pools included) and the
  `headers` of health checks. `GET /config/files` shows the same keys as
  `***` when they are written in the file, and the placeholder itself when
  they come from one. A placeholder anywhere else (a backend address, a
  `request.headers` value) prints its value: keep secrets in those keys.
- What `GET /config` printed loads again with `POST /load`: a `***` stands
  for the running secret at the same place (the same pool, or the server at
  the same position with the same `name`, or `listen` without one). A
  `***` where nothing runs, or in a server that moved, is refused: type the
  secret there.
- The CLI commands that edit the files (`rxh upstream`, `rxh pool`,
  `rxh service`) keep the placeholders in the file, and validate the result
  with the environment and the files the CLI can read.

## Quick commands without a file

`rxh file-server [--listen ADDR] [--root DIR] [--no-browse] [--hide PATTERN]...
[--dotfiles] [--encode]` serves a directory in the foreground (default
`127.0.0.1:8080` and `.`). Unlike `serve` in a file, it lists directories
unless told `--no-browse`. Names that start with a dot (`.env`, `.git`) answer
`404` and are not listed, except `.well-known`; `--dotfiles` serves them.
`--hide '*.key'` hides more, see [File server](#file-server).
`rxh reverse-proxy [--from ADDR] --to BACKEND... [--policy P] [--protocol http|tcp|udp]
[--host NAME]` proxies in the foreground (default
`127.0.0.1:8080` too). Both disable the admin API, and
reload requests answer "no configuration file to reload".

## Shell completions and man pages

`rxh completions SHELL` prints the completion script for `bash`, `zsh`,
`fish`, `elvish` or `powershell`; `rxh man` prints the rxh(1) man page, and
`rxh man --dir DIR` writes `rxh.1` plus one page per command
(`rxh-upstream-add.1`, ...) into `DIR`, creating it. Both come from the
command line definition, so they always match the binary.

```sh
rxh completions bash > /usr/share/bash-completion/completions/rxh
rxh completions zsh > /usr/share/zsh/site-functions/_rxh
rxh completions fish > /usr/share/fish/vendor_completions.d/rxh.fish
rxh man --dir /usr/share/man/man1
```

## Converting a Caddyfile or an nginx configuration

`rxh adapt FILE` prints the RXH configuration of a Caddyfile or an nginx
configuration on standard output. The format comes from the file name
(`Caddyfile`, `*.caddyfile`; `nginx*`, `*.conf`), else from the content (nginx
when a line ends with `;`); `--adapter caddyfile|nginx` forces it. What has
no RXH equivalent is left out and listed, with its line, on standard error
and as `# Not converted:` comments at the top of the output. The command
fails when the file cannot be parsed, when nothing could be converted, when
access control was lost, or when RXH rejects the result (the last two are
still printed, to fix by hand).

```sh
rxh adapt /etc/caddy/Caddyfile > rxh.toml
rxh adapt --adapter nginx /etc/nginx/sites-available/app > rxh.toml
rxh validate -c rxh.toml
```

The result is never more open than the source without an error. A request
that Caddy or nginx would have answered in a way RXH cannot (a fixed page,
FastCGI, a variable in `proxy_pass`) gets `403` instead of the next route.
Access control without an equivalent is listed as `access control: ...`:

- The requests it protects get `403`, or the whole site when they cannot be
  told apart (a server whose client certificates cannot be checked is left
  out), and the command fails.
- `--allow-open` converts them without that protection instead, and
  succeeds. The lines are still printed.
- In the middle of a Caddy path matcher (`/a/*/b`), `*` stops at a slash, and
  in RXH it does not. The routes are printed as usual, but the command fails
  when a stricter route follows that one.

Paths keep their meaning: the path matchers of Caddy and `location ~*` of
nginx get `ignore_case = true`, and the prefixes of both (`/old*`,
`location /old`) stay plain prefixes, `path = "/old*"`.

Caddyfile: global `email`, `acme_ca`, `admin`, `http_port`, `https_port`,
`auto_https off|disable_redirects` and `grace_period`; site addresses (one
server per listen address, `tls = "auto"` for host names like Caddy's
automatic HTTPS); `reverse_proxy` with load balancing, retries, active and
passive health checks, `header_up`/`header_down` and the `http` transport's
timeouts and TLS (header values keep the placeholders rxh knows, and a header
with another one is left out); `file_server`, `root`, `redir`, `handle`, `handle_path`,
`route`, `encode`, `header`, `request_header`, `basic_auth`, `forward_auth`
(`uri`, `copy_headers`), `respond`, `error` and `abort` as a plain `403`,
`bind`, `tls` with certificate files, `protocols` and `client_auth`,
`{$VAR}` as `{env.VAR}`, and named matchers on `path`, `method`, `host`,
`header`, `query`, `remote_ip` and `client_ip`. `respond @outside 403` with
`@outside not remote_ip RANGES` becomes `ip_allow`; other `not` matchers have
no equivalent. Routes are ordered as Caddy orders its directives: `handle`
blocks by path with the ones without a matcher last, `route` blocks as
written. The prefix of `handle_path` becomes `strip_prefix`, or `uri` for
files. `basic_auth` and `forward_auth` with a matcher make a second route
for the requests they cover. A `try_files` of `{path}`, `{path}` with a suffix
and plain paths becomes `serve.try_files` of the `file_server` that gets the
same requests; with a policy, a query or a glob, before another handler such
as `reverse_proxy`, or when a later rule protects one of its files, it is
reported. Snippets, `import`, `php_fastcgi`, `rewrite` and other directives are
reported; an unknown one, or an `import` that may restrict access, counts as
access control.

nginx: `http` and `stream` servers (or bare `server` blocks of a
`sites-available` file), `upstream` blocks with weights, `max_fails`,
`fail_timeout`, `least_conn`, `ip_hash`, `random`, `hash` and `keepalive`;
`listen`, `server_name`, `ssl_certificate`, `ssl_protocols TLSv1.3` as
`tls_options.min_version`, exact and prefix `location`s, and those with a
simple regular expression (`~ \.php$`, `~ /\.ht`, `~ ^/(a|b)/`), with
`proxy_pass` (`http://unix:/run/app.sock` too), `root`, `alias`, `index`,
`autoindex`, `return` of a redirect, `add_header`, `proxy_set_header`, `gzip` and
`client_max_body_size`, ordered as nginx picks them. `$host`,
`$request_uri`, `$uri`, `$args` and `$server_name` become placeholders. The
URI of `proxy_pass` becomes `strip_prefix` and `rewrite` when it and the
`location` both end with a slash, or with `location =`; other ones are
reported.
`try_files` becomes `serve.try_files` when its last file is served by the same
`location` (`$uri $uri/ /index.html`) or is `=404`. Named locations, other
regular expressions and variables, `include`, `try_files` with another
fallback (`@app`, `/index.php?$args`), `ssl_ciphers`, and `return` of a
body are reported.

nginx access control: `allow` and `deny` become `ip_allow` and `ip_deny` (in
RXH a deny always wins, which can only refuse more), `ssl_verify_client` with
`ssl_client_certificate` becomes `client_auth`, and `return 403` and
`internal` a refused route. `auth_basic` becomes `basic_auth` with the users of
`auth_basic_user_file`, read relative to the directory of the converted file:
only bcrypt hashes (`htpasswd -B`) work, other users are left out. With
`satisfy any` both the address and the password are needed. `auth_request`,
`limit_except`, an `if` that refuses requests, `set_real_ip_from` with
address rules, and an `include` inside a server have no equivalent.

Caddy's `header` and nginx's `add_header` become `response.headers`. Both
servers send files whose name starts with a dot, so every converted `serve`
has `dotfiles = true`: remove it unless the site needs them.

```nginx
upstream app { server 10.0.0.1:8080 weight=3; server 10.0.0.2:8080; }
server {
    listen 80;
    server_name example.com;
    location / { proxy_pass http://app; }
}
```

becomes

```toml
# Converted from nginx.conf by rxh adapt.

[upstream.app]
backends = [{ address = "10.0.0.1:8080", weight = 3 }, "10.0.0.2:8080"]

[[server]]
listen = "0.0.0.0:80"
host = "example.com"

[[server.match]]
forward = "@app"
```

## Formatting and editor completion

`rxh fmt [FILE...]` rewrites configuration files (the configuration file
when no FILE is given) in one layout: no indentation, one space around
`=`, no spaces inside `[table]` headers, a blank line before each table,
at most one blank line in a row and one newline at the end. Only
whitespace changes: keys, values, their order and every comment stay. The
spaces before a trailing comment and the inside of arrays and inline
tables are kept as written, so aligned comments and lists stay aligned.
`--check` changes nothing, prints the files that are not formatted and
fails if there is any, for CI. A file that is not valid TOML is reported
and left alone; `fmt` checks the syntax only, `rxh validate` the meaning.

```sh
rxh fmt                            # rxh.toml, or -c FILE
rxh fmt --check conf.d/*.toml      # CI: fails when a file needs formatting
```

`rxh schema` prints the JSON schema (draft 07) of the configuration file,
generated from the same definitions the parser uses, with the
documentation of every key. The schema of this version is also in
[`docs/rxh.schema.json`](rxh.schema.json). Editors with a TOML language
server that reads JSON schemas ([Taplo](https://taplo.tamasfe.dev/), the
Even Better TOML extension of VS Code, [Tombi](https://tombi-toml.github.io/tombi/))
then complete keys, show their documentation on hover and flag unknown
keys and wrong values as you type. Point the file at the schema with a
directive on its first line:

```toml
#:schema ./rxh.schema.json
# or the published copy:
#:schema https://raw.githubusercontent.com/LOSEARDES77/rxh/main/docs/rxh.schema.json

[[server]]
listen = "127.0.0.1:8080"
forward = "127.0.0.1:3000"
```

```sh
rxh schema > rxh.schema.json
```

The directive is a comment, so RXH ignores it. The schema describes the
main file; files pulled in with `include` hold only `upstream` and `server`
and match it too. Checks that need more than one key (`forward` and
`match` together, a pool that does not exist) are left to `rxh validate`.

## Installing a release package

Every `v*` tag publishes a GitHub release with these files (the `Release`
workflow, [`.github/workflows/release.yml`](../.github/workflows/release.yml)):

| File | Contents |
|---|---|
| `rxh-0.3.0-x86_64-unknown-linux-musl.tar.gz`, `rxh-0.3.0-aarch64-unknown-linux-musl.tar.gz` | static musl binary, runs on any Linux distribution |
| `rxh-0.3.0-x86_64-apple-darwin.tar.gz`, `rxh-0.3.0-aarch64-apple-darwin.tar.gz` | macOS binary |
| `rxh_0.3.0_amd64.deb`, `rxh_0.3.0_arm64.deb` | Debian and Ubuntu |
| `rxh-0.3.0-1.x86_64.rpm`, `rxh-0.3.0-1.aarch64.rpm` | Fedora, RHEL, openSUSE |
| `PKGBUILD`, `rxh-bin.install` | the `rxh-bin` AUR package |
| `rxh.rb` | the Homebrew formula (macOS and Linux) |
| `SHA256SUMS` | checksums of every file above it |

A pre-release (`v*-rc.*`) can come without the macOS archives and `rxh.rb` when no
macOS runner was available; they are added when those builds run again.

Each archive holds `rxh`, the man pages (`man/`), the bash, zsh and fish
completions (`completions/`), the systemd units with `ExecStart=/usr/bin/rxh`
(`systemd/`), the default package configuration `rxh.toml` and the license.
The `.deb`, `.rpm` and AUR packages install them in the usual places:
`/usr/bin/rxh`, `/etc/rxh/rxh.toml` (kept on upgrade when edited),
`/usr/lib/systemd/system/rxh.service` and `rxh.socket`, man pages and
completions. They do not enable or start the service. The configuration can
hold tokens, so it is installed as `0640 root:rxh`: root and the members of
the group `rxh` read it, and a save of the daemon keeps that mode and owner.
An upgrade changes a file that is still `0644 root:root`, as earlier versions
installed it, and leaves any other mode or owner as it is. A unit of your own
that runs the daemon as another user needs `Group=rxh` (or
`SupplementaryGroups=rxh`) to read it. The default
configuration has no `[[server]]`, so the daemon only runs the admin API on
`127.0.0.1:2019` until servers are added.

```sh
sudo apt install ./rxh_0.3.0_amd64.deb      # or: sudo dnf install ./rxh-0.3.0-1.x86_64.rpm
sudoedit /etc/rxh/rxh.toml
sudo systemctl enable --now rxh
yay -S rxh-bin                              # Arch Linux, from the AUR
brew install loseardes77/rxh/rxh            # Homebrew tap; `brew services start rxh`
```

Homebrew installs the configuration at `$(brew --prefix)/etc/rxh/rxh.toml`.
The AUR package and the Homebrew tap are updated by the workflow for
releases only (not pre-releases), and only when the repository has the
`AUR_SSH_PRIVATE_KEY` secret, or the `HOMEBREW_TAP` variable
(`owner/homebrew-rxh`) and the `HOMEBREW_TAP_TOKEN` secret; otherwise the
`PKGBUILD` (with its `rxh-bin.install`) and `rxh.rb` of the release can be
published by hand. To build the
same files locally, see the comments of [`dist/stage.sh`](../dist/stage.sh),
[`dist/nfpm.yaml`](../dist/nfpm.yaml), [`dist/pkgbuild.sh`](../dist/pkgbuild.sh)
and [`dist/homebrew.sh`](../dist/homebrew.sh).

## Upgrading the binary without downtime

On Linux a running daemon can be replaced by a new binary without closing
its listening sockets. Install the new binary over the old one, then:

```sh
rxh upgrade                  # or: kill -USR2 "$(cat rxh.pid)", or POST /upgrade
```

The daemon starts its own command line again (same program name, arguments,
environment and working directory, so the binary now at that path runs) and
leaves it a duplicate of every socket it listens on: `http`, `tcp` and `udp`
servers and the admin API. The new process loads the configuration file,
its listeners use the sockets whose address equals their `listen`, and it
tells the old process once everything is up. The old process then stops
accepting, lets its open connections finish as on `rxh stop` (`grace_period`,
`stream_close_delay`) and exits. WebSocket tunnels end with the old process
unless one of those two keys gives them time. Both processes share the sockets in between,
so no connection is refused and nothing waiting in a backlog is lost.

- If the new process exits before it is ready (a configuration the new
  version rejects, a binary that does not start), the old one logs
  `Upgrade failed, this process keeps serving` and nothing changes;
  `rxh upgrade` and `POST /upgrade` report the failure (`400`). A new process
  that hangs before it is ready leaves the old one serving too.
- `rxh upgrade` waits until the new process answers `GET /status`. Without
  the admin API it sends `SIGUSR2` to the PID in `--pid-file` and returns.
  Without that option it looks where `rxh start` puts the file:
  `/run/rxh/rxh.pid` for root, `$XDG_RUNTIME_DIR/rxh/rxh.pid` for other users
  (`/tmp/rxh-UID/rxh.pid` without a session), with the log next to it. The
  directory is created for its user only and refused when another user can
  write to it. A daemon started by 0.3.0 or earlier, with its file in
  `/tmp/rxh`, is still found if nobody else could have made that file; else
  name it with `--pid-file`.
- `rxh stop` uses the same PID file when the configuration file has an error
  and so cannot tell where the admin API is. The other commands need the
  address then: `--admin`, and `--admin-token` if it has a token.
- `rxh stop` says how many open connections it waits for, and for how long:
  without `grace_period` there is no limit.
- A command that finds no daemon says the address it tried and the file it
  comes from, or that the file does not exist and the default was used.
- A daemon started with `rxh start` keeps its log file, and its PID file
  names the new process once the old one has exited.
- Refused while rxh runs as PID 1, as in a container without an init
  (`running as PID 1 (a container): restart the container instead`, `400`):
  the kernel stops every process of the container when PID 1 exits, the new
  one too. Restart the container instead. Behind an init (`docker run
  --init`, compose `init: true`) the upgrade is not refused, but the init
  exits with the process it started, so it ends the container as well.
- The new process starts from the configuration file, like a restart:
  changes made through the admin API only, drain and maintenance states,
  counters, rate limit and sticky session tables are not carried over.
- A `listen` on port 0 gets a new port. With `runtime = "per_core"` one
  socket per address is handed over and the new process binds the others;
  connections queued on the old ones can be reset, as on a reload.
- With systemd, the old process sends `MAINPID=` so the unit follows the new
  one. Sockets that came from socket activation are handed over like the
  others, but systemd already keeps those open across `systemctl restart`,
  which is the simpler way to upgrade there.
- The challenge-only ACME listener is not handed over: it is only open
  while a certificate is being obtained, and the new process retries until
  the port is free.

Not available on other systems: `rxh upgrade` fails and the daemon keeps
running.

## Running under systemd

[`dist/rxh.service`](../dist/rxh.service) runs `rxh run` as a
`Type=notify-reload` service. When `NOTIFY_SOCKET` is set, rxh sends
`READY=1` once every listener, the routes of `[docker]` and the service
catalogs, and the admin API are up, `RELOADING=1` and
then `READY=1` around every reload (`SIGHUP`, `rxh reload`, `watch`), with
`STATUS=Reload failed: ...` when the new configuration is rejected (the
previous one keeps running), and `STOPPING=1` on shutdown. No watchdog.

The unit runs the daemon as root, like the master process of nginx, so
that it writes its own configuration (the dashboard, `rxh service add` and
the other commands that edit it) and reads certificates that belong to
root. A sandbox keeps the rest away: `CapabilityBoundingSet=` leaves only
`CAP_NET_BIND_SERVICE`, so root reads and writes the files root owns and
no other, `ProtectSystem=strict` with `ReadWritePaths=/etc/rxh` lets it
write `/etc/rxh` alone, and `InaccessiblePaths=` hides `/etc/shadow`,
`/etc/ssh`, `/root` and the like. The users file (`rxh-data/users.toml`) and
the ACME storage (`rxh-data/certificates`) are kept in `/etc/rxh` by
default.

The unit runs with `Group=rxh`, the group that
[`dist/rxh.sysusers`](../dist/rxh.sysusers) creates (the packages install
it), and the configuration the packages install
([`dist/rxh.toml`](../dist/rxh.toml)) serves the admin API twice:

```toml
[admin]
listen = "127.0.0.1:81"          # the dashboard: http://127.0.0.1:81/dashboard
socket = "/run/rxh/admin.sock"   # rxh commands, mode 0660, group rxh
```

`rxh status`, `rxh service add` and the other commands find the socket in
`/etc/rxh/rxh.toml` (the file they read when the current directory has no
`rxh.toml`) and send their changes to the daemon, which writes the files.
Members of the group run them without `sudo`, like the members of the
`docker` group, which makes them as powerful as root:

```sh
sudo usermod -aG rxh "$USER"   # then log in again
rxh service add --listen 0.0.0.0:80 --to 127.0.0.1:3000 --host app.example.com
```

On the TCP port nobody is an administrator for connecting from the machine,
since every user of the machine reaches it: the dashboard asks to sign in.
The first user is created with `rxh user add NAME` (the first one is an
administrator), or on the page with the setup code the daemon writes to its
log (`journalctl -u rxh`) while no user exists.

A unit installed from 0.3.0 or earlier runs with `DynamicUser=yes` and
cannot write `/etc/rxh`: creating the first user fails with
`/etc/rxh/rxh-data: Permission denied`, and so does every save of the
dashboard. Install the new unit, `dist/rxh.sysusers` and the `[admin]`
table above:

```sh
sudo install -Dm644 dist/rxh.service /etc/systemd/system/rxh.service
sudo install -Dm644 dist/rxh.sysusers /etc/sysusers.d/rxh.conf
sudo systemd-sysusers && sudo systemctl daemon-reload && sudo systemctl restart rxh
```

With socket activation ([`dist/rxh.socket`](../dist/rxh.socket)), systemd
binds the sockets and passes them in `LISTEN_FDS`. A listener whose `listen`
address equals the local address of a passed socket of the same kind uses
that socket instead of binding its own: TCP sockets (`ListenStream=`) for
`http` and `tcp` servers, UDP sockets (`ListenDatagram=`) for `udp` servers,
and a TCP or unix socket for `[admin] listen`. Matching is exact:
`ListenStream=443` is `[::]:443`, not `0.0.0.0:443`. Reloads reuse the same
sockets, so nothing is ever closed; listeners without a passed socket bind
as usual, and a passed socket no listener uses is reported on startup. The
challenge-only ACME listener always binds its own port.

```ini
# rxh.socket
[Socket]
ListenStream=0.0.0.0:80
ListenStream=/run/rxh/admin.sock
# systemd creates the file with mode 0666 otherwise: anyone could use the API.
SocketMode=0600
```

```toml
[admin]
listen = "unix//run/rxh/admin.sock"

[[server]]
listen = "0.0.0.0:80"
forward = "@app"
```

## Running in a container

Images for linux/amd64 and linux/arm64 are published on
`ghcr.io/loseardes77/rxh` (and Docker Hub when the repository is set up for
it) from every release tag, built from [`dist/Dockerfile`](../dist/Dockerfile):

| Variant | Tags | Base |
|---|---|---|
| Debian | `latest`, `0.3`, `0.3.0` | `debian:bookworm-slim` |
| Alpine | `alpine`, `0.3-alpine`, `0.3.0-alpine` | `alpine:3`, static musl binary |
| Distroless | `distroless`, `0.3-distroless`, `0.3.0-distroless` | `gcr.io/distroless/cc-debian12`, no shell |

`MAJOR.MINOR` tags follow the last patch release; pre-releases
(`0.4.0-rc.1`) only get their own tag and never move `latest`. From 1.0 a
`MAJOR` tag (`1`, `1-alpine`) is added.

Every image runs `rxh run` as UID 65532 with `/var/lib/rxh` as working
directory; arguments replace the command (`docker run ... ghcr.io/loseardes77/rxh
validate`). The configuration is `/var/lib/rxh/rxh.toml`, the
`rxh.toml` of the working directory, when it exists, else
`/etc/rxh/rxh.toml` when it is mounted there. The start logs the file in
use (`Main => Configuration file /var/lib/rxh/rxh.toml`) and warns when
both exist, as after a first run (below) followed by a mount of
`/etc/rxh/rxh.toml`: to use the mounted one, delete
`/var/lib/rxh/rxh.toml` from the volume or set
`RXH_CONFIG=/etc/rxh/rxh.toml`.

Listeners must bind `0.0.0.0` (or `[::]`) to be reachable from outside the
container. The binary has the file capability `cap_net_bind_service`, so
ports below 1024 work as the unprivileged user whatever
`net.ipv4.ip_unprivileged_port_start` is (`--network host`, Kubernetes,
Podman). A container that drops every capability must add that one back,
or the binary does not start (`exec ... operation not permitted`):

```sh
docker run --cap-drop ALL --cap-add NET_BIND_SERVICE ... ghcr.io/loseardes77/rxh
```

```yaml
# Kubernetes
securityContext:
  capabilities: { drop: ["ALL"], add: ["NET_BIND_SERVICE"] }
```

With `no-new-privileges` (`allowPrivilegeEscalation: false`) the binary
starts without the capability and only ports from
`ip_unprivileged_port_start` up bind. A hot upgrade (`rxh upgrade`,
`SIGUSR2`) is refused while rxh is PID 1, as it is in these images: the new
process would die with the container. Restart the container instead.

### First run without a configuration

The images ship no configuration and set `RXH_INIT_ADMIN=0.0.0.0:81`: when
neither file exists, `rxh run` writes `/var/lib/rxh/rxh.toml` with only the
admin API, over HTTPS with a self-signed certificate written next to it
(`admin-cert.pem`, `admin-key.pem`), and starts. Open the dashboard, accept
the certificate, create the first user with the setup code of the log, and
add the servers there, like in Nginx Proxy Manager:

```sh
docker run -d --name rxh -p 80:80 -p 443:443 -p 81:81 \
  -v rxh-data:/var/lib/rxh \
  ghcr.io/loseardes77/rxh:0.3
docker logs rxh   # "... use the setup code XXXX-XXXX"
# https://localhost:81/dashboard
```

The written file, which the dashboard edits from then on:

```toml
# Written by rxh on its first run. ...
[admin]
listen = "0.0.0.0:81"
tls = { cert = "/var/lib/rxh/admin-cert.pem", key = "/var/lib/rxh/admin-key.pem" }
```

Keep `/var/lib/rxh` on a volume, or the configuration, the users and the
certificate go with the container. Replace the certificate files with your
own to stop the browser warning: they are served within 5 seconds, without a
restart. Outside the images the option is
`rxh run --init-admin ADDR` (or `RXH_INIT_ADMIN`), which writes the file
`--config` names, `rxh.toml` by default; without it a missing file is an
error. An existing file is never touched.

### Mounting a configuration

Listener TLS certificates and keys, and
static file roots, use the working directory, `/var/lib/rxh`, for relative
paths. Use absolute paths for these files when mounting them under
`/etc/rxh`. Includes, ACME storage and the admin users file use the
configuration directory. The image user cannot write under `/etc/rxh`.
Point the ACME storage and users file at
`/var/lib/rxh`, which belongs to UID 65532, and keep it on a volume:

```toml
[admin]
users = "/var/lib/rxh/users.toml"

[acme]
storage = "/var/lib/rxh/certificates"
```

```sh
docker run -d --name rxh -p 80:80 -p 443:443 \
  -v "$PWD/rxh.toml:/etc/rxh/rxh.toml:ro" \
  -v rxh-data:/var/lib/rxh \
  ghcr.io/loseardes77/rxh:0.3
docker exec rxh rxh status   # the admin API stays on 127.0.0.1:2019 inside
docker inspect -f '{{.State.Health.Status}}' rxh   # from the image's `rxh health`
docker kill -s HUP rxh       # reload
```

To open the dashboard from outside the container, the admin API must listen
on `0.0.0.0` and be published: the listener needs `token` or `tls`. On
such a listener nobody is an administrator for where it connects from, not
even a command inside the container, because some port forwarders (rootless
Podman, `kubectl port-forward`) make every outside client arrive from the
container's own address or from loopback. Every caller needs the token or a
session. With `tls` and no `token`, the first user is created with the
setup code of the log (`docker logs rxh`) or with
`docker exec -it rxh rxh user add ana`, and `rxh status` and the other
commands that talk to the daemon need a `token` to be set as well; see
[Docker](guides/docker.md#the-dashboard-from-outside-the-container).

The Docker provider needs the socket mounted and readable by UID 65532
(`--group-add` the group of the socket, or a socket proxy over TCP).

## `[admin]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `true` | Serve the admin API. The CLI needs it for live changes; without it, `stop` and `reload` fall back to signals and the PID file, and only signal a daemon that still holds the lock on that file (`stale PID file` otherwise). |
| `socket` | none | Absolute path of a unix socket served besides `listen`, with mode `0660` and the group of the daemon: whoever may open it is an administrator (or needs the token, when `token` is set), and the CLI uses it when the file exists. With it, a TCP connection from the machine is no administrator for that alone and signs in, and the setup code opens the creation of the first user over plain HTTP from the machine. Must not be the socket of `listen`. Changes need a restart. |
| `listen` | `"127.0.0.1:2019"` | Where the admin API listens: `ip:port`, or `unix//absolute/path.sock` for a unix socket. A TCP address outside loopback needs `token` or `tls`, and there nobody is an administrator for where it connects from: every caller, the `rxh` commands on the machine included, needs the token or a session. Port 0 is for tests: RXH tells its own admin API from a backend by the configured port. Changes need a restart. |
| `token` | none | Secret every request must send as `Authorization: Bearer <token>`; `401` otherwise. At least 16 printable ASCII characters, no spaces. Changes need a restart. |
| `tls` | none | `{ cert = "admin.pem", key = "admin.key" }`: HTTPS on the admin listener, from PEM files. Plain HTTP on the same port is answered for connections from the machine (the `rxh` commands); a browser opening a page over plain HTTP where it could not sign in (any `listen` outside loopback), and every plain HTTP request from another machine, get a `308` redirect to the same URL over HTTPS, on the host and port of their `Host` (else the address they connected to). A connection from another machine gets that redirect and nothing else, then is closed. `"auto"` is not available here. A file that cannot be read stops the start. Changed files are served within 5 seconds, like the certificate files of the servers, and `POST /certificates/reload` (`rxh certs reload`) reads them at once; setting or removing `tls` needs a restart. |
| `users` | `"rxh-data/users.toml"` | File holding the user accounts and roles of the admin API. A relative path is relative to the directory of the configuration file, like `[acme] storage`, so the daemon and `rxh user` find the same file wherever they run. Must not be empty. Changes need a restart. In the container images the configuration directory is not writable: set an absolute path on the volume, `users = "/var/lib/rxh/users.toml"`. |
| `public_url` | none | Address where browsers reach the admin API: an `https://` URL, or `http://` on a loopback address (`http://127.0.0.1:2019`), without a user, a password, a query or a fragment; a trailing `/` is removed. `http://` is accepted only with a `listen` that is a loopback address or a unix socket: on any other listener nobody signs in over plain HTTP, so use `https://` there. Required by `oidc`. Changes need a restart. |
| `oidc` | none | Sign-in through an OpenID Connect provider, see [OpenID Connect](#openid-connect). Changes need a restart. |

`listen` and `socket` take 64 connections each, so a flood of them leaves
file descriptors for the proxy. One more closes another: first one whose
sender is unknown (not signed in, no token), of the address with the most of
them and the oldest, then one that waits between two requests, then the
request of a user without the `admin` role. The request of an administrator
is never cut. A client has 30 seconds to send the body of a request (`408`
after that) and may stop reading an answer for 30 seconds at most.

On a unix socket the API is reachable only by the user running the daemon
(and root): the file is created with mode `0600`, a socket left behind by a
dead daemon is replaced, and the file is removed on shutdown.

```toml
[admin]
listen = "unix//run/rxh/admin.sock"
```

`socket` shares the API with a group instead: the commands of its members
reach the daemon there, while the dashboard on the TCP port asks everybody
to sign in. Run the daemon with that group (`Group=rxh` in systemd).

```toml
[admin]
listen = "127.0.0.1:81"
socket = "/run/rxh/admin.sock"
```

For remote administration, listen on a reachable address and set a token
or `tls`. RXH refuses to start with a non-loopback `listen` and neither.

```toml
[admin]
listen = "10.0.0.5:2019"
token = "kq3Zp0uX7mV9cR2tLw8yHs4d"   # for instance: openssl rand -base64 24
```

```toml
[admin]
listen = "0.0.0.0:2019"
tls = { cert = "/etc/rxh/admin.pem", key = "/etc/rxh/admin.key" }
users = "/var/lib/rxh/users.toml"
```

```sh
curl -H "Authorization: Bearer kq3Zp0uX7mV9cR2tLw8yHs4d" http://10.0.0.5:2019/status
```

From another machine, `rxh` needs `tls` on the admin API to send its token:

```sh
rxh --admin https://admin.example.com:2019 --admin-token kq3Zp0uX7mV9cR2tLw8yHs4d status
rxh --admin https://10.0.0.5:2019 --admin-ca admin-ca.pem status   # a private CA
```

- On a `listen` that is not a loopback address (`0.0.0.0` and `::`
  included) nobody is an administrator for where it connects from. A port
  forwarder in front of a container can connect from the container's own
  address (rootless Podman) or from loopback (`kubectl port-forward`) for
  every outside client, so the address of a connection proves nothing
  there. Every caller needs the token or a session, a session needs HTTPS,
  and the first user is created with the setup code, with the token or
  with `rxh user add`. With `tls` and no `token`, `rxh status`, `rxh
  reload` and the other commands that talk to the daemon get `401`: set a
  `token` as well to use them (the CLI reads it from the configuration
  file). `rxh user` needs none, it edits the users file. Only a listener
  on a loopback address or a unix socket trusts the machine as described
  below.

- With `tls` the listener tells a TLS handshake from HTTP by the first byte
  of each connection, so one port answers both. HTTPS (HTTP/1.1, TLS 1.2
  and 1.3, the defaults of a server without `tls_options`) is for
  everybody. Plain HTTP is answered only to a connection from the machine
  itself; from anywhere else every request gets a `308` redirect to the
  same URL over HTTPS and nothing else, and the connection is closed. A
  browser on the machine opening a page (`GET` or `HEAD` that accepts
  HTML) over plain HTTP gets that redirect too when `listen` is not a
  loopback address, where it could not sign in. So the CLI and `curl` on
  the machine reach the API as without `tls`, and `http://host:2019/dashboard`
  in a browser lands on `https://host:2019/dashboard`. The redirect keeps
  the host and port of `Host`, or uses the address the connection came to
  when `Host` is missing or is not a host name or address with a port. On `listen =
  "10.0.0.5:2019"`, not a loopback address, every caller sends the token or
  a session, the machine included:

  ```sh
  H='Authorization: Bearer kq3Zp0uX7mV9cR2tLw8yHs4d'
  curl -H "$H" https://10.0.0.5:2019/status   # from anywhere: HTTPS
  curl -b jar https://10.0.0.5:2019/status    # or a session, see Accounts
  curl -H "$H" http://10.0.0.5:2019/status    # on the machine: plain HTTP
  rxh status                                  # on the machine: plain HTTP, token of the file
  ```

  On `listen = "127.0.0.1:2019"` without a token, the machine needs
  neither: `curl http://127.0.0.1:2019/status`.
- A connection is from the machine when it comes over the unix socket, or
  over TCP from a loopback address or from the very address it connected to
  (the machine calling its own address). The address is the one of the
  connection, not one a header claims. That decides whether plain HTTP is
  answered or redirected to HTTPS on a `tls` listener. It makes the caller an administrator
  without a token, lets it hold a session on plain HTTP and create the
  first user without the setup code only when `listen` is a unix socket or
  a loopback address. So what stands in front of the API decides, not the
  caller behind it:
  - A reverse proxy or a tunnel on the same machine connects from loopback,
    which makes every request it forwards a request from the machine,
    wherever the caller is; most proxies also send the address they
    connect to as `Host`. Without a token that is administrator access for
    everybody who reaches the proxy: set `token` whenever a proxy on the
    machine forwards to the API.
  - A proxy on another machine makes every request remote. A port
    forwarder may not: a published Docker port usually arrives from the
    bridge gateway or from the client, but rootless Podman and `kubectl
    port-forward` connect from the container's own address or from
    loopback. A published port needs a `listen` that is not loopback,
    where that gives nobody anything.
  - RXH itself is such a proxy, so without a `token` it does not connect to
    its own admin API for anybody: a `forward`, pool member, health check,
    mirror, `forward_auth`, webhook or tracing endpoint that leads there is
    a backend that refuses connections (`502` for HTTP, a closed connection
    for TCP, an unhealthy member), and the log says `refused to proxy to
    the admin API of this process; set [admin] token to allow it` once a
    minute at most. What counts is the address the connection goes to, not
    how it is written: the `listen` address, any loopback address with the
    admin port (a name that resolves to one too), any address of the
    machine when `listen` is `0.0.0.0` or `::`, and the admin unix socket
    under any name. Other ports and other machines are not concerned. With
    a `token` the API can be published through a host, since every request
    then needs the token or a session:

    ```toml
    [admin]
    listen = "127.0.0.1:2019"
    token = "kq3Zp0uX7mV9cR2tLw8yHs4d"

    [[server]]
    name = "admin"
    listen = "0.0.0.0:8080"
    forward = "127.0.0.1:2019"
    ```
- On a `tls` listener a connection has 10 seconds to send its first byte
  and finish the TLS handshake, then it is closed. On every admin
  listener a connection has 30 seconds to send the head of each request.
- Without a token, on TCP and on a unix socket alike, a request from the
  machine is refused
  with `403` unless its `Host` is
  `localhost`, `127.0.0.1` or `::1` (or the
  `listen` address of a TCP listener) and its `Origin`, when it has one, is
  that same `Host`, port included. The first stops a page of another site
  that reaches the API through DNS rebinding; the second stops a form or a
  script of any other page, including one served by another web server of
  the same machine (`http://localhost:3000`). A unix socket is checked too
  because a browser reaches it once it is forwarded to a local port
  (`ssh -L`). The CLI and `curl` send no `Origin`, and the dashboard sends
  its own, whatever the local port of a tunnel. With a token any `Host` and
  `Origin` are accepted: the token is the check, also on a unix socket. A
  request from another machine (over `tls`) without a token is nobody's
  until it signs in, see [Accounts](#accounts): `401`.

  ```sh
  curl --unix-socket /run/rxh/admin.sock http://localhost/status         # 200
  curl --unix-socket /run/rxh/admin.sock http://rxh/status               # 403: use localhost
  curl -H 'Origin: http://localhost:3000' http://localhost:2019/status   # 403
  ```
- `GET /dashboard`, `/dashboard/app.js` and `/dashboard/app.css` are
  served without the token: the page and its script and style
  hold no data. The page asks who it is, shows a sign-in form to nobody, and
  sends the cookie of the session or the token on its requests.
  So are `GET /auth/session`, `POST /auth/login`, `POST /auth/logout`,
  `POST /auth/setup`, `GET /auth/oidc/login` and `GET /auth/oidc/callback`,
  the way in and out for [accounts](#accounts).
- `GET /healthz` (and `HEAD`) is for health checks and answers anybody,
  without the token or a session: `200` with the body `ok` (`text/plain`)
  while the daemon serves, `503` once its listeners shut down (after
  `rxh stop`, `SIGTERM` or `POST /stop`, while open connections finish).
  It says nothing else. A daemon with no `[[server]]` answers `200` until
  the admin API closes. Plain HTTP from the machine is answered on a `tls`
  listener too, so a container health check needs no certificate. `rxh
  health` asks it, prints `ok` and exits with 0, or tells why not and exits
  with 1:

  ```sh
  rxh health
  wget -q -O /dev/null http://127.0.0.1:81/healthz   # exit 0 while it serves
  ```
- Without `tls` the admin API speaks plain HTTP: the token is as private as
  the network it crosses. Set `tls`, or use a private network, a VPN or an
  SSH tunnel (`ssh -L 2019:/run/rxh/admin.sock host`), not the open
  internet.
  - A tunnel or a port forwarder whose far end connects from loopback
    makes every caller a request from the machine. `ssh -L` to a loopback
    or unix socket `listen`, and `kubectl port-forward` (it connects from
    loopback inside the pod's network namespace) to a loopback `listen`,
    reach a daemon without a token as an administrator: whoever can open
    the forward is one. Set `token` when other people can.
  - A token sent to an `http://` address through a forwarder that crosses
    the network (a published container port, a forward on another
    machine) travels in clear on the way. Set `tls` and send it to
    `https://` there.
- The CLI finds the address in `--admin` / `RXH_ADMIN` (`ip:port`,
  `unix//path` or `https://host[:port]`, port 443 by default), else in `[admin] listen` of its configuration file. The
  token comes from `--admin-token` / `RXH_ADMIN_TOKEN`, else from `[admin]
  token` of that file, which is only sent to the `listen` address of the
  same file.
- The CLI never sends a token to another machine without encryption: an
  `ip:port` there is refused before anything is sent. Use `https://`, or a
  tunnel (`ssh -L 2019:127.0.0.1:2019 host`). Redirects are not followed.
- With `https://` the certificate must be valid for the name or address in
  `--admin`. It is checked against the public CAs, or only against the PEM
  file in `--admin-ca` / `RXH_ADMIN_CA`; no option skips the check. For a
  self-signed certificate give the certificate itself, made as one that is
  not a CA (`openssl req -x509 ... -addext
  "basicConstraints=critical,CA:FALSE" -addext "subjectAltName=IP:10.0.0.5"`).
- `GET /config` shows the token and the other secrets as `***`. Keep the
  configuration file readable by the daemon's user only.
- Every answer has `Cache-Control: no-store` (the dashboard files
  `no-cache`) and `X-Content-Type-Options: nosniff`; over HTTPS it also
  has `Strict-Transport-Security: max-age=31536000`, for the host of the
  admin API only (no `includeSubDomains`, no preload). Plain HTTP never
  gets it, and neither does a request whose `Host` is an IP address
  (browsers ignore it there), `localhost` or a name under `.localhost`
  (it would send every port of the machine to HTTPS). Once a browser has
  seen it, it uses HTTPS for every port of that host name for a year:
  reach the admin API by a name that serves nothing else over plain HTTP,
  or by its address.
- `HEAD` answers as `GET` without the body, to the same callers. A method
  a route does not have is `405` with `Allow` listing the ones it has
  (`HEAD` with `GET`), for anybody, before the token is asked for; a path
  that is no route stays `404` (`401` without the token). `PATCH` is only
  listed on `/config/upstream/{name}` and `/config/server/{name}`. `HEAD`
  on `/auth/oidc/login` and `/auth/oidc/callback` is `405` with `Allow:
  GET`: it starts no sign-in and uses no code. A body longer
  than the route takes (64 KiB, 4 MiB for configurations) is `413`: at
  once, without `100 Continue`, when the client sends `Expect:
  100-continue` (as `curl` does for large bodies) and a `Content-Length`
  over the limit; otherwise once the limit is passed.

### Accounts

People sign in to the admin API with a name and a password of their own,
kept in the file `[admin] users` (bcrypt hashes, mode `0600`, created on
first use). The token and the CLI keep working as they are. Who sends a
request is the first of these that holds:

1. `Authorization: Bearer <token>` equal to `[admin] token`: an
   administrator.
2. The cookie of a session, over HTTPS or from the machine on a loopback
   or unix socket `listen`: that user,
   with the roles the users file gives the user at that moment. A user that
   was removed from the file, or whose password in the file is not the one
   it signed in with, is nobody, and the session ends.
3. No `token` configured, a `listen` that is a loopback address or a unix
   socket, and a request from the machine (the rule above): an
   administrator. This is what `rxh status` and `curl` on the machine are.
   On any other `listen` nobody is an administrator this way.
4. Otherwise nobody: `401`, with `WWW-Authenticate: Bearer` when a token is
   configured.

Only an administrator (the token, a request from the machine without a
token, or a user with the `admin` role) is answered by the routes of the
admin API; any other signed-in user gets `403 {"error": "this needs the
admin role"}` on them, except on the routes that read and change hosts, which
answer as far as the roles of the user allow: see
[Permissions](#permissions). `[admin] users`, like every other `[admin]`
key, is read when the daemon starts: a reload that changes one keeps
the running value and says `[admin] changes take effect after a restart`
in the log.

```toml
[admin]
listen = "0.0.0.0:2019"
tls = { cert = "/etc/rxh/admin.pem", key = "/etc/rxh/admin.key" }
users = "/var/lib/rxh/users.toml"   # default: rxh-data/users.toml
```

| Route | For | Does |
|---|---|---|
| `GET /auth/session` | anyone | Who the caller is, see below. |
| `POST /auth/login` | anyone | `{"name", "password"}`: `204` and the session cookie. `401 {"error": "wrong name or password"}` for a wrong password and for an unknown name alike; `429` after too many attempts, see below; `403` on plain HTTP from another machine. |
| `POST /auth/logout` | anyone | Ends the session of the cookie and clears the cookie: `204`, also when there is no session. |
| `POST /auth/setup` | see First run | `{"name", "password", "code"?}`: creates the first user and signs it in, `204`. `409` once a user exists. |
| `PUT /auth/password` | a signed-in user | `{"current", "new"}`: `204`. Ends every session of the user and gives this browser a new one. `403` when `current` is wrong, and `403 {"error": "this account signs in through the provider"}` for a user who signed in through the provider. |
| `GET /auth/oidc/login`, `GET /auth/oidc/callback` | anyone | The two steps of [signing in through a provider](#signing-in-through-a-provider). `404` without `[admin.oidc]`. |

```sh
curl -c jar -d '{"name": "ana", "password": "correct horse"}' https://rxh.example.com:2019/auth/login
curl -b jar https://rxh.example.com:2019/auth/session
curl -b jar https://rxh.example.com:2019/status
curl -b jar -X POST -H 'Origin: https://rxh.example.com:2019' https://rxh.example.com:2019/auth/logout
```

```json
{
  "user": "ana",
  "admin": true,
  "roles": ["admin"],
  "grants": [],
  "creatable_groups": [],
  "setup": false,
  "setup_needs_code": false,
  "password_login": true,
  "oidc": false,
  "oidc_issuer": null,
  "local": true,
  "tls": true,
  "token": false
}
```

- `user` is `null` for a caller that is not signed in, which includes the
  token and a request from the machine: for those `admin` is `true`.
  `grants` and `creatable_groups` are what the roles of a user without
  `admin` allow, and empty for an administrator, who may do everything.
- `setup` is `true` while the users file has no user. `setup_needs_code`
  says that this caller can create the first one only with the setup code
  (no token is set and the caller is not an administrator). It says so on
  plain HTTP too, where the code is refused: the page then asks for HTTPS.
- `oidc` says whether `[admin.oidc]` is set, and `oidc_issuer` is the host
  of its `issuer`, to name it. `local` is `true` for a user of the users
  file, who has a password to change, and `false` for one signed in
  through the provider, which has no password here, and for a caller that
  is not signed in.
- `token` says whether `[admin] token` is set; the sign-in form offers
  the token only then.
- `tls` says whether the admin listener has `[admin] tls`, whatever this
  request came over. On plain HTTP to such a listener the page links to
  the same address over HTTPS; without it, it asks for the token.
- `password_login` says whether `POST /auth/login` works on this
  connection: over HTTPS, or from the machine on a loopback or unix socket
  `listen`. A password does not travel in clear text over the network, so
  plain HTTP to any other listener only takes the token.
- A session is a cookie, `rxh_session`, with `HttpOnly; SameSite=Strict;
  Path=/` and, over HTTPS, `Secure`. It ends after an hour without a
  request that uses it, and 12 hours after the sign-in whatever its use.
  The dashboard asks the daemon every few seconds while it is open, which
  keeps the session; a closed tab or a sleeping computer lets it end.
  Sessions are kept in memory, at most 10 for a user (its
  own oldest goes when it signs in once more) and 1000 in all (then the
  oldest goes): a restart or a hot upgrade of the daemon signs everybody
  out.
- A request with a session cookie that is not a `GET` or a `HEAD` must
  carry an `Origin` equal to its `Host`, port included, as a page of the
  dashboard does: `403` otherwise. `curl` needs `-H 'Origin: ...'` for
  those, as above; requests with the token need nothing.
- `POST /auth/login`, `/auth/logout` and `/auth/setup` refuse (`403`) an
  `Origin` that is not their `Host`, with or without a token, so the page
  of another site cannot sign a browser in as an account of its choice.
  Without an `Origin`, as `curl` sends them, they are answered.
- A session exists only over HTTPS, or on a connection from the machine
  to a loopback or unix socket `listen`. On any other plain HTTP a cookie
  is ignored and none is given: `POST /auth/setup` with the token creates
  the user there and signs nobody in.
- At most 4 passwords are hashed or compared at a time. A sign-in, a
  password change or a setup that comes while 4 are at it waits for its
  turn, and gets `429` when none came within 5 seconds. A sign-in that
  waited and was refused is not a failed one for its name, whose password
  was never compared; it is one of the attempts of its address.
- After 5 failed sign-ins for a name from one client address, that name is
  refused from that address for a minute (`429` with `Retry-After: 60`,
  like the limit below), with the right password too. For both limits an IPv6 client is its /64 network, not one address
  of it, and an IPv4 address is the same client when it comes mapped in
  IPv6. A wrong `current` in `PUT /auth/password` counts as one. A sign-in
  counts as failed until its password is found right, so more than five at
  the same time under one name from one address are refused as well.
- One client address gets 10 sign-in attempts a minute, right or wrong and
  whatever the names: the eleventh is `429` until the oldest is a minute
  old. A password change, a `POST /auth/setup` that sends a `code`, and a
  `GET /auth/oidc/login` count as attempts; `GET /auth/oidc/callback` does
  not, so a sign-in through the provider takes one of the ten. A unix socket has no such limit, and requests with
  the token or with a session are not sign-ins. Clients behind one address
  (a NAT, a reverse proxy) share its ten.
- A password has at least 8 characters and at most 72 bytes. Hashes never
  leave the daemon.
- Each sign-in, failed or refused sign-in, sign-out, password change and
  the creation of the first user is a line in the log of the daemon, with
  the name and the address of the client.
- Behind a reverse proxy on the same machine every request comes from the
  machine under the name of the proxy, which without a token is refused
  (`403`) before it can sign in: set `token` there, as said above, and
  people sign in with their accounts all the same. They then all count as
  one client address for the two limits above.

#### First run

While the users file has no user the API works as without accounts, and
`POST /auth/setup` creates the first user, with the `admin` role. It is
answered:

- to an administrator: the holder of the token, or a request from the
  machine when no token is set and `listen` is a loopback address or a
  unix socket;

  ```sh
  curl -d '{"name": "ana", "password": "correct horse"}' http://127.0.0.1:2019/auth/setup
  ```
- to anyone who sends the setup code over HTTPS, on a `tls` listener
  without a `token`. The code is 10 characters, new at every start, and
  written to the log of the daemon while no user exists:

  ```text
  Admin => no user exists yet; to create the first one over HTTPS use the setup code k7m2xq9hpd
  ```

  ```sh
  curl -d '{"name": "ana", "password": "correct horse", "code": "k7m2xq9hpd"}' https://rxh.example.com:2019/auth/setup
  ```

Anybody else gets `403`: `wrong setup code` when a code was sent where
it can be used and is not the one of the log, otherwise `creating the
first user needs an administrator or the setup code`. Once a user exists
everybody gets `409`: the code is of no use any more. There are no default credentials. On a
`listen` that is not loopback, with `tls` and no `token`, the code is the
only way through the API, from the machine too; `rxh user add` creates the
first user without the API.

#### From the command line

`rxh user` edits the users file directly, with or without a running
daemon, so it is also the way back in when every password is lost. It
reads `[admin] users` from the configuration file (`-c`, default
`rxh.toml`) and, like the daemon, takes a relative path from the directory
of that file: give it the `-c` the daemon runs with, from any directory.
It reads nothing else of the file and replaces no `{env.NAME}` or
`{file.PATH}` placeholder, so it works from a shell that has none of the
secrets of the service; a placeholder in `users` itself is an error, write
the path there.
The rules are the ones of the routes below, and their refusals are printed
as they are.

```sh
rxh -c /etc/rxh/rxh.toml user add ana   # the first user gets the admin role
rxh user add luis --role web-editors --role shop
rxh user list                       # "ana admin", "luis web-editors,shop"
rxh user passwd ana
rxh user rm luis                    # never the last administrator
echo 'correct horse' | rxh user passwd ana
```

`add` and `passwd` ask the password twice, without showing it, on a
terminal, and read one line of standard input otherwise. A new password
written by `rxh user passwd`, by hand or by any other process ends the
sessions of that user in a running daemon at their next request, as
`PUT /users/{name}` does.

#### Users and roles

An administrator manages the users file through these routes, which
answer nobody else. They change the file the way an edit by hand does, and
a change applies to the next request, of a signed-in user too.

| Route | Does |
|---|---|
| `GET /users` | `[{"name", "roles"}]`, in the order of the file. Never a hash. |
| `POST /users` | `{"name", "password", "roles"?}`: adds a user, `201` with `{"name", "roles"}`. |
| `PUT /users/{name}` | `{"roles"?, "password"?}`, at least one: replaces them, `204`. A new password ends every session of the user. |
| `DELETE /users/{name}` | Removes the user and ends its sessions, `204`. |
| `GET /roles` | The built-in role first, as `{"name": "admin", "builtin": true}`, then every `[[role]]` as `{"name", "grant"}`. |
| `POST /roles` | `{"name", "grant"?}`: defines a role whose name is free, `201` with the role. |
| `PUT /roles/{name}` | `{"name"?, "grant"}`: replaces the grants of a defined role, `204`. A `name` in the body must be the one of the path. |
| `DELETE /roles/{name}` | Removes a role that no user has, `204`. |

- What the rules of the users file refuse is `409` with their reason: a
  name that is taken or not valid, a password shorter than 8 characters or
  longer than 72 bytes, a role that is not defined, `create` on a host
  grant, the last administrator removed or without `admin`, the `admin`
  role defined or removed, a role some user has (the reason names them).
- A name in the path that names no user or role is `404`; a body that is
  not JSON, lacks a field or has an unknown one is `400`.
- Names in the path are percent-decoded: `/users/ana%40example.com` is the
  user `ana@example.com`.
- Adding a user or setting a password hashes it, and waits for its turn
  with the sign-ins (at most 4 at a time, `429` after 5 seconds).
- Each change is a line in the log of the daemon with who made it (the
  user, `token` or `local`), never a password or a hash.

```sh
H='Authorization: Bearer s3cret-admin-token'
API=https://rxh.example.com:2019
curl -H "$H" $API/users
curl -H "$H" -d '{"name": "web-editors", "grant": [{"group": "web", "allow": ["view", "modify", "create"]}]}' $API/roles
curl -H "$H" -d '{"name": "luis", "password": "luis-password", "roles": ["web-editors"]}' $API/users
curl -H "$H" -X PUT -d '{"roles": ["admin"]}' $API/users/luis
curl -H "$H" -X PUT -d '{"grant": [{"host": "shop", "allow": ["view"]}]}' $API/roles/web-editors
curl -H "$H" -X DELETE $API/users/luis
curl -H "$H" -X DELETE $API/roles/web-editors
```

```text
Admin => Role web-editors created by token
Admin => User luis created by token
Admin => User luis changed by ana
```

#### Permissions

A role grants permissions on hosts: on every `[[server]]` whose `groups` has
a group, or on the one whose `name` is the `host` of the grant. The
permissions of a user on a host add up over its roles and over the groups
of the host; none implies another, so `modify` without `view` changes
nothing.

```toml
# rxh.toml
[[server]]
name = "shop"
listen = "0.0.0.0:8080"
groups = ["web"]
forward = "@api"
```

```toml
# users.toml
[[role]]
name = "web-editors"
grant = [
  { group = "web", allow = ["view", "modify", "create", "delete"] },
  { host = "intranet", allow = ["view"] },
]
```

| Action | Needs |
|---|---|
| See a host in lists, its statistics and its form | `view` |
| Change a host (form or the TOML of its table) | `view` and `modify`, and only the keys of the list below |
| Add a group to a host | `modify` on the host and `create` on the added group |
| Remove a group from a host | `modify` on the host, and still `modify` on it after the change |
| Change the `name` of a host, give it one or take it away | the `admin` role |
| Create a host whose `name` a `host` grant of any role names | the `admin` role |
| Create a host | `create` on every group in its `groups`, which must not be empty; only the keys of the list below, a `host` of its own, and `listen` addresses that are already listened on |
| Set any other key of a host, a value with an `{env.NAME}` or `{file.PATH}` placeholder, a unix socket as a forward target, or a new `listen` address | the `admin` role |
| Delete a host | `view` and `delete` |
| Anything else: pools, sections, whole files, certificates, `GET /config`, `/metrics`, reload, load, patch, upgrade, stop, users and roles | the `admin` role |

A forward target is free text, so a user with `modify` may write the address
of the admin API itself. Without `[admin] token` RXH refuses to connect
there (see [`[admin]`](#admin)): such a host answers `502` and gives nobody
the rights of a request from the machine.

`modify` is trust over the host, not a subset of harmless keys: a user
with it can change the matchers around an entry an administrator
protected, so that other requests reach it or none do, and the
verification of the upstream certificate and the health check port of a
host whose other keys it cannot touch. Give it to people who may decide
where the traffic of that host goes.

What a signed-in user without the `admin` role gets from each route
(`401` when signed out, as on every route):

| Route | Answer |
|---|---|
| `GET /config/files` | `files` as `{"index", "revision"}` only (no path, no text); of the entities the servers with `view`, whole, and the pools as `{"kind": "upstream", "key": NAME}`; no section. |
| `POST /config/entities/server` | `201` with `create` on every group of the new host. `403` otherwise, for a host without groups, for a key that is not on the list below, and `403 {"error": "this name is reserved"}` for a name a `host` grant names (told only to who may create in those groups). |
| `PUT /config/entities/server/{key}` | `200` with `view` and `modify`, when the change keeps the name, adds only groups with `create`, leaves the host one the user may change and touches only keys of the list below. `403` otherwise. |
| `DELETE /config/entities/server/{key}` | `200` with `view` and `delete`, `403` with `view` only. |
| the three routes above, on a host without `view` or a key that names no host | `404 {"error": "no such host"}`, the same for both. |
| the three routes above, for `upstream` and `section` | `403`. |
| `PUT /config/files/{index}` | `403`. |
| `GET /status` | `version`, `uptime_seconds`, the `servers` with `view` and an empty `pools`. A listener shared with servers the user does not view is listed under the names of the viewed ones. |
| `GET /stats/history` | The samples with the series of the servers with `view` and an empty `pools`. |
| `GET /schema` | The schema, as for everybody. |
| every other route | `403 {"error": "this needs the admin role"}`. |

- Every server entity of `GET /config/files` has `permissions`, what the
  caller may do with it, in this order: `["view", "modify", "create",
  "delete"]` for an administrator. `create` is there when the user may
  create in one of the groups of the host.
- The entity keys (`FILE:POSITION`) and the revision of each file are the
  ones an administrator gets. They tell that the file has other tables and
  that something changed, and nothing else: a save with another revision
  than the one of the file is `409 {"error": "the configuration changed,
  read it again"}`, whatever the key.
- The grants are checked against the `name` and the `groups` the table has
  in the file, and for a change against the ones it would have, secrets put
  back: the form and the TOML text are checked the same. A `name` or a
  group written as a placeholder is not the name or the group it expands
  to, so no grant reaches it.
- A validation error of a save is passed on as it is: a clash with the name
  or the address of a host the user does not view shows there.
- `GET /status` and `GET /stats/history` go by the `name` and the `groups`
  of the running configuration, hosts made by a provider (Docker, Consul,
  Kubernetes...) included; those take their groups from the `rxh.groups`
  option (Kubernetes hosts have none) and no editing route reaches them. A series is shown only when every running
  server that counts under it is viewed: two servers with the same name, or
  the requests that match no server of a shared listener, are shown to who
  views them all. A series is kept under its name for an hour, whatever
  happens to the server: after a server is removed or renamed its series is
  for administrators, and a new server that takes the name shows the counts
  the name had before to who views the new one.
- A user with `modify` or `create` can point a host at any address the
  daemon can reach: give them to people you trust.

A host table can make the daemon read files, run programs, call other
services and open sockets, so a user without the `admin` role sets only the
keys that route or answer traffic for the host. Any other key, and any key
this list does not have, keeps the value it has in the file (it may be
there, set by an administrator, next to a change) and is absent from a new
host; a change to one is `403 {"error": "this needs the admin role:
match[0].forward.health.hooks"}`, with the path of the key. The keys of a
`[[server.match]]` and of a `subroute` entry are the ones of the server.

| Keys | A user may set them |
|---|---|
| `name`, `groups` | As the grants say, see the table above. |
| `listen` | Only addresses a server of the running configuration listens on, port `0` excluded: no new socket. |
| `host` | Yes, except the names of a host the user may not change, see below. A new host must have one, and a host that has one keeps one; blank names do not count. |
| `http_host`, `path`, `uri`, `ignore_case`, `method`, `query`, `header`, `regexp`, `regexp_count`, `remote_ip`, `sni`, `alpn` | Yes: which requests the host takes. |
| `ip_allow`, `ip_deny`, `country_allow`, `country_deny`, `rate_limit` | Yes: who reaches the host. |
| `forward` (a pool name, addresses, weighted pools) | Yes, except a `unix//` socket. |
| `redirect`, `strip_prefix`, `rewrite`, `request`, `response`, `cors`, `encode`, `security_headers` | Yes, every key they have today. |
| `cache`: `enabled`, `ttl_seconds` | Yes. `max_entries`, `max_body_bytes`: no, the memory of the daemon. |
| `handle_response`: `status`, `header`, `redirect`, `replace_status`, `rewrite`, `copy_response` | Yes. `serve`: no. |
| `tls = "auto"` | Yes, see below. `tls = { cert, key }`: no, paths. |
| inline `forward` pool: `backends`, `policy`, `choose`, `key`, `hash_type`, `hash_balance_factor`, `retries`, `try_duration`, `try_interval`, `retry_budget`, `retry_match`, `hedge_delay`, `dial_timeout`, `read_timeout`, `write_timeout`, `response_header_timeout`, `queue_timeout`, `flush_interval`, `h2c`, `grpc_web`, `slow_start`, `passive`, `circuit_breaker`, `fallback` (`policy`, `choose`, `key`) | Yes: where the requests of the host go, and how. |
| inline `forward` pool, `health`: `interval`, `timeout`, `uri`, `method`, `port`, `headers`, `request_body`, `status`, `body`, `passes`, `fails`, `grpc`, `grpc_service` | Yes: checks of the forward targets. |
| inline `forward` pool, `tls`: `server_name`, `insecure_skip_verify` | Yes. `ca`, `client_cert`, `client_key`: no, paths. |
| `serve`, `error_pages` | No: paths on the machine of the daemon. |
| `forward.health.hooks`, `forward.health.upstream`, `forward.health.follow_redirects`, `forward.dynamic`, `forward_auth`, `mirror` | No: programs, and requests to somewhere else than the forward targets. |
| `basic_auth`, `forward.secret`, `forward.fallback.secret` | No: credentials. |
| `trusted_proxies`, `client_auth`, `proxy_protocol`, `proxy_protocol_in` | No: who is trusted. |
| `protocol`, `http2`, `http3`, `https_redirect`, `tls_options`, `max_connections`, `max_connections_per_ip`, `match_timeout`, `idle_timeout`, `read_header_timeout`, `read_body_timeout`, `send_timeout`, `stream_timeout`, `stream_close_delay`, `udp_idle_timeout` | No: sockets, and what every server of a shared listener gets. |
| inline `forward` pool: `keepalive`, `keepalive_idle_conns_per_host`, `http2_conns_per_host`, `max_conns_per_host`, `max_connections`, `queue_size`, `request_buffers`, `response_buffers` | No: memory and connections of the daemon. |

- The first server that matches a request answers it, so a user cannot use
  a name of a host without `modify` on the same address: `403 {"error":
  "this needs the admin role: payroll.example.com on 0.0.0.0:80 is of a host
  you may not change"}`. It counts wherever each server is in the files, for
  `host` of the server and of its `match` entries, for a wildcard over the
  name and a name under its wildcard, whatever the case, the final dot or
  the form of an internationalized name, for the hosts a provider makes, and
  for the redirect to HTTPS on `[acme] http_port`. `0.0.0.0` and `[::]` are
  the same address as any other on that port.
  - A name the host already had on that address stays, and the rest of the
    host still changes. If the host goes before the other one, its matchers
    (`uri`, `path`, `ignore_case`, `method`, `header`, `query`, `remote_ip`) cannot change
    to take more requests under that name.
  - A server without `host` has no names to protect. If it has `groups`, a
    user without `modify` on it cannot put a new name before it. Without
    `groups` it is the page for names nobody has, and any host may go before
    it. Give the hosts of a group a `host`.
- No string a user sets may have an `{env.NAME}` or a `{file.PATH}`
  placeholder: `403`. One an administrator wrote stays as it is.
- A host whose table has such a placeholder in any string, or a secret that
  is shown as `***` (the `headers` of a health check, the `secret` of a
  `cookie` policy), keeps its forward targets: `forward`, the `backends` and
  their addresses, and the pools of a weighted `forward`, at every depth,
  new `match` entries included. It also keeps `port`, `uri` and `method` of
  `forward.health`, and `forward.tls`. A user who pointed the host at a
  backend of its own would receive the value there. The answer is `403
  {"error": "this host carries values only an administrator may redirect:
  forward"}`; the other keys of the list still change.
- `tls = "auto"` set by a user does more than answer: the daemon orders
  certificates for the names of `host` the user chose, and, unless
  `https_redirect` (a key for administrators) says no, listens on
  `[acme] http_port` of the same address to redirect to HTTPS. Give
  `create` and `modify` on hosts of a TLS listener with that in mind.
- The list has the keys under the names the reference gives them. An alias
  (`connections` for `max_connections`) and a key the daemon does not know
  are refused like a key for administrators, and so is `protocol`, also as
  the matcher of a `match` entry of a `tcp` server.
- The entries of an array (`match`, `handle_response`, backends) are
  compared by position: an entry with a key for administrators cannot be
  moved or removed by a user, nor can an entry before it.
- An administrator (the token, a request from the machine without a token,
  a user with `admin`) is not limited by any of this.

```sh
API=https://rxh.example.com:2019
ORIGIN="Origin: $API"
curl -c jar -d '{"name": "luis", "password": "luis-password"}' $API/auth/login
curl -b jar $API/config/files      # the hosts of luis, each with "permissions"
curl -b jar $API/status            # their listeners
curl -b jar -H "$ORIGIN" -d '{"value": {"listen": "0.0.0.0:8080", "host": "news.example.com", "groups": ["web"], "forward": "@api"}}' \
  $API/config/entities/server      # 201 {"key": "0:4"}
curl -b jar -H "$ORIGIN" -X DELETE "$API/config/entities/server/0:4?revision=$REVISION"
curl -b jar -H "$ORIGIN" -X PUT -d '{"value": {}, "revision": "..."}' $API/config/entities/upstream/api   # 403
```

```json
{
  "kind": "server",
  "key": "0:0",
  "file": 0,
  "value": { "name": "shop", "listen": "0.0.0.0:8080", "groups": ["web"], "forward": "@api" },
  "toml": "name = \"shop\"\nlisten = \"0.0.0.0:8080\"\ngroups = [\"web\"]\nforward = \"@api\"\n",
  "permissions": ["view", "modify", "create", "delete"]
}
```

#### Accounts and permissions, step by step

How the pieces above fit together, from a fresh install to a user who
manages its own hosts and nothing else.

1. **HTTPS on the admin listener.** A password must not cross the network
   in clear text, so people who sign in from other machines need `tls`.
   Any certificate the browsers of those people trust will do; for a
   test, a self-signed one:

   ```sh
   openssl req -x509 -newkey rsa:2048 -nodes -days 365 -subj /CN=rxh.example.com \
     -addext subjectAltName=DNS:rxh.example.com \
     -keyout /etc/rxh/admin.key -out /etc/rxh/admin.pem
   ```

2. **The configuration.** On a `listen` that is not a loopback address
   nobody is an administrator for where it connects from: everybody signs
   in, and `rxh status`, `rxh reload` and the other commands that talk to
   the daemon need a `token` in `[admin]` as well (leave it out if the
   dashboard is all you use). Put the users file where the daemon can
   write: next to the configuration by default, where it cannot under the
   shipped systemd unit and in the container images (see
   [Running under systemd](#running-under-systemd) and
   [Running in a container](#running-in-a-container)). Give the hosts
   groups.

   ```toml
   [admin]
   listen = "0.0.0.0:2019"
   tls = { cert = "/etc/rxh/admin.pem", key = "/etc/rxh/admin.key" }
   users = "/var/lib/rxh/users.toml"

   [[server]]
   name = "shop"
   listen = "0.0.0.0:443"
   host = "shop.example.com"
   tls = "auto"
   groups = ["web"]
   forward = "127.0.0.1:8080"
   ```

3. **The first administrator.** At start, while the users file has no
   user, the daemon writes a setup code to its log. Open
   `https://rxh.example.com:2019/dashboard`: the page asks for a name, a
   password and that code, from the machine too. Or, on the machine:

   ```sh
   curl -k -d '{"name": "ana", "password": "correct horse", "code": "k7m2xq9hpd"}' https://127.0.0.1:2019/auth/setup
   rxh -c /etc/rxh/rxh.toml user add ana     # or this, with the daemon running or not
   ```

4. **Roles and users.** In the Users tab (or with `POST /roles` and
   `POST /users`), make a role with grants on groups or on single hosts,
   then a user with that role. The role `web-editors` with View, Modify
   and Create on the group `web`, and the user `luis` with it, give luis
   the hosts of `web` in Overview and Hosts, "New host" in `web`, and
   nothing else.

5. **Every day.** People sign in at `/dashboard`; a session lasts 12
   hours. With a `token` set, `rxh status`, `rxh reload` and the other
   commands keep working on the machine over plain HTTP on the same port;
   without one they get `401` on this listener. `rxh user passwd`
   is the way back in when a password is lost, and ends the sessions of
   that user.

6. **Through a provider, if you have one.** People can sign in with the
   accounts of an OpenID Connect provider instead of, or next to, the users
   file; their groups at the provider give them roles. Take a self-hosted
   provider at `https://id.example.com/realms/ops` whose certificate comes
   from the company's own authority. At the provider (the menus differ from
   one product to another; these are the settings to look for):
   - a client `rxh`, confidential (with a secret), for the authorization
     code flow, whose secret is sent with HTTP Basic
     (`client_secret_basic`);
   - the redirect URI `https://rxh.example.com:2019/auth/oidc/callback`,
     that is `{public_url}/auth/oidc/callback`, exactly;
   - the groups of the user in the ID token, as a claim named `groups`
     (often a "groups" mapper or scope of the client to switch on).

   Then in rxh, with the secret in an environment variable of the service
   and the authority's certificate in a file:

   ```toml
   [admin]
   listen = "0.0.0.0:2019"
   tls = { cert = "/etc/rxh/admin.pem", key = "/etc/rxh/admin.key" }
   users = "/var/lib/rxh/users.toml"
   public_url = "https://rxh.example.com:2019"

   [admin.oidc]
   issuer = "https://id.example.com/realms/ops"   # as the provider publishes it
   client_id = "rxh"
   client_secret = "{env.RXH_OIDC_SECRET}"
   ca = "/etc/rxh/company-ca.pem"   # added to the public roots, not instead
   roles = { ops = ["admin"], web = ["web-editors"] }
   ```

   After a restart the sign-in form has a "Sign in with id.example.com"
   button. A member of `web` gets the role `web-editors` of step 4; a
   member of `ops` is an administrator; a person in neither group is
   refused by a page that names the person and the groups received, and
   the log says the same. `web-editors` is a role of the users file: one
   that is not defined there gives nothing, and a member of `web` would be
   signed in with no permission at all. The flow is described in
   [Signing in through a provider](#signing-in-through-a-provider).

   Keep the local administrator of step 3 (`ana`): with an empty users
   file the setup code is written to the log at every start and stays
   valid, and a local administrator is the way back in when the provider
   is down. A provider session ends after an hour unused or 12 hours in
   all, at sign-out, or when
   the daemon restarts or is upgraded; removing the person at the provider
   does not end one already made. To take someone's access at once, remove
   or empty the role in the users file (`web-editors` here).

What is not there:

- **More than a password, here.** No two-factor codes, no passkeys, no
  password reset by e-mail: an administrator or `rxh user passwd` sets a
  new one. An identity provider that has those can be the way in, see
  [OpenID Connect](#openid-connect).
- **Sessions that outlive the daemon.** Sessions are kept in memory: a
  restart, and a hot upgrade (`rxh upgrade`), sign everybody out. A
  reload does not.
- **ACME or client certificates on the admin listener.** `tls` in
  `[admin]` takes files only (`"auto"` is refused); renew them with
  your own tool and `rxh cert reload`.
- **Live changes of `[admin]`.** Every key of `[admin]` is read at
  start; a reload keeps the ones the daemon started with and says so in
  the log when any of them changed. Restart to apply them.
- **Permissions on anything but hosts.** Pools, certificates, the other
  sections, whole files, reload and stop are for administrators.
- **Groups on Kubernetes hosts.** Docker, Podman, Swarm, Consul, Nomad
  and etcd hosts take `rxh.groups`; Kubernetes Ingresses and routes carry
  no such option, so their hosts are for administrators.
- **More than one provider.** `[admin.oidc]` names one issuer.
- **A check of the ID token's signature.** The token is read only from
  the token endpoint's answer, over TLS to the provider, which OpenID
  Connect Core 3.1.3.7 allows in place of the signature: the TLS
  connection already proves where it comes from. A token from anywhere
  else (a query parameter, a fragment) is never accepted.
- **Single sign-out.** Signing out of rxh ends the rxh session only, not
  the one at the provider; signing out at the provider leaves the rxh
  session until it is an hour unused or 12 hours old.
- **Refresh.** No refresh token is kept and nothing is asked of the
  provider after the sign-in. The groups, and so the roles, of a provider
  user are those of the sign-in for the whole session; taking
  someone out of a group at the provider takes effect at their next
  sign-in. What a role grants is read from the users file on every
  request, so a role edited or removed there applies at once.
- **Provider users in the users file.** They are not stored: not listed
  in `GET /users` or the Users tab, no password here, at most 10 sessions
  each like everybody.

Known limits:

- **One writer at a time on the users file.** The daemon and `rxh user`
  do not lock the file against each other: when both write at the same
  moment, the last write wins and the other change is lost. A change
  made by one is seen by the other at its next read (the daemon rereads
  the file when its modification time changes).
- **A local firewall redirect to the admin port is not seen.** RXH
  refuses to proxy to its own admin API while no token is set, by the
  address and port it connects to. A `nftables` or `iptables` rule of the
  machine that redirects another port to the admin port hides that: set
  a `token` on a machine with such rules.
- **Modify is trust over the routing of a host.** A user with `modify`
  may change the matchers around an entry an administrator protected (a
  `match` entry with `serve` or `basic_auth`, for example: its `path` or
  `host`), so that it matches nothing, and append an entry without
  protection that takes its requests. The keys for administrators stay as
  they are, but which requests reach them is the user's to change.
- **Literal secrets in a host are visible to View.** A header value
  written as it is in `request.headers` (an API key for the backend, for
  example) is shown to every user with `view` on the host, in the form
  and the TOML. Put such values in an `{env.NAME}` or `{file.PATH}`
  placeholder: the user sees the placeholder, not the value, and cannot
  point the host elsewhere.
- **The form does not know the allow list.** Without the `admin` role
  the host form still shows every field; a change to a key for
  administrators is refused by the daemon when saving, `403` with the
  path of the key, shown next to the form.
- **The sign-in limits count per address.** Clients behind one address
  (a NAT, a proxy on the machine) share them, and an IPv6 network gives
  one client many addresses.
- **The page reads the session when it opens.** A role given or taken
  away shows in the page at its next load; the daemon applies it at the
  next request.

#### OpenID Connect

`[admin.oidc]` lets users sign in through an OpenID Connect provider
(Keycloak, Authentik, Dex, Auth0, ...), next to the users of the users file
or instead of them. The flow is the standard authorization code flow; it
is tested against a stand-in provider, not against any of these products.
A worked example is step 6 of
[Accounts and permissions, step by step](#accounts-and-permissions-step-by-step).

| Key | Default | Description |
|---|---|---|
| `issuer` | required | Issuer of the provider, written exactly as the provider publishes it, a trailing `/` included when it has one (Auth0): an `https://` URL, or `http://` on a loopback address, without a user, a password, a query or a fragment. The discovery document is read from `{issuer}/.well-known/openid-configuration`, and its `issuer` and the `iss` of every ID token must be equal to this value, character by character. |
| `client_id` | required | Client ID registered at the provider. Must not be empty. |
| `client_secret` | required | Client secret registered at the provider. Must not be empty. `GET /config`, `rxh config show` and the configuration editor show it as `***`; use an `{env.NAME}` or `{file.PATH}` placeholder to keep it out of the file. |
| `scopes` | `["openid", "profile", "email"]` | Scopes asked for. Must contain `"openid"`. |
| `groups_claim` | `"groups"` | Claim of the ID token that lists the groups of the user. |
| `name_claim` | `"preferred_username"` | Claim of the ID token that names the user. |
| `roles` | `{}` | Roles granted for each value of `groups_claim`: claim value to role names (`admin` or a role of the users file, `[a-z0-9][a-z0-9_-]*`). |
| `ca` | none | Path to a PEM file with root certificates trusted for the connections to the provider, besides the public ones: for a provider whose certificate comes from a private authority. Read at start; a file that cannot be read stops the start. |

`oidc` needs `public_url` in `[admin]`, and `tls` in `[admin]` or a
loopback or unix socket `listen`, since a session cookie is only offered
over TLS or from the machine. For the same reason an `http://`
`public_url` is refused unless `listen` is a loopback address or a unix
socket: the browser would come back from the provider over plain HTTP,
where no session starts. Like every `[admin]` key, `[admin.oidc]` is
read at start only: changes need a restart.

```toml
[admin]
listen = "0.0.0.0:2019"
tls = { cert = "/etc/rxh/admin.pem", key = "/etc/rxh/admin.key" }
public_url = "https://rxh.example.com:2019"

[admin.oidc]
issuer = "https://id.example.com/realms/ops"
client_id = "rxh"
client_secret = "{env.RXH_OIDC_SECRET}"
roles = { ops = ["admin"], web = ["web-editors"] }
```

A provider inside the network, with a certificate of the company's own
authority:

```toml
[admin.oidc]
issuer = "https://id.internal.example/realms/ops"
client_id = "rxh"
client_secret = "{file./run/secrets/rxh-oidc}"
ca = "/etc/rxh/internal-ca.pem"
roles = { ops = ["admin"] }
```

##### Signing in through a provider

At the provider, register rxh as a client:

- **A confidential client** (one with a secret) for the authorization
  code flow. Its ID and secret are `client_id` and `client_secret`. The
  secret is sent to the token endpoint with HTTP Basic, both values encoded
  as RFC 6749 section 2.3.1 says (`client_secret_basic`).
- **Redirect URI**: `{public_url}/auth/oidc/callback`, exactly, for
  example `https://rxh.example.com:2019/auth/oidc/callback`.
- **The groups in the ID token**: a claim (`groups_claim`, `groups` by
  default) that is the name of one group or a list of names. Most
  providers add it only when asked: a "groups" mapper or scope on the
  client. Add that scope to `scopes` when the provider wants it asked for.
  `roles` gives roles to those names; a group that is not there gives
  nothing.

How a sign-in goes:

1. The browser opens `GET /auth/oidc/login`. rxh reads the discovery
   document of the provider (kept for an hour) and answers `302` to its
   authorization endpoint, with a new `state`, `nonce` and PKCE challenge
   (`S256`), and a cookie (`rxh_oidc`, `HttpOnly`, `SameSite=Lax`, 10
   minutes, `Secure` over TLS) that ties the sign-in to this browser.
   A request that the page of another site made the browser send
   (`Sec-Fetch-Site: cross-site`, or a `Sec-Fetch-Dest` other than
   `document`: an image, a frame, a script) goes no further: it answers
   `403` and does not count as a sign-in attempt. A client that sends
   neither header, like `curl`, passes. Open the page under the host name
   of `public_url`: under another name of the same listener (for example
   `localhost` instead of `127.0.0.1`) the provider sends the browser back
   to `public_url`, where the cookie of the other name is not sent, and
   the sign-in is refused as "not started in this browser".
2. The user signs in at the provider, which sends the browser back to
   `GET /auth/oidc/callback?code=...&state=...`.
3. rxh checks that the `state` is one it gave to this browser less than 10
   minutes ago (the cookie), and uses it up. It sends the code, with the
   PKCE verifier and the client secret, to the token endpoint, and reads
   the ID token of the answer.
4. The claims are checked, all of them: `iss` is `issuer` exactly; `aud`
   is `client_id`, or a list with it (and then `azp` is `client_id` when
   the list has more than one entry); an `azp`, when there is one, is
   `client_id`; `exp` is not past, with a minute of margin for clocks;
   `nonce` is the one of step 1.
5. The name is the claim `name_claim`, or `sub` without it. The roles are
   those `roles` gives to the groups, all together. The session lasts 12
   hours, like any other, with the cookie `rxh_session`. The answer is a
   small page that goes on to `{public_url}/dashboard`.

What the user may do is worked out on every request from the roles of the
session and the users file as it is then: a role edited or removed with
`PUT`/`DELETE /roles/{name}` applies at once. The groups are those of the
sign-in: a user taken out of a group at the provider keeps its roles until
the session ends, 12 hours at most (an hour unused). Signing out ends the rxh session only,
not the one at the provider.

A session of a provider user ends in three ways: after an hour unused or
12 hours in all, when
the user signs out, and when the daemon restarts or is upgraded
(`rxh upgrade`), which ends every session. Removing the person at the
provider, or from a group there, does not end a session already made. To
take the access of such a user now, remove its role from the users file
or empty it (`DELETE` or `PUT /roles/{name}`): that applies at the next
request, to everybody who has the role. For a user whose groups give
`admin`, which is not a role of the file, restart the daemon.

With only provider users the users file stays empty. On a `tls` listener
without a `token` the daemon then writes the setup code to its log at
every start, and the code stays valid: whoever reads the log can create
the first local user, an administrator. Create one local administrator
yourself (`rxh user add`, or the form of the dashboard): it closes the
setup, and it is the way back in when the provider is down.

A user of the provider is not a user of the users file, even under the same
name: it has only the roles its groups give, it is not listed in
`GET /users`, it has no password here (`PUT /auth/password` answers `403`),
and what ends the sessions of the local user of that name leaves its own.
Its sign-in is logged as `"name" signed in through the provider`, with its
roles and groups, and the changes it makes, and its sign-out, as `"name" (oidc)`. A user
keeps at most 10 sessions. Provider users are not stored anywhere: the
session is all rxh knows of them.

A sign-in that does not happen answers with a small page that says why in
one sentence, and starts no session:

| Answer | When |
|---|---|
| `403` | `GET /auth/oidc/login` was sent by the page of another site, or for something that is not a page (see step 1). Not counted as an attempt. |
| `403` | The callback is not of a sign-in this browser started: no cookie or another one, an unknown or used `state`, or more than 10 minutes. Start again. |
| `403` | The provider sent an error instead of a code (the user said no, for example), or no code. |
| `403` | A claim of the ID token is wrong or missing, or the token does not name the user, or names it with control characters or more than 256 bytes. |
| `403` | None of the groups of the user gives a role. The page names the user and the groups received: the first 20, each up to 64 bytes. |
| `502` | The provider could not be reached (the log says why), took more than 10 seconds, answered more than 1 MiB, answered an error or a redirect, or sent no ID token; or its discovery document is of another issuer, or names an endpoint that is not `https` (an `http` endpoint on a loopback address is taken only from an issuer that is itself `http` on a loopback address). |
| `429` | The client address used up its 10 sign-in attempts of the minute, which `GET /auth/oidc/login` shares with `POST /auth/login`. The callback is not an attempt: it does nothing without a sign-in that was started. |
| `404` (JSON) | `[admin.oidc]` is not set. |
| `403` (JSON) | The connection is one where no session may be: plain HTTP from another machine, and also plain HTTP from the machine itself on a `tls` listener that is not loopback, where the position of a client is not trusted. |

Known limits:

- **The signature of the ID token is not checked.** The token is read
  only from the answer of the token endpoint, over TLS checked against the
  public roots upstream TLS uses and those of `ca`, which OpenID Connect
  Core 3.1.3.7 allows. A
  token from anywhere else is never accepted.
- **One sign-in at a time for a browser.** Starting a second one (another
  tab) replaces the cookie of the first, whose callback is then refused.
- **The provider is reached directly.** No proxy setting, no redirects
  followed, HTTP/1.1.
- **Sign-ins under way live in one process.** Several rxh instances
  behind one `public_url` need the balancer to send a browser to the same
  instance for the whole sign-in (stickiness): the callback is refused by
  an instance that did not start it. A sign-in under way when the daemon
  restarts or is upgraded answers "start again".
- **Cookies belong to a host name, not to a port.** A browser sends
  `rxh_session` and `rxh_oidc` to every port of the host name of the
  admin API, so to every other service under that name. Give the admin
  API a host name of its own (`rxh.example.com`, not a port of a name
  other services share).
- **Names come from the provider.** With a `name_claim` users can edit
  at the provider, two people can show under one name in the log; roles
  never depend on the name.

### Dashboard

`GET /dashboard` on the admin API is a web page that shows what the daemon
does and changes its configuration. It is embedded in the binary, loads
nothing from other sites, and has no key: it is there whenever the admin API
is. `/dashboard/` redirects to `/dashboard`, and so does `/` for a browser
(a request whose `Accept` names `text/html`); the CLI and `curl` still get
the status there. The redirect is relative (`Location: dashboard` from
`/`, `../dashboard` from `/dashboard/`), so it stays under the path
prefix of a proxy that serves the API at `https://example.com/rxh/`. The
page and its files are sent with `Referrer-Policy: no-referrer`. The daemon writes the address to its log when it starts
(`Admin => Dashboard on http://127.0.0.1:2019/dashboard`), and `rxh status`
prints it on its `dashboard` line.

```toml
[admin]
listen = "127.0.0.1:2019"   # then open http://127.0.0.1:2019/dashboard
```

Six sections, listed in a column beside the page (a row above it on a
narrow screen; the arrow keys move between them). Users is only for an
administrator, see [Accounts](#accounts). The foot of the column shows the
version, the uptime and the name of the configuration file (its path on
hover):

| Tab | Shows | Changes |
|---|---|---|
| Overview | Requests per second, share of `5xx`, latency p95, requests in flight and healthy backends; a chart of requests per second by status class and one of latency p50, p95 and p99, over 5 minutes, 15 minutes or 1 hour; one row per pool and per server with a trend; the certificates that expire within 30 days. | Nothing. |
| Hosts | Every `[[server]]` of the files: name, host names, listen addresses, protocol and TLS, target, state of its listeners and the file it is in. A server with several `listen` addresses is one row. | New host, Edit, Delete. |
| Pools | Every pool with its backends: health (`unchecked` when the pool has no active check) with the error of the last connection that failed, state, weight, requests in flight, total requests, failures. | New pool, Edit (backends are part of the pool form), and Ready, Drain, Maintenance on each backend. |
| Certificates | The certificates served, soonest expiry first, with listener, source, issuer and OCSP staple, and the state and last error of every ACME name. | "Reload certificates" (`POST /certificates/reload`), and the `[acme]` form. |
| Settings | The other sections (`top` level keys, `[admin]`, `[log]`, `[tracing]`, `[docker]`, `[consul]`, `[etcd]`, `[nomad]`, `[kubernetes]`), set or not, and every configuration file as text. | A form per section ("Set up" for one that is not in the file), "Save and reload" of a file edited as text, and the daemon controls: Reload, Upgrade, Stop. |
| Users | The users of `[admin] users` with their roles, and the roles with their grants; `admin` is built in. | New user, the roles of a user (ticked, then Save), Set password, Remove; New role, Edit (a row per grant: group or host, its name chosen from the groups and host names of the servers or typed, View, Modify, Create, Delete) and Remove. |

- Every key of the configuration has a field, drawn from the JSON schema
  (`GET /schema`), with the description of the key as help. The common keys
  of a host and of a pool come first, the others are folded by topic. A
  "Form | TOML" switch at the top of every editor shows the same table as
  text; the two views are not converted into each other, switching starts
  again from the file.
- "Save and reload" writes the file and reloads, see
  [Editing from the dashboard](#editing-from-the-dashboard). An error of the
  daemon is shown above the form, which keeps what was typed.
- When the file changed on disk since the page read it, the save is refused
  (`409`) and the editor offers "Read again", which replaces what is typed
  with what the file holds now. For a file edited as text in Settings,
  "Read again" keeps the typed text and shows next to it what the file
  holds now.
- Hosts and pools that are in no file are shown read only with the badge
  "runtime": those made by Docker, Consul, etcd, Nomad or Kubernetes, the
  inline pools of a `forward`, and servers changed through `PATCH`.
- Ready, Drain and Maintenance are the runtime states of
  [Draining backends and maintenance](#draining-backends-and-maintenance):
  they last "until restart" and do not change the file.
- In Users, ticking Modify, Create or Delete on a grant ticks View, which
  the others need; Create cannot be ticked on a host grant. A refusal of the
  daemon (a name that is not valid, the last administrator, a role some
  user has) is shown next to its row or form, which keeps what was typed.
  Remove asks first, and so does an administrator taking `admin` from
  itself: either one takes the Users tab away at once.
- Upgrade and Stop ask to type the word `upgrade` or `stop`. After Upgrade
  the page keeps working with the new process, whose history starts empty.
  After Stop the page says the daemon was stopped and asks nothing more.
- Without a configuration file (the quick commands) nothing can be saved:
  the tabs that edit (Hosts, Pools, Certificates and Settings) read "No
  configuration file: read only". The Overview tab changes nothing and
  shows no notice.
- Light or dark follows the browser (`prefers-color-scheme`). Every control
  has a label and works from the keyboard: the arrow keys move between the
  tabs, `Tab` between the controls. Focus is not moved into an editor when
  it opens, nor back to the list when it closes.

On a remote host, tunnel the admin address
(`ssh -L 2019:127.0.0.1:2019 host`) and open the same URL. With `token`
set, the page shows its sign-in form; "Use the admin token" there asks for
the token once per browser tab, keeps it in `sessionStorage` (gone when the
tab is closed) and sends it on its requests; a wrong token is asked again.
Without `tls` the admin API is plain HTTP: the token and everything the
page saves cross the network as sent, so keep the tunnel. A browser cannot
open a unix socket: forward it to a local port
(`ssh -L 2019:/run/rxh/admin.sock host`).

The page and [accounts](#accounts):

- It reads `GET /auth/session` when it opens. A caller that is nobody (no
  session, and no token or request from the machine that makes it an
  administrator) gets the sign-in form and nothing else: name and
  password, or the token where `password_login` is `false`. The password
  is sent to `POST /auth/login` and kept nowhere; signing in with a
  password drops a token kept for the tab, which would outrank the session.
  Opened over plain HTTP where `password_login` is `false`, the form says
  "Open this page over https to sign in." with the same address in
  `https://`, and "Use the admin token" stays.
- With `[admin.oidc]`, the form starts with "Sign in with" and the host of
  the `issuer`: a link to `auth/oidc/login`. It is there where
  `password_login` is `true`, while no user exists too (an administrator
  of the provider needs no local user), and the password form stays under
  it. After the provider the browser comes back to the dashboard signed
  in; a refused sign-in is a page of the daemon with a link back.
- While no user exists (`setup`), a caller that may create the first one
  gets the form for it, with a "Setup code" field when `setup_needs_code`
  says so. An administrator (the machine without a token, or the token)
  can answer "Not now": the choice is kept in the `localStorage` of the
  browser and the API works without accounts as before. A user of the
  provider does not get it: it creates local users in the Users tab.
- A signed-in user has its name, "Change password" (`PUT /auth/password`)
  and "Sign out" in the header; a user of the provider has no "Change
  password". Under the users list, the Users tab says that users of the
  provider are not listed and get their roles from `[admin.oidc.roles]`. A caller that is an administrator without
  being a user, as a browser of the machine is by default, has none of
  them and sees no form.
- Without the `admin` role the page has the Overview and Hosts tabs. The
  overview shows the servers the user views, without pools and
  certificates. Hosts lists them with their groups, and follows the
  `permissions` of each: "Edit" with `modify`, "View" (a form that takes
  no input, without the TOML view) otherwise, "Delete" with `delete`, and
  "New host" for a user with a group to create in, whose form starts with
  the first of its `creatable_groups` in `groups`. The paths of the files
  are not shown. What the daemon refuses, a key the user may not set for
  example, is shown next to the form with the path of the key, and the
  form keeps what was typed.
- A session ends after 12 hours, after an hour without a request (the
  open page polls, so this is a closed or sleeping tab), or when the
  password of the user changes:
  the next call is answered `401` and the sign-in form comes over the
  page. An open form stays behind it with what was typed, to be saved
  after signing in. Until then the page asks the daemon nothing. When
  somebody else signs in, or the token is given, the tabs start again:
  nothing the user before had on screen is kept, an open form included.

Differences from the design of the page
([`docs/superpowers/specs/2026-11-20-webui-design.md`](superpowers/specs/2026-11-20-webui-design.md)):
a value the form cannot draw gets a JSON box for that key, not a TOML one
(no key of the schema needs it today); the Overview reads `/stats/history`
and `/certificates` and not `/status`; the statistics are sampled by a
thread, not a task, so they outlive the runtimes of the admin API.

#### Statistics history

The daemon takes one sample of its counters every 5 seconds and keeps the
last 720, one hour, in memory. The history survives reloads and is lost on
restart and on a binary upgrade. It is always on when the admin API is.

```sh
curl -s localhost:2019/stats/history | jq '.samples | length'
# Only the samples taken after a time (unix seconds): what the page asks
# every 5 seconds, with the time of the newest sample it has.
curl -s "localhost:2019/stats/history?since=$(($(date +%s) - 60))" | jq '.samples | length'
```

`GET /stats/history` answers `200` with `interval_seconds` (5), `buckets`
(the bounds of the duration histogram, in seconds) and `samples`, oldest
first. A sample has `time` (unix seconds), `servers` (per server: `status`,
the responses by class `1xx` to `5xx`; `duration_count`, `duration_sum`,
`duration_buckets`; `connections` of layer 4) and `pools` (per pool:
`requests`, `failures`, `responses`, `server_errors`, `response_seconds`,
the gauges `active`, `healthy`, `backends`, and `checked`, false when the
pool has no active health check). Counters are cumulative:
the page draws the difference between two samples. With `?since=<unix
seconds>` only the samples with a later `time` are sent (`interval_seconds`
and `buckets` are always there); a `since` that is not a whole number is
`400`. The answer is JSON on one line.

- Latency percentiles are interpolated inside the histogram buckets, whose
  bounds are 5, 10, 25, 50, 100, 250 and 500 ms, 1, 2.5, 5 and 10 s. Requests
  faster than 5 ms all fall in the first bucket, so their percentiles show
  at most 5 ms whatever the real time (a proxy answering in 0.4 ms reads
  "p95 4.8 ms"); a percentile beyond 10 s shows 10 s. The latency of a pool
  row is a mean, from `response_seconds`, and has no such floor.
- "Errors" is the share of `5xx` answers; `4xx` are in the chart only.
- A server or pool that was removed keeps its row until its samples leave
  the range.
- For anything longer than an hour, or kept across restarts, scrape
  `GET /metrics` with Prometheus.

#### Building the page

The page is a Svelte application in `crates/server/ui`. Its compiled files
(`crates/server/ui/dist/index.html`, `app.js`, `app.css`) are committed and
embedded in the binary, so `cargo build`, `cargo install` and the packages
need neither Bun nor Node. Only a change of the page needs Bun:

```sh
cd crates/server/ui && bun install && bun run build   # then commit dist/
bun run check && npm test                             # types and unit tests
```

Bun installs the locked dependencies. Run Vitest with Node.js because its
fork workers require Node IPC support. CI uses Node.js 24.

The CI job `ui` runs the same commands and fails when the committed `dist/`
differs from a fresh build.

### Editing from the dashboard

The page saves through these routes, which `curl` can call too. They need
the token like every other route, and answer `{"error": "..."}` on failure.

| Method | Path | Body | Success | Failure |
|---|---|---|---|---|
| `GET` | `/schema` | | `200`: the JSON schema `rxh schema` prints | |
| `POST` | `/config/edit[?reload=true]` | `{"op": ...}`, a change of `rxh pool`, `rxh service` or `rxh upstream` (below) | `200` `{"message", "reloaded"}`: what was written where | `400` unknown operation or field, pool or service not found, not valid; `409` no configuration file. Writes the files; with `reload=true` it reloads too, and puts the files back if the reload is refused (`400`). Without it the CLI changes the running pool itself. For administrators |
| `GET` | `/stats/history[?since=...]` | | `200`, see [Statistics history](#statistics-history) | `400` `since` is not a number |
| `GET` | `/config/files` | | `200`: `editable`, `files`, `entities`, and `error` when the files on disk are not a valid configuration (see below) | `500` a file cannot be read |
| `PUT` | `/config/files/{index}` | `{"text", "revision"}` | `200` `{"saved": true}`, and `restart` when part of it waits for one | `400` not valid TOML, not a valid configuration, reload refused; `404` no such file; `409`; `413` |
| `POST` | `/config/entities/{kind}` | `{"value"}` or `{"toml"}`, `"key"` (name of a pool or section), `"file"` (index, default 0) | `201` `{"key": "..."}` | `400` both or neither of `value` and `toml`, name missing or taken, not valid; `404` unknown kind or file; `409` |
| `PUT` | `/config/entities/{kind}/{key}` | `{"value"}` or `{"toml"}`, and `"revision"` | `200` `{"saved": true}` | `400` as above, or `revision` missing; `404` unknown kind, or `key` in no file; `409` |
| `DELETE` | `/config/entities/{kind}/{key}?revision=...` | | `200` `{"saved": true}` | `400` `revision` missing, or the configuration is not valid without it; `404`; `409` |

The API also answers `GET /status` and `GET /pools`, whose pools have
`checked` (false without an active health check: `healthy` then stays true
until something says otherwise) and whose backends have `last_error` while
the last connection to them failed.

`409` is answered when `revision` is not the one of the file on disk ("the
file changed, read it again"), and by every write route when the daemon runs
without a configuration file. `500` means a file could not be written or
put back; the message names it. Bodies are JSON, limited to 4 MiB.

The operations of `POST /config/edit`, which the CLI sends when the daemon
runs on the file it is pointed at: `add_backend` (`pool`, `address`,
`weight`), `remove_backend` (`pool`, `address`), `add_pool` (`name`, `spec`
with `policy`, `backends` and the options of `rxh pool add`, `file`),
`remove_pool` (`name`), `add_service` (`spec` with `listen`, `protocol`,
`to`, `serve`, `name`, `uri`, `host`, and `file`), `remove_service`
(`service`, a name or a listen address, `name` and `host` to pick one of
several, `all` to remove every one). `file` is the `--file` of the
command, relative to the directory of the main file.

```sh
curl -X POST localhost:2019/config/edit \
  -d '{"op": "add_backend", "pool": "api", "address": "10.0.0.3:8080", "weight": 1}'
```

```sh
# The files: the main one first, then the included ones.
curl -s localhost:2019/config/files | jq '.files[] | {index, path, revision}'
curl -s localhost:2019/config/files | jq '.entities[] | {kind, key, file}'
curl -s localhost:2019/schema | jq '.properties | keys'

# Change one pool: the whole table as JSON, with the revision of its file.
rev=$(curl -s localhost:2019/config/files | jq -r '.files[0].revision')
curl -X PUT localhost:2019/config/entities/upstream/api \
  -d '{"value": {"backends": ["10.0.0.1:8080", "10.0.0.2:8080"], "policy": "least_conn"}, "revision": "'$rev'"}'

# The same as TOML: the body of the table, without its header.
curl -X PUT localhost:2019/config/entities/upstream/api \
  -d '{"toml": "backends = [\"10.0.0.1:8080\"]\npolicy = \"least_conn\"\n", "revision": "'$rev'"}'

# A new server in the main file, a new pool in the second file.
curl -X POST localhost:2019/config/entities/server \
  -d '{"value": {"name": "blog", "listen": "0.0.0.0:8081", "forward": "@api"}}'
curl -X POST localhost:2019/config/entities/upstream \
  -d '{"key": "blog", "value": {"backends": ["10.0.0.9:80"]}, "file": 1}'

# Delete the server at position 2 of file 0, then a section.
curl -X DELETE "localhost:2019/config/entities/server/0:2?revision=$rev"
curl -X DELETE "localhost:2019/config/entities/section/tracing?revision=$rev"

# Replace a whole file.
jq -n --rawfile text new.toml --arg revision "$rev" '{text: $text, revision: $revision}' |
  curl -X PUT localhost:2019/config/files/0 -d @-
```

- `GET /config/files` lists each file with `index`, `path`, `revision`
  (the SHA-256 of its text on disk) and `text`, and each table as an
  entity `{kind, key, file, value, toml}`: `value` is the table as JSON as
  written (placeholders not replaced, aliases kept), `toml` its text without
  the header. `editable` is `false`, with no file, when the daemon has no
  configuration file. Every write changes the revision: read it again
  before the next one.
- When the files on disk do not load, an administrator gets `error`, which
  says why, and a file that is not valid TOML has no `text`: its secrets
  cannot be told from the rest to mask them. `PUT /config/files/{index}`
  repairs it with a whole new text, validated like any other; a `***` in it
  is refused, as there is nothing to restore it from. Two files broken at
  once are repaired on the machine. Other users get `500`.
- Changes of `[admin]` and `[cluster]` need a restart. The answer of a write
  route, of `POST /config/edit?reload=true` and of `POST /reload` then has
  `restart`, a sentence that says so, for administrators; the commands and
  the dashboard show it.
- `kind` is `server`, `upstream` or `section`. The `key` of a pool is its
  name; of a section `top` (the keys outside any table), `admin`, `log`,
  `tracing`, `acme`, `docker`, `consul`, `etcd`, `nomad` or `kubernetes`;
  of a server `{file index}:{position in that file}`, as `GET
  /config/files` gives it. Positions shift when a server above is deleted:
  the revision check is what stops a delete from reaching another server.
  The section `top` cannot be deleted.
- A `value` is the whole table: a key with a new value is set, a key left
  out is removed, tables merge by the same rule, arrays are replaced.

What a save does, in order:

1. The revision is compared with the file on disk (`409`).
2. Only the table of the entity is edited; the rest of the file keeps its
   text, and inside the table the keys that did not change keep their
   comments and layout.
3. The file is written atomically (a temporary file next to it, synced to
   disk, then a rename), and the whole configuration is loaded from the main
   file as
   `rxh validate` does. If it is not valid the file is put back and the
   answer is `400` with the reason. A configuration file that is a symbolic
   link stays one: the file it points to is replaced, with the temporary
   file next to that file. The link is followed again at every save and
   reload, so a link that moved is saved where it points now.
4. The daemon reloads. If the reload is refused (a port in use, a
   certificate that does not load), the file is put back and the answer is
   `400` with the reason.

A save that fails leaves every file byte for byte as it was. Two saves never
run at the same time.

Limits of the edit that keeps comments:

- An array of tables inside an entity that a `value` changes, such as the
  `[[server.match]]` routes of a server, is written back as one inline
  array (`match = [{ ... }, { ... }]`) and loses the comments inside it.
  Left unchanged, it keeps its text. To keep the layout, edit it as TOML.
- In text sent as `toml`, a comment after the last key is dropped; comments
  above and beside the keys are kept.
- A pool written with dotted keys (`upstream.api.backends = [...]`) becomes
  an `[upstream.api]` table when it is saved as `toml`.

Secrets:

- These keys are shown as `***` by `GET /config/files`, in `value`, `toml`
  and `text`, when they hold a literal: `token` of `[admin]`, `[consul]`,
  `[etcd]`, `[nomad]` and `[kubernetes]`; `api_token`, `secret_access_key`
  and `tsig_secret` of `[acme.dns]`; `secret` of a pool, of an inline pool
  of `forward`, and of their `fallback` chains.
- A `***` sent back keeps the value stored in the file; anything else
  replaces it. A `***` where the file stores nothing is refused (`400`).
- A value with a placeholder (`{env.NAME}`, `{file.PATH}`) names where the
  secret is: it is shown and saved as written, never replaced.
- The values of `headers` of a health check are shown as `***` as well,
  every one of them.
- Not masked: credentials in the headers a route sets (`request.headers`,
  such as `Authorization = "Bearer ..."`) and the bcrypt hashes of
  `basic_auth`. Whoever can read the admin API reads them. Keep header
  credentials out of the file with a placeholder:
  `headers = { Authorization = "Bearer {file.secrets/health-token}" }`.
- When a whole file is saved (`PUT /config/files/{index}`), a `***` inside
  a `[[server]]` is restored only if that server is still the one stored at
  its position: same `name`, or same `listen` when it has no name. It is
  refused (`400`, "type its secret again instead of ***") when the server
  moved, or when its name (else its listen address) is not unique in the
  file.

File permissions:

- A save keeps the mode of the file. A file that did not exist is created
  with mode `0600`, because a configuration file can hold secrets. The
  owner and group are kept only when the process may `chown` (root);
  otherwise the saved file belongs to the user of the process.
- The same holds for the CLI commands that edit the files (`rxh upstream
  add`, `rxh pool add`, `rxh service add`, ...): a file that `rxh` creates
  as root is readable by root only, and a daemon running as another user
  cannot read it until it is given (`chown`, or `chmod 640` with its group).
- A save is a new file next to the configuration file, then a rename over
  it. So the user of the daemon must be able to write the directory of each
  configuration file (the directory of the file a symbolic link points to)
  and to read the file; the file itself does not need to be writable.
  Without that the save answers `500`, "the configuration file ... cannot
  be written, nothing was changed", with the error of the system, and
  nothing changes.
- The packaged service cannot save, from the page or from the admin API, as
  it is shipped. The `.deb`, `.rpm` and AUR packages install
  `/etc/rxh/rxh.toml` with mode `0644`, owned by root, and
  [`dist/rxh.service`](../dist/rxh.service) runs the daemon as a dynamic
  user (`DynamicUser=yes`) with `ConfigurationDirectory=rxh` and
  `ProtectSystem=strict`: the daemon reads its configuration and cannot
  write the directory, so the page shows everything and every save answers
  `500`. A setup that saves needs a fixed user for the service that owns
  the configuration directory, and a unit that lets it write there. The
  packages do not provide that yet: they create no such user, and no
  recipe for it has been tested. A daemon started by hand, or by a unit of
  your own, as a user that owns the directory of its configuration file
  saves without anything else.

### Changing the configuration through the API

`POST /load` runs the configuration in the request body instead of the
running one. `PATCH /config/upstream/{name}` and `PATCH /config/server/{name}`
change one pool or one server. All three validate the result and swap to it
like `rxh reload`: zero downtime, and a rejected change (`400` with the
reason) leaves the running configuration untouched. A `***` that
`GET /config` printed for a secret stands for the running one in all
three, see [Environment variables and secret files](#environment-variables-and-secret-files)
for what is masked.

```bash
# A whole configuration, TOML or JSON.
curl -X POST localhost:2019/load --data-binary @new.toml
curl -s localhost:2019/config > running.json   # edit it, then:
curl -X POST localhost:2019/load --data-binary @running.json

# One pool: only the keys in the body change.
curl -X PATCH localhost:2019/config/upstream/api -d '{"policy": "least_conn"}'
curl -X PATCH localhost:2019/config/upstream/api \
  -d '{"backends": ["10.0.0.1:8080", "10.0.0.2:8080"], "health": null}'

# One server, by name or by its position in `GET /config`.
curl -X PATCH localhost:2019/config/server/web -d '{"max_connections": 2000}'
curl -X PATCH localhost:2019/config/server/0 --data-binary 'name = "front"'
```

- **Nothing is written to disk.** The change lives until the next reload
  (`rxh reload`, `SIGHUP`, `POST /reload`, an edit seen by `watch = true`) or
  restart, which read the configuration file again. To make a change
  permanent, edit the file, use `rxh pool`, `rxh upstream` and
  `rxh service`, or save it through the routes of
  [Editing from the dashboard](#editing-from-the-dashboard).
- A body that starts with `{` is JSON, anything else is TOML, whatever the
  `Content-Type`. Bodies are limited to 4 MiB.
- `POST /load`: `[admin]` in the body is ignored, the API keeps the address
  and token it started with. `include` is rejected, send the merged
  configuration. Secrets sent as the `***` of `GET /config` keep their
  running value. Without a body, `/load` reloads the file like `/reload`.
- `PATCH` is a JSON merge patch ([RFC 7396](https://www.rfc-editor.org/rfc/rfc7396)):
  tables merge key by key, `null` removes a key (back to its default), arrays
  and other values are replaced whole. It is merged into the pool or server
  as `GET /config` prints it, so use those keys: `policy` rather than
  `lb_policy`, and the routes of a server under `match` even when the file
  has a bare `forward`. Backends added through `POST /pools/{name}/upstreams`
  are kept.
- `PATCH` answers `404` for a pool or server that does not exist; it does not
  create or delete them (upload a configuration for that). Inline `forward`
  groups are part of their server.

### Draining backends and maintenance

A backend can be taken out of rotation without removing it, to deploy or
restart it, like HAProxy's `set server state`:

```bash
rxh upstream drain web 10.0.0.1:80   # no new requests; sticky sessions stay
rxh upstream maint web 10.0.0.1:80   # no requests at all (alias of maintenance)
rxh upstream ready web 10.0.0.1:80   # back into rotation (alias: enable)

# The same through the API; `state` is ready, drain or maintenance.
curl -X PUT localhost:2019/pools/web/upstreams/state \
  -d '{"address": "10.0.0.1:80", "state": "drain"}'
```

| State | New requests and connections | `cookie` sticky sessions | In flight |
|---|---|---|---|
| `ready` | yes | yes | finish |
| `drain` | no | yes | finish |
| `maintenance` | no | no, they move to another backend | finish |

- The CLI prints how many requests are still in flight; `rxh upstream list`
  shows `drain` or `maint` in the `STATE` column, and `GET /pools` has
  `state` on every backend. Wait for `ACTIVE` to reach 0 before stopping the
  backend.
- Hash policies (`ip_hash`, `uri_hash`, ...) send the keys of a backend out
  of rotation to the others, as when it is unhealthy. When no backend is
  left, the pool answers `503`.
- The state is runtime only: it is not written to the configuration file
  and is lost on restart, but a reload (`rxh reload`, `SIGHUP`, `/load`,
  `PATCH`, `watch`) keeps it for the backends that are still there. Health
  checks keep running in every state. With `slow_start`, a backend put back
  to `ready` ramps up again.
- The address is the one listed by `rxh upstream list`. Answers `404` for an
  unknown pool or backend and `400` for an unknown state.

## `[log]`

| Key | Default | Description |
|---|---|---|
| `format` | `"text"` | `"text"` keeps one human readable line per request. `"json"` writes one JSON object per line, for requests and for the messages of the daemon. |
| `output` | `"stdout"` | `"stdout"`, `"stderr"` or a file path (created if missing, always appended to). Only access lines go here; startup and error messages stay on stdout and stderr. |
| `access` | `true` | `false` disables access lines. |
| `status` | `[]` | HTTP statuses whose lines are always written: codes (`404`) or classes (`"5xx"`). |
| `min_duration` | none | Requests and layer 4 connections lasting at least this long are always written, like `"500ms"`. |
| `sample_ratio` | `1`, or `0` with `status` or `min_duration` | Share of the other lines that are written, from 0 to 1, drawn at random per line. |

### Filters and sampling

A line is written when it matches a filter (`status` or `min_duration`),
otherwise with the probability `sample_ratio`. Setting a filter alone keeps
only the matching lines, like Traefik's access log filters; adding
`sample_ratio` keeps a share of the rest. Without filters, `sample_ratio`
samples every line. Errors and slow requests in full, 1 % of the rest:

```toml
[log]
format = "json"
status = ["5xx", 429]
min_duration = "1s"
sample_ratio = 0.01
```

`status` only applies to HTTP requests; TCP connections and UDP sessions
are kept by `min_duration` or sampled. The text line written when a UDP
session opens is only sampled, as the session has not lasted yet.
Operational messages (failed dials, timeouts) are never filtered. Metrics
count every request whatever the log keeps.

JSON lines for HTTP requests have `ts` (RFC 3339 UTC with milliseconds),
`server` (server name, or its listen address), `remote`, `client_ip` (after
`trusted_proxies`), `method`, `uri`, `proto`, `status`, `duration_ms` (time
until the response ended, body included) and `upstream` (backend address, or
`null` for files, cache hits and errors) and `trace_id` (`null` without
[`[tracing]`](#tracing-opentelemetry)), `upstream_latency_ms` (time the
backend that answered took to send its headers, `null` without one),
`bytes_sent` (bytes of the response body handed to the client connection,
after compression and without the framing of HTTP), `cut` (`true` when the
response did not reach its end: the backend broke it off, or the client left)
and `request_id` (the [`X-Request-Id`](#headers-rxh-sets-on-proxied-requests)
that the backend and the client get). TCP connections have `ts`,
`server`, `protocol`, `remote`, `upstream`, `bytes_sent` (client to backend),
`bytes_received`, `duration_ms`; UDP sessions are logged when they end, with
`protocol = "udp"`.

The line of an HTTP request is written when its response ends, so a long
download or an event stream shows up once it is over, and `min_duration` counts
all of it. What the client did not read of the last pieces handed to its
connection is not subtracted from `bytes_sent`. A request whose client left
before there was a response has the status `499`, like in nginx. An upgraded
connection (WebSocket) gets its line when it opens, with `101` and without the
bytes of the tunnel. A text line ends with `(cut after N bytes)` when the
response was cut. The `rxh_http_request_duration_seconds` metric and the spans
of `[tracing]` still measure the time until the response headers.

A client that closes its sending side after an HTTP/1.1 request (`nc -N`,
`shutdown(SHUT_WR)`) counts as gone, as in nginx: it gets no response, the
request to the backend is cancelled and the status is `499`. The two cases
look the same on the wire, and waiting for a client that left would keep
backends busy for nobody. `tcp` servers do pass a half-closed connection on.

```json
{"ts":"2025-01-01T12:00:00.123Z","server":"web","remote":"203.0.113.5:51000","client_ip":"203.0.113.5","method":"GET","uri":"/api/users","proto":"HTTP/1.1","status":200,"duration_ms":3.4,"upstream":"10.0.0.1:8080","upstream_latency_ms":3.1,"bytes_sent":512,"cut":false,"trace_id":null,"request_id":"f10cc687ec03d102"}
```

With `format = "json"` every other line of the daemon is a JSON object too,
whatever `access` says, with `ts`, `level` and `msg`, the text that
`format = "text"` writes. `level` is `info` (on stdout), `warn` for what was
refused, given up or left out, often because of a client (on stderr), or
`error` for what failed (on stderr): a dial, a health check, a reload. A
reload changes the format of the lines that follow. Lines about the life of
the daemon have an `event` as well: `started`, `reloaded` (any new
configuration running, also from the admin API or Docker), `reload_failed` or
`stopped`. Only what is written before the configuration is read, like an
error in the file at the start, and a crash of rxh itself are plain text:

```json
{"ts":"2025-01-01T12:00:00.123Z","level":"error","event":"reload_failed","msg":"server[0]: unknown upstream group @api"}
{"ts":"2025-01-01T12:00:03.456Z","level":"error","msg":"api => dial 10.0.0.1:8080 failed: Connection refused (os error 111)"}
```

### Rotating the log file

RXH does not rotate the file of `output` itself. When another program moves
or deletes it, rxh opens a new one under the same name within a second of the
next line, without a reload or a signal. If it cannot (the directory is gone,
or not writable), the lines keep going to the moved file and rxh tries again
every second. For `logrotate`, in `/etc/logrotate.d/rxh`:

```text
/var/log/rxh/*.log {
    daily
    rotate 14
    compress
    delaycompress
    missingok
    notifempty
    create 0640 rxh rxh
}
```

`delaycompress` matters: a line can still reach the moved file for a second.

The packages log to standard output, so to the journal, and install no
`logrotate` file. Their systemd unit can write only in its own directories: to
log to `/var/log/rxh/access.log`, run `systemctl edit rxh` and add

```ini
[Service]
LogsDirectory=rxh
```

What `rxh start --log-file` writes is the output of the process, which cannot
be opened again: use `copytruncate` for that file.

### Metrics

`GET /metrics` on the admin API returns Prometheus text format 0.0.4.
Counters survive reloads; upstream series are read from the live pools. The
series of a server that a reload or a provider (`[docker]`, the catalogs)
removes go away once its last connection ends, so short-lived containers do
not add up. A server that comes back after that starts at zero, like after a
restart, which `rate()` and `increase()` handle.

| Metric | Labels | Type |
|---|---|---|
| `rxh_build_info` | `version` | gauge, always 1 |
| `rxh_http_requests_total` | `server`, `code` | counter |
| `rxh_http_request_duration_seconds` | `server` | histogram, buckets 0.005 to 10 seconds |
| `rxh_l4_connections_total` | `server`, `protocol` | counter (`tcp` connections, `udp` sessions) |
| `rxh_max_connections_reached_total` | `server` | counter, times a server was at its `max_connections` with a client waiting |
| `rxh_idle_connections_closed_total` | `server` | counter, idle connections closed to make room for new clients |
| `rxh_upstream_requests_total` | `pool`, `upstream` | counter |
| `rxh_upstream_failures_total` | `pool`, `upstream` | counter, requests and connections without a response |
| `rxh_upstream_retries_total` | `pool`, `upstream` | counter, requests and connections tried again after failing on this upstream (dial, round trip or `retry_match.status`) |
| `rxh_upstream_responses_total` | `pool`, `upstream` | counter, HTTP responses |
| `rxh_upstream_server_errors_total` | `pool`, `upstream` | counter, HTTP responses with a 5xx status |
| `rxh_upstream_response_seconds_total` | `pool`, `upstream` | counter, time to the response headers summed over the responses |
| `rxh_upstream_active_requests` | `pool`, `upstream` | gauge |
| `rxh_upstream_healthy` | `pool`, `upstream` | gauge, 1 or 0 |
| `rxh_cluster_refused_datagrams_total` | `reason` | counter, only with `[cluster]`: datagrams ignored because they are signed with another `secret` (or not at all), are too old or too new (`time`), were seen before (`replay`), or are `malformed` |

`server` is the server name, or its listen address when unnamed (requests that
match no route use the listener name).

### `rxh top`

`rxh top` reads `/metrics` every second and shows the traffic of every pool
since the previous read:

```sh
$ rxh top --interval 2s
rxh top  admin 127.0.0.1:2019  every 2s
POOL                         REQ/S     ERR/S    ERR%    LATENCY  ACTIVE  HEALTHY
api                          121.8       0.5     0.4      3.2ms       4      2/2
db                            12.0       0.0     0.0          -       1      1/1
```

`REQ/S` counts requests and connections sent to the pool, `ERR/S`
requests and connections that failed without a response plus 5xx responses,
`ERR%` the share of errors among the requests that finished, `LATENCY` the
mean time to the response headers (HTTP pools only), `ACTIVE` requests in
flight and `HEALTHY` healthy backends out of all. On a terminal the table is
redrawn in place until Ctrl-C; piped, one table is appended per refresh.
`--count N` stops after `N` tables. It uses `--admin` and `--admin-token`
like the other commands.

## `[tracing]`: OpenTelemetry

Off unless the table is present. With it, every request of the `http`
servers becomes one span, sent to an OpenTelemetry collector (or Jaeger,
Tempo, any OTLP endpoint) over OTLP/HTTP in JSON.

```toml
[tracing]
endpoint = "http://127.0.0.1:4318/v1/traces"
service_name = "edge"
sample_ratio = 0.1
```

| Key | Default | Description |
|---|---|---|
| `endpoint` | required | `http://` or `https://` URL of the OTLP traces endpoint. The path is not added for you: collectors listen on `/v1/traces`. |
| `service_name` | `"rxh"` | `service.name` of the spans. |
| `sample_ratio` | `1.0` | Share of the traces that start at rxh that are sampled, from `0` to `1`. The decision comes from the trace ID, so services with the same ratio keep the same traces. |

Trace context follows the W3C `traceparent` header:

- A request with a valid `traceparent` continues that trace: the span of
  rxh is a child of the caller's span and keeps the caller's sampling
  decision, whatever `sample_ratio` says. `tracestate` is passed on
  untouched.
- A request without one, with a malformed one or with several starts a new
  trace, and its `tracestate` is dropped.
- Backends, `forward_auth` services and mirrors receive a `traceparent`
  that names the span of rxh as their parent, also for traces that are not
  sampled (flags `00`).

Without `[tracing]`, `traceparent` and `tracestate` reach the backends as
the client sent them.

Each span is a server span named after the method and the `uri` of the
`match` entry (`GET /api`), from the arrival of the request until the
response headers are ready, with the attributes `http.request.method`,
`url.scheme`, `url.path`, `url.query`, `network.protocol.version`,
`server.address` and `server.port` (the `Host`), `client.address` (after
`trusted_proxies`), `http.response.status_code`, `http.route`, `rxh.server`
and `rxh.upstream`.
Responses with a 5xx status mark the span as an error. JSON access lines
carry the `trace_id`.

Spans are sent in batches one second after the first of the batch
finished. A collector that does not answer with a 2xx status within 10
seconds loses the batch; this is logged once until it answers again, and
requests are never held back. At most 2048 spans wait per listener, more
are dropped, and the spans of the last second before rxh stops are not
sent. OTLP over gRPC, request headers for the collector, spans for layer 4
connections and separate client spans per backend attempt are not
implemented.

## `[acme]`: automatic HTTPS

`tls = "auto"` on an `http` server obtains a certificate for every name of
its `host` list from an ACME certificate authority (Let's Encrypt by default)
with the HTTP-01 challenge (default), the TLS-ALPN-01 challenge or the
[DNS-01 challenge](#dns-01-and-wildcard-certificates) (the one for wildcard
names), like Caddy's automatic HTTPS:

```toml
[acme]
email = "ops@example.com"

[[server]]
listen = "0.0.0.0:443"
host = ["example.com", "www.example.com"]
tls = "auto"
forward = "@app"
```

| Key | Default | Description |
|---|---|---|
| `email` | | Contact address of the ACME account, for expiry notices. |
| `ca` | `"https://acme-v02.api.letsencrypt.org/directory"` | Directory URL of the CA (must be `https://`). Let's Encrypt staging is `https://acme-staging-v02.api.letsencrypt.org/directory`. |
| `ca_root` | | PEM root certificate trusted for the CA's own HTTPS instead of the system roots, for test CAs like Pebble. Relative to the main file's directory. |
| `storage` | `"rxh-data/certificates"` | Directory of the account and the certificates, relative to the directory of the main configuration file (to the current directory for `rxh reverse-proxy` and other runs without a file). |
| `renew_before` | `"30d"` | Certificates expiring within this time are renewed. |
| `http_port` | `80` | Plain HTTP port: the CA connects to it for HTTP-01 challenges, and [`https_redirect`](#http-to-https-redirect) listens on it. Change it only behind a port forward or for a test CA. |
| `eab_kid`, `eab_hmac_key` | | External account binding, for the CAs that ask for it (ZeroSSL, DigiCert, ...): the key id and the base64url HMAC key the CA gives. They go together and are only used to register the account; with an account already stored for the `ca` they do nothing. `eab_hmac_key` is a secret: `GET /config` shows `***`, and `{env.NAME}` or `{file.PATH}` keep it out of the file. |
| `ari` | `true` | Ask the CA when to renew (ACME renewal information, RFC 9773): see below. |
| `challenge` | `"http-01"` | How the CA validates the names: `"http-01"` (a request to port 80) or `"tls-alpn-01"` (a TLS handshake on port 443, no plain HTTP port needed) or `"dns-01"` (a TXT record created at the DNS provider of [`[acme.dns]`](#dns-01-and-wildcard-certificates); no open port needed, and the only one for wildcards). |

- Every name in `host` must be an exact, fully qualified domain name (no
  IP address or `localhost`; a wildcard like `*.example.com` only with
  `challenge = "dns-01"`); a `tls = "auto"` server without
  `host` is a validation error. Each name gets its own certificate and key.
- Every `http` listener answers `GET /.well-known/acme-challenge/TOKEN` for
  pending challenges before routing. Who answers on `http_port`:
  - A plain (non-TLS) `http` server listening on `http_port` answers them.
    It must be reachable by the CA: one bound to a loopback address only, or
    with `proxy_protocol_in` without a balancer in front that sends the
    PROXY header, cannot pass validation.
  - The [HTTP to HTTPS redirect](#http-to-https-redirect), on by default
    for every server with `tls`, is such a server: it listens on the
    addresses of the TLS server with `http_port`, all the time. Port 80
    usually needs root or `CAP_NET_BIND_SERVICE`; with HTTP-01 challenges
    it must be bound, or the daemon does not start.
  - With `https_redirect = false` and no server of the configuration on
    `http_port`, rxh opens a challenge-only listener on `0.0.0.0:http_port` while it obtains
    certificates, and closes it afterwards. It never shares the port
    (no `SO_REUSEPORT`): if another process holds it, the attempt fails and
    is retried later. A reload that adds a server on that port closes it
    first, and the new server answers the pending challenges; if that reload
    fails, the challenge-only listener opens again. Port 80
    usually needs root or `CAP_NET_BIND_SERVICE`.
  - If only TLS or `tcp` servers use `http_port`, challenges cannot be
    answered: rxh logs it and obtains nothing.
- With `challenge = "tls-alpn-01"` the CA connects to port 443 of each name
  with ALPN `acme-tls/1`, so port 443 must reach the listener of the
  `tls = "auto"` server (listen on it, or forward it there). That listener
  answers the handshake with a temporary self-signed certificate that proves
  control of the name, then closes the connection; ordinary clients never
  see it, and a handshake with `acme-tls/1` for a name without a pending
  challenge fails. Nothing has to listen on `http_port`, and no
  challenge-only listener is opened; the HTTP to HTTPS redirect stays on
  unless `https_redirect = false`:

  ```toml
  [acme]
  email = "ops@example.com"
  challenge = "tls-alpn-01"

  [[server]]
  listen = "0.0.0.0:443"
  host = "example.com"
  tls = "auto"
  https_redirect = false    # nothing on port 80
  forward = "@app"
  ```

  A TLS terminating balancer or CDN in front of rxh breaks TLS-ALPN-01 (the
  CA's handshake must arrive untouched); use HTTP-01 or DNS-01 there. Only
  one challenge type is used, there is no fallback to another.
- On start and reload, stored certificates are served right away. Missing
  ones and ones expiring within `renew_before` are obtained in the
  background and swapped in without a restart; a daily check renews them.
  After a failed order a name waits an hour before the next one at the same
  CA, then twice as long after each failure in a row, up to a day, also
  across reloads and restarts (logged once); a certificate obtained starts
  again from an hour; changing `ca` or fixing a local
  problem (blocked or busy `http_port`, storage that cannot be written) and
  reloading retries at once. To order again before the wait is over, or to
  replace a certificate that is not due, run `rxh cert renew NAME` (`POST
  /acme/NAME/renew`, administrators): one order, now. CAs limit the orders
  and the failures of a name, so it is never repeated by itself, and after
  another failure the wait goes on growing. A CA that cannot be reached is tried again after 30 seconds, then
  twice as long each time, up to 10 minutes, and at once after a restart. An
  order that is running when the configuration reloads finishes, and the new
  configuration picks the certificate up from the storage within 10 seconds.
  Up to four names are ordered at the same time (one with DNS-01), so a name
  whose validation hangs does not hold up the others. A round gives up
  after one minute for the account plus five minutes per name.
- Nothing is ordered while `storage` cannot be written, as the certificate
  would be lost at the next restart. If storing a new certificate fails after
  all, it is served from memory, also after a reload, and storing it is tried
  again every minute; until then `GET /acme` shows the name as `failed` with
  `served` true. A restart before that loses it.
  Until a name has a certificate its TLS handshakes fail and an error is
  logged (once a minute per name). ACME errors never stop the daemon.
- With `ari`, the daily check also asks the CA for the renewal window it
  suggests for each certificate not due yet, and renews at once when the
  window has started, for example before a mass revocation. It never delays
  a renewal: `renew_before` still applies. A CA without renewal information,
  an error or no answer in 10 seconds count as no suggestion.
- `GET /acme` (administrators), and the ACME card of the Certificates tab of
  the dashboard, tell where every name stands: `state` is `valid`, `waiting`
  (no order yet), `ordering` or `failed`, with the last `error` and, after a
  failed order, `retry_in_seconds`. `served` tells whether handshakes get a
  certificate: a failed renewal keeps the previous one.

  ```json
  [{"name":"example.com","state":"failed","served":false,"error":"...","retry_in_seconds":3540}]
  ```
- A CA with external account binding, here ZeroSSL:

  ```toml
  [acme]
  email = "ops@example.com"
  ca = "https://acme.zerossl.com/v2/DV90"
  eab_kid = "the-key-id"
  eab_hmac_key = "{env.EAB_HMAC_KEY}"
  ```
- `renew_before` must be shorter than the certificate lifetime (90 days at
  Let's Encrypt), else a certificate is renewed at every daily check and a
  warning is logged.
- The first issuance registers an account, which accepts the CA's terms of
  service, and stores it for later runs.
- Only the daemon (`rxh run`, `rxh start`) manages certificates; an embedded
  `Master` serves `tls = "auto"` names only once a certificate is set through
  `Master::cert_resolvers`.

### DNS-01 and wildcard certificates

With `challenge = "dns-01"` the CA looks up a TXT record at
`_acme-challenge.NAME`. rxh creates it through the API of the DNS provider
in `[acme.dns]`, waits `propagation_wait`, asks the CA to validate and
deletes the record afterwards (also when the order fails or times out).
A reload lets the order go on. When the daemon stops or is upgraded, the
order ends and its record is deleted first, within `grace_period` (10 seconds
without one; the log says if that was not enough), and the next process
orders again.
Nothing has to be reachable from the internet, and it is the only challenge
that certifies wildcards:

```toml
[acme]
email = "ops@example.com"
challenge = "dns-01"

[acme.dns]
provider = "cloudflare"
api_token = "..."

[[server]]
listen = "0.0.0.0:443"
host = ["*.example.com", "example.com"]   # two certificates
tls = "auto"
forward = "@app"
```

| Key | Default | Description |
|---|---|---|
| `provider` | required | `"cloudflare"`, `"route53"` or `"rfc2136"`. |
| `propagation_wait` | `"60s"` | Time between creating the record and asking the CA to validate, for the record to reach every name server of the zone. `"0s"` is allowed. |
| `api_token` | | Cloudflare (required): API token with the `Zone:Read` and `DNS:Edit` permissions for the zones. |
| `access_key_id`, `secret_access_key` | | Route 53 (required): access key of an IAM user allowed `route53:ListHostedZonesByName` and `route53:ChangeResourceRecordSets`. |
| `zone_id` | | Cloudflare, Route 53: identifier of the zone, instead of looking it up by name. Needed for a Cloudflare token without `Zone:Read`, or when a public and a private Route 53 zone share a name. Only for configurations whose names are all in that zone. |
| `api_url` | the public API | Cloudflare, Route 53: base URL of the API (`http://` or `https://`), for tests and compatible services. |
| `server` | | RFC 2136 (required): primary name server of the zones, `"host"` or `"host:port"` (port 53; an IPv6 address with a port in brackets). Updates and the zone lookup go over TCP. |
| `tsig_key`, `tsig_secret` | | RFC 2136: name and base64 secret of the TSIG key that signs the updates (HMAC-SHA256, as `tsig-keygen` makes). Without them updates are unsigned, for servers that allow them by address. |

```toml
[acme.dns]
provider = "route53"
access_key_id = "AKIA..."
secret_access_key = "..."
```

```toml
[acme.dns]
provider = "rfc2136"          # BIND, Knot, PowerDNS, ...
server = "ns1.example.com"
tsig_key = "rxh-key"
tsig_secret = "bWFkZSB3aXRoIHRzaWcta2V5Z2Vu..."
```

- Keys of another provider are a validation error, as is
  `challenge = "dns-01"` without `[acme.dns]`. `[acme.dns]` with another
  challenge is accepted and unused.
- A wildcard is one leading label (`*.example.com`). It gets its own
  certificate, which does not cover `example.com`: list both for both. `host`
  wildcards match several labels (`a.b.example.com`), certificates only one,
  so deeper names fail verification in the client.
- The zone is found by asking the provider for the record name and each of
  its parents, longest first, so delegated subzones and names of several
  zones work. A `_acme-challenge` CNAME to another zone is not followed.
- The secrets are in the configuration file: keep it private (`chmod 600`).
  `GET /config` on the admin API shows them as `***`.
- One provider for all names. DNS-01 orders run one at a time. Route 53
  replaces other TXT values at the challenge name while validating, and only
  the `aws` partition is supported (no session tokens, China or GovCloud).
- The HTTP to HTTPS redirect still listens on `http_port` unless
  `https_redirect = false`; the challenge itself opens no port.
- A wildcard is stored as `wildcard_.example.com`.

### Certificate storage

Storage layout (files `0600`, directories `0700` on unix; private keys are
never logged):

```text
rxh-data/certificates/
  accounts/acme-v02.api.letsencrypt.org_directory.json              account per CA
  acme-v02.api.letsencrypt.org_directory/example.com/cert.pem       certificate chain
  acme-v02.api.letsencrypt.org_directory/example.com/key.pem        private key
  acme-v02.api.letsencrypt.org_directory/example.com/failed.json    last failed order, until one succeeds
```

Accounts and certificates are kept per CA: the directory name is the `ca` URL
without `https://`, other characters than letters, digits, `.` and `-`
replaced by `_`. Switching `ca` (for example from staging to production)
therefore obtains new certificates instead of serving the old CA's.

## `[docker]`: routes to containers from their labels

```toml
[docker]
provider = "docker"      # or "podman", "swarm"
endpoint = "unix:///var/run/docker.sock"
listen = "0.0.0.0:80"
tls_listen = "0.0.0.0:443"
```

With a `[docker]` table the daemon asks Docker for the running containers
labelled `rxh.enable=true`, routes to them as their other `rxh.*` labels say,
and follows the Docker events: a container is routed when it starts and
dropped when it dies, without a reload. Nothing is written to the
configuration file.

| Key | Default | Description |
|---|---|---|
| `provider` | `"docker"` | Engine that runs the containers: `"docker"`, `"podman"` or `"swarm"`, see [Podman](#podman) and [Docker Swarm](#docker-swarm). |
| `endpoint` | `"unix:///var/run/docker.sock"`, `"unix:///run/podman/podman.sock"` with Podman | Engine API: `unix:///path/to/docker.sock` or `tcp://host:port` (plain TCP, for a socket proxy; TLS is not supported). |
| `refresh` | `"15s"` | How often the Swarm services and tasks are listed. Unused by Docker and Podman, whose events are followed; their containers are also listed after 30 seconds without an event. |
| `listen` | `"0.0.0.0:80"` | Address of the HTTP servers made from `rxh.http.host` labels. Servers of the file can listen on the same address. |
| `tls_listen` | `"0.0.0.0:443"` | Address of the HTTPS servers made from `rxh.http.host` labels with `rxh.http.tls=auto`. On the address of `listen`, such routes are ignored. |

Labels of a container:

| Label | Description |
|---|---|
| `rxh.enable` | `true` to route to the container. Containers without it are never looked at. |
| `rxh.http.host` | Host names of an HTTP route on `[docker] listen`, comma separated, exact or `*.example.com`. |
| `rxh.http.port` | Container port of the HTTP route. May be left out when the container exposes exactly one TCP port. |
| `rxh.http.tls` | `auto`: the hosts are served over HTTPS on `[docker] tls_listen` with certificates from [`[acme]`](#acme-automatic-https), like `tls = "auto"`, and plain HTTP requests for them on `[acme] http_port` are redirected to HTTPS. HTTP routes only. |
| `rxh.tcp.listen` | Address of a `tcp` server for the container: `:5432` (every address) or `127.0.0.1:5432`. |
| `rxh.tcp.port` | Container port of the TCP route, with the same default as `rxh.http.port`. |
| `rxh.pool` | Name of the pool. Containers with the same pool are load balanced. Defaults to `PROJECT.SERVICE` for Docker Compose containers, so the replicas of a service share a pool, else to the container name. Letters, digits, `-`, `_` and `.`. |
| `rxh.policy` | Load balancing policy of the pool, see [Policies](#policies). Default `weighted_round_robin`. |
| `rxh.health.uri` | Path of the [active health check](#upstreamnamehealth-active-health-checks) of the pool, an HTTP `GET` that must answer `2xx`. |
| `rxh.health.interval` | Time between two health checks, `30s` by default. Set alone, the check is a TCP connect. |
| `rxh.weight` | Weight of the container in its pool for `weighted_round_robin`, `1` by default; `0` takes no new requests. |
| `rxh.backup` | `true`: the container is only used while no other one of the pool can be, see [Backup backends](#backup-backends). |
| `rxh.network` | Network the container is reached on, by name, when it is on several (Docker and Swarm). Without it, the first network by name. |
| `rxh.groups` | `groups` of the server, comma separated: the admin API users whose roles grant View on one of them see it in `rxh status` and the dashboard (see [Permissions](#permissions)). Each name matches `[a-z0-9][a-z0-9_-]*`, 64 bytes at most, a repeat counted once. The groups of a pool are those of all its replicas: any container that joins the pool adds its groups to the server. The server stays read only for them: it is not in a file. |

```yaml
# compose.yaml
services:
  app:
    image: my-app
    deploy:
      replicas: 3
    labels:
      rxh.enable: "true"
      rxh.http.host: app.example.com
      rxh.http.port: "8080"
      rxh.http.tls: auto
      rxh.policy: least_conn
      rxh.health.uri: /health
      rxh.health.interval: 5s
      rxh.network: shop_front
      rxh.groups: web, customers
  db:
    image: postgres:16
    labels:
      rxh.enable: "true"
      rxh.tcp.listen: ":5432"
```

Every pool becomes a server named `docker-POOL` and a pool whose members are
the containers, at their IP address on the Docker network and the container
port (published ports are not needed). Both show in `rxh status` and in the
metrics, not in `rxh config`. A replica that starts or stops, or changes its
weight, only changes the members of its pool; when a pool appears,
disappears or changes its hosts, groups, address, policy, TLS or health
check the listeners are swapped as a reload does, without dropping
connections.

- rxh must reach the container addresses: run it on the Docker host or in a
  container on the same Docker network. A container on several networks is
  reached at its address on the one `rxh.network` names, else on the first
  one by name; one with `network_mode: host` at `127.0.0.1`.
- A container is HTTP or TCP: `rxh.http.host` and `rxh.tcp.listen` cannot be
  combined. The containers of a pool must agree on `rxh.policy`,
  `rxh.tcp.listen`, `rxh.http.tls` and `rxh.health.*`; their hosts and
  groups are merged.
- A container whose labels are wrong (unknown `rxh.*` label, missing port,
  invalid host, policy or group name), whose pool has the name of an `[upstream.NAME]`
  of the file, or whose server would make the configuration invalid is
  ignored and reported once on standard error. The other containers are
  not affected.
- While Docker cannot be reached the last known containers stay routed and
  the connection is retried every 2 seconds.
- A route whose address cannot be bound (another process has the port) is
  left out and reported like a bad label, and the other containers are
  routed. It is tried again every 5 seconds.
- A daemon that starts lists the containers and routes to them before it
  reports ready (`rxh start`, systemd, `rxh health`, the admin API, the end
  of `rxh upgrade`). The servers of the file answer meanwhile. It waits 10
  seconds at most, and starts without the routes when Docker cannot be
  reached. During `rxh upgrade` it keeps trying for those 10 seconds, while
  the old process serves.
- Beyond the labels the routes cannot be tuned (no header rules, rate
  limits or authentication, no path rules); put a server of the file in
  front for those. HTTPS needs `[acme]` reachable for the hosts, as any
  `tls = "auto"` server.
- The Docker socket gives control of the host. Prefer a socket proxy that
  only allows `GET /containers/json` and `GET /events` (`GET /services` and
  `GET /tasks` for Swarm).

### Podman

```toml
[docker]
provider = "podman"
# Rootless: the socket of the user, enabled with
# `systemctl --user enable --now podman.socket`.
endpoint = "unix://{env.XDG_RUNTIME_DIR}/podman/podman.sock"
listen = "0.0.0.0:80"
```

Podman is followed through its Docker compatible API with the same labels;
`podman-compose` sets the Compose labels, so its replicas share a pool too.
The difference is how containers are reached: the network of rootless
containers lives in a namespace the host cannot route to, so a container
that publishes the chosen port (`-p 8080` or `-p 127.0.0.1::8080`) is
reached at that host port, on `127.0.0.1` when published on every address.
A port that is not published is reached at the container address, as with
Docker, which works for rootful Podman only.

### Docker Swarm

```toml
[docker]
provider = "swarm"
endpoint = "unix:///var/run/docker.sock"   # of a manager node
listen = "0.0.0.0:80"
refresh = "15s"
```

In Swarm mode the labels are read from the services (`deploy.labels` in a
stack file, `docker service create --label`), and every running task of a
service labelled `rxh.enable=true` is a member of its pool. The pool
defaults to the service name (`STACK_SERVICE` for a stack). A task is
reached at its address on the first network of the service by name, the
`ingress` routing mesh left out, so rxh must be attached to that overlay
network, typically as a service on a manager node. `rxh.http.port` and
`rxh.tcp.port` may be left out when the service publishes exactly one TCP
port: its target port is used.

```yaml
# stack.yaml, `docker stack deploy -c stack.yaml shop`
services:
  web:
    image: my-app
    deploy:
      replicas: 3
      labels:
        rxh.enable: "true"
        rxh.http.host: shop.example.com
        rxh.http.port: "8080"
```

Swarm only sends the events of a node's own containers, so the services and
tasks are listed every `refresh` instead: a task that starts or stops is
routed within that delay. Tasks are reached directly, not through the
virtual IP of the service.

## `[consul]`, `[etcd]`, `[nomad]`: routes from a service catalog

```toml
[consul]
endpoint = "http://127.0.0.1:8500"
token = "{env.CONSUL_HTTP_TOKEN}"
listen = "0.0.0.0:80"
refresh = "15s"
```

Each table makes the daemon list a service catalog every `refresh` and
route to its service instances with the options of the
[`[docker]` labels](#docker-routes-to-containers-from-their-labels)
(`rxh.enable`, `rxh.http.host`, `rxh.http.port`, `rxh.tcp.listen`,
`rxh.tcp.port`, `rxh.pool`, `rxh.policy`, `rxh.groups`): a tag
`rxh.groups=web,customers` for Consul and Nomad, a key
`PREFIX/SERVICE/INSTANCE/groups` for etcd. An instance is reached at its
address and port, so `rxh.http.port` and `rxh.tcp.port` are rarely needed.
The pool defaults to the service name, and the server of a pool is named
after the section: `consul-web`. Instances that come and go change the
members of the pool; the listeners are swapped only when the routes change.
While a catalog cannot be reached, or answers something that cannot be
read, the instances last listed stay routed and the catalog is retried
every `refresh`. An instance whose entry is not valid (a port above 65535, an
etcd value that is not text) is left out and reported, and the others are
routed. The tables can be used together and with `[docker]`, but a
pool belongs to one of them: an instance of a pool already routed by
another provider is ignored and reported. Busy addresses and the start of
the daemon are handled as for the containers of `[docker]`.

| Key | Default | Description |
|---|---|---|
| `endpoint` | `"http://127.0.0.1:8500"` (Consul), `"http://127.0.0.1:2379"` (etcd), `"http://127.0.0.1:4646"` (Nomad) | HTTP API of the catalog: `http://host:port`. HTTPS and Unix sockets are not supported. |
| `token` | unset | ACL token, sent as `X-Consul-Token` or `X-Nomad-Token`. Not accepted by `[etcd]`. Use a `{env.NAME}` or `{file.PATH}` placeholder to keep it out of the file. |
| `prefix` | `"rxh/"` | `[etcd]` only: where the instances are written. |
| `ingress_class` | unset | `[kubernetes]` only, see [below](#kubernetes-ingress-and-gateway-api). |
| `listen` | `"0.0.0.0:80"` | Address of the HTTP servers made from `rxh.http.host` options. |
| `tls_listen` | `"0.0.0.0:443"` | Address of the HTTPS servers made from `rxh.http.host` options with `rxh.http.tls=auto`. Unused by `[kubernetes]`. |
| `refresh` | `"15s"` | How often the catalog is listed. |

### Consul

The services of the catalog tagged `rxh.enable=true` are routed, and of
those only the instances whose health checks pass
(`/v1/health/service/NAME?passing`). The options are the `rxh.KEY=VALUE`
tags of each instance; other tags are ignored. An instance without a
service address is reached at the address of its node.

```sh
consul services register -name web -port 8080 \
  -tag rxh.enable=true -tag rxh.http.host=app.example.com
```

### Nomad

The services of Nomad's native service discovery tagged `rxh.enable=true`
are routed, in every namespace the token can read, with the `rxh.KEY=VALUE`
tags of each registration as options. The service API of Nomad does not
report the health of a registration, so an instance is routed for as long
as it is registered. The pool defaults to the service name in the `default`
namespace and to `NAMESPACE.SERVICE` in the others.

```hcl
service {
  name     = "web"
  port     = "http"
  provider = "nomad"
  tags     = ["rxh.enable=true", "rxh.http.host=app.example.com"]
}
```

### etcd

Instances are keys under `prefix`, read through the JSON gateway of the
etcd v3 API (`/v3/kv/range`): `PREFIX/SERVICE/INSTANCE/OPTION`, where
`OPTION` is `address` (`ip:port`, or an IP with `http.port` or `tcp.port`)
or an option without its `rxh.` prefix. Every instance is enabled unless
its `enable` key is not `true`, and its pool defaults to `SERVICE`.
Authentication is not supported.

```sh
etcdctl put rxh/web/1/address 10.0.0.5:8080
etcdctl put rxh/web/1/http.host app.example.com
etcdctl put rxh/web/2/address 10.0.0.6:8080
etcdctl put rxh/web/2/http.host app.example.com
```

## `[kubernetes]`: Ingress and Gateway API

```toml
[kubernetes]
endpoint = "http://127.0.0.1:8001"   # kubectl proxy
ingress_class = "rxh"
listen = "0.0.0.0:80"
refresh = "15s"
```

The daemon lists the Ingresses (`networking.k8s.io/v1`), the Gateway API
HTTPRoutes (`gateway.networking.k8s.io/v1`, skipped when the cluster does
not have them), the Services and the EndpointSlices of every namespace
every `refresh`, and serves each host on `listen`. A host is routed to the
ready endpoints of the Service port it points at, directly at the pod
addresses, not through the cluster IP. Each Service port is one pool named
`NAMESPACE.SERVICE.PORT` (server `kubernetes-NAMESPACE.SERVICE.PORT`),
shared by every Ingress and HTTPRoute that points at it; pods that come and
go only change its members. It behaves like the
[service catalogs](#consul-etcd-nomad-routes-from-a-service-catalog)
otherwise: while the API cannot be reached or read, the last routes stay.
Ingresses and HTTPRoutes carry no `rxh.*` options, so their servers have no
`groups` and only administrators see them in the admin API.

| Key | Default | Description |
|---|---|---|
| `endpoint` | `"http://127.0.0.1:8001"` | Kubernetes API over plain HTTP: `http://host:port`. The default is the address of `kubectl proxy`, which can run as a sidecar of rxh in the cluster. |
| `token` | unset | Bearer token sent to the API (`Authorization: Bearer`). Not needed through `kubectl proxy`. |
| `ingress_class` | unset | Only the Ingresses of this class (`spec.ingressClassName`, or the `kubernetes.io/ingress.class` annotation) are routed. Unset routes every Ingress. HTTPRoutes are not filtered. |
| `listen` | `"0.0.0.0:80"` | Address of the HTTP servers of the hosts. |
| `refresh` | `"15s"` | How often the API is listed. |

```yaml
apiVersion: networking.k8s.io/v1
kind: Ingress
metadata:
  name: shop
spec:
  ingressClassName: rxh
  rules:
    - host: shop.example.com
      http:
        paths:
          - path: /
            pathType: Prefix
            backend:
              service:
                name: web
                port:
                  number: 80
```

The account that reads the API needs `list` on `ingresses`, `httproutes`,
`services` and `endpointslices` in every namespace.

This is a first cut. What is missing:

- The API is only reached over plain HTTP: no TLS, no in-cluster service
  account (token and CA files), no kubeconfig. Run `kubectl proxy` next to
  rxh.
- Only whole hosts are routed. Paths other than the prefix `/`, `Exact`
  paths, rules without a host, `defaultBackend` and resource backends of an
  Ingress, and the matches (path, headers, query, method), filters and
  weighted `backendRefs` of an HTTPRoute are left out and reported in the
  log (`Kubernetes => ignored object Ingress default/shop: ...`).
- Gateways and GatewayClasses are not read: every HTTPRoute with
  `hostnames` is served on `listen`, whatever its `parentRefs`, and a route
  without `hostnames` is left out. `ReferenceGrant` is not checked for
  Services of another namespace. No GRPCRoute, TLSRoute, TCPRoute or
  UDPRoute.
- No TLS from the cluster: `spec.tls` and its Secrets are not read, and the
  hosts are served over plain HTTP on one address.
- Nothing is written back: no `status.loadBalancer` on an Ingress, no
  route or Gateway status, no IngressClass or GatewayClass controller name.
- The API is polled, not watched, and the namespaces cannot be restricted.
- A wildcard host `*.example.com` matches one or more labels, where
  Kubernetes asks for exactly one. A Service without ready endpoints has no
  route, instead of answering `503`. `ExternalName` Services, annotations
  and the `rxh.policy` option are not supported.

## `[cluster]`: state shared between instances

Several RXH instances that run the same configuration behind one address
(replicas of a Docker Swarm service, pods of a Kubernetes Deployment, VMs
behind a cloud load balancer) can share their state, so a client cannot
multiply its rate limit by the number of replicas, and a backend that fails
on one instance is avoided by all of them.

```toml
[cluster]
listen = "0.0.0.0:7946"
peers = ["tasks.rxh_proxy:7946"]
secret = "{env.RXH_CLUSTER_SECRET}"
interval = "1s"
```

| Key | Default | Meaning |
|---|---|---|
| `listen` | `"0.0.0.0:7946"` | UDP address the messages of the peers arrive at. |
| `peers` | required | Other instances, as `host:port`. A host name is resolved every `interval` and every address it has is a peer, so one name finds every replica; the instance's own address may be among them. |
| `secret` | required | Key that signs the messages, at least 16 characters, the same on every instance. Use a placeholder (`{env.NAME}`, `{file.PATH}`) to keep it out of the file; it shows as `***` in the admin API. |
| `interval` | `"1s"` | How often the state is sent and the peer names are resolved. |

Every `interval` each instance sends its peers what happened on it since
the previous send:

- The tokens its [rate limits](#rate-limits) took, per client. A peer takes
  them from its own bucket of that client, so the `rate` and `burst` of a
  limit are for the whole cluster, give or take one `interval` of requests.
  A limit is the same on every instance when it belongs to the server of the
  same `name` (or the same position, `server[N]`, without one) and to the
  same `match` entry.
- The passive health failures of its backends (see
  [`[upstream.NAME.passive]`](#upstreamnamepassive-passive-health-checks)).
  A peer counts them as its own, for the pool of the same name and the
  backend of the same address, so `max_fails` is for the whole cluster too.

What a peer receives is applied, never sent on, so nothing echoes between
instances. Instances that are not reachable just miss that state; there is
no leader and nothing to elect.

Not shared: active health checks (each instance checks for itself, which
already gives the same answer), drain and maintenance states set with
`rxh upstream` or the admin API (set them on each instance), circuit
breakers, slow start, connection counts and the response cache. The
`cookie` policy and the hashing policies need nothing shared: the cookie is
an HMAC of the backend address with the pool `secret`, and the hashes depend
only on the request, so every instance with the same configuration picks the
same backend.

Messages are UDP datagrams of at most 1200 bytes, signed with HMAC-SHA256 of
`secret`; altered ones, replays and ones more than 30 seconds away from the
receiver's clock are dropped, so the clocks must be roughly in sync (NTP).
They count in `rxh_cluster_refused_datagrams_total` by reason, and a datagram
signed with another `secret` is logged with its sender, once a minute at most
for the peers and once for all other addresses. The
content is not encrypted: it names pools, backend addresses and rate limits,
but clients only appear as hashes keyed with `secret`, never as IP addresses
or header values. Keep the port on a private network (in Swarm, an overlay
network created with `--opt encrypted` also encrypts it).

`[cluster]` is read when the daemon starts; a reload that changes it logs a
warning and keeps the running one. The port is bound with `SO_REUSEPORT` on
Unix, so [`rxh upgrade`](#upgrading-the-binary-without-downtime) can start
the new process while the old one runs. A port already taken by another
program stops the startup.

[Clustering](guides/cluster.md) has complete Docker Swarm and Kubernetes
deployments.

## `[upstream.NAME]`: load balancing pools

A pool is a group of backends plus the rules to choose between them. Servers
use it with `forward = "@NAME"`. The same table can also be written inline in
a server: `forward = { policy = "...", backends = [...] }`. Pool names
appear in `rxh status`; inline pools are named `server[INDEX]#PATTERN` or
`SERVER_NAME#PATTERN`, so `#` is not allowed in the name of a
`[upstream.NAME]` table (`rxh validate` rejects it).

| Key | Default | Caddy equivalent | Description |
|---|---|---|---|
| `policy` | `"weighted_round_robin"` | `lb_policy` | Selection policy, see below. Alias: `lb_policy`. The old `algorithm` is deprecated, see [migration](migration.md). |
| `backends` | `[]` | upstreams | List of addresses or `{ address = "...", weight = N, backup = true }`, see [Backup backends](#backup-backends) for the last key. Address forms: `host:port`, `http://host[:port]` (default port 80), `https://host[:port]` (TLS, default port 443) and `unix//absolute/path.sock` (unix socket, not for UDP). Port ranges `"host:8001-8004"` expand to several backends. Port `0` is an error. Host names are resolved on each dial. A pool cannot mix `https://` and plain backends. Alias: `to`. |
| `choose` | `2` | `random_choose <n>` | Sample size of `random_choose`. |
| `key` | | `query [key]`, `header [field]`, `cookie [name]` | Query parameter, header or cookie name. Required for `query` and `header`; `cookie` defaults to `lb`. |
| `secret` | `""` | `cookie name <secret>` | HMAC secret of the `cookie` policy. |
| `fallback` | `"random"` | `fallback` | Policy used when the key of `query`, `header`, `uri_hash` or `cookie` is missing. A policy name, or a table `{ policy, key, choose, secret, fallback }` whose own `fallback` nests another one, for example `fallback = { policy = "header", key = "x-user", fallback = "round_robin" }`. A `query`, `header` or `cookie` fallback uses its own `key`. Cookie values use the secret of the first `cookie` policy in the chain. |
| `retry_match` | unset | `lb_retry_match` | `{ method = [...], status = [...] }`. `method`: methods whose bodyless requests are retried on another backend (default `GET`, `HEAD`, `OPTIONS`). `status`: response statuses (`"503"`, `"5xx"`) that make the proxy drop the response and retry another backend (the same one only when no other is available), only for requests retryable under `method`. Retries obey `retries` and `try_duration`; when they run out, the last response is returned. After a `response_header_timeout` the backend may still be running the request, so then only idempotent methods (`GET`, `HEAD`, `OPTIONS`, `TRACE`, `PUT`, `DELETE`) are retried, whatever `method` lists. |
| `retries` | unset | `lb_retries` | Extra attempts after a failure. Unset (and without `try_duration`), a request or a `tcp` connection whose backend refuses the connection, or cannot be reached within `dial_timeout`, goes to each other available backend once, like in nginx: the backend got nothing, so this holds for every method and the body is sent whole. Nothing else is retried then. `0` never tries another backend. With a number, `retry_match` requests are also retried after a failed round trip or a `response_header_timeout`. A retry goes to a backend the request has not failed on yet (a failed connection, a failed round trip or a `retry_match.status` response), whatever the policy (`first`, hash and `cookie` included), and back to the failed ones only when no other backend is available. |
| `try_duration` | unset | `lb_try_duration` | Keep retrying for this long. Wins over `retries`. A retry that has to wait `try_interval` is skipped when that wait would pass this limit, counted from the first attempt. |
| `try_interval` | `"250ms"` | `lb_try_interval` | Wait before a request goes back to a backend it already failed on, because no other is available. Another backend is tried at once. |
| `retry_budget` | unset | Envoy `retry_budget` | `{ percent = 20, min_retries = 3 }`: bound on the requests of the pool that are retrying or hedged at the same time, see [Retry budgets and hedging](#retry-budgets-and-hedging). |
| `hedge_delay` | unset | Envoy `hedge_policy` | A retryable HTTP request without response headers after this long is also sent to a second backend; the first response wins, see [Retry budgets and hedging](#retry-budgets-and-hedging). `0` is rejected. |
| `dial_timeout` | `"3s"` | `dial_timeout` | Connect timeout. |
| `response_header_timeout` | `"60s"` | `response_header_timeout` | Time the backend has for the response headers once it has the whole request. While a request body is on its way, the time starts again with each piece the backend takes, and does not run while rxh waits for the client. On expiry the client gets `504 Gateway Timeout` and the backend counts a passive failure. The default matches Nginx `proxy_read_timeout`; give long-polling backends that hold the response headers longer a larger value (`0` is rejected). |
| `read_timeout` | unset | `read_timeout` | A connection to the backend on which nothing arrives and nothing is sent for this long fails (also idle pooled connections, upgraded tunnels and `tcp` connections). Data sent to the backend counts, so a long upload is not cut. A client that stops sending its request body for this long gets `408 Request Timeout`, and the backend counts no failure. |
| `write_timeout` | unset | `write_timeout` | An upstream write that makes no progress for this long fails the connection. |
| `h2c` | `false` | `h2c://` | Speak cleartext HTTP/2 to the backends, over `http2_conns_per_host` shared connections each. A request the backend refuses without processing it (`GOAWAY`, `REFUSED_STREAM`, as a restarting server does) is sent again on another connection, whatever its method and `retries`, unless more than 64 KiB of its body were sent: then the client gets `502`. A connection on which a request timed out, with no answer to any other request meanwhile, takes no new ones: the next request opens another, and the streams already on it go on. |
| `grpc_web` | `false` | Envoy `grpc_web` | Translate gRPC-Web requests to gRPC and the responses back, see [gRPC-Web](#grpc-web). Needs `h2c`. |
| `http2_conns_per_host` | `1` | | HTTP/2 connections kept open to each backend of an `h2c` pool. The first requests open them, later ones use them in turn, and a closed one is replaced by the next request. More than one helps when a backend limits the concurrent streams of a connection, or when one TCP connection is the bottleneck. A burst on a backend without any open connection may open more; those carry one request and are closed. `0` is rejected. Ignored without `h2c`. |
| `keepalive` | `"2m"` | `keepalive` | How long idle upstream HTTP connections are kept. `"0s"` disables pooling. |
| `keepalive_idle_conns_per_host` | `32` | `keepalive_idle_conns_per_host` | Idle connections kept per backend. |
| `max_conns_per_host` | `0` | `max_conns_per_host` | Most HTTP/1.1 connections open to each backend, idle ones included. Requests over the limit wait for a free connection (they are not failed or sent elsewhere; use `passive.unhealthy_request_count` for that). Upgraded tunnels (WebSockets) count. `0` means no limit. Ignored with `h2c`, which shares `http2_conns_per_host` connections per backend, and on `tcp` and `udp` servers. |
| `request_buffers` | `0` | `request_buffers` | [Size](#sizes): bytes of each request body read before a backend is picked and dialed. A body that fits is sent with a `Content-Length`; the rest of a larger one is streamed. `0` streams everything. Not applied to upgrades. |
| `response_buffers` | `0` | `response_buffers` | [Size](#sizes): bytes of each response body read before the response goes to the client, which frees the backend from slow clients. Same rules as `request_buffers`; a backend failing meanwhile gives `502`. |
| `flush_interval` | unset | `flush_interval` | Hold back response data and write it to the client in batches, at most this long after the first held byte (or as soon as 64 KiB are held, or the body ends). Only for responses with a `Content-Length` that are not `text/event-stream`; streams of unknown length and server-sent events are always written as they arrive, like in Caddy. Unset writes every chunk at once (Caddy's `-1`); `0` and negative values are rejected. |
| `tls` | | `transport http { tls }` | Table of TLS client settings, see below. Setting it enables TLS for every backend, also without `https://`. |
| `health` | | active health checks | Table, see below. |
| `passive` | | passive health checks | Table, see below. |
| `circuit_breaker` | | Traefik `CircuitBreaker` | Table, see below. |
| `hash_type` | `"rendezvous"` | HAProxy `hash-type`, Envoy `MAGLEV` | How the hash policies map a key to a backend: `"rendezvous"` or `"maglev"`, see [Consistent hashing](#consistent-hashing). |
| `hash_balance_factor` | unset | HAProxy `hash-balance-factor` | Bounded loads for the hash policies: the most a backend may carry, in percent of the average load, see [Consistent hashing](#consistent-hashing). At least `100`. |
| `slow_start` | unset | Nginx Plus `slow_start` | Duration over which a backend that joins the pool at runtime or comes back healthy ramps up to its full share of the traffic, see [Slow start](#slow-start). `0` is rejected. |
| `max_connections` | `0` | HAProxy `maxconn` | Most requests in flight (connections on `tcp` servers, sessions on `udp`) on each backend, see [Connection limits](#connection-limits). `0` means no limit. |
| `queue_size` | `0` | HAProxy `maxqueue` | Requests that may wait for a backend when all are at `max_connections`. `0` answers `503` at once. Needs `max_connections`. |
| `queue_timeout` | `"5s"` | HAProxy `timeout queue` | Longest wait in the queue before `503`. |

Example: at most 8 connections per backend, uploads up to 64 KiB buffered
before they are sent, responses up to 1 MiB buffered:

```toml
[upstream.app]
backends = ["10.0.0.1:8080", "10.0.0.2:8080"]
max_conns_per_host = 8
request_buffers = "64KiB"
response_buffers = "1MiB"
```

Example: four HTTP/2 connections to each gRPC backend:

```toml
[upstream.grpc]
backends = ["10.0.0.1:50051", "10.0.0.2:50051"]
h2c = true
http2_conns_per_host = 4
```

#### gRPC-Web

Browsers cannot read HTTP trailers, where gRPC puts the status of a call,
so they speak gRPC-Web instead. With `grpc_web = true` a request with the
content type `application/grpc-web` or `application/grpc-web-text` (the
same in base64), with or without a suffix like `+proto`, reaches the
backends as `application/grpc` with `te: trailers`. The response gets the
content type the client used, and its trailers are appended to the body as
a frame flagged `0x80`. Clients may use HTTP/1.1 or HTTP/2. Unary and server
streaming calls work; each chunk of a `-text` response is padded base64 of
its own. Other requests of the pool, native gRPC included, are not touched.
A `-text` body that is not base64 gets `502`. Browsers on another origin
also need [`cors`](#cors) on the route, exposing `grpc-status` and
`grpc-message`.

```toml
[upstream.grpc]
backends = ["10.0.0.1:50051", "10.0.0.2:50051"]
h2c = true
grpc_web = true
health = { grpc = true }
```

Example: fewer, larger writes to clients of a backend that sends many small
chunks:

```toml
[upstream.reports]
backends = ["10.0.0.3:8080"]
flush_interval = "100ms"
```

### Sizes

A size is a number of bytes (`4096`) or a string with a unit, case
insensitive: `"512B"`, decimal `"KB"`, `"MB"`, `"GB"` (powers of 1000) or
binary `"KiB"`, `"MiB"`, `"GiB"` (powers of 1024). No fractions.

### Policies

| Policy | Picks | Protocols |
|---|---|---|
| `random` | A random available backend. | all |
| `random_choose` | The least loaded of `choose` random backends. | all |
| `first` | The first available backend in order. Use it for primary/standby failover. | all |
| `round_robin` | Each backend in turn, ignoring weights. The turns of a backend that is down or drained go to every other backend in turn, not only to the next one. | all |
| `weighted_round_robin` | Each backend in proportion to its `weight`, smoothly interleaved (nginx's smooth weighted round robin; any weight up to 4294967295 costs the same). Weight 0 takes a backend out of rotation; the share of a backend that is down or drained goes to the others in proportion to their weights. | all |
| `least_conn` | The backend with the fewest requests (HTTP) or connections (TCP/UDP) in flight. | all |
| `ip_hash` | Rendezvous hash of the peer IP. | all |
| `client_ip_hash` | Rendezvous hash of the client IP from `X-Forwarded-For`, when the peer is in `trusted_proxies`. | all |
| `uri_hash` | Rendezvous hash of path and query. | http |
| `query` | Rendezvous hash of query parameter `key`. | http |
| `header` | Rendezvous hash of header `key`. | http |
| `cookie` | The backend whose signed value is in cookie `key` (`lb` by default). New clients get one through `fallback` and a `Set-Cookie`, which scripts cannot read (`HttpOnly`). | http |

Only available backends are picked: healthy for active and passive checks,
with a circuit breaker that is not open, and below `unhealthy_request_count`. When none is available the client gets
`503` (HTTP) or the connection is closed (TCP/UDP).

### `[upstream.NAME.tls]`: TLS to the backends

Used when the pool has `https://` backends or this table. Backend certificates
are checked against the bundled Mozilla roots (`webpki-roots`) plus `ca`. For
HTTPS backends the proxied `Host` header is the backend host (and port unless
443), as in Caddy 2.11, unless the route sets `request.headers.set.Host`.
TLS is pool-wide: with this table an `http://` or `unix//` backend is dialed with TLS too, and unix sockets send SNI `localhost` unless `server_name` is set. Backends added at runtime (`rxh upstream add`, admin API) follow the same rules: mixing schemes or adding `unix//` to a pool used by a UDP server is rejected with `400`.
Layer 4 pools with this table also connect to the backends over TLS, and
active health checks use TLS too.

Without this table the scheme decides, however the backend got into the pool
(configuration, `rxh upstream add`, DNS, a provider): every connection to an
`https://` backend uses TLS with the defaults below, from `http` and `tcp`
servers, mirrors and active health checks. That includes health checks sent
elsewhere with `health.port` or `health.upstream`, and the `srv` members of a
pool whose `backends` are `https://`.

| Key | Default | Description |
|---|---|---|
| `server_name` | backend host | SNI name sent and checked against the certificate. |
| `insecure_skip_verify` | `false` | Accept any certificate. Insecure. |
| `ca` | | PEM file with extra trusted root certificates. A self-signed certificate of the backend itself works too, also one marked as a CA (`openssl req -x509` makes those); its name and dates are still checked. |
| `client_cert` | | PEM client certificate chain for mutual TLS. Needs `client_key`. |
| `client_key` | | PEM private key of `client_cert`. |

### `[upstream.NAME.dynamic]`: members from DNS

Caddy `dynamic a` and `dynamic srv`. The members are the static `backends`
plus the addresses resolved by the last lookup. A refresh adds new addresses
and removes vanished ones; members present before and after keep their health
state and counters. When a lookup fails the previous set stays and the error
goes to stderr. A reload starts the new pools with the DNS members of the old ones. `rxh upstream rm` of a DNS member comes back at the next refresh. A changed SRV weight replaces the member (its counters reset). Members from DNS are not written back by `rxh upstream`
persistence, and a pool with `dynamic` may have an empty `backends`.

```toml
[upstream.app]
backends = []
dynamic = { a = "app.internal:8080", refresh = "30s", versions = ["ipv4"] }
```

| Key | Default | Description |
|---|---|---|
| `a` | | `name:port`. Every `A`/`AAAA` record becomes an `ip:port` backend. Exactly one of `a` and `srv`. |
| `srv` | | `_service._proto.name`. Every record becomes a `target:port` backend (weight = record weight, at least 1). The target stays a host name, resolved on dial. |
| `refresh` | `"1m"` | Time between lookups. |
| `resolvers` | system | List of `ip:port` DNS servers, queried over UDP and TCP. Default: `/etc/resolv.conf`. |
| `versions` | `["ipv4", "ipv6"]` | Record types for `a`. Error together with `srv`. |

With TLS, an `a` pool has IPs as backend hosts, so SNI and certificate
verification cannot use the host name: when `tls` is set (or `a` is used with
`https://` backends in the same pool) `tls.server_name` is required, and
validation fails without it. `srv` backends keep the target name, so
`server_name` is optional there.

A lookup that fails keeps the members it gave before. `A` and `AAAA` are
looked up apart: when only one of them fails, the members of the other are
still updated. An answer without addresses of a family is not a failure.

### `[upstream.NAME.health]`: active health checks

Checks run in the background for every backend. With `grpc` the check is a
call of the gRPC health checking protocol; with `uri` an HTTP request;
without either, a TCP connect.

| Key | Default | Description |
|---|---|---|
| `uri` | | Path and query to request. Over HTTP/1.1, or over HTTP/2 to the backends of an `h2c` pool. A check sent elsewhere with `port` or `upstream` uses HTTP/1.1, or HTTP/2 if both ends agree on it in the TLS handshake. |
| `grpc` | `false` | Call `grpc.health.v1.Health/Check` over HTTP/2 (TLS when the pool uses it, which then needs `h2c = true`). The backend passes while it answers `SERVING`; `NOT_SERVING`, an error status such as `UNIMPLEMENTED` or no gRPC answer fail it. `headers` are sent as metadata. Cannot be combined with `uri` or `body`. |
| `grpc_service` | | Service name of gRPC checks. Unset asks for the server as a whole. |
| `port` | backend port | Check this port on the backend host. A pool that a `udp` server uses needs it (or `upstream`, `uri` or `grpc`): the plain check is a TCP connection. |
| `upstream` | | Check this fixed `host:port` for every backend. |
| `interval` | `"30s"` | Time between the checks of a backend, above `0s`. Each backend has its own schedule: one that hangs is checked again once its check timed out, and delays no other one. |
| `timeout` | `"5s"` | Limit for one check, above `0s`. |
| `passes` | `1` | Consecutive passes to mark a backend healthy. |
| `fails` | `1` | Consecutive failures to mark a backend unhealthy. |
| `method` | `"GET"` | HTTP method. |
| `status` | `"2xx"` | Expected status: a code (`200`) or a class (`2xx`). |
| `body` | | Regular expression the body must match. |
| `headers` | `{}` | Extra request headers, for example `{ Host = "api.internal" }`. |
| `request_body` | | Request body. |
| `follow_redirects` | `false` | Follow redirects instead of failing on them. A `Location` can be relative; a host in it is ignored, the check stays on the backend. |
| `hooks` | | Command and webhook for health events. Table, see below. |

The backends of a DNS service that listens on UDP and TCP, checked with a
TCP connection:

```toml
[upstream.dns]
backends = ["10.0.0.1:53", "10.0.0.2:53"]
health = { port = 53, interval = "5s" }

[[server]]
listen = "0.0.0.0:53"
protocol = "udp"
forward = "@dns"
```

#### `[upstream.NAME.health.hooks]`: health event hooks

When active checks mark a backend `healthy` or `unhealthy`, RXH writes the
log line and then runs the pool's hooks. Hooks run in the background, one
event after the other per pool and in the order the events happened, so a
slow hook never delays the checks. Each run has 10 seconds; a hook that fails,
times out or cannot be reached is logged to stderr and the next event still
runs. Passive health checks do not fire hooks.

| Key | Default | Description |
|---|---|---|
| `command` | `[]` | Program and arguments, run without a shell. Its stdout and stderr go to RXH's. |
| `webhook` | | `http://` or `https://` URL that receives a JSON `POST` per event. HTTPS verifies the certificate against the public roots. |

At least one of the two is required. The command gets the event in its
environment: `RXH_EVENT` (`healthy` or `unhealthy`), `RXH_POOL`,
`RXH_UPSTREAM` (the backend address) and `RXH_REASON` (why the last check
failed, empty for `healthy`). It runs first; the webhook is called after it
exits. The webhook body is:

```json
{"event":"unhealthy","pool":"api","upstream":"10.0.0.2:8080","reason":"status 503 Service Unavailable, expected 2xx"}
```

`reason` is left out for `healthy`. Any `2xx` answer counts as delivered;
events are not retried.

```toml
[upstream.api]
backends = ["10.0.0.1:8080", "10.0.0.2:8080"]

[upstream.api.health]
uri = "/health"
interval = "10s"

[upstream.api.health.hooks]
command = ["/usr/local/bin/page-oncall", "--service", "api"]
webhook = "https://hooks.example.com/rxh"
```

### `[upstream.NAME.passive]`: passive health checks

Failures in real traffic take a backend out of rotation for `fail_duration`.
Failed dials always count.

| Key | Default | Description |
|---|---|---|
| `fail_duration` | `"30s"` | How long a failure is remembered. |
| `max_fails` | `1` | Failures within `fail_duration` that mark a backend down. |
| `unhealthy_status` | `[]` | Statuses that count as failures, like `["5xx", 429]`. |
| `unhealthy_latency` | unset | Responses slower than this (time to headers) count as failures. |
| `unhealthy_request_count` | `0` | Requests in flight above which a backend is skipped. `0` means no limit. |

### `[upstream.NAME.circuit_breaker]`: circuit breaker

Each backend of the pool gets a breaker that watches its real traffic. While
it is **closed**, requests are counted over `window`. When the share of
failed requests reaches `error_ratio`, or the share of slow ones reaches
`latency_ratio`, the breaker **opens** and the backend is out of rotation for
`open_duration`: the other backends take its requests, and when none is left
the client gets `503` (or the next pool of a weighted split takes over).
After `open_duration` the breaker is **half open**: the backend gets one
trial request at a time. A good answer closes the breaker and starts a new
window; a failed or slow one opens it again for `open_duration`.

At least one of `error_ratio` and `latency` is required; with both, either
condition opens the breaker.

| Key | Default | Description |
|---|---|---|
| `error_ratio` | unset | Share of failed requests that opens the breaker, above `0` up to `1` (`0.5` is half of them). Failed dials, response header timeouts, broken responses and `error_status` responses are failures. |
| `error_status` | `["5xx"]` | Response statuses that count as failures, like `["5xx", 429]`. |
| `latency` | unset | Responses slower than this (time to headers) count as slow. |
| `latency_ratio` | `0.5` | Share of slow responses that opens the breaker, above `0` up to `1`. `0.5` opens when the median latency is over `latency`, `0.05` when the 95th percentile is. |
| `window` | `"10s"` | Period over which requests are counted. Counters start from zero every `window`. |
| `min_requests` | `10` | Requests in a window below which the breaker stays closed. |
| `open_duration` | `"10s"` | How long an open breaker keeps its backend out before the trial request. |

```toml
[upstream.api]
backends = ["10.0.0.1:8080", "10.0.0.2:8080"]

[upstream.api.circuit_breaker]
error_ratio = 0.3        # 30% of the requests failed...
latency = "500ms"        # ...or half of them took over 500ms
window = "10s"
min_requests = 20
open_duration = "30s"
```

The breaker differs from `passive` checks in counting a ratio instead of a
number of failures, so it follows the traffic volume, and in probing with a
single request before the backend takes its full share again. Both can be
set on the same pool.

On `tcp` servers an established connection is a success and a failed dial a
failure; `latency` has no effect. `udp` sessions never report a success, so
do not set a breaker on pools used by `udp` servers. The state is per
backend and per process, starts closed after a reload, and is shown as
`circuit` (`closed`, `open`, `half_open`) in `GET /pools` of the admin API.

### Consistent hashing

The hash policies (`ip_hash`, `client_ip_hash`, `uri_hash`, `query` and
`header`) are consistent: a key stays on its backend while that backend is
available, and adding or removing a backend moves only a small share of the
keys. Two settings of the pool tune them, at every level of a `fallback`
chain. Hash policies ignore `weight`.

```toml
[upstream.cache]
policy = "uri_hash"
backends = ["10.0.0.1:8080", "10.0.0.2:8080", "10.0.0.3:8080"]
hash_type = "maglev"
hash_balance_factor = 125
```

`hash_type` chooses how a key finds its backend:

- `"rendezvous"` (default): highest random weight hashing, computed over
  the backends on each request. Removing a backend moves its keys only.
- `"maglev"`: a lookup table of 65537 entries (Google's Maglev, the default
  size of Envoy), built when the members of the pool change, where every
  backend owns an almost equal share. A pick costs the same with any number
  of backends; a membership change can move a few keys between the other
  backends too.

`hash_balance_factor` adds bounded loads (HAProxy `hash-balance-factor`,
Envoy `hash_balance_factor`), with either hash type. It is the most a
backend may carry, in percent of the average number of requests (HTTP) or
connections (TCP/UDP) in flight per available backend: with `125`, no
backend takes more than 1.25 times the average. A key whose backend is at
the bound goes to the next backend of that key, always the same one, and
comes back when the load drops. This keeps a hot key from overloading one
backend, at the price of some stickiness. `100` spreads the load evenly;
values below are rejected. Without it, a key never leaves an available
backend.

With both hash types, the keys of a backend that is unavailable or at the
bound go to the next backend in rendezvous order.


### Backup backends

A backend with `backup = true` gets requests only while no other backend of
the pool can take one, like in nginx:

```toml
[upstream.api]
backends = ["10.0.0.1:8080", "10.0.0.2:8080", { address = "10.0.0.9:8080", backup = true }]
```

- The others count as unavailable when they are down for the health checks,
  `passive` or the circuit breaker, draining, in maintenance, or at
  `max_connections`: a backup is used before the queue. A request that could
  not connect to any of them goes to a backup too, unless `retries` stops it
  before.
- Several backups share the requests with the `policy` of the pool, hash
  policies included.
- A `cookie` session placed on a backup moves to another backend as soon as
  one is available. The sessions of a draining backend stay on it.
- A request is not hedged from another backend to a backup.
- Backups have health checks like the others. `rxh status` and
  `rxh upstream list` mark them with `(backup)`.
- `rxh upstream add POOL ADDRESS --backup` and the label `rxh.backup=true`
  add one.

### Connection limits

`max_connections` caps the requests in flight on each backend of a pool
(HAProxy `maxconn`): connections on `tcp` servers, sessions on `udp`. A
backend at its limit is skipped by every policy. When all the usable backends
are at their limit, a request gets `503` (a `tcp` connection is closed),
unless the pool has a queue:

```toml
[upstream.api]
backends = ["10.0.0.1:8080", "10.0.0.2:8080"]
max_connections = 50     # per backend
queue_size = 200         # requests waiting, for the whole pool
queue_timeout = "2s"     # default "5s"
```

Up to `queue_size` requests then wait for a backend to finish a request, and
get `503` after `queue_timeout`. Requests over `queue_size` are refused at
once, and nothing waits for backends that are down, draining or in
maintenance. `GET /pools` shows the requests waiting as `queued`.

The limit is one value for all the backends of the pool and is counted per
process. It is different from `max_conns_per_host`, which bounds the
HTTP/1.1 connections of the transport and makes requests wait for that same
backend without a limit or a timeout. A request with a `cookie` session
whose backend is full goes to another backend. `udp` datagrams of new
sessions over the limit are dropped, never queued.

### Retry budgets and hedging

`retries` and `try_duration` bound the attempts of one request. When many
requests fail at once, each of them retrying multiplies the load on backends
that are already in trouble. `retry_budget` bounds the retries of the whole
pool instead (Envoy `retry_budget`):

```toml
[upstream.api]
backends = ["10.0.0.1:8080", "10.0.0.2:8080", "10.0.0.3:8080"]
retries = 2
retry_match = { status = ["502", "503"] }
retry_budget = { percent = 20, min_retries = 3 }
hedge_delay = "100ms"
```

| Key | Default | Envoy | Meaning |
|---|---|---|---|
| `percent` | `20` | `budget_percent` | Most requests retrying at the same time, in percent of the requests in flight on the pool. `0` to `100`, fractions allowed. |
| `min_retries` | `3` | `min_retry_concurrency` | Requests that may always retry at the same time, so a pool with little traffic can still retry. |

A request counts against the budget from its first retry (after a refused
connection, a failed round trip or a `retry_match.status` response) or its
hedge, until its response is fully sent. A request that wants to retry while
the budget is used up is not retried: the client gets the answer of the
attempt that failed (`502`, or the upstream response for `retry_match.status`).
`retry_budget = {}` uses the defaults. On `tcp` servers a retried connection
counts until it closes. Without `retry_budget` nothing is counted. The budget
is counted per process.

`hedge_delay` cuts the tail latency (Envoy `hedge_policy`, "hedged
requests"): when a backend has not sent its response headers after the
delay, the same request also goes to a second backend. The first response
wins and the other request is cancelled. A good value is the 95th or 99th
percentile of the latency of the backends, so that few requests are sent
twice.

- Only requests that may be retried are hedged: no body, and a method of
  `retry_match.method` (`GET`, `HEAD` and `OPTIONS` by default). Upgrades
  (WebSocket) are not.
- A request is hedged once, on its first attempt, and only on a backend
  other than the first one. `round_robin`, `least_conn` and the random
  policies pick another; hash policies and `cookie` sessions keep picking
  the same backend, so their requests are not hedged. A hedge does not wait
  in the `max_connections` queue.
- A hedge counts against `retry_budget` like a retry. Setting both is
  recommended: without a budget, slow backends double the requests.
- When the first attempt fails and the hedge answers, the client gets the
  hedge's response, without `retries`. When neither answers, the error of
  the first attempt is handled as usual (`retries` apply).
- The cancelled request is not reported to passive health checks or the
  circuit breaker. `response_header_timeout` applies to each of the two.

### Slow start

`slow_start` gives a backend time to warm up (caches, JIT, connection pools)
before it takes its full share of the traffic. Its share starts at nothing
and grows linearly to full over the duration: half way through, it gets half
of the requests it would normally get.

```toml
[upstream.api]
policy = "least_conn"
backends = ["10.0.0.1:8080", "10.0.0.2:8080"]
slow_start = "30s"
health = { uri = "/health", interval = "5s" }
```

A backend ramps up when it:

- joins the pool at runtime: through `POST /pools/{name}/upstreams` or
  `rxh upstream add`, or found by DNS, Docker or another discovery source;
- is marked healthy again by active health checks;
- is healthy again because its `passive` failures expired;
- has its circuit breaker closed by a good trial request;
- is put back to `ready` after `rxh upstream drain` or `maintenance`.

Backends listed in the configuration take their full share when RXH starts
or reloads. The ramp applies to `round_robin`, `weighted_round_robin`,
`random`, `random_choose`, `least_conn` and `first`, so a new idle backend is
not flooded by `least_conn`. Hash policies (`ip_hash`, `client_ip_hash`,
`uri_hash`, `header`, `query`) and `cookie` ignore it to keep their keys on
the same backend, except when they fall back to random. When every available
backend is ramping and slow start turns them all away, the request still
goes to one of them instead of failing.

## `[[server]]`: listeners

Each `[[server]]` is a service. Every address in `listen` gets its own
socket, except that `http` servers listing the same address share one socket
(see [Virtual hosts on a shared address](#virtual-hosts-on-a-shared-address)).

| Key | Default | Description |
|---|---|---|
| `listen` | required | `"ip:port"`, `":port"` or a list of them. `":8080"` is `"0.0.0.0:8080"`: every IPv4 address of the machine, without IPv6. `"[::]:8080"` takes IPv6 and, on Linux with its default settings, IPv4 too, whose clients then show up as `::ffff:1.2.3.4`. Port `0` picks a free port. Every other `listen` and `tls_listen` accepts `":port"` as well, with the same meaning. |
| `protocol` | `"http"` | `http`, `tcp` or `udp`. |
| `name` | | Name shown in logs, in `rxh status`, and in `Forwarded: by=` and `Via`. Must be unique: inline pools, metrics labels and `rxh service` use it. |
| `forward` | | Proxy target: `"@pool"`, `"host:port"`, a list of backends, an inline pool table, or a weighted split between pools, see [Traffic splitting and canary releases](#traffic-splitting-and-canary-releases). |
| `serve` | | Serve static files: a directory, or a table, see [File server](#file-server) (http only). |
| `redirect` | | Answer with a redirect: `"target"` or `{ to, status }`, see [Rewrites and redirects](#rewrites-and-redirects) (http only). |
| `uri` | `"/"` | Path prefix for the single `forward`, `serve` or `redirect` of this server, by whole segments (http only). |
| `ignore_case` | `false` | Compare the paths of the single pattern without regard to case, same as in `match` entries (http only). |
| `strip_prefix` | | Path segments to take off for the single `forward` or `redirect`, same as in `match` entries (http only). |
| `rewrite` | | New URI for the single `forward` or `serve`, same as in `match` entries (http only). |
| `host` | | Host name(s) this server answers to. In the single pattern form it is the `host` matcher; with `match` it is the default of every entry without its own `host`. Not allowed on `udp` servers. |
| `path`, `method`, `header`, `query`, `remote_ip` | | Request matchers for the single pattern form, same as in `match` entries. |
| `match` | | List of patterns instead of `forward`/`serve`/`redirect`/`uri`: HTTP routes on `http` servers, layer 4 routes on `tcp` servers, see below. |
| `max_connections` | from the open files limit; `1024` for `udp` | Concurrent connections (or UDP sessions), see [Limit of a server](#limit-of-a-server). Extra clients wait in the backlog; a QUIC connection over the limit is refused, see [HTTP/3](#http3). The old `connections` is deprecated, see [migration](migration.md). |
| `tls` | | `{ cert = "cert.pem", key = "key.pem" }`: TLS termination for `http` (with h2 via ALPN) and `tcp`. `"auto"` (http only): certificates from an ACME CA for every name in `host`, see [Automatic HTTPS](#acme-automatic-https). Servers sharing an address pick their certificate by SNI. |
| `groups` | | Groups of this host, like `["web", "customers"]`; admin API roles grant permissions on groups. Each name matches `[a-z0-9][a-z0-9_-]*`, at most 64 bytes, listed once. |
| `client_auth` | | `{ mode, ca, header }`: ask clients for a certificate in the TLS handshake, see [Client certificates (mTLS)](#client-certificates-mtls) (servers with `tls` only). |
| `tls_options` | | `{ min_version, cipher_suites, curves, ocsp_stapling, strict_sni }`: what the TLS handshake accepts, and OCSP stapling, see [TLS options](#tls-options) (servers with `tls` only). |
| `https_redirect` | `true` with `tls` | Redirect plain HTTP requests for this TLS server to HTTPS, like Caddy, see [HTTP to HTTPS redirect](#http-to-https-redirect) (http servers with `tls` only). Unset, a redirect port that cannot be bound is skipped with a warning, except when `tls = "auto"` servers use HTTP-01 challenges; `true` makes it an error. |
| `http2` | `true` | Accept HTTP/2 (h2 over TLS, h2c in cleartext). |
| `http3` | unset | Serve HTTP/3 on the UDP port of each `listen` address, see [HTTP/3](#http3). Unset means on for `http` servers with `tls`. `true` makes a UDP port that cannot be bound a start error. `false` turns HTTP/3 off. |
| `trusted_proxies` | `[]` | CIDR ranges (or `"private_ranges"`) allowed to set `X-Forwarded-*` and the client IP. With `proxy_protocol_in`, also the only peers allowed to send a PROXY header (any peer when empty). |
| `ip_allow`, `ip_deny` | `[]` | CIDR ranges or addresses of the clients this server accepts and rejects, on every protocol, see [IP allow and deny lists](#ip-allow-and-deny-lists). |
| `country_allow`, `country_deny` | `[]` | Two letter codes of the countries this server accepts and rejects, on every protocol. Need `[geoip]`, see [Country allow and deny lists](#country-allow-and-deny-lists-geoip). |
| `rate_limit` | | `{ rate, per, burst, key }`: requests each client may send, see [Rate limits](#rate-limits) (http only). |
| `basic_auth` | | `{ users, realm }`: ask for a user name and password, see [Basic auth](#basic-auth) (http only). |
| `forward_auth` | | `{ url, copy_headers, timeout }`: let an external service (Authelia, Authentik, oauth2-proxy) decide, see [Forward auth](#forward-auth) (http only). |
| `error_pages` | | `{ "404" = "404.html", "5xx" = "50x.html" }`: files replacing the body of the errors rxh answers itself, see [Error pages](#error-pages) (http only). |
| `max_connections_per_ip` | | Concurrent connections of one client IP; more are closed on accept, see [Connections per client](#connections-per-client) (http and tcp). WebSocket tunnels count until they end. QUIC connections count too. |
| `proxy_protocol` | | `"v1"` or `"v2"`: send a PROXY protocol header with the client address on every new connection to a backend, see [PROXY protocol output](#proxy-protocol-output) (http and tcp). |
| `proxy_protocol_in` | `false` | Require a PROXY protocol header (v1 or v2) at the start of every connection and use its source address as the client address and its destination as the address connected to, see [PROXY protocol input](#proxy-protocol-input) (http and tcp). Set `trusted_proxies` too: with it empty any directly connecting client can spoof its address. |
| `match_timeout` | `"3s"` | Time a client has to send the PROXY header (`proxy_protocol_in`) and, on `tcp` servers with layer 4 matchers, the first bytes the matchers look at. |
| `read_header_timeout` | `"30s"` (TLS handshake `"10s"`) | Time a client has to send the request headers; slower clients are disconnected (http only). It also bounds the TLS handshake (`http` and `tcp` servers with `tls`) and the time to the first complete request head of a connection, HTTP/2 included, so clients that connect and send nothing are closed too. When unset, request heads get 30 seconds and TLS handshakes 10 seconds. On a listener shared by several http servers, this, `send_timeout` and `idle_timeout` come from the first server. |
| `read_body_timeout` | `"60s"` | Longest time a client may send nothing of a request body rxh waits for: the client gets `408 Request Timeout`, the backend connection is closed and the backend counts no failure (http only, HTTP/1.1, HTTP/2 and HTTP/3). It is not a limit on the whole upload: every piece received starts it again, and time spent waiting for a slow backend does not count. It is suspended while a response is on its way to the client, so both directions of a stream can stay open, and does not apply to upgraded connections (WebSockets) nor to gRPC calls over HTTP/2 or HTTP/3 to `h2c` pools. `0` is rejected. Example: `read_body_timeout = "20s"`. |
| `send_timeout` | `"60s"` | Longest time a client may take nothing of a response that is ready for it, like Nginx `send_timeout`: the connection is closed, or only the stream reset over HTTP/2 and HTTP/3 (http only). It is not a limit on the whole response: slow downloads that keep moving and event streams with nothing to send go on. Upgraded connections (WebSockets) have none. See [Clients that stop reading](#clients-that-stop-reading). `0` is rejected. Example: `send_timeout = "2m"`. |
| `idle_timeout` | `"5m"` (http), unset (tcp) | Keep-alive HTTP connections without traffic and without requests in flight for this long are closed, HTTP/1 and HTTP/2 alike; for HTTP/3, connections without requests in flight, see [HTTP/3](#http3). For `tcp`, a connection with no traffic in either direction for this long is closed; unset, it stays open while both ends are there, see [How `tcp` connections end](#how-tcp-connections-end). |
| `stream_timeout` | unset | Maximum lifetime of upgraded HTTP tunnels (WebSockets) and of `tcp` connections. |
| `stream_close_delay` | unset | Upgraded HTTP tunnels (WebSockets) are closed this long after the listener stops, on a reload that replaces it or on shutdown; `"0s"` closes them at once, like Caddy's default. Spreading the reconnects of many clients over the delay avoids a thundering herd. Unset keeps tunnels open across reloads until either side ends them. `rxh stop` and `rxh upgrade` wait for the delay, for `grace_period` at most if that is set; with neither key, tunnels end with the process. Example: `stream_close_delay = "5m"` (http only). |
| `udp_idle_timeout` | `"60s"` | Idle time after which a UDP client session ends (udp only), above `0s`. |
| `request`, `response`, `cache`, `encode` | | Same as in `match` entries, for the single pattern form. |

A `udp` server takes exactly one `forward` and no `match`, and its backends
are plain: `https://` and `unix//` addresses and pools with a `tls` table are
rejected, also when a backend is added to a running pool. A `tcp` server
takes one `forward`, or a `match` list of [layer 4 routes](#match-entries-of-tcp-servers-layer-4-routing).

On Linux a `tcp` server moves the bytes with `splice(2)`, inside the kernel
and without copying them through rxh, when rxh encrypts neither side: no
`tls` on the server (TLS passthrough counts as plain bytes) and `host:port`
backends without upstream TLS. Bytes read ahead for `match` or
`proxy_protocol_in` are forwarded first. Every other case (TLS termination,
TLS to the backends, `unix/` backends, other operating systems) copies
through a buffer, with the same behaviour: timeouts, byte counts in the
access log, half-closed connections and resets work alike. There is no key to set:

```toml
# Spliced on Linux: plain TCP on both sides.
[[server]]
listen = "0.0.0.0:5432"
protocol = "tcp"
forward = "10.0.0.5:5432"
```

### How `tcp` connections end

- Each direction ends on its own: a client or a backend that is done sending
  can still receive.
- When one side is gone, what it had sent still reaches the other. A backend
  that answers and closes in the middle of an upload gets its answer through:
  the rest of the upload is read away until the client has it.
- The other side then sees the same ending. End of file stays end of file, and
  a reset becomes a reset, so a truncated response does not look complete. On
  systems other than Linux, and with `unix//` backends, whose sockets have no
  reset to send, a reset can arrive as an end of file.
- A client that keeps sending after that is cut after 30 seconds, and one that
  takes nothing of what is left for it after 10.
- Every TCP connection, to clients and to backends, has the keepalive of the
  kernel on: after a minute without traffic it is probed every 15 seconds, and
  a peer that vanished without closing is dropped after about three minutes.
  A peer that is there but silent stays connected; use `idle_timeout` to close
  those.

### How `udp` sessions work

- Each client address gets a session with one backend until `udp_idle_timeout`
  passes without a datagram. On a wildcard address (`0.0.0.0`, `[::]`) a client
  has one session per address of the machine it sends to, and on Linux the
  answers leave from that address.
- A session leaves a backend that is unhealthy, removed or in `maintenance`: the
  next datagram of the client opens one with another backend. A backend that
  only drains keeps its sessions.
- The name of a backend is resolved when a session opens, within
  `dial_timeout`. Only that client waits: up to 16 of its datagrams (64 KB) are
  kept meanwhile and sent in order.

### Clients that stop reading

`send_timeout` starts when rxh has something to write and the client leaves no
room for it, so buffers on the way delay it:

- Over TCP the response first fills the send buffer of rxh's socket and the
  receive buffer of the client. On Linux they grow to several megabytes: 6 to
  10 MB of a response went out in tests on one machine before the time
  started. A response that fits in them is sent whole, and the client that
  does not read it only holds an idle connection, which `idle_timeout` closes.
- On Linux any byte the client acknowledges counts as progress. It is checked
  every quarter of the limit, every 5 seconds at most, so the cut comes up to
  that much later. On other systems only new room in the socket buffer counts,
  which a client slower than about a megabyte per `send_timeout` may not make.
- Over HTTP/2 and HTTP/3 a stream must take 16 KiB within the limit, about
  270 bytes per second with the default. Clients announce new room in steps,
  often half of their window: a client with a large window that reads very
  slowly needs a longer `send_timeout`.

### Traffic splitting and canary releases

`forward` can split the traffic between named pools by weight, for canary
releases and blue-green switches. Each entry is `{ pool, weight }`: `pool`
names an `[upstream.NAME]` (without `@`) and `weight` (default `1`) is its
share relative to the other entries. HTTP servers split requests, `tcp`
servers split connections; `udp` servers cannot split.

```toml
[upstream.v1]
backends = ["10.0.0.1:8080", "10.0.0.2:8080"]

[upstream.v2]
backends = ["10.0.1.1:8080"]

[[server]]
listen = "0.0.0.0:80"
# 9 requests out of 10 to v1, 1 to v2.
forward = [{ pool = "v1", weight = 90 }, { pool = "v2", weight = 10 }]
```

The pools take turns in the smooth weighted round robin order (the one of
`weighted_round_robin`), so the shares hold exactly over every cycle of
`sum of weights` requests, then each pool picks a member with its own
policy, retries and health checks. A pool whose members are all down or
full (active or passive health checks) is left out and its share goes to
the other pools in proportion to their weights, so a broken canary stops
getting traffic until it recovers; when no pool has an available member,
they all take turns as usual and answer with their error.

Weight `0` keeps a pool listed without traffic; change the weights and
reload (`rxh reload`, or `watch = true`) to shift the traffic. At least
one weight must be above zero, and a pool can be listed once. Every pool is
checked against the server like a plain `forward`: a `tcp` server cannot
split to a pool with an HTTP-only policy. Splits are not sticky: a client
can land on either version from one request to the next; use a `match`
entry on a cookie or header to pin testers to the canary.

### Request mirroring

`mirror` on a `forward` route sends a copy of the requests to other pools
(shadow traffic), to try a new version with production traffic before it
answers anyone. The client only ever gets the response of the `forward`: the
mirror's responses are read and dropped, and a slow, failing or down mirror
never delays or changes it. Each entry is a table, or a list of them:

| Key | Default | Description |
|---|---|---|
| `pool` | | Name of an `[upstream.NAME]`, without `@`. |
| `percent` | `100` | Share of the requests copied, from `0` to `100`, spread evenly: `10` copies one request out of every ten. |
| `max_body_size` | `"1MiB"` | [Size](#sizes): largest request body copied. |

```toml
[upstream.v2]
backends = ["10.0.1.1:8080"]

[[server]]
listen = "0.0.0.0:80"
forward = "@v1"
# A copy of 1 request out of 4 goes to v2 as well.
mirror = { pool = "v2", percent = 25 }
```

The copy is the request as the `forward` sends it: same method, URI (after
`rewrite`), `Host`, body, and headers after the `request.headers` rules,
`X-Forwarded-*` and the PROXY protocol header of the server. It is sent at
the same time as the forwarded request, to a member picked by the mirror
pool's own policy; its failures are logged and fed to the pool's passive
health checks, never retried. Notes:

- A request with a body is copied only when its `Content-Length` is at
  most `max_body_size`. The body is then read before it is forwarded;
  bodies without a length (chunked) and larger ones are forwarded without a
  copy.
- WebSocket and other upgrade requests, and responses served from `cache`,
  are not copied.
- A copy may take 30 seconds, response included. Past 1024 copies in flight
  per mirror, requests go without one until some finish.
- `mirror` is only allowed on `forward` routes of `http` servers, and
  `proxy_protocol` with an `h2c` mirror pool is rejected like on `forward`.

### Virtual hosts on a shared address

Several `http` servers may list the same `listen` address. They share one
socket and their routes are tried in configuration order, each route keeping
the settings of its own server (`name`, `trusted_proxies`, `host`, headers,
cache). Give each server a `host` so requests reach the right one; a request
no route accepts gets `404`. `http2` and `max_connections` of the shared
socket come from the first server, `max_connections_per_ip` must be the same
on all of them, and `rxh status` shows one listener whose name joins the
server names.

With TLS every server on the address needs its own `tls`, and the certificate
is picked by the SNI name of the client against the servers' `host` patterns:
an exact name beats a wildcard, and a client without SNI (or with a name that
matches nothing) gets the first certificate loaded, unless
[`strict_sni`](#tls-options) refuses it. Only the first TLS server
on an address may omit `host`: a later host-less server's certificate would
never be served, so it is a validation error. `tls = "auto"` and
`tls = { cert, key }` servers may share an address: each name gets the
certificate of its own server, and the handshake for a `tls = "auto"` name
fails (it never falls back to the first certificate) until its certificate
exists.

```toml
[[server]]
listen = "0.0.0.0:443"
host = "a.example.com"
tls = { cert = "/etc/rxh/a.pem", key = "/etc/rxh/a.key" }
forward = "@a"

[[server]]
listen = "0.0.0.0:443"
host = ["b.example.com", "*.b.example.com"]
tls = { cert = "/etc/rxh/b.pem", key = "/etc/rxh/b.key" }
forward = "@b"
```

It is a validation error to share an address between an `http` server and a
`tcp` server, between two `tcp` servers or two `udp` servers, or between `http`
servers with and without `tls` or with different `client_auth` or `tls_options` tables. TCP and UDP sockets never conflict, so a `udp`
server may use the address of a `tcp` or `http` server. Port `0` is never
shared: every port `0` entry gets its own free port.

### Certificate reload and expiry

Certificate files are read again without a restart: every listener checks
the contents of its `cert` and `key` files every 5 seconds and serves the new
certificate to the next handshakes when they change. Open connections keep
the certificate they started with. A pair that fails to load (a half-written
file, a key that does not match the certificate) is logged and the previous
certificate stays until the files change again, so write the key and the
certificate in either order. Symbolic links are followed, as certbot's
`live/` directory uses them. A new certificate gets its OCSP staple on the
next stapling round, within the hour.

`rxh cert reload` (`POST /certificates/reload`) reads every file now, changed
or not, and fails listing the pairs that did not load, for a deploy hook:

```sh
certbot renew --deploy-hook "rxh cert reload"
```

`rxh cert renew NAME` orders the certificate of a `tls = "auto"` host now,
prints the outcome and fails when the order does.

`rxh cert list` (`GET /certificates`) shows what each TLS listener serves,
soonest expiry first, `tls = "auto"` certificates included:

```text
$ rxh cert list
LISTEN                 HOSTS                          EXPIRES               DAYS OCSP   SOURCE
0.0.0.0:443            a.example.com (default)        2027-01-02T10:00:00     44 yes    /etc/rxh/a.pem
0.0.0.0:443            *.b.example.com                2027-02-11T08:30:00     84 no     acme
```

`--json` prints the admin API answer: `subject`, `issuer`, `names` (the DNS
names of the certificate), `not_before`, `not_after`, `days_left` (negative
once expired), `hosts`, `default`, `source` (`"file"` or `"acme"`),
`cert_file`, `key_file` and `ocsp_stapled`.

### Client certificates (mTLS)

`client_auth` on a server with `tls` (files or `"auto"`, `http` or `tcp`)
asks the client for a certificate during the TLS handshake. A client that
does not satisfy the mode fails the handshake and never reaches a backend.

| Key | Default | Description |
|---|---|---|
| `mode` | `"require_and_verify"` | What is asked of the client, see the modes below. |
| `ca` | | PEM file, or list of PEM files, with the certificate authorities that sign client certificates. Required by `verify_if_given` and `require_and_verify`, rejected by the other modes. A missing file or one without certificates fails the start. |
| `header` | | Request header that carries the subject of the client certificate to the backends, such as `CN=alice, O=Example` (http servers, verifying modes only). A value of this header sent by the client is always removed, and `request.headers` rules cannot change it. Without a client certificate (`verify_if_given`) the backend gets no such header. A subject with control characters is not passed. |

| `mode` | Client without a certificate | Certificate checked against `ca` |
|---|---|---|
| `"request"` | accepted | no |
| `"require"` | refused | no |
| `"verify_if_given"` | accepted | yes: a certificate that is not signed by `ca`, expired or not valid yet is refused |
| `"require_and_verify"` | refused | yes |

They are Traefik's `RequestClientCert`, `RequireAnyClientCert`,
`VerifyClientCertIfGiven` and `RequireAndVerifyClientCert`. `request` and
`require` accept any certificate, self-signed ones included, so they say
nothing about who the client is; that is why `header` needs a verifying
mode.

```toml
[[server]]
listen = "0.0.0.0:443"
host = "internal.example.com"
tls = { cert = "/etc/rxh/internal.pem", key = "/etc/rxh/internal.key" }
client_auth = { ca = "/etc/rxh/clients-ca.pem", header = "X-Client-Subject" }
forward = "@internal"

# Certificates are optional here; the backend tells users apart by the header.
[[server]]
listen = "0.0.0.0:8443"
tls = { cert = "/etc/rxh/internal.pem", key = "/etc/rxh/internal.key" }
forward = "@app"

[server.client_auth]
mode = "verify_if_given"
ca = ["/etc/rxh/clients-ca.pem", "/etc/rxh/partners-ca.pem"]
header = "X-Client-Subject"
```

The handshake happens before the request names a host, so `http` servers
sharing a listen address must have the same `client_auth` table. Use
different addresses for different policies. The `ca` files are read when the
listener starts. There is no revocation check (CRL or OCSP).

### TLS options

`tls_options` on a server with `tls` (files or `"auto"`, `http` or `tcp`)
narrows what its TLS handshakes accept. Without it a server takes TLS 1.2
and 1.3 with every cipher suite and curve below, which are all safe today:
set it to follow a stricter policy, not to fix a default.

| Key | Default | Description |
|---|---|---|
| `min_version` | `"1.2"` | Lowest TLS version accepted: `"1.2"` or `"1.3"`. TLS 1.0 and 1.1 are not implemented. |
| `cipher_suites` | all | List of the cipher suites offered, by IANA name, see below. The client's order of preference decides among them. TLS 1.2 clients need one of the `TLS_ECDHE_*` suites for the key type of the certificate (`ECDSA` or `RSA`), TLS 1.3 clients one of the first three; a list without TLS 1.3 suites is rejected with `min_version = "1.3"`. |
| `curves` | all | List of the key exchange groups offered: `"X25519MLKEM768"` (post-quantum hybrid, TLS 1.3 only), `"X25519"`, `"secp256r1"`, `"secp384r1"`. Case insensitive. The client's order of preference decides among them. |
| `ocsp_stapling` | `true` | Staple OCSP responses to the handshakes, see [OCSP stapling](#ocsp-stapling). |
| `strict_sni` | `false` | Refuse the handshakes whose SNI name matches no `host` of the servers on the address, and those without SNI, instead of answering with the first certificate. Needs `host` on the server. |

Cipher suites:

| TLS 1.3 | TLS 1.2 |
|---|---|
| `TLS_AES_256_GCM_SHA384` | `TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384` |
| `TLS_AES_128_GCM_SHA256` | `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256` |
| `TLS_CHACHA20_POLY1305_SHA256` | `TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256` |
| | `TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384` |
| | `TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256` |
| | `TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256` |

```toml
# TLS 1.3 only, on the two classic curves.
[[server]]
listen = "0.0.0.0:443"
host = "example.com"
tls = "auto"
tls_options = { min_version = "1.3", curves = ["X25519", "secp384r1"] }
forward = "@app"

# AES-256 only, for both protocol versions, and no OCSP requests.
[[server]]
listen = "0.0.0.0:8443"
tls = { cert = "/etc/rxh/internal.pem", key = "/etc/rxh/internal.key" }
forward = "@internal"

[server.tls_options]
cipher_suites = [
    "TLS_AES_256_GCM_SHA384",
    "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
    "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
]
ocsp_stapling = false

# Scanners that connect by address, or ask for other names, learn nothing.
[[server]]
listen = "0.0.0.0:9443"
host = "app.example.com"
tls = { cert = "/etc/rxh/app.pem", key = "/etc/rxh/app.key" }
tls_options = { strict_sni = true }
forward = "@app"
```

A client that shares no version, cipher suite or curve with the server
fails the handshake. Like `client_auth`, the handshake happens before the
request names a host, so `http` servers sharing a listen address must have
the same `tls_options` table.

#### OCSP stapling

A certificate can name the OCSP responder of its authority, which says
whether the certificate has been revoked. With stapling rxh asks the
responder itself and sends the signed answer in the handshake, so clients
neither wait for the responder nor tell it which sites they visit. It is on
for every TLS listener, with certificates from files and from ACME alike,
and does nothing for certificates that name no responder (Let's Encrypt
stopped naming one in 2025).

- The answer is fetched in the background with an HTTP `POST` to the
  responder when the listener starts, so the first handshakes may go
  without it, and again halfway through its validity (checked every hour).
- When the responder fails or says anything but `good`, the last answer
  stays stapled until it expires; then handshakes go on without one. Each
  failure is logged (`OCSP => http://...: reason`).
- The certificate file must hold the certificate of the issuer after the
  server certificate (a full chain), as the request is built from both.
  Only `http://` responders are asked, which is what authorities use.
- rxh does not verify the signature of the answer: the clients do.
- `ocsp_stapling = false` stops the requests, for hosts that cannot reach
  the responder.

### HTTP/3

An `http` server with `tls` answers HTTP/3 (QUIC) on the UDP port of each of
its `listen` addresses, next to HTTP/1.1 and HTTP/2 on the TCP port. Nothing
else is needed: `http3` is unset by default, which means on.

```toml
[[server]]
name = "app"
listen = "0.0.0.0:443"
tls = { cert = "/etc/rxh/app.pem", key = "/etc/rxh/app.key" }
forward = "127.0.0.1:3000"
http3 = false                   # unset: on; true: a taken UDP port fails the start
```

- Open the UDP port in the firewall, next to the TCP port.
- `http3` unset: HTTP/3 is on for `http` servers with `tls`. A UDP port that
  cannot be bound gives a warning in the log, and the server runs without
  HTTP/3 and without `Alt-Svc`. With `http3 = true` the same error fails the
  start. `http3 = false` turns HTTP/3 off.
- `http3 = true` is a validation error on a server that cannot serve it: not
  an `http` server, no `tls`, `proxy_protocol_in` set, or
  `tls_options.cipher_suites` without a TLS 1.3 suite (QUIC needs TLS 1.3).
  With `http3` unset, such a server runs without HTTP/3.
- Servers that share a listen address share one QUIC endpoint. A server
  that sets `http3` must agree with what the first server on the address
  does: `http3 = false` on a later server while the first one serves
  HTTP/3, or `http3 = true` while it does not, is a validation error.
- A `udp` server and HTTP/3 cannot share a UDP port. `http3 = true` on an
  address whose port a `udp` server listens on (same IP, or either one is
  `0.0.0.0` or `[::]`) is a validation error. With `http3` unset, HTTP/3 is
  off on that address and `Alt-Svc` is not sent.
- RXH adds `Alt-Svc: h3=":<port>"; ma=86400` to responses over HTTP/1.1 and
  HTTP/2 that have none, so clients try HTTP/3 next time. The port is the
  one RXH listens on: behind a port mapping, it is not the public one. The
  header is not sent while HTTP/3 is off.
- `tls`, `client_auth`, `tls_options`, routes, matchers, limits and the
  access log work as for HTTP/1.1 and HTTP/2.
- `max_connections` and `max_connections_per_ip` count QUIC and TCP
  connections together. A QUIC connection over `max_connections` waits up to
  a second for an [idle connection](#limit-of-a-server) to make room, and
  is refused when none does.
- When fewer than half of the `max_connections` slots are free, a new QUIC
  client must first prove its address (a QUIC Retry, one more round trip),
  so spoofed packets cannot take the slots. With `max_connections_per_ip`
  set, every new QUIC connection gets a Retry, one more round trip each, so
  spoofed packets cannot take the slots of an address they do not own.
- The request header section is limited to 16 KiB, as for HTTP/2.
- A `Content-Length` that is not one valid length (a sign, letters, an empty
  value, two different values) is answered `400` and never reaches a
  backend. Repeated identical values count as one, and the backend gets
  one. A body shorter or longer than its `Content-Length` resets the
  request stream with `H3_MESSAGE_ERROR`; the backend request is aborted
  and its connection closed, so nothing of the request is read as the
  start of the next one. The bytes that complete the declared length are
  forwarded once the client ends the request stream, which clients do with
  the last bytes.
- A request without `Content-Length` whose end arrives after RXH started to
  forward it goes to an HTTP/1.1 backend with `Transfer-Encoding: chunked`
  when its method takes a body (`POST`, `PUT`, ...). A `GET` or `HEAD`
  goes without a body: what arrives late is dropped.
- One request stream may have 1 MiB of request body on the way, and one
  connection 8 MiB over all its streams (QUIC flow control, fixed). A
  backend that reads slowly slows the client down instead of RXH buffering
  more.
- `idle_timeout` works as over TCP: a connection without requests in
  flight for that long gets a GOAWAY and is closed: the GOAWAY leaves
  between one and two `idle_timeout`s after its last response. A request in flight is never cut
  by it, however long the backend takes. Unset, it is 5 minutes.
  Apart from that, RXH sends a QUIC PING every 10 seconds and drops a
  connection whose client stays silent for 30 seconds.
- With `runtime = "per_core"`, QUIC runs on the main runtime.
- Not available over HTTP/3: WebSockets and other upgrades (clients use
  HTTP/1.1 or HTTP/2 for them), 0-RTT, and HTTP/3 to backends (RXH talks
  HTTP/1.1 or HTTP/2 to them).

When a client cancels a request, RXH cancels the backend request, with one
exception. A client that cancels after it sent the whole request (a `GET`,
for example) and before the response starts is not noticed: the backend
request runs to its end. A cancel while the request body is still being
sent, or once the response is being written, is noticed. This is a limit of
the `h3` crate (0.0.8).

On a reload, the UDP socket and its QUIC endpoint stay: nothing is rebound,
and no packet is lost between two sockets. A connection open at the reload
gets a GOAWAY that covers every request the client sent before it. Those
requests finish with the configuration they started under, then RXH closes
the connection. A request the client sends on it after the GOAWAY is
refused with `H3_REQUEST_REJECTED`, which tells the client it was not
processed. The next request of the client opens a new connection, served
by the new configuration. A reload cuts requests in flight only in two
cases:

- they are still running when `grace_period` runs out;
- the new configuration gives the UDP port to a `udp` server: the QUIC
  endpoint and its connections are closed at once when the new
  configuration takes over. A reload that fails does not touch them.

On `rxh stop`, connections drain the same way as on a reload: a GOAWAY, and
the requests in flight finish within `grace_period`. A connection without
requests gets the GOAWAY too before it is closed, so a request already on
its way is known not to be processed. A drained connection is closed at
most 3 seconds after its last response.

`rxh upgrade` does not hand the UDP sockets over: the new process binds the
UDP port itself (`SO_REUSEPORT`), and the old process closes its QUIC
connections at once, without a GOAWAY drain. HTTP/3 requests in flight
fail; clients open a new connection to the new process.
With systemd socket activation (`ListenDatagram=` on the port), the UDP
socket systemd passed is not handed over either. The new process cannot
bind the port while the old one holds that socket, so it runs without
HTTP/3 (with `http3 = true` it fails to start and the old process keeps
running). Use `systemctl restart` to upgrade there.

### `match` entries (HTTP routes)

Routes are tried in order; the first one whose matchers all accept the
request wins. Every matcher given on an entry must match (AND). No match
means `404`.

```toml
[[server]]
listen = "0.0.0.0:80"
match = [
    { uri = "/api", forward = "@api" },
    { uri = "/", serve = "/var/www" },
]
```

| Key | Description |
|---|---|
| `uri` | Path prefix, by whole segments: `"/old"` takes `/old` and `/old/a`, not `/oldfoo` (`path = "/old*"` does). `"/old/"` takes what is inside, not `/old` itself. Default `"/"`, every path. Combined (AND) with the matchers below. See [How paths are compared](#how-paths-are-compared). |
| `host` | Host name or list: exact (`"example.com"`) or leading wildcard (`"*.example.com"`, one or more labels, not `example.com` itself). Case insensitive; the port and a final dot (`example.com.`) are ignored. Uses the `Host` header, or the `:authority` of HTTP/2. An internationalized name (`"bücher.example"`) matches its ASCII form (`xn--bcher-kva.example`), which clients send. |
| `path` | Pattern or list; any may match. Exact (`"/health"`), prefix (`"/api/*"`), suffix (`"*.php"`) or with `*` in the middle (`"/user/*/profile"`). Must start with `/` or `*`. `*` matches any run of characters, `/` included. Or `~` and a [regular expression](#regular-expressions-in-path). Case sensitive without `ignore_case`. See [How paths are compared](#how-paths-are-compared). |
| `ignore_case` | `true` compares `uri`, `path` and `strip_prefix` without regard to case, in any alphabet. For backends that do the same, so that `/ADMIN` does not get past a rule for `/admin`. Default `false`. |
| `method` | Method or list, case insensitive. |
| `header` | `{ name = "value" }`: the header must have this exact value (one of its values); `"*"` only requires the header. |
| `query` | `{ key = "value" }`: same for query parameters; `"*"` only requires the key. Names and values are compared decoded, on both sides: `%XX`, and `+` for a space. Write a literal `+` as `%2B`. |
| `remote_ip` | List of CIDR ranges the directly connected peer must belong to. |
| `response_header_timeout` | Replaces the [`response_header_timeout`](#upstreamname-load-balancing-pools) of the pool for the requests of this route, like `"2s"`. Entries with `forward` on `http` servers only. |
| `ip_allow`, `ip_deny` | Client IP lists of this route, on top of the server's; a request the route matches but its lists reject gets `403`, see [IP allow and deny lists](#ip-allow-and-deny-lists). |
| `country_allow`, `country_deny` | Country lists of this route, on top of the server's, answering `403` the same way, see [Country allow and deny lists](#country-allow-and-deny-lists-geoip). |
| `rate_limit` | Rate limit of this route, on top of the server's, see [Rate limits](#rate-limits). |
| `basic_auth`, `forward_auth` | Authentication of this route, each replacing the server's, see [Authentication](#authentication). |
| `forward` / `serve` / `redirect` | Action, exactly one. `serve` is a directory or a [file server table](#file-server), `redirect` a target or `{ to, status }`, see [Rewrites and redirects](#rewrites-and-redirects). |
| `strip_prefix` | Path segments taken off the start of the path before it is forwarded, redirected or rewritten: `"/api"`, see [Rewrites and redirects](#rewrites-and-redirects) (`forward` and `redirect` only). |
| `rewrite` | New URI of the request before it is forwarded or served, see [Rewrites and redirects](#rewrites-and-redirects). |
| `handle_response` | List of handlers for upstream responses: change the status, or answer with a file or a redirect instead, see [Handling upstream responses](#handling-upstream-responses) (`forward` only). |
| `mirror` | Copies of the requests sent to other pools, their responses dropped: `{ pool, percent, max_body_size }` or a list, see [Request mirroring](#request-mirroring) (`forward` only). |
| `request.method` | Method the request is forwarded or served with instead of its own (upper cased), for example `"POST"`. |
| `request.max_body_size` | [Size](#sizes): largest request body accepted, for example `"10MB"`. Larger ones get `413 Content Too Large`: at once when `Content-Length` says so (nothing is sent to the backend), else when the streamed body passes the limit, which aborts the upstream request (with `request_buffers` at least as large, the backend is never contacted). Unset means no limit; `0` is rejected. Also on `serve` and `redirect` routes, by `Content-Length`. Example: `request = { max_body_size = "10MB" }`. |
| `encode` | List of `zstd`, `br`, `gzip`: compress this route's responses (files and proxied) with the first one the client accepts in `Accept-Encoding`. Only text, JSON, YAML, JavaScript, XML, SVG and WebAssembly responses without a `Content-Encoding`, and never `206` or `304`. Removes `Content-Length` and `Accept-Ranges`, adds `Vary: Accept-Encoding`, makes a strong `ETag` weak. |
| `request.headers.set` | Headers to set on the upstream request, `{ name = "value" }`. |
| `request.headers.add` | Headers to append a value to, keeping existing ones, `{ name = "value" }`. |
| `request.headers.remove` | Headers to remove from the upstream request. A trailing `*` removes every header with that prefix (`"x-debug-*"`); `"*"` alone is rejected. |
| `request.headers.replace` | `{ "name" = { search = "regex", replace = "text $1" } }`: rewrites each value of the header with a regex. An invalid regex is a configuration error. |
| `request.headers.forwarded` | `{ extend = true, by = "name" }`: RFC 7239 `Forwarded` header. `extend = true` appends to the value of a peer in `trusted_proxies`; values from other peers, and every value with `extend = false`, are replaced. |
| `response.headers.set` / `add` / `remove` / `replace` | Same for the response: of the backend, a file, a redirect or an error rxh answers itself, see [Rules on the responses of RXH](#rules-on-the-responses-of-rxh). |
| `response.headers.via` | `{ extend = true }` appends this proxy to `Via`. |
| `response.headers.server` | `{ override = true, version = true }`: replace the backend `Server` header with `rxh/VERSION`. The responses rxh makes always say `rxh/VERSION`, or `rxh` with `version = false`. |
| `cache` | `{ enabled = true, ttl_seconds = 30, max_entries = 1024, max_body_bytes = 1048576, max_total_bytes = 134217728 }`: cache `200` responses to `GET` requests, see [Response cache](#response-cache). |

Header rules apply in this order: `remove`, `replace`, `set`, `add`.

#### Rules on the responses of RXH

`response.headers` of a route also apply to what rxh answers for it: files and
listings, redirects, and errors, those of [`error_pages`](#error-pages)
included. For example, for a site of static files:

```toml
[[server]]
listen = "0.0.0.0:80"
serve = "/var/www"
response = { headers = { set = { cache-control = "public, max-age=3600", x-frame-options = "DENY" } } }
```

- `Content-Length`, `Content-Range` and `Transfer-Encoding` stay as they are
  whatever the rules say, so ranges, `HEAD` and `304` keep working.
- On an error (`4xx` and `5xx`) rxh answers itself, the rules do not change
  `Content-Type`, `Content-Encoding`, `Cache-Control` and `Expires`: a
  `Cache-Control` for the files would keep a `502` in the caches.
- They do not apply where no route answers: a request that matches none,
  CORS preflights, health checks, ACME challenges and the admin API.

#### Placeholders in header rules

The values of `set` and `add`, for requests and responses, take these
placeholders:

| Placeholder | Value |
|---|---|
| `{client_ip}` | IP of the client, found through `trusted_proxies` like for `X-Forwarded-For`. |
| `{remote_ip}` | IP of the directly connected peer. |
| `{host}` | Host of the request, without the port. |
| `{path}`, `{query}`, `{uri}` | Path, query string without `?`, and both, as the client sent them: before `strip_prefix` and `rewrite`, and still percent encoded. |
| `{scheme}` | `https` when the client connection to rxh uses TLS, else `http`. |
| `{request_id}` | The [`X-Request-Id`](#headers-rxh-sets-on-proxied-requests) of the request, for a header with another name. |

```toml
[[server]]
listen = "0.0.0.0:80"
forward = "@web"
request.headers.set = { X-Real-IP = "{client_ip}", X-Correlation-ID = "{request_id}" }
```

- Only a name between braces is a placeholder (a letter, then letters, digits,
  `_`, `.` or `-`). An unknown one is a configuration error. Other braces are
  plain text, so JSON values such as `{"group":"csp"}` need no change.
- Write `{{name}}` for the text `{name}`.
- `{env.NAME}` and `{file.PATH}` are
  [replaced earlier](#environment-variables-and-secret-files), when the
  configuration loads. A placeholder in the text they bring counts too.
- The text of `replace` takes no placeholders.
- A response from the [cache](#response-cache) gets the values of the request it
  answers.

Virtual hosts on one listener:

```toml
[[server]]
listen = "0.0.0.0:80"
host = "example.com"          # default for entries without `host`
match = [
    { host = "api.example.com", forward = "@api" },
    { path = ["/admin/*"], remote_ip = ["10.0.0.0/8"], forward = "@admin" },
    { method = ["GET", "HEAD"], header = { x-beta = "*" }, forward = "@beta" },
    { forward = "@web" },
]
```

### How paths are compared

A rule for `/admin` has to hold for every spelling a backend takes for
`/admin`. `uri` and `path` are compared with a normalized copy of the request
path, and are normalized themselves:

- `%XX` escapes are decoded once (`/%61dmin` is `/admin`). Characters that
  cannot be written in a path keep one escaped form, so `"/my files"` and
  `"/my%20files"` are the same rule.
- Repeated slashes are merged (`//admin`), and `.` and `..` segments are
  resolved (`/./admin`), encoded or not.

Backends still get the path as the client wrote it, and so do the access log
and the `{path}` and `{uri}` placeholders. `serve` looks files up with the
normalized path.

An encoded slash (`%2F`) is data to some backends and a separator to others,
and the same goes for backslashes and for `..` segments that a backend does
not resolve. rxh does not guess: it finds the route for each of these
readings, and when they do not all lead to the same one, the request gets
`400`. With `ip_deny` on `/admin` and another route for `/`:

| Request path | Answer |
|---|---|
| `/%61dmin`, `//admin`, `/./admin` | Route of `/admin`: `403`. |
| `/x/../admin`, `/x%2F..%2Fadmin`, `/admin/../public` | `400`: either route could be meant. |
| `/@scope%2Fpackage`, `/a/../b` | Route of `/`: every reading leads there. |

To give paths with an encoded slash a route of their own, write it in the
pattern (`path = "/@scope%2F*"`) or put the `*` before it (`"/@scope*"`); a
`"/@scope/*"` next to a route for `/` makes `/@scope%2Fpackage` ambiguous.

A path with a `..` segment also gets `400` on routes with `forward_auth`,
which could authorize another resource than the one the backend serves, and
when it would end up in the path built by a `rewrite`.

`uri = "/admin"` covers `/admin` with path parameters too (`/admin;x=1`),
because many backends ignore them. It does not cover `/admin.json` or
`/admin-old`: if the backend answers there as well, use `path = "/admin*"`.
An exact `path` covers neither.

The case of letters counts unless the entry has `ignore_case = true`. Set it
on rules that protect a path when the backend ignores case (IIS, a file
system of Windows or macOS). Allowing what is public is still safer than
denying what is not.

### Regular expressions in path

```toml
[[server]]
listen = "0.0.0.0:80"
match = [
    # /user/42/orders reaches the backend as /orders?user=42.
    { path = '~^/user/([0-9]+)/(?<page>[a-z]+)$', rewrite = "/{re.page}?user={re.1}", forward = "@web" },
    { path = '~\.(bak|old)$', ignore_case = true, ip_deny = ["0.0.0.0/0", "::/0"], forward = "@web" },
    { forward = "@web" },
]
```

A `path` that starts with `~` is a regular expression, in the
[syntax of the regex crate](https://docs.rs/regex/latest/regex/#syntax): no
backreferences or lookaround, so matching takes linear time. Use single
quotes in TOML to write backslashes once.

- It matches anywhere in the path: start it with `^` and end it with `$` to
  match all of it.
- It sees the [normalized](#how-paths-are-compared) path, without the query,
  with other characters percent encoded in capitals (`%20`, `%C3%A9`). An
  expression with a space or a letter beyond ASCII is an error that says what
  to write.
- `{re.1}`, `{re.2}`... and `{re.NAME}` in `rewrite` and `redirect` are what
  its groups matched, normalized; `{re.0}` is the whole match. They are empty
  when the group, or another pattern of the list, matched. With several
  expressions, the first one that matches fills them. A group that no
  expression has is a configuration error.
- One that takes more than 1 MiB once compiled is rejected.

### Response cache

```toml
[[server]]
listen = "0.0.0.0:80"
forward = "@web"
cache = { enabled = true, ttl_seconds = 30 }
```

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Store the responses of this route in memory. |
| `ttl_seconds` | `30` | How long a response that does not say it is kept. |
| `max_entries` | `1024` | Most responses kept. |
| `max_body_bytes` | `1048576` | Largest body stored. A larger one is sent on as it comes. |
| `max_total_bytes` | `134217728` (128 MiB) | Most memory for the stored responses of this route, headers included. `0` is rejected. |

When there is no room left, the responses that expire first leave first.

The cache is shared by all clients and follows the rules of RFC 9111 for
shared caches:

- A response is not stored with `Set-Cookie`, with `Vary: *`, or with
  `no-store`, `no-cache` or `private` in `Cache-Control`, nor when the request
  says `no-store`.
- A response is kept for its `s-maxage`, else its `max-age`, else until its
  `Expires`, minus the `Age` it came with. `ttl_seconds` is only for responses
  without any of them, so a backend can ask for a longer time.
- With `Vary`, each combination of the named request headers has its own
  entry. Every one counts toward `max_entries`.
- Requests of authenticated clients are neither stored nor answered from the
  cache, unless the response says `public` or `s-maxage`. These are requests
  with an `Authorization` header, on routes with `basic_auth` or
  `forward_auth`, or with a client certificate and `client_subject_header`.
- A request with `no-cache`, `no-store` or a `max-age` below the age of the
  stored response goes to the backend. Responses from the cache carry `Age`.
- A stored response answers `If-None-Match` and `If-Modified-Since` with
  `304` when the client has it already.
- A response without `Content-Length` is stored when its end is certain: a
  chunked one, or one over HTTP/2. One that ends with its connection could be
  cut, so it is not stored, and neither are event streams without a length.
  Bodies are sent to the client as they arrive, and stored once complete.

`Cache-Status` (RFC 9211) tells what the cache did, after what the caches
behind rxh say. `response.headers.remove = ["cache-status"]` leaves it out.

| Value | Meaning |
|---|---|
| `rxh; hit` | From the cache. |
| `rxh; fwd=miss` | From the backend. |
| `rxh; fwd=miss; stored` | From the backend, and stored once the body is complete. |
| `rxh; fwd=request`, `rxh; fwd=request; stored` | The same, because the client asked for a new response (`no-cache`, `max-age=0`). |

Requests that miss the same entry at the same time are joined: the first one
goes to the backend, and the others wait for its response to be stored. They
follow the rules above: when the response cannot be stored, or is of another
`Vary` variant, each asks the backend itself. When the first request fails or
its client leaves, one of the others takes its place, once. None waits longer
than 5 seconds. After a response that could not be shared, the requests for
the same page are not joined for a minute.

A `Cookie` alone does not keep a response out of the cache: a backend whose
pages depend on a session cookie must send `private` (or `Vary: Cookie`).
The response header rules of the route apply before the response is stored,
so `response.headers.set` can add a `Cache-Control` the backend does not send.

### IP allow and deny lists

`ip_allow` and `ip_deny` take CIDR ranges (`"10.0.0.0/8"`, `"fd00::/8"`) or
single addresses (`"192.0.2.7"`). A client is accepted when it is in no
`ip_deny` range and, if `ip_allow` is not empty, in an `ip_allow` range: a
deny wins, so `ip_deny` can cut holes in the allowed ranges. IPv4-mapped
IPv6 clients (`::ffff:10.0.0.1`) are checked as IPv4.

| Protocol | Client IP | Rejected client |
|---|---|---|
| `http` | The right-most `X-Forwarded-For` entry not in `trusted_proxies` when the peer is in it (see below), else the peer (or the PROXY header source with `proxy_protocol_in`) | `403 Forbidden`, nothing reaches the backend |
| `tcp` | The peer, or the PROXY header source | Connection closed before the TLS handshake, with a log line |
| `udp` | The sender of the datagram | Datagram dropped, without a log line |

On `http` servers the lists can also go on `match` entries, and a request
must pass both the server's lists and those of the route it matches. Unlike
the `remote_ip` matcher, which makes a request skip to the next route, a
route whose lists reject the client answers `403`. On a shared address each
server's lists apply to its own routes only. `tcp` and `udp` servers take the
lists on the server, not in `match` entries.

With `trusted_proxies`, rxh reads `X-Forwarded-For` from the right and
takes the first address that is not in `trusted_proxies`, like Nginx
`real_ip_recursive on`: each trusted proxy appended the address it saw, so
entries further left were written by the client and are ignored. A proxy
in front may append to what the client sent. When every entry is trusted
the left-most one is the client; an entry that is not an IP address stops
the walk at the last trusted address. Example: peer `10.0.0.2` (trusted)
and `X-Forwarded-For: 6.6.6.6, 1.2.3.4, 10.0.0.9` give `1.2.3.4`.

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "example.com"
trusted_proxies = ["10.0.0.0/8"]       # the load balancer in front
ip_deny = ["203.0.113.0/24"]
match = [
    # Office and VPN only, except one VPN address.
    { uri = "/admin", ip_allow = ["198.51.100.0/24", "10.8.0.0/16"], ip_deny = ["10.8.0.66"], forward = "@admin" },
    { forward = "@web" },
]

[[server]]
listen = "0.0.0.0:5432"
protocol = "tcp"
ip_allow = ["10.0.0.0/8"]
forward = "10.0.0.5:5432"
```

### Country allow and deny lists (GeoIP)

`country_allow` and `country_deny` take two letter ISO 3166-1 country codes
(`"ES"`, `"fr"`: any case, kept in uppercase). They work like the IP lists:
same places (servers on every protocol, `match` entries of `http` servers),
same client IP (see the table above, `X-Forwarded-For` from
`trusted_proxies` included), same answer to a rejected client (`403`,
closed connection, dropped datagram). A client is accepted when its country
is in no `country_deny` entry and, if `country_allow` is not empty, in
`country_allow`. A client must pass the IP lists and the country lists.

The country comes from the `[geoip]` database, which these keys require:

| Key | Default | Description |
|---|---|---|
| `database` | required | Path of a MaxMind DB file with `country.iso_code` records: GeoLite2 or GeoIP2 Country or City, or a DB-IP country or city file. Relative to the directory of the main configuration file. |

- The file is read into memory at start and on every reload. A missing or
  corrupt file stops the start, and a reload with one keeps the running
  configuration. rxh does not download or update it: run `geoipupdate`
  (or your own job) and then `rxh reload`.
- Addresses without a country in the database fail `country_allow` and
  pass `country_deny`. This covers private, loopback and link-local
  clients: with `country_allow`, put such servers behind `trusted_proxies`
  so the real client IP is looked up, or keep `country_allow` off them.
- The country is the one of the address (`country`), not the one of the
  network owner (`registered_country`).

```toml
[geoip]
database = "/var/lib/GeoIP/GeoLite2-Country.mmdb"

[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "shop.example.com"
country_deny = ["KP"]
match = [
    # The admin panel from Spain and Portugal only.
    { uri = "/admin", country_allow = ["ES", "PT"], forward = "@admin" },
    { forward = "@web" },
]

[[server]]
listen = "0.0.0.0:25565"
protocol = "tcp"
country_allow = ["ES", "FR", "DE"]
forward = "10.0.0.7:25565"
```

### Rate limits

`rate_limit` on an `http` server, or on one of its `match` entries, caps the
requests each client may send. Every client has a bucket of `burst` tokens
that gains `rate` tokens every `per`; a request takes one token, and a
request that finds the bucket empty gets `429 Too Many Requests` with a
`Retry-After` header (seconds until the next token, rounded up) without
reaching the backend. Requests are rejected, never delayed.

| Key | Default | Meaning |
|---|---|---|
| `rate` | required | Requests allowed every `per`, at least 1. |
| `per` | `"1s"` | Period of `rate`: `{ rate = 30, per = "1m" }` is one request every 2 seconds. |
| `burst` | `rate` | Size of the bucket: requests a client can send at once after a pause. |
| `key` | `"client_ip"` | What identifies a client. `"client_ip"`: the right-most `X-Forwarded-For` entry not in `trusted_proxies` when the peer is in it, else the peer (or the PROXY header source). `"header:<name>"`: the value of a request header, such as an API key; requests without the header are counted by client IP. |

A server limit is shared by all the routes of the server; a route limit
counts the requests of that route only. A request must pass both, the
server's first, and takes a token from each one it passes. Clients rejected
by `ip_allow` or `ip_deny` get `403` and use no tokens. On a shared address
each server's limit applies to its own routes only.

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "example.com"
trusted_proxies = ["10.0.0.0/8"]
# 100 requests per second for each client IP, bursts of 200.
rate_limit = { rate = 100, burst = 200 }
match = [
    # 5 login attempts per minute for each client IP.
    { uri = "/login", rate_limit = { rate = 5, per = "1m" }, forward = "@web" },
    # 1000 requests per hour for each API key.
    { uri = "/api", rate_limit = { rate = 1000, per = "1h", burst = 50, key = "header:X-Api-Key" }, forward = "@api" },
    { forward = "@web" },
]
```

The buckets live in memory: they are shared by the runtimes of one process,
start full again after a reload or restart, and are shared with other
rxh instances only through [`[cluster]`](#cluster-state-shared-between-instances). An IPv6 client is one address, not its `/64`. With
`key = "header:..."` the header is whatever the client sends, so a client
that changes it gets a new bucket: use it for values the backend checks
(API keys), together with a server limit by client IP.

### Limit of a server

`max_connections` of an `http` or `tcp` server is the number of connections
it holds at once. Without it, the limit is 7/16 of the files the process may
open, 65536 at most: a proxied connection takes a descriptor for the client
and one for the backend, and an eighth is left for the rest. rxh raises its
soft limit of open files to the hard one at start (up to 1048576), and the
commands of health hooks run with the original one. With 1024 files the
default is 448 connections; without a limit, 65536. The default is per
server: with several busy servers and a low limit, set `max_connections` on
each.

When an `http` server is at its limit and a client waits, the connections
that have been idle for longest are closed to make room. Idle means that no
request is in flight for a second or more: between two requests, HTTP/2 and
HTTP/3 connections without open streams (they get a `GOAWAY`), and clients
that never finished a TLS handshake or a first request head. A connection
with a request in flight, a WebSocket or another tunnel is never closed for
this. When all are busy, new clients wait in the backlog. The same happens
when the process runs out of descriptors.

A `tcp` server cannot tell an idle connection from a quiet one, so it closes
none: new clients wait. Use `idle_timeout` there.

Reaching the limit is logged once a minute at most, and counted in
`rxh_max_connections_reached_total`; the connections closed for others are
counted in `rxh_idle_connections_closed_total`.

### Connections per client

`max_connections_per_ip` on an `http` or `tcp` server is the number of
connections one client IP may have open at once. A connection over the limit
is closed as soon as it is accepted (after the PROXY header with
`proxy_protocol_in`, before the TLS handshake), without a log line.
`max_connections` still caps the total.

```toml
[[server]]
listen = "0.0.0.0:5432"
protocol = "tcp"
max_connections = 500
max_connections_per_ip = 10
forward = "10.0.0.5:5432"
```

The client is the peer of the connection, or the source of the PROXY header:
`X-Forwarded-For` is not known when a connection is accepted, so behind an
HTTP proxy that does not send a PROXY header every client shares the proxy's
count; use `rate_limit` there. It counts connections, not requests: an
HTTP/2 connection with many streams counts once, and a WebSocket counts until
its tunnel ends, here and in `max_connections`. Connections that survive a
reload are not counted by the new listeners. `udp` servers do not take it.

### Authentication

`basic_auth` and `forward_auth` on an `http` server protect every route of
the server; on a `match` entry they protect that route, and each one
replaces the server's setting of the same name there. A route with both
checks the password first. Both run after `ip_allow`/`ip_deny` and
`rate_limit`, so a rate limit also bounds password guessing.

#### Basic auth

`basic_auth` asks for a user name and password (RFC 7617). Requests without
valid credentials get `401 Unauthorized` with `WWW-Authenticate` and never
reach the backend.

| Key | Default | Meaning |
|---|---|---|
| `users` | required | `{ name = "hash" }`: user names and the bcrypt hash of their passwords (`$2a$`, `$2b$` or `$2y$`), never the passwords themselves. |
| `realm` | `"Restricted"` | Name shown in the password prompt of browsers. |

Comparing a bcrypt hash is slow on purpose, so wrong passwords are limited: a
client that sends 10 in a minute, under any names, gets `429 Too Many
Requests` with `Retry-After` until the oldest is a minute old. Credentials
that were right before keep working from that same address, and other
clients are not affected. The client is the real one behind
`trusted_proxies`, and the /64 network of an IPv6 address. All the servers
together compare as many passwords at a time as half of the processors; a
request that waits 5 seconds for its turn gets `429`. The counts are kept
per `basic_auth` table and start over on a reload.

`rxh hash-password` hashes the password it reads from standard input;
`htpasswd -nB` and `caddy hash-password` produce the same format:

```console
$ echo 'correct horse' | rxh hash-password
$2b$12$kPuqTnXRi3Y7cvkLWm8wAeYpyHmdD9oIczdT8rhRWgBWjBVy7B5.G
```

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "example.com"
match = [
    { uri = "/admin", rate_limit = { rate = 10, per = "1m" }, basic_auth = { realm = "Admin", users = { root = "$2b$12$kPuqTnXRi3Y7cvkLWm8wAeYpyHmdD9oIczdT8rhRWgBWjBVy7B5.G" } }, forward = "@admin" },
    { forward = "@web" },
]
```

Use it over TLS only: the browser sends the password with every request. A
bcrypt check takes tens of milliseconds on purpose, so rxh runs it off the
request threads and remembers (as a SHA-256, in memory, until a reload) the
credentials that passed; wrong passwords pay the full cost each time. The
`Authorization` header is forwarded to the backend unchanged. bcrypt only
looks at the first 72 bytes of a password.

#### Forward auth

`forward_auth` asks an external service whether a request may pass, the way
Traefik's `ForwardAuth` and Caddy's `forward_auth` do. For each request rxh
sends a `GET` without a body to `url` with the headers of the request
(cookies and `Authorization` included) plus:

| Header | Value |
|---|---|
| `X-Forwarded-Method` | Method of the request. |
| `X-Forwarded-Proto` | `https` or `http`. |
| `X-Forwarded-Host` | Host the client asked for. |
| `X-Forwarded-Uri` | Path and query of the request, before `rewrite`. The path is [normalized](#how-paths-are-compared), so `/%61dmin` arrives as `/admin`; an encoded slash stays `%2F`. |
| `X-Forwarded-For` | Client IP. |

`X-Forwarded-For`, `-Proto` and `-Host` sent by the client are only kept
when the peer is in `trusted_proxies`, as for the backends; the method and
URI are always those of the request. A `2xx` answer lets the request
through. Any other answer goes to the client as it is, with its status,
headers and body: the redirect to the login page, or a `401`. When the
service cannot be reached the client gets `502`, when it does not answer
within `timeout`, `504`: without an answer there is no access.

| Key | Default | Meaning |
|---|---|---|
| `url` | required | `http://` or `https://` URL of the verification endpoint of the service. |
| `copy_headers` | `[]` | Headers of the `2xx` answer set on the request sent to the backend, such as the user name. The same headers sent by the client are removed, so the backend can trust them. |
| `timeout` | `"10s"` | Time the service has to answer. |

Authelia:

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "app.example.com"
forward_auth = { url = "http://authelia:9091/api/authz/forward-auth", copy_headers = ["Remote-User", "Remote-Groups", "Remote-Email", "Remote-Name"] }
forward = "@app"
```

Authentik (proxy provider in "forward auth" mode): the outpost path must
reach the outpost without the check, so the check goes on the application
route instead of the server.

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "app.example.com"
match = [
    { uri = "/outpost.goauthentik.io", forward = "authentik:9000" },
    { forward_auth = { url = "http://authentik:9000/outpost.goauthentik.io/auth/traefik", copy_headers = ["X-Authentik-Username", "X-Authentik-Groups", "X-Authentik-Email", "X-Authentik-Name", "X-Authentik-Uid"] }, forward = "@app" },
]
```

oauth2-proxy (started with `--reverse-proxy --upstream=static://202`, and
`--set-xauthrequest` for the headers): its root answers `202` to signed in
users and redirects the others to the provider.

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "app.example.com"
match = [
    { uri = "/oauth2", forward = "oauth2-proxy:4180" },
    { forward_auth = { url = "http://oauth2-proxy:4180/", copy_headers = ["X-Auth-Request-User", "X-Auth-Request-Email"] }, forward = "@app" },
]
```

Every check opens a new connection to the service. An `https://` service is
verified against the public certificate authorities. `Set-Cookie` headers of
a `2xx` answer are not passed on to the client.

### Security headers

`security_headers` adds a preset of security response headers to every
response of an `http` server or of a `match` entry, the ones RXH makes
itself (redirects, `401`, `403`, `404` of a route...) included. A header the
response already has, from the backend or from `response.headers.set`, is
kept as it is: the preset only fills the gaps.

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "app.example.com"
security_headers = "basic"
match = [
    { uri = "/admin", security_headers = "strict", forward = "@admin" },
    # The backend manages its own headers.
    { uri = "/embed", security_headers = "off", forward = "@widgets" },
    { forward = "@app" },
]
```

| Header | `basic` | `strict` |
|---|---|---|
| `X-Content-Type-Options` | `nosniff` | `nosniff` |
| `X-Frame-Options` | `SAMEORIGIN` | `DENY` |
| `Referrer-Policy` | `strict-origin-when-cross-origin` | `no-referrer` |
| `Strict-Transport-Security` (TLS servers only) | `max-age=31536000` | `max-age=63072000; includeSubDomains` |
| `Content-Security-Policy` | | `default-src 'self'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'; object-src 'none'` |
| `Cross-Origin-Opener-Policy` | | `same-origin` |
| `Permissions-Policy` | | `camera=(), microphone=(), geolocation=(), payment=(), usb=()` |

- An entry's `security_headers` replaces the server's; `"off"` turns the
  server's off for that entry.
- `basic` breaks no ordinary site. `strict` forbids scripts, styles and
  images from other origins and inline scripts: set your own
  `Content-Security-Policy` with `response.headers.set` (or in the backend)
  when a site needs more, the rest of the preset stays.
- HSTS is only sent by servers with `tls`: browsers ignore it over plain
  HTTP. `preload` is never added, submit the domain to the preload list
  yourself and set the header with `response.headers.set`.

### CORS

`cors` makes RXH handle cross-origin resource sharing for an `http` server
or a `match` entry, whatever the backend does.

```toml
[[server]]
listen = "0.0.0.0:443"
tls = "auto"
host = "api.example.com"
cors = { origins = ["https://app.example.com", "https://*.example.com"], credentials = true, max_age = "1h" }
match = [
    # Anybody may read the public data.
    { uri = "/public", cors = { origins = "*", methods = ["GET", "HEAD"] }, forward = "@api" },
    { forward = "@api" },
]
```

| Key | Default | Meaning |
|---|---|---|
| `origins` | required | Allowed origins: `"https://app.example.com"` (scheme, host and port must match), `"https://*.example.com"` for any subdomain (not `example.com` itself), or `"*"` for any origin. Lowercase, without a path. A string or a list. |
| `methods` | `["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"]` | `Access-Control-Allow-Methods` of preflight answers. |
| `headers` | the requested ones | `Access-Control-Allow-Headers` of preflight answers. Unset, a preflight is allowed the headers it asks for in `Access-Control-Request-Headers`. |
| `expose_headers` | none | `Access-Control-Expose-Headers`: response headers scripts may read besides the safelisted ones. |
| `credentials` | `false` | Allows cookies and `Authorization` (`Access-Control-Allow-Credentials: true`). Cannot be combined with `"*"`. |
| `max_age` | unset | `Access-Control-Max-Age`: how long browsers may cache a preflight answer, as a duration (`"10m"`). |

- Preflights (`OPTIONS` with `Origin` and `Access-Control-Request-Method`)
  are answered by RXH with `204` and never reach the backend. They skip
  `basic_auth` and `forward_auth`, since browsers send them without
  credentials, but not `ip_allow`, `ip_deny` or `rate_limit`. A preflight
  from an origin that is not allowed gets a `204` without the
  `Access-Control-Allow-*` headers, which makes the browser block the
  request.
- Other responses of an allowed origin get `Access-Control-Allow-Origin`
  (the request's origin, or `*` when `origins` has `"*"`),
  `Access-Control-Allow-Credentials` and `Access-Control-Expose-Headers`.
  The `Access-Control-Allow-Origin`, `-Allow-Credentials` and
  `-Expose-Headers` of the backend are always removed, and `Vary: Origin`
  is added unless the answer is `*`.
- An entry's `cors` replaces the server's.

### Rewrites and redirects

```toml
[[server]]
listen = "0.0.0.0:80"
match = [
    # GET /api/users?page=2 reaches the backend as POST /v2/api/users?page=2.
    { uri = "/api", rewrite = "/v2{path}", request = { method = "POST" }, forward = "@api" },
    # Single page application: every path under /app serves one file.
    { path = "/app/*", rewrite = "/app.html", serve = "/var/www" },
    # GET /shop/cart reaches the backend as /cart.
    { uri = "/shop", strip_prefix = "/shop", forward = "@shop" },
    { uri = "/old", redirect = "/new{path}" },                                   # 302
    { host = "example.com", redirect = { to = "https://www.example.com{uri}", status = 301 } },
    { forward = "@web" },
]
```

`rewrite` and `redirect` targets take these placeholders:

| Placeholder | Value |
|---|---|
| `{host}` | Host of the request (`Host` header or HTTP/2 `:authority`), without the port. |
| `{path}` | Path of the request. |
| `{query}` | Query string without `?`, empty when there is none. |
| `{uri}` | Path, plus `?query` when there is one. |

They also take the groups of a
[regular expression in `path`](#regular-expressions-in-path), as `{re.1}` or
`{re.NAME}`.

A redirect never leaves the site because of the path: browsers take a
`Location` that starts with `//` or `/\` for another host, so slashes and
backslashes at its start that come from the request become a single `/`
(`GET //other.example/` with `redirect = "{uri}"` goes to `/other.example/`).
Two slashes written in the option itself stay.

- `strip_prefix` takes whole segments off the start of the path:
  `"/api"` makes `/api/users` into `/users` and `/api` into `/`, and leaves
  `/apis` as it is. The rest stays as the client wrote it, with one slash at
  its start. It does not choose the route: write `uri` or `path` too. It
  applies first, so `{path}` and `{uri}` in `rewrite` and `redirect` are what
  is left: `strip_prefix = "/api"` with `rewrite = "/v2{path}"` makes
  `/api/users` into `/v2/users`. The backend gets the prefix in
  `X-Forwarded-Prefix`. `serve` already looks files up without its `uri`, and
  rejects the key.
- `rewrite` must start with `/` and may carry a query
  (`"/search?q={query}"`); without one the query of the request is kept. It
  applies after the route is chosen, so routes are not matched again, and
  it changes what `forward` sends upstream and which file `serve` looks up
  (on a `serve` route with a `uri` prefix, the rewritten path must still
  start with it). Access logs keep the method and URI the client sent. A request
  whose rewrite is not a valid URI (only a malformed `Host` with `{host}`
  can cause it) gets `400`, and so does one that puts a `..` segment in the
  rewritten path: `/public{path}` never leads out of `/public`.
- `redirect` answers with an empty body and `Location` set to the rendered
  target, which may be absolute or a path. `status` is `302` by default;
  `301`, `303`, `307` and `308` are accepted. `rewrite` and `request.method`
  are rejected on a `redirect` route.
- Unknown placeholders, spaces and control characters are configuration
  errors.

### Handling upstream responses

`handle_response` on a `forward` route decides what happens with the
responses of the backend (Caddy's `handle_response`, `replace_status` and
`copy_response`). Each entry has matchers and exactly one action; the first
entry that matches a response runs, and responses matching none are proxied
as usual.

```toml
[[server]]
listen = "0.0.0.0:80"
forward = "@app"
handle_response = [
    # Keep the response, change its status.
    { status = 404, replace_status = 200 },
    # X-Accel-Redirect: the backend names a file, rxh sends it.
    { header = { x-accel-redirect = "*" }, serve = "/srv/private", rewrite = "{header.x-accel-redirect}" },
    # 504 passes untouched, the other errors get /srv/errors/502.html, ...
    { status = 504, copy_response = true },
    { status = "5xx", serve = "/srv/errors", rewrite = "/{status}.html" },
    { status = 401, redirect = { to = "/login?next={path}", status = 303 } },
]
```

| Key | Description |
|---|---|
| `status` | Matcher: a status code, a class (`"5xx"`) or a list of them; any may match. Unset matches every status. |
| `header` | Matcher: `{ name = "value" }`, the response must have the header with this exact value; `"*"` only requires the header. |
| `replace_status` | Action: send the upstream response with this status (`200` to `599`). |
| `copy_response` | Action: send the upstream response as it is (`true`), which exempts it from the entries below, or with a status (`copy_response = 500`, same as `replace_status`). |
| `serve` | Action: drop the upstream response and answer with a file from this directory or [file server table](#file-server). |
| `rewrite` | With `serve`: path of the file instead of the request path. |
| `redirect` | Action: drop the upstream response and answer with a redirect, `"target"` or `{ to, status }` as in [Rewrites and redirects](#rewrites-and-redirects). |

- `rewrite` and `redirect` take the request placeholders (`{host}`,
  `{path}`, `{query}`, `{uri}`) plus `{status}`, the upstream status code,
  and `{header.NAME}`, the first value of an upstream response header
  (empty when missing). A `rewrite` with `{path}`, `{query}` or `{uri}` that
  ends up with a `..` segment is answered `404`.
- Matching uses the response as the backend sent it, before
  `response.headers` rules. Responses kept by `replace_status` and
  `copy_response` then go through those rules, `cache` and `encode` as
  usual; responses made by `serve` and `redirect` go through the rules and
  `encode`.
- A file found by `serve` is sent with the status of the upstream response,
  so an error page keeps its `503`; a missing file is a `404`. The file
  answers any request method, and it cannot be outside the root whatever
  the backend puts in a header.
- Only responses of a backend are handled: the `502`, `503` and `504` that
  rxh answers itself when no backend can be reached are not (use
  [`error_pages`](#error-pages) for those). Passive health
  checks and `retry_match` see the upstream status, not the replaced one.
- An entry without action or with two, a `replace_status` outside `200` to
  `599`, `copy_response = false`, `rewrite` without `serve` and
  `handle_response` on a `serve` or `redirect` route are configuration
  errors.

### Error pages

`error_pages` on an `http` server replaces the body of the error responses
rxh generates itself (Nginx `error_page`, Traefik `errors`) with a file. Keys
are a status code (`"404"`) or a class (`"5xx"`) from `4xx` and `5xx`;
values are file paths, relative to the working directory like `serve`.

```toml
[[server]]
listen = "0.0.0.0:80"
forward = "@app"
error_pages = { "404" = "/srv/errors/404.html", "503" = "/srv/errors/maintenance.html", "5xx" = "/srv/errors/50x.html" }
```

- An exact code wins over its class; a status with no page keeps the
  default body: a line of plain text (`HTTP 404 NOT FOUND`), or a small HTML
  page when the `Accept` of the request names `text/html`, as browsers do.
  gRPC clients always get plain text. These answers carry `Vary: Accept`.
- The pages cover what rxh answers on its own: `404` when no route
  matches, `403` from `ip_allow`, `ip_deny`, `country_allow` and
  `country_deny`, `429` from `rate_limit`, `401` from `basic_auth`, `413` from `max_body_size`, `400` for invalid
  requests, `502`, `503` and `504` when no backend can be reached or
  answers in time, and the `404`, `405` and `400` of the file server.
- Responses of a backend, of a `forward_auth` service and the `416` of
  range requests are never replaced: handle backend errors with
  [`handle_response`](#handling-upstream-responses).
- The status and the other headers stay (`Retry-After`,
  `WWW-Authenticate`, `Allow`); `Content-Type` comes from the file
  extension, as in the file server. `encode`, `cors` and
  `security_headers` apply to the page as to any response.
- Files are read once, when the server starts and on every reload. A file
  that cannot be read fails the start or the reload; edit a page and
  reload to send the new version.
- Requests that match no route of a listener shared by several servers
  get the pages of the first of them.
- A key outside `4xx` and `5xx` (`"302"`, `"2xx"`), an invalid status, an
  empty path and `error_pages` on `tcp` or `udp` servers are configuration
  errors.

### HTTP to HTTPS redirect

```toml
[[server]]
listen = "0.0.0.0:443"
host = "example.com"
tls = { cert = "cert.pem", key = "key.pem" }
https_redirect = true    # must bind; unset: skipped with a warning if it cannot
forward = "@app"
```

`https_redirect` on a TLS `http` server makes rxh also listen for plain HTTP
on the addresses of that server with the port replaced by `[acme] http_port`
(80 by default; here `0.0.0.0:80`) and answer `308` with
`Location: https://{host}{uri}`, plus `:port` when the server does not
listen on 443 (the first port of `listen` is used).

- It is on by default for every `http` server with `tls`, certificate
  files included, like Caddy; `https_redirect = false` turns it off. Port
  80 usually needs root or `CAP_NET_BIND_SERVICE`. When the default
  redirect (`https_redirect` unset) cannot bind its port, because it is
  taken or needs privileges, rxh logs a warning
  (`HTTP to HTTPS redirect not started: cannot listen on ...`) and starts,
  or reloads, without it; set `https_redirect = false` or another `[acme]
  http_port` to silence it. With `https_redirect = true` the same failure
  stops the start (or the reload), and so it does while a `tls = "auto"`
  server gets certificates with HTTP-01 challenges, which are answered on
  that port. A redirect listener shared with a plain `http` server of the
  configuration must always bind.
- Only requests for the `host` names of the TLS server are redirected;
  without `host`, every request is. Other requests get `404`.
- Plain `http` servers of the configuration on the same address share the
  socket and their routes go first, so they can keep serving some paths or
  hosts over HTTP; a route there that matches everything disables the
  redirect.
- The redirect listener inherits `host`, `trusted_proxies`,
  `proxy_protocol_in`, `max_connections`, `max_connections_per_ip`,
  `groups` and the timeouts of the TLS server, and nothing else: its
  `basic_auth`, `forward_auth`, `rate_limit`, IP and country lists,
  `cors`, `security_headers` and `error_pages` do not run before the
  redirect, so no password is asked for over plain HTTP. On an address a
  plain server already uses, `proxy_protocol_in` and
  `max_connections_per_ip` come from that server. It shows up as an extra
  listener in `rxh status`.
- `https_redirect = true` is a configuration error on servers without `tls`,
  when every `listen` port is 0, and when a TLS or `tcp` server uses
  `http_port`. The default redirect (`https_redirect` unset) is skipped
  silently in the last two cases.
- Plain HTTP sent to the TLS port itself gets `400 Bad Request` with
  `Client sent an HTTP request to an HTTPS server.` (like Go and Caddy) and
  the connection is closed.

### `match` entries of `tcp` servers (layer 4 routing)

A `tcp` server can pick the backend from the first bytes of each connection,
like caddy-l4. Entries are tried in order and the first one whose matchers
all hold wins; an entry without matchers matches everything (the default).
When no entry matches, the connection is closed.

```toml
# TLS passthrough: route HTTPS by SNI without terminating it.
[[server]]
listen = "0.0.0.0:443"
protocol = "tcp"
match = [
    { sni = "a.example.com", forward = "10.0.0.1:443" },
    { sni = ["b.example.com", "*.b.example.com"], alpn = "h2", forward = "@b_h2" },
    { protocol = "ssh", forward = "10.0.0.9:22" },
    { forward = "@fallback" },
]

# One port for the office: databases and a SOCKS5 proxy, nothing for others.
[[server]]
listen = "0.0.0.0:5432"
protocol = "tcp"
match = [
    { remote_ip = ["10.0.0.0/8", "fd00::/8"], subroute = [
        { protocol = "postgres", forward = "@postgres" },
        { regexp = '^\x05[\x01-\xff]', regexp_count = 2, forward = "10.0.0.7:1080" },
    ] },
]
```

| Key | Description |
|---|---|
| `sni` | Server name or list from the TLS ClientHello, same patterns as `host`: exact or leading `*.` wildcard, case insensitive. |
| `alpn` | ALPN protocol or list; matches if the client offers any of them. |
| `protocol` | `"tls"` (a TLS ClientHello), `"http"` (an HTTP/1 request line, or the h2c preface `PRI * HTTP/2.0`), `"ssh"` (an `SSH-` banner) or `"postgres"` (the first message of a PostgreSQL client: a startup message of protocol 3, or an SSL, GSSAPI encryption or cancel request). |
| `http_host` | `Host` header of an HTTP/1 request, same patterns as `host`; the port is ignored. |
| `remote_ip` | List of CIDR ranges the client must belong to: the connected peer, or the source of the PROXY header with `proxy_protocol_in`. Needs no bytes from the client. |
| `regexp` | Regular expression ([syntax](https://docs.rs/regex/latest/regex/#syntax)) searched in the first `regexp_count` bytes of the connection. It is not anchored (start it with `^`) and matches bytes, not UTF-8 text: `\xff` is the byte 0xff; `(?u)` turns Unicode on. A client that sends fewer bytes does not match. |
| `regexp_count` | Bytes `regexp` looks at: 1 to 16384, `4` by default. Needs `regexp`. |
| `forward` | Where matching connections go. Each entry has its own pool. Required unless the entry has a `subroute`. |
| `subroute` | Instead of `forward`: a nested `match` list, tried in order on the connections this entry matches. When none of its entries matches, the outer list goes on with the next entry. Subroutes can be nested. |

`postgres` only tells that the client speaks PostgreSQL; clients that start
with an SSL request (most do) hide the user and the database from the proxy.
A `subroute` saves repeating the matchers of the outer entry, and RXH still
reads the first bytes once, whatever the depth. The inline pool of a nested
entry is named after its position: `NAME#1.0` is the first entry of the
subroute of `match[1]`.

To decide, RXH reads up to 16 KiB from the client for at most
`match_timeout`; these bytes are not lost, they are replayed to the chosen
backend. A client that sends nothing in time (protocols where the server
speaks first), closes early or sends something unrecognized only matches
entries without matchers (and those that only use `remote_ip`). The
ClientHello may span several TLS records. With `regexp` entries RXH also
waits, within `match_timeout`, until the client has sent the largest
`regexp_count`. When the first entry has no matchers, or the entries only
use `remote_ip`, nothing is read.

When the `tcp` server terminates TLS (`tls` is set), `sni` and `alpn` come
from the completed handshake and `protocol = "tls"` matches every
connection; `http_host`, `regexp` and the other protocols look at the
decrypted stream. The server offers the `alpn` values of its entries during the
handshake and `alpn` matches the negotiated protocol. Entries using only
`sni`, `alpn` or `protocol = "tls"` then need no extra read.

HTTP request matchers (`uri`, `host`, `path`, `method`, `header`, `query`)
are rejected on `tcp` and `udp` servers, `remote_ip` on `udp` servers, and
the other layer 4 matchers and `subroute` on `http` and `udp` servers. `rewrite`, `request`, `response`, `handle_response`,
`mirror`, `encode` and `cache` only apply to `http` servers and are rejected
elsewhere.

### PROXY protocol input

Behind a load balancer that speaks the PROXY protocol (HAProxy, AWS NLB,
another RXH with `proxy_protocol`), set `proxy_protocol_in = true` on an
`http` or `tcp` server. Every connection must then start with a v1 or v2
header, read within `match_timeout`, before TLS and before any matching. Its
source address becomes the client address everywhere: logs, `ip_hash`,
`remote_ip`, `X-Forwarded-For`, `Forwarded`, `trusted_proxies` decisions and
the outgoing `proxy_protocol` header. Its destination address stands for the
address the client connected to: it is the destination of the outgoing
`proxy_protocol` header, and the `Host` given to HTTP/1.0 requests without
one. Connections without a valid header are closed. A v2 `LOCAL` header
(health checks of the balancer), `UNKNOWN` (v1) and unix or unspecified
addresses keep the real peer and the listener address.

```toml
[[server]]
listen = "0.0.0.0:80"
proxy_protocol_in = true
trusted_proxies = ["10.0.0.0/8"]   # only the balancer may send the header
forward = "@web"
```

If `trusted_proxies` is not empty, only peers in it may connect; others are
closed. **With an empty `trusted_proxies`, any client that can reach the
listener directly can send its own PROXY header and claim any source
address**, defeating `remote_ip`, `ip_hash`, logs and `X-Forwarded-For`. Set
`trusted_proxies` to the balancer's addresses, or make sure only the balancer
can reach the port. Servers sharing a listen address must agree on `proxy_protocol_in`,
and the first one's `trusted_proxies` and `match_timeout` apply to the
header.

### PROXY protocol output

`proxy_protocol = "v1"` (text) or `"v2"` (binary) on an `http` or `tcp` server
starts every new connection to a backend with a PROXY protocol header: the
source is the client address and the destination the address the client
connected to (both from the incoming header with `proxy_protocol_in`).
When only one of them is IPv6 (an IPv6 client on an IPv4 listener, or an
IPv4-mapped address in the incoming header), the other one is sent as an IPv4-mapped IPv6 address
(`::ffff:192.0.2.1`), as HAProxy does, with `TCP6` (v1) or `AF_INET6` (v2).
The backend must expect it (`accept-proxy` in HAProxy, `listen ... proxy_protocol`
in nginx, `proxy_protocol_in` in RXH). With TLS backends the header goes first,
in cleartext, and the TLS handshake follows.

```toml
[[server]]
listen = "0.0.0.0:80"
proxy_protocol = "v2"
forward = "@web"
```

On `http` servers:

- The header describes one client connection, so an upstream keep-alive
  connection is only reused for requests of the client connection it was
  opened for. Idle ones are closed after `keepalive`; `max_conns_per_host`
  only counts connections carrying a request.
- It applies to every `forward` of the server, and is rejected when one of
  them uses an `h2c` pool, whose connections are shared by all clients.
- Active health checks send no header: check a port of the backend that does
  not require it (`health.port`), or rely on passive checks.

### File server

`serve = "/var/www"` serves a directory with every default below. The table
form changes them:

```toml
serve = { root = "/var/www", browse = true, index = ["index.html"], hide = ["*.pem"], precompressed = ["zstd", "br", "gzip"] }
```

| Key | Default | Description |
|---|---|---|
| `root` | required | Directory to serve. Paths that resolve outside it (`..`, symlinks) answer `404`. |
| `browse` | `false` | List directories that have no index file, directories first, then by name. With `false` they answer `404`. |
| `index` | `["index.html"]` | Index file names tried in order for a directory. |
| `hide` | `[]` | File names or `*` globs matched against every component of the path; matching paths answer `404` and are left out of listings. |
| `dotfiles` | `false` | Serve files and directories whose name starts with a dot. With `false` every path with one (`/.env`, `/.git/config`, `/%2eenv`) answers `404`, and they are left out of listings. `.well-known` is always served. |
| `try_files` | `[]` | Paths to look for, in order, instead of the one of the request, see [Fallback files](#fallback-files). |
| `precompressed` | `[]` | `zstd`, `br`, `gzip`: when the client accepts it and `FILE.zst`, `FILE.br` or `FILE.gz` exists, that file is sent with `Content-Encoding` and `Vary: Accept-Encoding`, keeping the type of `FILE`. Tried in the listed order. |

Files are streamed in chunks, never loaded in memory. Only `GET` and `HEAD`
are allowed. Responses carry `Content-Length`, `Last-Modified`, an `ETag`
(size and modification time; weak when `encode` compresses the file) and `Accept-Ranges: bytes`. `If-None-Match` and
`If-Modified-Since` give `304`. A single `Range` (`a-b`, `a-`, `-n`) gives
`206` with `Content-Range`, a range outside the file gives `416`, and
multiple ranges send the whole file. `If-Range` is honored with the
`Last-Modified` date or the `ETag`. Request paths are percent decoded.

A symlink to a hidden name inside the root (`env.txt` to `.env`) answers `404`
too.

A directory asked for without its final slash (`/docs`) answers
`308 Permanent Redirect` to the same path with it (`/docs/`), query included,
so the relative links of its page work. There is no redirect when a `rewrite`
chose the directory (the last part of the path is not the one the client
sent), when the path with the slash belongs to another route, or in
`handle_response`: the page is then sent as it is.

#### Fallback files

`try_files` is for single page applications, whose paths exist only in the
browser, and for pages without their extension:

```toml
serve = { root = "/srv/app", try_files = ["{path}", "{path}.html", "/index.html"] }
```

- `{path}` at the start of an entry is the path of the request below `uri`;
  other entries start with `/` and are below `root`. Other placeholders,
  `..`, `?` and `#` are configuration errors.
- The first entry that exists answers, with `200`. An entry that ends with `/`
  is only a directory, any other only a file. `{path}` alone is a directory for
  a request that ends with `/`: add `"{path}/"` to redirect `/docs` to
  `/docs/` rather than answer with the fallback. When none exists the answer is `404`.
- `hide`, `dotfiles` and the limits of `root` hold for every entry. A path that
  is hidden answers `404`, not the fallback.
- An entry changes neither the route nor its access rules: they are those of
  the path of the request.

### Headers RXH sets on proxied requests

| Header | Value |
|---|---|
| `X-Forwarded-For` | Client IP. Appended to the existing value only when the peer is trusted. |
| `X-Forwarded-Proto` | `http` or `https`. |
| `X-Forwarded-Host` | Original `Host`. |
| `Forwarded` | `for="ip:port";by=NAME;host=HOST;proto=http`. Appended to the client's value only when the peer is trusted and `forwarded.extend` is on. |
| `Via` | `1.1 NAME` |
| `Host` | The host the request was routed on. The authority of an absolute-form target (`GET http://example.com/ HTTP/1.1`) or the HTTP/2 and HTTP/3 `:authority` replaces the client's `Host`. An HTTP/1.0 request without `Host` gets the listener address. |

| `X-Forwarded-Prefix` | What [`strip_prefix`](#rewrites-and-redirects) took off the path, after the value of a peer that is trusted. Not sent when there is none. |
| `X-Request-Id` | Identifier of the request, also sent to the client and in the [JSON access line](#log). |

The identifier is the trace ID with [`[tracing]`](#tracing-opentelemetry), else
16 random hexadecimal digits. The one a peer in `trusted_proxies` sends is
kept if it has at most 128 letters, digits and `-_.:+/=`. The client gets it
in every response, in place of one from the backend. A rule in
`response.headers` for `X-Request-Id` wins: `remove = ["x-request-id"]` hides
it.

`X-Real-IP`, `X-Forwarded-Port`, `X-Forwarded-Prefix` and
`X-Forwarded-Server` sent by a peer that is not in `trusted_proxies` are
removed; `request.headers.set` can still set them.

An HTTP/1.1 request without `Host`, and any request with more than one
`Host` line, is answered `400 Bad Request` before routing (RFC 9112
section 3.2).

A request or a backend response over HTTP/1 may have 256 header lines. A
request with more gets `431`, a response with more `502`.

`CONNECT` gets `501 Not Implemented`: RXH is not a forward proxy.
`OPTIONS *`, which asks about the server itself, gets an empty `200`.

Hop-by-hop headers (`Connection`, `Keep-Alive`, `TE`, `Upgrade`,
`HTTP2-Settings`, ... and every header listed in `Connection`) are removed
in both directions, except what an upgrade (WebSocket) needs and
`TE: trailers`, which backends need to send trailers (gRPC). HTTP/3 has no
such headers, and a request that brings one gets `400`. `Connection`
cannot list `Host`, `Content-Length`, `X-Forwarded-Prefix` or `X-Request-Id`
away. `Upgrade: h2c` is never passed
on: the request reaches the backend as an ordinary HTTP/1.1 request, and
other protocols listed with it are still offered. An upgrade request with
a body (a `Content-Length` above 0 or a chunked body) gets
`400 Bad Request`: only bytes after the head are tunneled.

### Trailers, `100 Continue` and early hints

- **Trailers** of a response reach HTTP/2 and HTTP/3 clients, and HTTP/1.1
  clients that send `TE: trailers`. In HTTP/1.1 only the ones the backend
  announces in `Trailer` are sent, so those of an `h2c` backend that does not
  send that header are left out. Compressed (`encode`) responses lose them, and
  a response that announces some is not cached. Trailers of a request reach
  `h2c` backends only.
- **`Expect: 100-continue`** of an HTTP/1.1 client is answered by the backend:
  the client gets `100 Continue` when the backend sends it, and a backend that
  rejects the request at once never gets the body. After one second without
  either, rxh asks for the body itself, for backends that ignore the header.
  rxh answers at once when it needs the body first (`request_buffers`,
  `mirror`), when the pool is `h2c`, or when a rule removes `Expect`.
- **`103 Early Hints`** and other informational responses of a backend are
  dropped: the HTTP library of rxh cannot send them to clients. The headers
  they carry are normally repeated in the final response.

The version of the backend's answer stays behind: an HTTP/1.0 backend does not
turn the answer to an HTTP/1.1 client into HTTP/1.0.

## Reloads

`rxh reload`, `SIGHUP` or `POST /reload` re-read the file. The new
configuration starts next to the old one: it reuses the TCP and UDP sockets of
the addresses that stay, with the connections and datagrams queued on them,
and binds the new ones. The old configuration then stops accepting and
drains. Open connections never delay the new configuration.

If the new file is invalid or one of its addresses cannot be bound (a port
another process uses), the reload fails at once and nothing changes: the
running configuration keeps serving, with the backends added or removed live.

Backends keep their state across a reload: active and passive health, circuit
breaker, slow start, counters (the Prometheus ones included), requests in
flight and the `drain` or `maintenance` state. This takes the same address and
weight in the pool of the same name, and a pool that judges its backends as
before: a change of `health`, `passive`, `circuit_breaker`, `slow_start`,
`max_connections`, `tls`, `h2c`, `dial_timeout`, `response_header_timeout`,
`read_timeout`, `write_timeout` or of the `cookie` secret starts its backends
afresh, healthy and with counters at 0, with only the `drain` or `maintenance`
state kept. Other changes, such as `policy` or `retries`, do not. A restart and
`rxh upgrade` start everything afresh.

The sessions of `udp` servers do not outlive a reload, even when nothing
changed for their server. The next datagram of a client opens a new session
with the new configuration: it may go to another backend, which sees another
source port, and an answer that was on its way for the old session is lost.
`rxh upgrade` does the same.

Backends added with `--no-save` are lost on reload;
the default `rxh upstream add` saves them to the file first.

`rxh pool` and `rxh service` save the file and reload. If the daemon refuses
the change (the port of a new service is busy), the files get their old text
back and the command fails. When the daemon does not answer in 10 seconds the
command fails with "the result is unknown": the daemon may still finish the
reload, `rxh status` shows what runs.
