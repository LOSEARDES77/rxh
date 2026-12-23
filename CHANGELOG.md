# Changelog

## Unreleased

## 0.4.0-rc.2 (2026-12-23)

### Changed

- A pre-release is published without the macOS archives when their builds did not
  run; running them again adds the archives and `rxh.rb`.

### Fixed

- The `debian` image, the default one, has the certificate authorities:
  `tls = "auto"` failed there with "No CA certificates were loaded from the system".

## 0.4.0-rc.1 (2026-12-23)

Read these before upgrading from 0.3.0. [docs/migration.md](docs/migration.md)
has examples for the first two:

- `serve` hides names that start with a dot and does not list directories.
- `uri = "/old"` matches whole path segments: check the entries that protect a
  path.
- A refused connection goes to the other backends of the pool by default
  (`retries = 0` turns it off).
- `rxh service rm ADDRESS` asks which one when several services match.
- Every `tls` server redirects HTTP to HTTPS (`https_redirect = false` turns it
  off).
- The packages install `/etc/rxh/rxh.toml` as `0640 root:rxh`.

### Added

- `rxh_cluster_refused_datagrams_total{reason}` counts the cluster datagrams an
  instance refuses. A wrong `[cluster] secret` is also logged, once a minute at most.
- `rxh cert renew NAME` and `POST /acme/{name}/renew` (administrators) order the
  certificate of a `tls = "auto"` host now, once, whatever its expiry and the wait
  after a failed order.
- `rxh service rm` takes `--name`, `--host` and `--all`.
- `/status` and `/pools` have `checked` per pool and `last_error` per backend;
  `/stats/history` has `checked` per pool.
- A configuration file that is not valid TOML can be repaired with
  `PUT /config/files/{index}` and in the Settings tab. `GET /config/files` answers
  administrators with `error` instead of `500`.
- Saving or reloading a change of `[admin]` or `[cluster]` says that it needs a
  restart (`restart` in the answers, a warning in the CLI, a note in the
  dashboard).
- `backup = true` on a backend: it only gets requests while no other backend of the
  pool can take them. Also `rxh upstream add --backup` and the label `rxh.backup`;
  `rxh adapt` translates it from nginx.
- Metrics `rxh_max_connections_reached_total` and
  `rxh_idle_connections_closed_total`.
- `rxh validate` warns about a pool with only backups.
- `serve.try_files`: paths to look for in order, for single page applications
  (`["{path}", "/index.html"]`). `rxh adapt` converts the common forms of Caddy
  and nginx.
- `serve.dotfiles` and `rxh file-server --dotfiles` serve names that start with a
  dot. `rxh file-server --hide PATTERN` hides more.
- Response cache: responses without `Content-Length` are stored, hits answer
  conditional requests with `304`, `Cache-Status` tells hits from misses,
  `cache.max_total_bytes` (128 MiB) limits the memory of a route, and simultaneous
  misses share one backend request.
- The file of `[log] output` is opened again when it is moved or deleted, so
  `logrotate` needs no reload.
- `strip_prefix` takes path segments off before forwarding, and tells the backend
  in `X-Forwarded-Prefix`. `rxh adapt` uses it for `handle_path` and for the URI
  of `proxy_pass` when they are whole segments.
- `ignore_case` compares the paths of an entry without regard to case.
- Regular expressions in `path` (`~^/user/([0-9]+)$`), with their groups in
  `rewrite` and `redirect` as `{re.1}` or `{re.NAME}`.
- `rxh --admin https://host[:port]` drives a daemon on another machine, with
  `--admin-ca FILE` (`RXH_ADMIN_CA`) for a private authority.
- `rxh validate` reports missing certificates and directories, paths that never
  match, hidden routes, unused and empty pools and settings without effect.
  `--skip-files` leaves the files out.
- `listen = ":8080"` means every IPv4 address, in all `listen` keys and CLI
  options.
- Header rules take placeholders: `{client_ip}`, `{remote_ip}`, `{host}`,
  `{path}`, `{query}`, `{uri}`, `{scheme}` and `{request_id}` in the values of
  `set` and `add`, for requests and responses. `rxh adapt` translates the ones
  of Caddy.
- `read_body_timeout` (server, `60s`): a client that sends nothing more of a
  request body for this long gets `408`, over HTTP/1.1, HTTP/2 and HTTP/3. The
  backend connection is closed and no backend failure is counted.
- `send_timeout` (server, `60s`): a client that takes nothing of a response for
  this long is cut (only its stream over HTTP/2 and HTTP/3). Slow downloads that
  keep moving, idle event streams and WebSockets are not affected.
- `rxh health`: exits 0 when the daemon answers `GET /healthz` with 200,
  exits 1 otherwise. The container images run it as their `HEALTHCHECK`.
- `GET /acme` and the Certificates tab of the dashboard: state, last error
  and next attempt of every `tls = "auto"` name.
- `[acme] eab_kid` and `eab_hmac_key`: External Account Binding support
  for CAs that require it (ZeroSSL, DigiCert). The EAB credentials are sent
  only when registering a new account. `eab_hmac_key` is masked in
  `GET /config` and the dashboard.
- `[acme] ari` (default `true`): honors the CA's ACME Renewal Information
  suggested renewal window. When the CA advertises `renewalInfo`, RXH
  fetches it and renews early if the suggested window has started, before
  the normal `renew_before` threshold triggers.
- `tls_options = { strict_sni = true }`: TLS servers reject connections whose SNI name is not
  a `host` of the listener, and those without SNI, instead of offering the
  first certificate. Needs `host`.
- Structured access log fields: `upstream_latency_ms`, `bytes_sent` and
  `request_id` are now included in every JSON access log line.
- Structured operational log events: when `log.format = "json"` and
  `log.access = true`, the daemon emits JSON lines for `started`,
  `stopped`, `reloaded` and `reload_failed` events.
- Per-route `response_header_timeout`: a `[[server.match]]` entry may now set
  `response_header_timeout` to override the pool-level value for requests that
  match that route. A route with a tight limit on a slow path no longer forces
  all other routes to share the same budget.
- `rxh_upstream_retries_total` Prometheus counter: number of times a request
  or connection was tried again after failing on each upstream (dial, round
  trip or status).
  Pairs with `rxh_upstream_requests_total` to give a retry rate per backend.

- First run without a configuration file, like Nginx Proxy Manager:
  `rxh run --init-admin ADDR` (`RXH_INIT_ADMIN`) writes the missing file with
  only the admin API on `ADDR` over HTTPS, with a self-signed certificate
  written next to it (`admin-cert.pem`, `admin-key.pem`), and starts. The log
  gives the setup code that creates the first user on the dashboard, where
  the servers are added. The images set `RXH_INIT_ADMIN=0.0.0.0:81`, so
  `docker run -p 81:81 -v rxh-data:/var/lib/rxh ghcr.io/loseardes77/rxh`
  starts with the dashboard on `https://localhost:81/dashboard`. An existing
  file is never touched, and without the option a missing file is still an
  error.
- `[cluster]`: several instances share their rate limit tokens and passive
  health failures. Every `interval` (1s) each instance sends its `peers`, over
  UDP on `listen` (`0.0.0.0:7946`), what it took and saw since the last send,
  signed with `secret`. Peers are resolved by DNS every time, so Docker
  Swarm `tasks.SERVICE` names and Kubernetes headless Services find every
  replica; `docs/guides/cluster.md` has a stack file and Kubernetes
  manifests. `[cluster]` appears in the dashboard settings and its secret is
  masked as `***`.
- GeoIP rules: `[geoip] database = "GeoLite2-Country.mmdb"` loads a MaxMind
  DB file, and `country_allow` and `country_deny` (two letter ISO codes)
  accept or reject clients by country on servers of every protocol and on
  `match` entries of `http` servers, like `ip_allow` and `ip_deny`: `403`,
  closed connection or dropped datagram. The file is read at start and on
  reload; a missing or corrupt file is a configuration error.
- Docker labels for what used to need a server of the file in front:
  `rxh.http.tls=auto` serves the hosts of a container over HTTPS on the new
  `[docker] tls_listen` (default `0.0.0.0:443`) with ACME certificates, and
  redirects plain HTTP to it; `rxh.health.uri` and `rxh.health.interval`
  set the active health check of the pool; `rxh.weight` the weight of a
  container; `rxh.network` the network it is reached on when it is on
  several. The same options work from Consul, etcd and Nomad (with
  `tls_listen` in their sections), `rxh.network` excepted.
- `crates/server/build.rs` rebuilds the web UI (`bun run build` in
  `crates/server/ui`) when its sources change, so `cargo build` embeds the
  current dashboard. It runs `bun install --frozen-lockfile` first when
  `node_modules` is missing. Without `bun`, or with `RXH_SKIP_UI_BUILD` set,
  the committed `ui/dist` is embedded as before.
- `[admin] socket = "/run/rxh/admin.sock"`: a unix socket served besides
  `listen`, mode `0660` with the group of the daemon, whose callers are
  administrators. With it, a TCP connection from the machine is no
  administrator for that alone: the dashboard asks to sign in, and the
  setup code (written to the log) creates the first user over plain HTTP
  from the machine.
- `POST /config/edit` applies a change of `rxh pool`, `rxh service` or
  `rxh upstream` to the configuration files. The CLI sends its edits there
  when the daemon runs on the file it is pointed at, and `rxh user` uses
  `/users`, so the daemon writes files the user of the CLI cannot. Without a
  daemon, or when it refuses the caller, the CLI edits the files as before.
- The CLI reads `/etc/rxh/rxh.toml` when the current directory has no
  `rxh.toml` and no `--config` is given, and reaches the daemon over
  `[admin] socket` when that file exists.
- The dashboard is easier to find: the daemon logs `Admin => Dashboard on
  http://.../dashboard`, `rxh status` prints a `dashboard` line (`"dashboard"`
  in `GET /status`), and a browser opening `/` is redirected to
  `/dashboard`.
- `GET /healthz` on the admin API answers anybody, without token or
  session: `200 ok` while serving, `503 shutting down` while the listeners
  drain.
- `GET /auth/session` reports `token` (whether `[admin] token` is set); the
  dashboard offers the token sign-in only then.
- `host` patterns written in Unicode (`bücher.example`) match their
  punycode form (`xn--bcher-kva.example`) in HTTP routing, TLS certificate
  selection and layer 4 SNI matching.
- A fresh dashboard explains what a host is and offers "Add your first
  host"; required fields are marked, leaving an editor with unsaved
  changes asks first, and errors show the reason before the details.

### Changed

- With `[log] format = "json"` every line of the daemon is a JSON object with `ts`,
  `level` and `msg`, not only requests. The events `started`, `reloaded`,
  `reload_failed` and `stopped` no longer need `access = true`.
- The packages install `/etc/rxh/rxh.toml` as `0640 root:rxh`, and an upgrade changes
  a file that still has the old mode and owner. Add a user to the group `rxh` to let
  them read it.
- Routing many containers is much faster: 600 routes are planned in milliseconds
  instead of seconds.
- **`rxh service rm ADDRESS` no longer removes several virtual hosts at once**: it
  lists them and asks for `--name`, `--host` or `--all`. `remove_service` of
  `POST /config/edit` does the same.
- `rxh status` and the dashboard say `unchecked`, not healthy, for backends of a
  pool without an active check, with the error of the last connection that failed.
- `--from` of `rxh reverse-proxy` is optional, `127.0.0.1:8080` by default.
- "daemon is not reachable" names the address and the configuration file it comes
  from. `rxh stop` says how many connections it waits for and for how long.
- `rxh user add`, `passwd` and `rm` confirm what they did.
- The hosts table of the dashboard fits a window of 1280 pixels.
- A connection a backend refuses goes to each other backend once by default, for
  every method. `retries = 0` turns it off.
- `try_interval` is only waited before a backend is repeated.
- The default `max_connections` of `http` and `tcp` servers follows the limit of
  open files (7/16 of it, 65536 at most) instead of 1024. RXH raises its soft limit
  at start.
- An `http` server at `max_connections` closes the connections idle for longest to
  serve new clients.
- Port 0 in a backend address is an error.
- Files and directories whose name starts with a dot answer `404` in `serve` and
  `rxh file-server`, except `.well-known`. Set `dotfiles = true` to serve them.
- `serve` no longer lists directories by default. Set `browse = true` to list them.
  `rxh file-server` still lists. See `docs/migration.md`.
- `response.headers` also apply to files, redirects and the errors RXH answers.
- Default error bodies end with a newline, and are HTML only for clients whose
  `Accept` names `text/html`, in the file server too.
- The `ETag` of files is strong. Listings show directories first, then sort by
  name.
- `uri` matches whole path segments: `/old` takes `/old` and `/old/a`, no longer
  `/oldfoo` or `/old.html`. Use `path = "/old*"` for a plain prefix. Check the
  entries that protect a path; see `docs/migration.md`.
- Every request has an `X-Request-Id`, sent to the backend and to the client and
  equal to `request_id` in the JSON log. Only a trusted proxy can choose it.
- `CONNECT` answers `501`, and `OPTIONS *` an empty `200`.
- HTTP/1 requests and backend responses may have 256 header lines, up from 100.
- `rxh validate` counts the listeners of HTTPS redirects, and reports a `uri` that
  can never match.
- A reload keeps the health, circuit breaker, slow start and counters of the
  backends that did not change.
- TCP keepalive is on for client and backend connections (after 60 seconds, then
  every 15), so peers that vanished do not hold them forever.
- A pool with `health` used by a `udp` server is rejected unless the check has a
  `port`, `upstream`, `uri` or `grpc`: it connected over TCP to the UDP port and
  took healthy backends out.
- `rxh validate` fails on files with a part that can never work, which it
  accepted before. The daemon still loads them.
- The CLI refuses to send a token to another machine without encryption.
- An unknown `{name}` in the value of a header rule is a configuration error; it
  was sent as text. Write `{{name}}` for the literal text.
- Access lines are written when the response ends: `duration_ms` and
  `min_duration` include the body, `bytes_sent` is what was sent, the new field
  `cut` marks a response that did not reach its end, and a client that leaves
  before the response is logged with `499`.
- The file server redirects a directory asked for without its final slash
  (`308`), so relative links work.
- Errors of client connections are logged with their cause.
- A path with `..`, `%2F` or a backslash that could belong to more than one
  route gets `400`. So does a `..` segment on routes with `forward_auth` or in a
  rewritten path. `X-Forwarded-Uri` sent to `forward_auth` carries the
  normalized path.
- In `query` matchers `+` means a space; write `%2B` for a plus.
- Adding an `https://` backend live is rejected when the pool needs
  `tls.server_name` or `h2c` for it.
- `response_header_timeout` counts from the moment the backend has the whole
  request.
- `rxh stop` and `rxh upgrade` give WebSocket tunnels their
  `stream_close_delay`, or `grace_period`, before the process exits.
- WebSocket tunnels count against `max_connections` and
  `max_connections_per_ip` until they end.
- Responses from the cache carry `Age`. `s-maxage`, `max-age` and `Expires` win
  over `ttl_seconds`.
- Default pool names of providers no longer join their parts with `-`, so two
  tenants cannot share a pool by accident: `PROJECT.SERVICE` for Compose,
  `NAMESPACE.SERVICE.PORT` for Kubernetes, `NAMESPACE.SERVICE` for Nomad outside
  the `default` namespace. Update dashboards and scripts that use the old names.
  `rxh.pool` works as before.
- A starting daemon routes to the containers and catalog instances before it
  reports ready and opens the admin API, for 10 seconds at most.
- `POST /config/edit?reload=true` reloads too, and puts the files back if the
  reload is refused.
- The Linux release binaries (musl tarballs, `.deb`, `.rpm`) and the Docker
  images are built with profile-guided optimization (`dist/pgo.sh`, trained
  with `rxh-bench --quick`); the macOS binaries are not. Measured on x86_64
  glibc, RXH spends 14 to 17% less CPU per HTTP request (cleartext, TLS,
  HTTP/2) and 5% less per TCP or WebSocket round trip; see
  [profiling](docs/profiling.md#profile-guided-optimization). The Docker
  build takes about twice as long.
- `rxh-bench` stops a native proxy with `SIGTERM` and kills it only if it
  still runs 5 seconds later, so an instrumented RXH writes its profile.

- The dashboard has a new look: the sections are a column of icons and
  names beside the page (a row that scrolls on a narrow screen, where the
  arrow keys follow the layout), the page names its section with a line on
  what it is for, version, uptime and configuration file sit at the foot of
  the column, and the figures of Overview are cards. States are coloured
  pills that keep their word (`healthy`, `ready`, `drain`, `listening`),
  each form has one filled primary button, the Ready / Drain / Maintenance
  choice and the Overview range are joined switches, and the save bar of an
  editor stays in view while scrolling. Light and dark themes were redone;
  no font, icon or script is loaded from another site.
- `dist/rxh.service` runs the daemon as root instead of `DynamicUser=yes`,
  with `Group=rxh`, `RuntimeDirectory=rxh`, `ReadWritePaths=/etc/rxh` and
  `InaccessiblePaths=` for `/etc/shadow`, `/etc/ssh`, `/root` and the like;
  the bounding set still holds `CAP_NET_BIND_SERVICE` alone. The packages
  install `dist/rxh.sysusers` (group `rxh`), the `.deb` and `.rpm` create
  the group after install, and the packaged `rxh.toml` sets `[admin] listen
  = "127.0.0.1:81"` and `socket = "/run/rxh/admin.sock"` (the Homebrew
  formula removes that table).
- An `rxh` command that may not open the admin socket says how to get
  access (the group `rxh`, or `sudo`) instead of editing the files.
- `https_redirect` defaults to on for every `tls` server, not only
  `tls = "auto"`: a server with certificate files also answers plain HTTP
  on `[acme] http_port` with a 308 to HTTPS. When that port is taken or
  needs privileges, the default redirect is skipped with a warning (on
  start and reload); `https_redirect = true`, or a `tls = "auto"` server
  using HTTP-01, keeps it mandatory. `rxh adapt` emits
  `https_redirect = false` for every nginx TLS server and applies Caddy
  `disable_redirects` to certificate files too.
- `idle_timeout` defaults to 5 minutes and `response_header_timeout` to 60
  seconds, so idle clients and stalled backends no longer hold a
  connection forever.
- With `proxy_protocol_in`, the destination of the incoming PROXY header is
  passed on in the outgoing `proxy_protocol` header instead of the listener
  address.
- `#` is not allowed in `[upstream.NAME]` names (reserved for inline
  pools); `health.interval`, `health.timeout` and `udp_idle_timeout` of
  `"0s"` are rejected by validation.
- `rxh start` waits until the daemon is ready, or says why it failed. CLI
  commands name the configuration file they read and fail on an unreadable
  one instead of using defaults.
- `rxh upgrade` is refused when the daemon runs as PID 1 (a container).
  The Docker image sets `cap_net_bind_service` on the binary; with
  `--cap-drop ALL`, add `--cap-add NET_BIND_SERVICE` back.
- ACME retries a failed order with exponential backoff, from 1 hour to 24
  hours. `dist/rxh.service` gets more systemd hardening (exposure 6.5 to
  2.7), `UMask=0027` and `TimeoutStopSec=90s`.
- Admin sessions also end after one hour without a request (the 12 hour
  cap stays).

### Fixed

- The metrics of servers that a reload or a provider removes go away with their last
  connection. Those of the other servers keep counting.
- A daemon that stops during a DNS-01 order deletes its TXT record first, within
  `grace_period`.
- The number columns of `rxh status` line up with their headers.
- An unknown key gets the closest valid one instead of the whole list, and a
  top-level key after a table is told to go before the first table.
- `rxh upstream add` and `rm` after the same command with `--no-save` no longer
  fail with `409` or `404`.
- A body too large for the configuration routes is `413`, not `400`; `?address=` of
  `DELETE /pools/{name}/upstreams` is percent-decoded.
- Idempotent requests without an answer within `response_header_timeout` use their
  `retries`.
- A self-signed certificate marked as a CA works in `tls.ca`.
- A client key that cannot be read is named in the error, not the certificate.
- A failed `A` or `AAAA` lookup no longer removes the members of that family.
- `If-Range` with an `ETag` was ignored and sent the whole file.
- `.webmanifest`, `.yaml`, `.yml` and `.otf` files were sent as
  `application/octet-stream`.
- `rxh adapt` keeps the case-insensitive matching of Caddy paths and of nginx
  `location ~*`, and no longer fails because of it.
- A final dot in `Host` or SNI (`example.com.`) is ignored.
- Requests without a route use the name of their server in metrics and in the JSON
  log.
- HTTP/3 requests with connection-specific fields get `400`.
- `udp` servers on `0.0.0.0` or `[::]` answer from the address the client used
  (Linux).
- UDP sessions leave a backend that is unhealthy, removed or in maintenance, and
  a slow DNS answer no longer stalls the other clients.
- `tcp` servers deliver an answer the backend sent during an upload before it
  closed, and pass a reset on as a reset.
- Health checks with `uri` speak HTTP/2 to `h2c` pools and follow relative
  redirects, and a backend that hangs no longer delays the checks of the others.
- The admin API saves the file a symbolic link points to now, not the one it
  pointed to when the daemon started.
- `rxh stop` works with a broken configuration file, through the PID file.
- The CLI no longer panics when nobody reads its output (`rxh status | head`).
- One invalid entry no longer freezes the routes of a whole Consul, etcd or
  Nomad catalog: it is left out and reported.
- A Docker API that hangs is noticed, and containers are listed again after 30
  seconds without an event.
- Trailers of a response reach HTTP/1.1 clients that send `TE: trailers`.
- With `Expect: 100-continue`, an HTTP/1.1 backend decides whether the client
  sends the body, and a backend that rejects the request never gets it.
- A hung `h2c` connection is replaced after a request times out on it, instead of
  failing every later request.
- An HTTP/1.0 backend no longer turns the response to an HTTP/1.1 client into
  HTTP/1.0.
- `HEAD` over HTTP/2 no longer gets the body of responses rxh generates.
- ACME: a certificate renewed while the configuration reloads is served by the
  new configuration, instead of the old one staying until it expires.
- ACME: nothing is ordered while `[acme] storage` cannot be written. A
  certificate that cannot be saved is served from memory and saved later,
  without a new order.
- ACME: the wait after a failed order survives a restart (`failed.json` in the
  storage), so a restart loop no longer calls the CA every time. Delete the file
  and restart to try at once.
- ACME: a CA that cannot be reached is tried again after 30 seconds, growing to
  10 minutes, instead of after an hour.
- ACME: up to four names are ordered at the same time, so one whose validation
  hangs does not hold up the others. DNS-01 orders still run one at a time.
- ACME: a failed reload that wanted the port of the challenge-only listener no
  longer leaves it closed.
- ACME: stopping rxh while a DNS-01 record is published no longer aborts the
  process with a stack overflow.
- TLS: a renewed certificate also replaces the one served to clients without SNI.
- A stalled upload or a client that stopped reading held its connections
  forever, and `rxh stop` with them.
- `redirect` and `handle_response` redirects with `{path}` or `{uri}` could lead
  to another site (`GET //evil.example/`): slashes and backslashes from the
  request at the start of `Location` become one `/`.
- `udp` servers accepted `https://` backends and pools with a `tls` table and
  sent the datagrams unencrypted. Both are now configuration errors, and such
  backends cannot be added live.
- A `SIGTERM`, `SIGHUP` or `SIGUSR2` that arrives as soon as the daemon starts to
  serve is handled. It killed the process at once, connections included, most
  often with `runtime = "per_core"`.
- `rxh adapt` puts `handle` blocks without a matcher last, keeps the order of
  `route` blocks, and orders servers by name.
- `rxh adapt` answers `403` for what it cannot convert (FastCGI, fixed pages)
  instead of sending it to the next route.
- `rxh adapt` maps `ssl_protocols TLSv1.3` to `tls_options.min_version`, converts
  `proxy_pass http://unix:/path`, and reports `try_files`, `ssl_ciphers`,
  `charset`, `http2 off` and `proxy_redirect`.
- A reload with a `udp` server, or onto a busy port, no longer stops all traffic
  until open connections end. UDP sockets are handed to the new configuration,
  and a busy port fails the reload at once.
- A failed reload keeps the backends added or removed live, and open HTTP/3
  connections.
- `rxh service` and `rxh pool` put the configuration file back when the daemon
  refuses the change. A daemon that does not answer in time is reported as
  "result unknown", not as a rejected reload.
- A container that asks for a busy port no longer blocks the routes of the
  others; its route is tried again every 5 seconds.
- `rxh upgrade` no longer drops provider routes while the new process lists them.
- `read_timeout` no longer cuts uploads in progress, on `http` and `tcp` servers.
- A `runtime = "per_core"` reload no longer cuts open WebSockets.
- Requests an `h2c` backend refuses with `GOAWAY` or `REFUSED_STREAM` are sent
  again instead of answered with `502`.
- The images build the dashboard from `crates/server/ui` in a `ui` stage
  (`oven/bun`), instead of embedding the `ui/dist` of the build context,
  which was stale when the sources had changed since its last build. The
  `node_modules` of the host are no longer sent to the build.
- The systemd service could not create the first user (`/auth/setup`
  failed with `/etc/rxh/rxh-data: Permission denied`), save from the
  dashboard (`/etc/rxh/rxh.toml.tmp: Permission denied`) or keep ACME
  certificates: `/etc/rxh` was read-only for its dynamic user.
- A listener that cannot bind names its address: `cannot listen on
  127.0.0.1:80: Permission denied`, with a hint about root and
  `CAP_NET_BIND_SERVICE` for ports below 1024, instead of `IO error:
  Permission denied`. A port already in use asks whether another server
  holds it; server listeners get the same hints as the admin API.
- With `[admin] tls`, plain HTTP gets a 308 to the same URL over HTTPS
  instead of a reset connection; plain HTTP sent to a TLS server gets
  `400 Client sent an HTTP request to an HTTPS server`.
- The admin API answers HEAD like GET, a method a route does not have with
  `405` and `Allow` (PATCH only where a section can be patched; HEAD on
  the OIDC routes starts no sign-in), a body over the limit with `413`, and
  `429` with `Retry-After`. A wrong setup code is `403 wrong setup code`.
  The redirects to the dashboard use a relative `Location`.
- Weighted round robin and traffic splits pick in O(backends): a weight of
  4000000000 aborted the daemon, and `rxh upstream add -w` could hang it.
  The turns of a drained or unhealthy backend are spread over the others
  by weight instead of going to its neighbour.
- HTTP and TCP retries go to a backend the request has not failed on yet,
  under every policy (`first`, hash and `cookie` included).
- PROXY protocol output keeps the client address when the client and
  listener families differ (IPv4-mapped IPv6) instead of sending
  `UNKNOWN`.
- An inline pool named like an upstream is an error instead of replacing
  it; `rxh upstream add/rm` edits pools written as inline tables.
- Durations are capped at 100 years, so huge `open_duration` and
  `try_interval` values no longer panic.
- A stale PID file no longer blocks `rxh start`; the daemon removes its PID
  file on exit. A replaced `[admin]` certificate is served without a
  reload.

### Security

- `basic_auth` limits the passwords compared at a time and the wrong ones of each
  client (`429`).
- The sticky cookie is `HttpOnly`.
- Errors about TOML files no longer quote the line or the value, which could be
  a token or a password, in the log, the CLI and the admin API.
- A user without the `admin` role can no longer send the masked secrets of a host
  (health check headers, cookie secrets) to another backend, port or path, or
  over weaker TLS: `403`.
- A user without the `admin` role can no longer create or edit a host whose names
  overlap those of a host they may not modify on the same address, including
  wildcards, `match` entries, hosts of the providers and HTTPS redirects: `403`.
- The admin API takes 64 connections per listener and closes unidentified ones
  first, gives a request body 30 seconds (`408`), cuts clients that stop reading,
  and pauses after a failed accept instead of using a whole CPU.
- `rxh adapt` no longer prints a configuration more open than its source without
  failing. It converts `basic_auth` with a matcher, `forward_auth`,
  `respond 403`, `client_auth` and `bind` from Caddy, and `allow`, `deny`,
  `auth_basic`, `ssl_verify_client`, `return 403` and `internal` from nginx.
  Requests whose access control has no equivalent get `403` and the command
  fails, unless `--allow-open` is given.
- `rxh start` keeps its PID file and log in `/run/rxh` (root) or
  `$XDG_RUNTIME_DIR/rxh`, in a directory only its user can write to, instead of
  `/tmp/rxh`. A daemon started by an older version is still found.
- `https://` backends without a `tls` table were sent plain text, credentials
  included, and their certificate was not checked. They now always get TLS: in
  named and inline pools, `tcp` servers, mirrors, health checks, backends added
  live and `srv` members. Health checks sent elsewhere with `health.port` or
  `health.upstream` use TLS too when the backend does.
- The response cache could give the response of one user to another. It now
  follows RFC 9111 for shared caches: requests with `Authorization` or on
  authenticated routes, `Vary`, `private`, `no-cache` and `no-store`.
- `uri`, `path` and `query` rules could be avoided with another spelling
  (`/%61dmin`, `//admin`, `/./admin`). They are now compared normalized;
  backends still get the original path.
- A client that sent a broken request body could take healthy backends out of
  rotation. It now gets `400`, and the backend counts no failure.
- `serde_json` 1.0.157 fixes RUSTSEC-2026-0649 (a `RawValue` read from a map
  skipped JSON validation), RUSTSEC-2026-0650 (deeply nested input could
  overflow the stack) and RUSTSEC-2026-0659 (a `bool` map key could give a
  non-UTF-8 error message). `serde` 1.0.230 and `pin-project-lite` 0.2.19
  replace yanked releases. The fuzz lockfile gets the same versions.
- The proxy closes request smuggling and spoofing gaps: an upgrade request
  with a body is `400`, a bad or conflicting `Host` is `400`, `Host` and
  `Content-Length` cannot be dropped through `Connection`, `Forwarded` and
  `X-Real-IP` from untrusted peers are not passed on, and
  `X-Forwarded-For` takes the right-most untrusted address.
- `GET /config` masks every secret (pool secrets, health-check headers, the
  cluster secret, catalog tokens), also when it comes from an `{env.}` or
  `{file.}` placeholder; a `***` sent back stands for the running secret.
- Admin answers carry `Cache-Control: no-store`,
  `X-Content-Type-Options: nosniff` and, over TLS except for `localhost`
  and IP addresses, `Strict-Transport-Security`.

## 0.3.0 (2026-11-23)

Caddy parity for HTTP routing, upstream transports, timeouts, observability,
the file server and automatic HTTPS, plus layer 4 routing. Configuration
files of 0.2.0 keep working, except for the stricter validation listed under
Changed.

### Added

- `[admin] tls = { cert, key }` for HTTPS on the admin listener (`"auto"` is
  rejected there), `[admin] users` naming the file of admin API accounts
  (default `"rxh-data/users.toml"`, relative to the directory of the
  configuration file), and `groups` on a `[[server]]`, the
  groups admin API roles grant permissions on. A non-loopback admin
  `listen` now accepts `tls` in place of `token`.
- `rxh.groups=web,customers` on a Docker container (label), a Consul or
  Nomad service (tag) or an etcd instance (`groups` key) sets the `groups`
  of its server, so the users whose roles grant View on one of them see
  the host in the admin API; the replicas of a pool merge their groups. An
  invalid group name ignores the container and reports it, like any bad
  label. Kubernetes hosts have no such option.
- The admin listener speaks TLS with `[admin] tls`: HTTPS and plain HTTP on
  one port, told apart by the first byte of the connection. Plain HTTP is
  answered only to connections from the machine itself, so the CLI works
  unchanged, and a connection has 10 seconds to send its first byte and
  finish the handshake. `POST /certificates/reload` reads the admin certificate again
  too, and a certificate file that cannot be read stops the start. A request
  without a token is local, and served, only when its connection comes from
  the machine (unix socket, loopback peer, or the machine calling its own
  address) besides the `Host` and `Origin` rule: headers alone no longer
  decide. On a `listen` that is not a loopback address nobody is trusted
  for where it connects from, since a port forwarder can make every client
  look like the machine: every caller needs the token or a session, the
  first user needs the setup code, the token or `rxh user add`, and the
  `rxh` commands need `token`. A connection to the admin API has 30
  seconds to send the head of each request.
- Accounts on the admin API: `POST /auth/login` signs a user of the users
  file in with a session cookie (`rxh_session`, `HttpOnly`,
  `SameSite=Strict`, `Secure` over HTTPS; 12 hours, in memory),
  `POST /auth/logout` ends it, `PUT /auth/password` changes one's own
  password and `GET /auth/session` says who the caller is. While no user
  exists `POST /auth/setup` creates the first administrator: for the token,
  for a request from the machine, or on a `tls` listener without a token
  with the setup code the daemon logs at start. Five failed sign-ins for a
  name from one address lock that pair for a minute and an address gets 10
  attempts a minute whatever the names (`429`; an IPv6 client is its /64),
  at most 4 passwords are checked at a time (the others wait up to 5
  seconds, and a wait that runs out is not a failure of the name), a user
  keeps at most 10 sessions, a cookie request that
  changes something needs an `Origin` equal to its `Host`, and sign-in,
  sign-out and setup refuse an `Origin` that is not their `Host`.
  The token and a request from the machine without a token stay
  administrators. Every route now passes one gate that refuses by default:
  a signed-in user without the `admin` role gets `403` on the admin routes.
- Managing accounts through the admin API, for administrators: `GET`,
  `POST /users`, `PUT`, `DELETE /users/{name}`, and `GET`, `POST /roles`,
  `PUT`, `DELETE /roles/{name}`. A refusal of the users file rules (the
  last administrator, a role in use, a taken or invalid name) is `409` with
  its reason, an unknown name `404`. Removing a user or setting its
  password ends its sessions, a role change applies to the next request,
  and every change is logged with who made it.
- `rxh user list|add|passwd|rm` edits the accounts of `[admin] users`
  directly, with or without a running daemon: the way back in when every
  password is lost. The first user added gets the `admin` role; passwords
  are asked twice without echo on a terminal, or read from standard input.
  A password changed outside the daemon (`rxh user passwd`, a hand edit)
  now ends the sessions of that user too. `rxh user` reads only `[admin]
  users` of the configuration file and replaces no placeholder, so it
  works without the environment of the service.
- A reload that changes any key of `[admin]` (not only `listen` and
  `token`) says in the log that the change waits for a restart.
- The dashboard signs in. It reads `GET /auth/session` first: where the
  caller is nobody it shows a sign-in form (name and password, or the admin
  token behind "Use the admin token"), and while no user exists the form
  that creates the first one, with the setup code where the daemon asks for
  it; an administrator of the machine or of the token can leave that form
  for later. A signed-in user has its name, "Change password" and "Sign
  out" in the header. Without the `admin` role the page shows the Overview
  and Hosts tabs only, without pools and certificates, and in Hosts what
  the permissions of each host allow: "New host" with a group to create in
  (the form starts in the first one), saving and the TOML view with
  `modify`, "Delete" with `delete`; a host that is only viewed opens as a
  read-only form. The hosts list has a Groups column. A `401` at any time
  brings the sign-in form over the page and keeps what is typed in an open
  form; a refused key of a save shows its path next to the form.
- The dashboard has a Users tab, for administrators: the users with a
  checkbox per role, "Set password" and "Remove", "New user"; the roles with
  their grants, "New role", "Edit" (a row per grant on a group or a host,
  whose name is offered from the servers of the files or typed, and View,
  Modify, Create, Delete: ticking one of the last three ticks View, Create
  is disabled on a host) and "Remove". A refusal of the daemon is shown next
  to its row or form, which keeps what was typed; removing, and taking
  `admin` from oneself, ask first. A local administrator whose cookie
  expired no longer keeps a sign-in form it cannot close, and the Overview
  no longer reports "Signed out." while the sign-in form is up.
- Grants on hosts: a signed-in user without the `admin` role now reads and
  changes the hosts its roles reach. `GET /config/files` gives it the
  servers it has `view` on, the names of the pools and the revision of each
  file (no text, no path, no section); `POST`, `PUT` and `DELETE
  /config/entities/server` need `create` on every group of a new host,
  `modify` or `delete` on an existing one, and the `admin` role to change a
  name or take one a grant names; `GET /status` and `GET /stats/history`
  show only the servers with `view` and no pool; `GET /schema` answers every
  signed-in user. A host without `view` answers `404` like one that does not
  exist, a stale revision `409` with a fixed text, and pools, sections and
  whole files stay for administrators. Each server entity of
  `GET /config/files` has `permissions`, what the caller may do with it.
  Such a user sets only the keys of a host that route or answer its
  traffic (matchers, `forward` and the routing of an inline pool,
  `redirect`, `rewrite`, headers, `cors`, `encode`, `rate_limit`, IP lists,
  `tls = "auto"`): any other key (`serve`, `error_pages`, `forward_auth`,
  health `hooks`, certificate files, `trusted_proxies`, `basic_auth`...)
  keeps the value it has in the file, and a change to one is `403` with the
  path of the key. It sets no `{env.NAME}` or `{file.PATH}` placeholder, no
  unix socket as a forward target, no `listen` address that is not listened
  on already, and a new host needs a `host`. A host whose table has a
  placeholder keeps its forward targets, so the value does not reach a
  backend the user chose.
- Documentation site (mdBook, `mdbook build docs`) with a guide per use
  case: HTTP load balancer, TLS gateway, Docker and layer 4 (TCP and UDP),
  next to the configuration reference. The `Docs` workflow builds it on
  every pull request and publishes it to GitHub Pages from `master`. The
  tests validate every configuration of the guides and check the links
  between pages.
- Hot binary upgrade on Linux: `rxh upgrade`, `SIGUSR2` or `POST /upgrade`
  make the daemon start its own command line again, which runs the binary
  now on disk, and hand it every listening socket (TCP, UDP, admin). The new
  process tells the old one when it serves; the old one then stops accepting
  and drains its connections, so no connection is refused. A new process
  that fails to start (broken configuration, bad binary) leaves the old one
  serving. `rxh start` daemons keep their PID file and log.
- `rxh validate` warns on standard error about deprecated keys and values,
  in the main file and in included files, naming the table and the
  replacement; the exit status stays 0. `docs/migration.md` sets the
  deprecation policy (old spellings keep working until the next major
  release), the upgrade steps and the table of deprecated keys.
- `rxh adapt FILE [--adapter caddyfile|nginx]` prints the RXH TOML of a
  Caddyfile or a simple nginx configuration: sites, reverse proxies with
  their load balancing and health checks, file servers, redirects, headers,
  basic auth, TLS files, `upstream` pools and `stream` servers. What has no
  equivalent is listed on standard error and as comments at the top of the
  output; the result is checked with RXH's own parser.
- `rxh fmt [--check] [FILE...]` rewrites configuration files in one layout
  (no indentation, one space around `=`, a blank line before each table,
  one newline at the end) keeping every comment; `--check` fails when a
  file needs formatting, for CI.
- `rxh schema` prints the JSON schema (draft 07) of the configuration file,
  also shipped as `docs/rxh.schema.json`: with a `#:schema` line, Taplo,
  Even Better TOML and Tombi complete keys, show their documentation and
  flag unknown keys and wrong values in the editor.
- Web UI at `GET /dashboard` on the admin API
  (`http://127.0.0.1:2019/dashboard` by default), embedded in the binary,
  without external resources. Five tabs: Overview (requests, errors and
  latency of the last hour, per pool and per server), Hosts, Pools,
  Certificates and Settings. Every key of the configuration has a form
  field generated from the JSON schema, with a "Form | TOML" switch; a save
  is written to the configuration file, validated, applied with a reload
  and rolled back when either fails, keeping the comments outside the
  table that changed. Backends can be drained, put in maintenance and made
  ready; reload, certificate reload, upgrade and stop have a control. With
  `[admin] token` the page and its two assets are served without the token
  and ask for it before reading any data. `/dashboard/` redirects to
  `/dashboard`. No certificate upload.
- Admin routes behind the page: `GET /schema`, `GET /stats/history` (one
  sample every 5 seconds, 720 kept, in memory; `?since=<unix seconds>`
  sends only the newer ones, which is what the page polls), `GET /config/files`,
  `PUT /config/files/{index}`, `POST /config/entities/{kind}`, and `PUT`
  and `DELETE /config/entities/{kind}/{key}`. Secrets are shown as `***`
  and a `***` sent back keeps the stored value.
- `rxh top`: requests per second, errors per second and error share,
  mean upstream latency, requests in flight and healthy backends of every
  pool, refreshed every `--interval` (1s) from `GET /metrics` until
  interrupted or for `--count` refreshes. New metrics behind it:
  `rxh_upstream_responses_total`, `rxh_upstream_server_errors_total` (5xx)
  and `rxh_upstream_response_seconds_total` (time to the response headers).
- Access log filters and sampling: `status` (codes or classes such as
  `"5xx"`) and `min_duration` in `[log]` always write the matching lines
  and drop the others; `sample_ratio` writes a random share of the lines no
  filter keeps (1 by default, 0 once a filter is set). Layer 4 connections
  are filtered by `min_duration` and sampled.
- OpenTelemetry tracing: a `[tracing]` table (`endpoint`, `service_name`,
  `sample_ratio`) sends one span per HTTP request to an OTLP/HTTP
  collector in JSON. The W3C `traceparent` of the caller is continued, or
  a trace is started, and backends receive a `traceparent` naming the span
  of rxh as their parent. JSON access lines gain `trace_id`.
- More layer 4 matchers in the `match` entries of `tcp` servers:
  `remote_ip` (client networks, the PROXY protocol source with
  `proxy_protocol_in`), `regexp` with `regexp_count` (a regular expression
  on the first bytes of the connection) and `protocol = "postgres"` (a
  PostgreSQL startup message or SSL, GSSAPI encryption or cancel request).
- Layer 4 subroutes: `subroute = [...]` instead of `forward` in a `match`
  entry of a `tcp` server nests a list of entries that is only tried on the
  connections the entry matches.
- gRPC health checks: `health = { grpc = true, grpc_service = "NAME" }` on
  a pool checks each backend with the gRPC health checking protocol
  (`grpc.health.v1.Health/Check` over HTTP/2) and keeps it in rotation
  while it answers `SERVING`.
- gRPC-Web: `grpc_web = true` on an `h2c` pool lets browsers call its gRPC
  backends. `application/grpc-web` and base64 `application/grpc-web-text`
  requests are sent on as gRPC, and the trailers of the response come back
  as the last frame of the body.
- Custom error pages: `error_pages = { "404" = "404.html", "5xx" =
  "50x.html" }` on an `http` server replaces the body of the error
  responses rxh answers itself (no matching route, IP lists, rate limits,
  basic auth, body size limits, `502`, `503` and `504` without a backend,
  file server errors). Status and headers are kept; backend responses are
  untouched. Pages are read at start and on reload.
- Retry budgets and hedged requests: `retry_budget = { percent = 20,
  min_retries = 3 }` on a pool bounds the requests retrying at the same
  time to a share of the requests in flight, so retries cannot multiply the
  load of failing backends. `hedge_delay = "100ms"` sends a retryable HTTP
  request that has no response headers after the delay to a second backend
  as well and uses the first response. Hedges count against the budget.
- Per backend connection limits with a queue: `max_connections` on a pool
  caps the requests in flight on each backend, and `queue_size` lets the
  requests over it wait up to `queue_timeout` (default 5s) for a free
  backend instead of getting `503` at once. `GET /pools` reports the
  requests waiting as `queued`.
- Consistent hashing with bounded loads and Maglev: on a pool with a hash
  policy, `hash_balance_factor = 125` keeps every backend at or below 125%
  of the average load by passing the keys of a busy backend on to the next
  one, and `hash_type = "maglev"` maps keys through a Maglev lookup table
  instead of rendezvous hashing.

- Drain and maintenance states: `rxh upstream drain web 10.0.0.1:80`,
  `rxh upstream maintenance` and `rxh upstream ready` (admin API
  `PUT /pools/{name}/upstreams/state`) take a backend out of rotation while
  requests in flight finish. A draining backend keeps its `cookie` sticky
  sessions; one in maintenance gets nothing. Kept across reloads, shown as
  `state` in `GET /pools` and in `rxh upstream list`.
- Slow start: `slow_start = "30s"` on a pool ramps the share of traffic of
  a backend up from nothing to full when it joins at runtime (admin API,
  DNS or service discovery) or comes back from active or passive health
  checks or an open circuit breaker. Applies to the non hash policies.
- Circuit breaker: `circuit_breaker = { error_ratio = 0.3, latency =
  "500ms" }` on a pool takes a backend out of rotation for `open_duration`
  when its share of failed requests, or of responses slower than `latency`,
  reaches a ratio within `window`. Afterwards one trial request decides
  whether it comes back. The admin API reports the state of each backend as
  `circuit`.
- Request mirroring: `mirror = { pool = "shadow", percent = 10 }` on a
  `forward` route sends a copy of the requests (a share of them with
  `percent`) to other pools in the background and drops their responses.
  Bodies are copied up to `max_body_size` (1 MiB by default).
- Traffic splitting for canary releases: `forward = [{ pool = "v1", weight
  = 90 }, { pool = "v2", weight = 10 }]` splits the requests of an `http`
  server, or the connections of a `tcp` server, between named pools by
  weight. A pool whose members are all down gives its share to the others.
- Release packages built by the `Release` workflow on `v*` tags and attached
  to the GitHub release: static musl archives for x86_64 and aarch64 Linux,
  macOS archives, `.deb` and `.rpm` packages (nfpm), the `rxh-bin` AUR
  `PKGBUILD` and a Homebrew formula, with `SHA256SUMS`. Packages install the
  binary in `/usr/bin`, the systemd units, man pages, shell completions and a
  default `/etc/rxh/rxh.toml` that only runs the admin API. The AUR package
  and a Homebrew tap are updated for releases when their credentials are set
  in the repository.
- Official container images for linux/amd64 and linux/arm64, published on
  GHCR (and Docker Hub when configured) by the `Images` workflow on release
  tags: `latest`/`0.x`/`0.x.y` on Debian slim, `-alpine` with a static musl
  binary and `-distroless`. They run `rxh run` as UID 65532 with
  `RXH_CONFIG=/etc/rxh/rxh.toml` and `/var/lib/rxh` as working directory;
  pre-releases never move the floating tags.
- Docker provider: with a `[docker]` table (`endpoint`, `listen`) the daemon
  routes to the running containers labelled `rxh.enable=true`. `rxh.http.host`
  and `rxh.http.port` make an HTTP route, `rxh.tcp.listen` and `rxh.tcp.port`
  a TCP server, `rxh.pool` groups replicas and `rxh.policy` picks the load
  balancing policy. Docker events are followed live: containers join and
  leave their pool as they start and die, and the listeners are swapped
  without dropping connections only when the routes themselves change. A
  container with wrong labels is ignored and reported; an unreachable Docker
  keeps the last routes and is retried.
- Podman and Docker Swarm providers: `[docker] provider = "podman"` follows
  the Docker compatible API of Podman (default endpoint
  `unix:///run/podman/podman.sock`) and reaches containers at the host port
  they publish, which rootless containers need. `provider = "swarm"` routes
  to the running tasks of the services labelled `rxh.enable=true`, with the
  labels of their service, polled every `[docker] refresh` (default 15s).
- Consul, etcd and Nomad providers: `[consul]`, `[etcd]` and `[nomad]`
  tables (`endpoint`, `listen`, `refresh`, plus `token` for Consul and
  Nomad and `prefix` for etcd) route to the instances of a service catalog,
  listed every `refresh` (default 15s), with the `rxh.*` options of the
  Docker labels. Consul: services tagged `rxh.enable=true`, instances whose
  health checks pass, options from `rxh.KEY=VALUE` tags. Nomad: services
  tagged `rxh.enable=true` in every namespace. etcd: keys
  `PREFIX/SERVICE/INSTANCE/OPTION` read through the v3 JSON gateway. An
  unreachable catalog keeps its last routes; a pool belongs to one provider.
- Kubernetes provider, first cut: a `[kubernetes]` table (`endpoint`,
  `token`, `ingress_class`, `listen`, `refresh`) routes the hosts of the
  Ingresses and of the Gateway API HTTPRoutes to the ready endpoints of
  their Services, one pool per Service port, listed every `refresh` (default
  15s). The API is reached over plain HTTP (`kubectl proxy` by default).
  Only whole hosts are routed: path rules, HTTPRoute matches, filters and
  traffic splitting are reported and left out; Gateways, TLS Secrets and
  status updates are not handled yet (see `docs/configuration.md`).
- systemd integration: `rxh run` reports readiness, reloads (with the
  failure reason in `STATUS=`) and shutdown over `NOTIFY_SOCKET`, and takes
  socket-activated listeners from `LISTEN_FDS`, matched to `listen` and
  `[admin] listen` by address and kept across reloads.
  `dist/rxh.service` is now `Type=notify-reload`; `dist/rxh.socket` is a
  socket activation example.
- `rxh completions SHELL` prints the completion script for bash, zsh, fish,
  elvish or PowerShell, and `rxh man` prints the rxh(1) man page
  (`rxh man --dir DIR` writes `rxh.1` and one `rxh-COMMAND.1` page per
  command and subcommand), both generated from the command line definition.
- `{env.NAME}` and `{file.PATH}` placeholders in any string value of the
  configuration file and its included files: the environment variable, or
  the contents of the file without trailing newlines (relative to the
  directory of the file that names it), so tokens, passwords and addresses
  stay out of the configuration. Replaced at startup and on every reload;
  an unset variable or an unreadable file is a configuration error. Keys,
  numbers and booleans are not replaced, and `POST /load` uploads are taken
  as sent.
- `POST /load` on the admin API runs the configuration sent in the body,
  TOML or JSON (what `GET /config` prints loads again), with the validation
  and rollback of a reload. `PATCH /config/upstream/{name}` and
  `PATCH /config/server/{name or index}` merge a JSON merge patch (RFC 7396,
  JSON or TOML) into one pool or server. Neither writes the configuration
  file: the next reload or restart goes back to it. `[admin]` of an upload
  is ignored, `include` is rejected, and `***` secrets keep their running
  value. `POST /load` without a body still reloads the file.
- `watch = true`: the daemon reloads when the configuration file or one of
  its included files changes (added and removed include matches too), with
  the validation and rollback of `rxh reload`. Contents are polled every
  500 ms and a change is applied once it stayed the same for one poll.
- `[admin] listen = "unix//run/rxh/admin.sock"`: the admin API on a unix
  socket only the daemon's user can open (mode `0600`, stale sockets
  replaced, removed on shutdown). `rxh --admin unix//path` and `RXH_ADMIN`
  accept the same form.
- `[admin] token`: every admin request must carry `Authorization: Bearer
  <token>` (`401` otherwise), which allows a non-loopback `listen` for
  remote administration. The CLI sends `--admin-token` / `RXH_ADMIN_TOKEN`,
  or the token of its configuration file; `GET /config` shows it as `***`.
- `security_headers = "basic" | "strict" | "off"` on `http` servers and on
  their `match` entries: presets of `X-Content-Type-Options`,
  `X-Frame-Options`, `Referrer-Policy`, HSTS (TLS servers only) and, with
  `strict`, a same-origin `Content-Security-Policy`,
  `Cross-Origin-Opener-Policy` and `Permissions-Policy`. Headers the
  response already has are kept.
- `cors = { origins, methods, headers, expose_headers, credentials,
  max_age }` on `http` servers and on their `match` entries: RXH answers
  preflights itself (`204`, before authentication) and sets the
  `Access-Control-*` headers of allowed origins, exact or
  `https://*.example.com`, replacing the backend's.
- `basic_auth = { users, realm }` on `http` servers and on their `match`
  entries: HTTP Basic authentication against bcrypt password hashes, `401`
  with `WWW-Authenticate` for everybody else. `rxh hash-password` hashes a
  password read from standard input.
- `forward_auth = { url, copy_headers, timeout }` on `http` servers and on
  their `match` entries: an external service (Authelia, Authentik,
  oauth2-proxy) gets the head of each request with `X-Forwarded-Method`,
  `-Proto`, `-Host`, `-Uri` and `-For`; a `2xx` answer lets the request
  through with the `copy_headers` of the answer, any other answer goes to
  the client. `502` or `504` when the service fails.
- `rate_limit = { rate, per, burst, key }` on `http` servers and on their
  `match` entries: a token bucket of `burst` requests refilled with `rate`
  requests every `per`, for each client IP or each value of a request header
  (`key = "header:X-Api-Key"`). Requests over the limit get
  `429 Too Many Requests` with `Retry-After`.
- `max_connections_per_ip` on `http` and `tcp` servers: connections of a
  client IP over the limit are closed on accept.
- `ip_allow` and `ip_deny` on servers (`http`, `tcp`, `udp`) and on the
  `match` entries of `http` servers: lists of CIDR ranges or addresses of
  the clients accepted and rejected, a deny winning over an allow. HTTP uses
  the client IP from `X-Forwarded-For` of `trusted_proxies` and answers
  `403`; `tcp` closes the connection, `udp` drops the datagram.
- Certificate files (`tls = { cert, key }`) are read again when their
  contents change, checked every 5 seconds, and served to new handshakes
  without a restart or reload. A pair that fails to load keeps the previous
  certificate.
- `rxh cert list [--json]` (`GET /certificates`): the certificates of every
  TLS listener, file and ACME ones, with names, expiry date, days left,
  source file and OCSP staple, soonest expiry first. `rxh cert reload`
  (`POST /certificates/reload`) reads every certificate file now.
- `tls_options = { min_version, cipher_suites, curves, ocsp_stapling }` on
  servers with `tls`: the lowest TLS version accepted (`"1.2"`, the default,
  or `"1.3"`), the cipher suites offered (IANA names) and the key exchange
  groups offered (`X25519MLKEM768`, `X25519`, `secp256r1`, `secp384r1`).
- OCSP stapling, on by default on every TLS listener
  (`tls_options = { ocsp_stapling = false }` turns it off): certificates
  that name an OCSP responder get its answer stapled to the handshake,
  fetched in the background and refreshed halfway through its validity.
- `client_auth = { mode, ca, header }` on servers with `tls`: mutual TLS with
  the four Traefik modes, `"request"`, `"require"`, `"verify_if_given"` and
  `"require_and_verify"` (default). `ca` lists the PEM files of the
  authorities that sign client certificates. On `http` servers `header`
  names a request header that carries the subject of the verified client
  certificate to the backends; a value sent by the client is dropped.
- `[acme] challenge = "dns-01"` with the `[acme.dns]` table (`provider`
  `"cloudflare"`, `"route53"` or `"rfc2136"`, their credentials, `zone_id`,
  `api_url`, `propagation_wait`): `tls = "auto"` certificates validated with
  the ACME DNS-01 challenge through a TXT record at the DNS provider, with
  no open port. It allows wildcard names (`host = "*.example.com"`) on
  `tls = "auto"` servers, stored as `wildcard_.example.com`. The admin API
  shows the provider secrets as `***`.
- `[acme] challenge = "tls-alpn-01"` (default `"http-01"`): `tls = "auto"`
  certificates validated with the ACME TLS-ALPN-01 challenge, answered by
  the TLS listener itself on port 443, so no plain HTTP port is needed.
- Criterion micro benchmarks of `Pool::select` for every load balancing
  policy with 4 and 64 backends: `cargo bench -p rxh-core --bench policies`.
  `cargo test` runs each once as a check.
- Benchmark history: `crates/bench/release.sh` runs `rxh-bench --docker` for
  a release and keeps the JSON in `docs/bench/history`, and
  `rxh-bench --history DIR` renders rxh's numbers across releases with
  regressions of more than 10% marked. Seeded with the 0.2.0 run.
- `runtime = "per_core"` (top level, default `"shared"`): one single-threaded
  runtime per CPU, each with its own `SO_REUSEPORT` listeners and upstream
  connections, instead of one work-stealing runtime. In the `throughput`
  scenario it serves 3% to 96% more requests per second (24% more on 32
  CPUs with 32 connections) at a lower p99: docs/profiling.md.
- `http2_conns_per_host` on a pool: number of HTTP/2 connections kept open
  to each backend with `h2c` (default `1`, as before). Requests use them in
  turn and closed ones are replaced.
- `rxh-bench` scenarios `tls` (HTTPS termination), `http2` (HTTP/2 clients
  over TLS), `large-body` (1 MiB echoed bodies), `websocket`, `udp`, `idle`
  (load next to thousands of idle keep-alive connections) and `memory` (proxy
  RSS per idle connection), and the `--idle-connections` flag. They run on
  rxh, Caddy, NGINX and Traefik.
- Request matchers on routes: `host` (exact or `*.wildcard`, also server
  wide), Caddy style `path` patterns, `method`, `header`, `query` and
  `remote_ip`, ANDed with the `uri` prefix. `rxh service add --host`.
- Virtual hosts: several `http` servers may share a `listen` address (one
  socket, routes tried in order, each keeping its own settings), with TLS
  certificates picked by SNI against `host`.
- Upstream transports: `https://` backends with a pool `tls` table
  (`server_name`, `insecure_skip_verify`, `ca`, `client_cert`/`client_key`),
  `unix//path` backends for HTTP, TCP and health checks.
- Dynamic upstreams: `[upstream.NAME.dynamic]` fills a pool from DNS `A`/`AAAA`
  or `SRV` records and refreshes it, keeping the health and counters of
  unchanged members.
- Timeouts: upstream `response_header_timeout` (`504`), `read_timeout` and
  `write_timeout`; server `read_header_timeout`, `idle_timeout` (also for
  `tcp` connections) and `stream_timeout` (tunnels and `tcp` connections).
- Observability: Prometheus `GET /metrics` on the admin API, and a `[log]`
  table for text or JSON access logs to stdout, stderr or a file; every TCP
  and UDP connection writes one record with its byte counts.
- `retry_match = { method, status }`: methods retried after a failed round
  trip and response statuses retried on another backend. `fallback` accepts
  a nested table with its own `key`, `choose`, `secret` and `fallback`.
- Header rules gain `add`, prefix wildcard `remove` (`x-internal-*`) and regex
  `replace`, applied in the order remove, replace, set, add.
- File server: `serve` takes a table (`root`, `browse`, `index`, `hide`,
  `precompressed`); files stream with `Content-Length`, `Last-Modified`, weak
  `ETag` and `Accept-Ranges`, conditional requests get `304`, single ranges
  `206`/`416`, and precompressed `.zst`/`.br`/`.gz` files are served when the
  client accepts them.
- `encode = ["zstd", "br", "gzip"]` on a route compresses file and proxied
  responses on the fly.
- `include` globs split `upstream` and `server` tables over several files;
  reloads re-read them and CLI edits change the file that defines the pool or
  service (`--file` for new ones). `rxh config show [--json]` prints the
  effective configuration.
- Quick commands without a configuration file: `rxh file-server` and
  `rxh reverse-proxy`.
- Layer 4 routing: `tcp` servers take `match` entries with `sni`, `alpn`,
  `protocol` (`tls`, `http`, `ssh`) and `http_host`, read within
  `match_timeout` and replayed to the backend (TLS passthrough by SNI).
- PROXY protocol output on `http` servers: `proxy_protocol = "v1"` or `"v2"`
  sends a PROXY header with the client address on every new connection to a
  backend, like on `tcp` servers. Upstream keep-alive connections are then
  kept per client connection. Rejected with `h2c` pools.
- PROXY protocol input: `proxy_protocol_in = true` on `http` and `tcp`
  servers, limited to `trusted_proxies` when set; the source address is the
  client address everywhere.
- Automatic HTTPS: `tls = "auto"` obtains and renews certificates for the
  server's `host` names from an ACME CA with HTTP-01 (`[acme]` with `email`,
  `ca`, `ca_root`, `storage`, `renew_before`, `http_port`), stored per CA and
  swapped in without a restart.
- `rewrite = "/v2{path}"` on a route changes the URI that is forwarded or
  served (the query is kept unless the rewrite has one) and
  `request.method` changes the method. Placeholders: `{host}`, `{path}`,
  `{query}`, `{uri}`.
- `handle_response` on `forward` routes, for upstream responses matched by
  `status` and `header`: `replace_status` and `copy_response` keep the
  response (with another status), `serve` (with `rewrite`) and `redirect`
  answer with a file or a redirect instead. `{status}` and `{header.NAME}`
  placeholders allow error pages per status and `X-Accel-Redirect`.
- `redirect = "target"` or `{ to, status }` as a route action next to
  `forward` and `serve`: answers `302` (or `301`, `303`, `307`, `308`) with
  the same placeholders in `Location`.
- `max_conns_per_host` on a pool caps the HTTP/1.1 connections to each
  backend; requests over the limit wait for a free connection.
- `request_buffers` and `response_buffers` on a pool read up to that many
  bytes of a body before passing it on; a body that fits is sent with a
  `Content-Length`. Sizes are bytes or strings like `"64KiB"` and `"10MB"`.
- `request.max_body_size` on a route answers `413 Content Too Large` to
  larger request bodies, before dialing when `Content-Length` says so.
- HTTP to HTTPS redirect: `https_redirect = true` on a TLS `http` server
  answers plain requests for its `host` names on `[acme] http_port` with
  `308` to `https://{host}{uri}`. On by default with `tls = "auto"`.
- `flush_interval` on a pool writes responses with a `Content-Length` to
  the client in batches collected for that long; server-sent events and
  streams of unknown length are still written at once.
- `stream_close_delay` on an `http` server closes upgraded tunnels
  (WebSockets) that long after the listener stops on a reload or shutdown;
  unset keeps them open as before.
- Health event hooks: `[upstream.NAME.health.hooks]` runs a `command`
  (event in `RXH_EVENT`, `RXH_POOL`, `RXH_UPSTREAM`, `RXH_REASON`) and posts
  JSON to a `webhook` when active checks mark a backend `healthy` or
  `unhealthy`, in event order and without delaying the checks.
- Tests: `crates/util` (`rxh-test-util`, not published) with `FlakyBackend`, a
  backend that refuses connections, accepts then closes them, delays its
  response head or truncates its body.
- Tests: property tests (`proptest`) of the load balancing policies in
  `crates/core/tests/policy_properties.rs`: weighted round robin picks each
  backend exactly its weight per cycle, hash policies only move the keys of
  a backend that is removed or marked down (and give them back when it
  returns), and no policy, fallback or cookie ever picks a backend that is
  down, failed or full.
- CI: a `coverage` job runs `cargo llvm-cov --fail-under-lines 85` over the
  workspace without `crates/bench` and fails below 85% line coverage.
- Fuzzing with `cargo fuzz` (`fuzz/`, see `docs/fuzzing.md`): targets for the
  configuration parser, the PROXY protocol parser and writer, the host and
  path matchers, layer 4 protocol sniffing and the response cache keys. A
  `fuzz` CI job runs each target for 60 seconds.
- CI: a `bench-gate` job runs `rxh-bench --quick` and fails when RXH fails
  or cannot run a scenario. Caddy runs alongside for information only.
- `docs/profiling.md`: CPU flame graphs, system call and allocation counts of
  the HTTP hot path, with the scripts to reproduce them (`docs/profiling/`).
  No runtime change.
- `SECURITY.md`: supported versions, private reporting through GitHub
  security advisories, scope. An `Audit` workflow runs `cargo audit` and
  `cargo deny` (policy in `deny.toml`: advisories, licenses, bans, sources)
  on every push, pull request and daily.
- Zero copy for `tcp` servers on Linux: connections with plain TCP on both
  sides (no TLS termination, no upstream TLS, `host:port` backends) are
  relayed with `splice(2)`, so the bytes stay in the kernel. Other
  connections and other systems keep the buffered copy. No configuration.
- HTTP/3 (QUIC): every `http` server with `tls` answers HTTP/3 on the UDP
  port of its `listen` addresses, and adds `Alt-Svc: h3=":<port>"; ma=86400`
  to responses over HTTP/1.1 and HTTP/2. New server key `http3`: unset is
  on, `true` makes a UDP port that cannot be bound a start error, `false`
  turns it off. Open the UDP port in the firewall. Not over HTTP/3:
  WebSockets and other upgrades, 0-RTT, HTTP/3 to backends. Reloads keep the
  UDP socket and drain open connections with a GOAWAY. `rxh upgrade` closes
  QUIC connections at once and the new process binds the UDP port itself;
  HTTP/3 requests in flight fail, and with systemd socket activation the new
  process runs without HTTP/3. A `Content-Length` that is not one valid
  length is answered `400`, and a body that does not match it resets the
  stream with `H3_MESSAGE_ERROR` without completing the backend request.
  Flow control holds at most 1 MiB per request stream and 8 MiB per
  connection. `idle_timeout` closes connections without requests in flight,
  as over TCP; RXH sends a QUIC PING every 10 s and drops silent clients
  after 30 s. With `max_connections_per_ip`, new QUIC clients get a Retry
  first. Servers sharing a listen address must agree on `http3`, and
  `http3 = true` on the UDP port of a `udp` server is a validation error.
  See [HTTP/3](docs/configuration.md#http3).
- `[admin] public_url` and `[admin.oidc]` (`issuer`, `client_id`,
  `client_secret`, `scopes`, `groups_claim`, `name_claim`, `roles`), the
  settings of sign-in through an OpenID Connect provider, read and checked
  at start: `https` URLs (or `http` on loopback), `openid` among the
  scopes, valid role names, `public_url` set, and `tls` or a loopback or
  unix socket `listen`. `client_secret` is shown as `***` like the other
  secrets. `issuer` is kept as it is written, a trailing `/` included,
  since the `iss` of the provider has to equal it; `issuer` and
  `public_url` with a user or a password in them are rejected. See
  [OpenID Connect](docs/configuration.md#openid-connect).
- Sign-in through an OpenID Connect provider: `GET /auth/oidc/login` sends
  the browser to the provider (authorization code flow with PKCE `S256`,
  `state`, `nonce`, and a cookie that ties the flow to the browser that
  started it), and `GET /auth/oidc/callback` exchanges the code, checks
  `iss`, `aud` (and `azp`), `exp` and `nonce` of the ID token, gives the
  roles `[admin.oidc] roles` maps the groups of the user to, and starts a
  12 hour session. A user without a mapped role is refused with a page that
  names it and its groups. Every request to the provider has 10 seconds and
  1 MiB, goes over TLS (plain HTTP on a loopback address only) and follows
  no redirect; `[admin.oidc] ca` names a PEM file of root certificates for
  a provider behind a private authority. Starting a flow counts against
  the 10 sign-in attempts a minute of a client address. A user of the provider is not the local user of the same name:
  it has only its mapped roles and no password here (`PUT /auth/password`
  answers `403`). `GET /auth/session` gains `oidc_issuer` and `local`. See
  [Signing in through a provider](docs/configuration.md#signing-in-through-a-provider).
- The dashboard offers the provider: "Sign in with" the host of the
  issuer on the sign-in form, no "Change password" for a user of the
  provider, and a note in the Users tab that those users are not listed.
  Over plain HTTP where no password is taken, the sign-in form says to
  open the page over https, with the link, instead of a form that would be
  refused (only where the listener has `tls`: without it there is no https
  to open); `GET /auth/session` says `setup_needs_code: true` there too.
- Documentation of sign-in through a provider: a worked example for a
  self-hosted provider (confidential client, redirect URI, a `groups`
  claim, `ca` for a private authority) and what is not there (one
  provider, no check of the ID token's signature and why, no single
  sign-out, no refresh, roles of sign-in time for 12 hours). The admin
  section says that `kubectl port-forward` reaches a loopback listener
  without a token as an administrator, and that a token sent to `http://`
  through a forwarder that crosses the network travels in clear.
- `GET /auth/oidc/login` refuses what the page of another site makes a
  browser send (`Sec-Fetch-Site: cross-site`, or a `Sec-Fetch-Dest` other
  than `document`) with `403`, before it counts as a sign-in attempt or
  starts a flow: another site could spend the 10 attempts a minute of the
  address, passwords included. An `http://` `public_url`
  with a `listen` that is not loopback or a unix socket is a validation
  error: use `https://`. The log names a user of the provider as
  `"name" (oidc)`, escaped, in the sign-out line too.

### Deprecated

- `connections` on `[[server]]`: use `max_connections`.
- `algorithm` on pools: use `policy`.
- The policy values `WRR` and `wrr`: use `weighted_round_robin`.

### Changed

- The daemon's log line with the setup code says `to create the first one
  over HTTPS use the setup code`, no longer "from another machine": on a
  listener that is not loopback the machine itself needs the code too.
- On an admin listener with `tls` and without `token`, a request from
  another machine is no longer refused with `403` on every route: the
  dashboard and the `/auth` routes answer it, so that people can sign in,
  and every other route answers `401` until they have.
- Without `[admin] token`, the admin API on a unix socket now refuses with
  `403` a request whose `Host` is not `localhost`, `127.0.0.1` or `::1`, as
  the TCP listener already did: once the socket is forwarded to a local
  port (`ssh -L 2019:/run/rxh/admin.sock host`) any web page could reach it
  and, with the routes that save the configuration, add a server. On both
  listeners `Origin` must now be the `Host` of the request, port included,
  so a page served on another local port (`http://localhost:3000`) is
  refused too. The CLI is not affected; a script that talks to the socket
  with another name (`curl --unix-socket ... http://rxh/status`) must use
  `http://localhost/`. With a token nothing changes.
- `rxh_upstream_failures_total` counts requests and connections that failed
  without a response only. Responses that passive health checks treat as
  failures (`unhealthy_status`, `unhealthy_latency`) are no longer added to
  it; 5xx responses are in `rxh_upstream_server_errors_total`.
- The commands that edit the configuration files (`rxh upstream add`,
  `rxh pool add`, `rxh service add`, ...) and the saves of the web UI keep
  the mode of the file they rewrite, and create a file that did not exist
  with mode `0600` instead of the mode the umask gave (usually `0644`). The
  owner is kept only when the process may `chown`. A configuration file
  created by `rxh` run as root is therefore not readable by a daemon
  running as another user until it is given to it (`chown`, or `chmod 640`
  with its group).
- `GET /dashboard` is the web UI and no longer the read only page; with
  `[admin] token`, `/dashboard/app.js` and `/dashboard/app.css` are served
  without the token too.
- `[admin] listen` on an address outside loopback is rejected unless
  `[admin] token` is set; it used to serve the admin API to the network
  without authentication.

- A proxied HTTP request makes 26 allocator calls instead of 84. The
  forwarding headers and the text access line are written into buffers kept
  per thread, values that never change (`Via`, `Server`, the peer IP) are
  built once and shared, the request head is copied for a retry only when
  one is possible, and backend addresses and host names are no longer copied
  for every request. The `throughput` scenario of `rxh-bench` serves 7% more
  requests per second (227 800 to 243 800). Headers sent to backends and
  clients, and log lines, are unchanged. Numbers in
  [docs/profiling.md](docs/profiling.md#after-fewer-allocations).

- `rxh-bench` exits with 1 only when rxh fails a scenario or cannot run it
  (`n/a`); failures of Caddy, NGINX and Traefik are reported but no longer
  change the exit code.

- Response cache keys carry the length of the pool name and of the `Host`
  header. Joined with `|`, a request with `Host: h|/a` for `/b` and one with
  `Host: h` for `/a|/b` shared an entry, so a client could plant a response
  for another host and path (found by the `cache_key` fuzz target).
- `proxy_protocol` on a `tcp` server with TLS backends sends the header
  before the TLS handshake, as the PROXY protocol requires, instead of inside
  the TLS session. A backend that refuses the header now counts as a failed
  dial and is retried on another backend.
- Servers with `tls = "auto"` now listen on `[acme] http_port` (their own
  addresses with that port) all the time, to redirect to HTTPS and answer
  challenges, instead of opening a challenge-only listener on `0.0.0.0`
  while issuing. Starting fails if the port cannot be bound; set
  `https_redirect = false` for the previous behaviour.

- `read_header_timeout` now also bounds the TLS handshake and the time to the
  first complete request of a connection, HTTP/2 included. When unset, TLS
  handshakes get 10 seconds and the first request head 30 seconds, so
  clients that connect and send nothing no longer hold a connection slot.
- `try_duration` also bounds round-trip and status retries, and round-trip
  retries wait `try_interval` between attempts, like dial retries.
- File routes answer methods other than `GET` and `HEAD` with `405`.
- `tls` is an enum in the configuration model (`{ cert, key }` or `"auto"`);
  existing TOML files are unaffected.
- Stricter validation, so `rxh validate` rejects what the daemon would:
  - HTTP request matchers on `tcp` and `udp` servers, and `rewrite`,
    `request`, `response`, `encode` and `cache` on them;
  - `host` on `udp` servers;
  - two servers with the same `name`;
  - a TLS server without `host` that is not the first on a shared address
    (its certificate would never be served);
  - an invalid `health.body` regex and a backend listed twice in one pool.
- Rust 1.100 toolchain (`rust-toolchain.toml`) and the latest dependency
  releases; the file server's HTML assets are embedded without a minifying
  build step.
- Dropped the unmaintained `daemonize` (RUSTSEC-2025-0069) and
  `rustls-pemfile` (RUSTSEC-2025-0134) crates. PEM files are read with
  `rustls-pki-types`; `rxh start` forks with `libc` directly.
- `rxh start` locks the PID file before forking: a second daemon with the
  same PID file now fails in the foreground ("is locked, is rxh already
  running?") instead of exiting silently in the background, and the PID file
  is written before `rxh start` returns.

### Fixed

- The commands that edit the configuration files and the saves of the web
  UI sync the new text to disk before it takes the name of the file, so a
  power loss right after a save cannot leave an empty configuration file.
  A configuration file that is a symbolic link stays a link and the file
  it points to is the one rewritten; the link used to be replaced by a
  regular file, leaving the real file with the old text.
- A configuration file that cannot be written (a read-only directory, for
  instance) is reported as such by the commands that edit the files and by
  the saves of the web UI: "the configuration file /etc/rxh/rxh.toml cannot
  be written, nothing was changed: ...". The message used to start with
  "the change would break the configuration" and to end with "rollback
  failed, check these files by hand", although nothing had been written.
- An HTTP/3 request carrying `Connection: upgrade` and `Upgrade` no longer
  asks the backend for the upgrade: the fields are dropped, as HTTP/3 has
  no upgrades.
- Reloading a configuration with a UDP server could fail with "Address
  already in use" and keep the old configuration: the stopped listener
  reported its shutdown while its sessions still held the socket. The
  sessions now end before the listener reports that it has stopped.
- Documentation: the container images and the systemd unit cannot write
  next to the configuration, where the ACME storage and the users file go
  by default (`/etc/rxh/rxh-data`); the container docs said the ACME
  storage landed in `/var/lib/rxh`. The Docker guide, the reference and
  the `Dockerfile` now say to set `[acme] storage` and `[admin] users` to
  `/var/lib/rxh`, and the reference gives the systemd drop-in
  (`StateDirectory=rxh`). The reference has an "Accounts and permissions,
  step by step" section with what is not there yet and the known limits.

### Security

- Without `[admin] token` the proxy no longer connects to the admin API of
  its own process. A request from the machine is an administrator there, so
  a forward target, pool member, health check, mirror, `forward_auth`,
  webhook or tracing endpoint that led to the admin API (its `listen`
  address, a loopback address or a name resolving to one with the admin
  port, an address of the machine when the API listens on `0.0.0.0` or
  `::`, or the admin unix socket under any name) gave administrator access
  to whoever reached that host. Such a connection is now refused like one
  the backend refuses (`502`, failed member) and logged once a minute at
  most. With a `token` nothing changes: the admin API can still be
  published through a host.
- `rxh config show` masks `[admin] token`, the `client_secret` of
  `[admin.oidc]` and the DNS provider credentials as `***` also when it
  reads the files because no daemon answers. It printed them as written
  there.

## 0.2.0 (unreleased)

RXH grows from an HTTP reverse proxy into a general reverse proxy and load
balancer with Caddy level load balancing.

### Added

- `http2_conns_per_host` on a pool: number of HTTP/2 connections kept open
  to each backend with `h2c` (default `1`, as before). Requests use them in
  turn and closed ones are replaced.
- Layer 4 proxying: `protocol = "tcp"` (with TLS termination and PROXY
  protocol v1/v2) and `protocol = "udp"` (per client sessions).
- Named load balancing pools (`[upstream.NAME]`, `forward = "@NAME"`).
- All Caddy load balancing policies: `random`, `random_choose`, `first`,
  `round_robin`, `weighted_round_robin`, `least_conn`, `ip_hash`,
  `client_ip_hash`, `uri_hash`, `query`, `header`, `cookie`, with `fallback`.
- Retries (`retries`, `try_duration`, `try_interval`), active HTTP/TCP health
  checks and passive health checks.
- Keep-alive connection pool to backends and optional h2c.
- `X-Forwarded-For/Proto/Host` with `trusted_proxies`, hop-by-hop header
  removal, quoted RFC 7239 `Forwarded` values.
- Admin API on `127.0.0.1:2019` and the `rxh` CLI: `run`, `start`, `stop`,
  `reload`, `status`, `validate`, `upstream`, `pool`, `service`, `policies`.
- Zero downtime reloads with `SO_REUSEPORT`; invalid files are rejected.
- `grace_period`, closing of idle keep-alive connections on shutdown.
- `rxh-bench`, a correctness and performance comparison against Caddy.
- [PARITY.md](PARITY.md), tracking feature parity with Caddy.

### Changed

- The project is a Cargo workspace: `rxh-core`, `rxh-server`, `rxh-cli`,
  `rxh-bench`. Builds and tests on stable Rust.
- The default policy is smooth weighted round robin (interleaved instead of
  blocks).
- CLI: `--daemon`, `--kill-daemon` and `--reload-config` became `rxh start`,
  `rxh stop` and `rxh reload`.
- TLS listeners negotiate HTTP/2 through ALPN.
- HTML escaping of file names and paths in the directory listing.
