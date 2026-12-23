# Tasks: bugs and improvements found on 2026-12-22

Result of testing RXH 0.3.0 (commit `ed00103`) as a black box and by reading
the code. Each task is written for one agent to take on its own.

`cargo fmt --check`, `clippy -D warnings`, `cargo test --workspace` and
`rxh-bench --quick --no-caddy` all passed on that commit: **the existing tests
catch none of what follows**.

## Rules for the agent

1. Take one task (or one group that says "do together"). Read `CLAUDE.md` first.
2. Reproduce the problem before changing code. If it does not reproduce, write
   that under the task and stop.
3. Write a regression test that fails before the fix. Then fix the root cause,
   not only the reported path: look for the other callers.
4. Line numbers are from `ed00103`. Search for the symbol if they moved.
5. "Do" is a proposal. Choose something better if you find it, and say why.
6. Pass the three checks of `CLAUDE.md`, repeat the reproduction with the real
   binary, and update the docs listed there.
7. Tick the box here. Leave the changes uncommitted unless told otherwise.
8. A task marked **Decision** changes a default or a public behaviour. Ask the
   maintainer before you implement it.

**Priority.** P0: security hole or full outage in a normal setup. P1: serious
failure in a plausible setup. P2: wrong behaviour with limited impact. P3:
minor or polish.

**Evidence.** `[run]` reproduced and checked in the main session. `[audit]`
reproduced once by an audit agent, not repeated. `[code]` found by reading only:
confirm it first.

**Test setup.** Always pass `-c FILE` and `--pid-file FILE`: without `-c`, rxh
falls back to `/etc/rxh/rxh.toml`. Set `[admin] listen` to a free port. Below,
`BACKEND` is any HTTP server that echoes the request.

## Suggested order

| Step | Tasks | Notes |
|---|---|---|
| 1 | T01, T02, T03, T05 | Independent, can run in parallel |
| 2 | T04, then T10, T11, T17 | All depend on the reload path: one agent, in this order |
| 3 | T06 to T09, T12 to T16, T18 to T24 | T12 and T23 together (`acme.rs`). T13 and T14 together. T16 after T04. T21 and T22 together |
| 4 | P2, then P3 and improvements | |

Files with many tasks, where parallel agents will conflict: `http/proxy.rs`
(T02, T03, T06, T13, T15), `daemon.rs` (T04, T10, T17, T24, T31), `acme.rs` (T12, T23),
`udp.rs` (T04, T16, T34), `adapt/*` (T21, T22, T46, T47), `core/src/config.rs`
(T01, T40, T41, T42).

---

## P0

### [x] T01. `https://` backends without a `tls` table get plain text `[run]`

- **Problem:** `forward = "https://host"` sends the request, `Authorization`
  included, unencrypted and without checking any certificate. It happens with
  named pools, inline pools, health checks and `tcp` servers. Adding any
  `tls = {...}` table avoids it.
- **Where:** `Pool::new` runs `settings.backends.clear()`
  (`crates/core/src/pool.rs:863`). `Group::new` (`crates/server/src/registry.rs:56`)
  then calls `Dialer::new(pool.settings())`, and `uses_tls()`
  (`crates/core/src/config.rs:3705`) finds no backend to look at.
- **Reproduce:** run `nc -l 127.0.0.1 9000`, proxy to `https://127.0.0.1:9000`,
  send a request. `nc` prints `GET / HTTP/1.1` instead of a TLS ClientHello.
- **Do:** decide TLS from the original group and keep the answer in the pool.
  Cover a pool that starts empty and gets its first `https://` backend live
  (`rxh upstream add`), and the other users of `pool.settings()`. Do not make
  `to_group()` write a `tls` table the user never wrote.
- **Done when:** tests check that the first byte the backend receives is `0x16`
  for named, inline, `tcp`, health check and live-added backends. Fix
  `https_backend_untrusted_is_bad_gateway` in `upstream_transports.rs`: it
  passes today only because the TLS server rejects the plain text.

### [x] T02. The response cache gives one user's response to another `[run]`

- **Problem:** the key is pool, host and URI only. The cache:
  - stores responses to requests with `Authorization`, and to requests that
    passed `basic_auth` or `forward_auth`;
  - ignores `Vary`;
  - stores `Cache-Control: no-cache` and `max-age=0`, and ignores `max-age` and
    `s-maxage` (it always uses `ttl_seconds`);
  - ignores `Cache-Control: no-cache` in the request.
- **Where:** `key`, `is_storable` and `put` in `crates/server/src/http/cache.rs`;
  its use in `http/proxy.rs:69-79` and `:478`.
- **Reproduce:** a route with `basic_auth` (users alice and bob) and
  `cache = { enabled = true, ttl_seconds = 60 }`. Request a URL as alice, then as
  bob: bob gets alice's response.
- **Do:** follow RFC 9111 for a shared cache. Do not store when the request has
  `Authorization` or the route is authenticated, unless the response says
  `public` or `s-maxage`. Add the `Vary` headers to the key and never store
  `Vary: *`. Take the lifetime from `s-maxage`, `max-age`, `Expires`, then
  `ttl_seconds`. Parse directives as tokens, not with `contains`.
- **Done when:** one test per rule, and the docs state exactly what is stored.

### [x] T03. A client can take healthy backends out of rotation `[run]`

- **Problem:** an error in the *client's* request body counts as a backend
  failure. With `passive` set, one cancelled upload or malformed chunk makes
  everybody get `503` for `fail_duration`. It also feeds the circuit breaker and
  is shared through `[cluster]`. Affects HTTP/1.1 `[run]`, HTTP/2 and HTTP/3
  `[audit]`.
- **Where:** `Err(SendError::Failed(err))` in `crates/server/src/http/proxy.rs:375`.
- **Reproduce:** pool with one backend and
  `passive = { fail_duration = "10s", max_fails = 1 }`. Send
  `Transfer-Encoding: chunked` with the body `ZZ\r\n`, then a normal request: it
  gets `503`. The same with `Content-Length: 100`, 3 bytes sent, and a close.
- **Do:** wrap the incoming body once and set a flag when the source fails, as
  `too_large` already does. When set, do not call `record_failure` and do not
  retry. Answer `400` to a malformed body (today `502`).
- **Done when:** tests for the three HTTP versions show the backend stays
  available, and a real backend failure during an upload still counts.

### [x] T04. A reload can stop all traffic for as long as one connection stays open `[run]`

- **Problem:** when a listener cannot be bound twice, the reload stops the old
  configuration and waits for its connections *before* starting the new one. No
  request is answered meanwhile. Without `grace_period` (the default) the wait
  has no limit. Two ways to get there:
  1. any configuration with a `udp` server, on every reload;
  2. adding a service on a port another process uses (`rxh service add`, the
     dashboard, a container label).
- **Where:** the `Error::Io(AddrInUse)` branch of `Daemon::apply`,
  `crates/server/src/daemon.rs:899-945` (`old.stop().await`).
- **Reproduce:** one `http`, one `tcp` and one `udp` server. Open a connection to
  the `tcp` one and keep it open. Run `rxh reload`: HTTP requests hang until that
  connection closes. A slow HTTP request does the same.
- **Do:** hand the bound UDP sockets to the new generation, as is done for TCP.
  Bind every new address before touching the old generation, and fail the reload
  there if one is busy. If a stop-first path is still needed, stop only the
  listeners in conflict.
- **Done when:** with a held TCP connection, both cases keep answering requests,
  the busy port is reported at once, and the old configuration still runs.
  Check whether UDP sessions can survive a reload too, and document the answer.

### [x] T05. Percent-encoding bypasses path rules `[run]`

- **Problem:** `uri` and `path` compare the raw path, but backends decode it.
  With `ip_deny`, `basic_auth` or a rate limit on `/admin` and a catch-all route
  after it, `GET /%61dmin` skips the rule and the backend serves `/admin`.
  `//admin`, `/./admin` and `/x/../admin` also reach the catch-all.
- **Where:** `RequestMatcher::matches`, `crates/core/src/matcher.rs`.
- **Reproduce:** route `uri = "/admin"` with `ip_deny = ["127.0.0.0/8"]`, then
  `uri = "/"`. `/admin` gives `403`, `/%61dmin` gives `200`.
- **Do:** match on a normalized copy: decode unreserved characters, merge `//`,
  resolve dot segments. Keep forwarding the original path. Decide what `%2F`
  means and document it. Check the matching in `files.rs`, the `path` patterns
  and the URI sent to `forward_auth`. Avoid allocating when there is nothing to
  normalize. Same for `query` (marked `ponytail:` in the code).
- **Done when:** table test of variants, plus an integration test with `ip_deny`.
  Extend the matcher fuzz target.

---

## P1

### [x] T06. Uploads longer than `response_header_timeout` fail with 504 `[run]`

- **Problem:** the timer starts when the request starts to be sent, so it covers
  the upload. The default is 60s: a slow upload over one minute gets `504`, and
  the backend is charged with a failure.
- **Where:** `Exchange::round_trip`, `crates/server/src/http/proxy.rs:542-560`.
- **Reproduce:** `response_header_timeout = "1s"` and a 40-byte body sent over 2s.
- **Do:** start the timer once the request body has been sent, like Caddy.
- **Done when:** a slow upload works, and a backend that never answers still
  gives `504`. Do T35 (`read_timeout`) with it: same kind of bug.

### [x] T07. A user limited to some hosts can steal masked health-check credentials `[run]`

- **Problem:** a user with `view` and `modify` sees
  `health.headers.Authorization = "***"`. They can save the table with their own
  server as backend: the secret is restored from disk and sent to that server.
- **Where:** `check` in `crates/server/src/host_keys.rs:304`. `guarded` is only
  true for `{env.` and `{file.` placeholders, not for literal secrets.
- **Do:** also set `guarded` when the stored table has a non-empty value on any
  path of `secret::PATHS`. Fix `docs/configuration.md:1990`, which says these
  headers are not masked.
- **Done when:** the save gives `403` in both the `value` and `toml` forms.

### [x] T08. A user limited to one group can take over another group's host `[run]`

- **Problem:** a user with rights only on group `web` can create or edit a server
  with `host = "payroll.test"`, which belongs to group `fin`. If it comes first
  in the configuration, it receives that traffic. A wildcard or a `match[].host`
  works too.
- **Where:** `check_table` in `crates/server/src/config_api.rs:152`, and `create()`.
- **Do:** for users without the `admin` role, reject any host name (server,
  `match`, wildcard) that overlaps a server on the same address that they may not
  modify.
- **Done when:** tests for create, edit, `match[].host` and wildcard give `403`.

### [x] T09. Unauthenticated clients can exhaust the admin API and stop the proxy `[run]`

- **Problem:** `read_body` has no timeout and there is no connection limit. 150
  connections sending `POST /auth/login` with an incomplete body stay open. With
  the descriptors exhausted, the proxy stops accepting (`Too many open files`),
  and the admin accept loop uses 100% of a CPU because it ignores the error.
- **Where:** `crates/server/src/admin.rs:1731` (`read_body`) and `:511` (`serve`).
- **Do:** time limit on the body (`408`), a cap on concurrent admin connections,
  and log plus a pause after an accept error, for TCP and unix sockets.
- **Done when:** a test holds more connections than the cap and the proxy still
  serves.

### [x] T10. A failed reload undoes live pool changes `[audit]`

- **Problem:** after a reload rejected for a busy port, backends added live
  disappear and removed ones receive traffic again.
- **Where:** `crates/server/src/daemon.rs:905` restores `generation.config`
  instead of `generation.current().live_config()`.
- **Do:** may disappear with T04. Keep a test: add and remove a backend live,
  reload onto a busy port, compare the members.

### [x] T11. The CLI leaves a broken configuration on disk, and says it changed nothing `[run]`

- **Problem:** `rxh service add` on a busy port fails, but the service stays in
  the file: the next restart does not start. The dashboard does restore the file.
  Also, when the daemon takes over 10s, `rxh reload` prints `reload rejected, the
  running configuration is unchanged: ... timed out`, and the reload is applied
  later.
- **Where:** `crates/cli/src/commands.rs:229`, `crates/cli/src/client.rs:122`, and
  the handler of `POST /config/edit`.
- **Do:** restore the file when the reload fails, sharing the code the dashboard
  uses. Report a timeout as "result unknown, see `rxh status`".
- **Done when:** the file is byte-for-byte the same after a failed `service add`.

### [x] T12. A renewed certificate is not served if a reload happens during the order `[audit]`

- **Problem:** the new certificate goes to the old generation only. The new one
  sees a served certificate and a fresh file on disk, so it does nothing. The old
  certificate stays until it expires or the daemon reloads. Docker route changes
  count as reloads.
- **Where:** `check` in `crates/server/src/acme.rs:723-735`.
- **Do:** compare the stored certificate with the served one and install it when
  it differs.
- **Done when:** a test reloads during an order and then sees the new serial.

### [x] T13. WebSockets are cut at once by stop, upgrade and `per_core` reloads `[run]`

- **Problem:** `stream_close_delay` and `grace_period` are documented to give
  tunnels time. The process exits in 0.01s with 20 of them open. With
  `runtime = "per_core"` even a reload cuts them.
- **Where:** `tunnel` is spawned detached in `crates/server/src/http/proxy.rs:405`;
  runtimes are dropped in `per_core.rs:112-142`.
- **Do:** track the tunnels per listener and wait for them within the limits.
- **Done when:** tests for stop, upgrade and `per_core` reload.

### [x] T14. WebSockets escape `max_connections` and `max_connections_per_ip` `[run]`

- **Problem:** the permit is released at the `101`. With
  `max_connections_per_ip = 2`, one client opened 20 WebSockets.
- **Where:** `_permit` and `_slot`, `crates/server/src/server.rs:876` and `:908`.
- **Do:** let the tunnel hold both. Do together with T13.

### [x] T15. A normal HTTP/2 backend restart gives `502` `[run]`

- **Problem:** a stream refused with `GOAWAY` or `REFUSED_STREAM` was not
  processed, so any method can be sent again (RFC 9113 section 8.7). RXH answers
  `502` and records a failure. POST, so all gRPC, is not saved by `retries`
  `[audit]`. gRPC servers send `GOAWAY` routinely.
- **Where:** `crates/server/src/http/transport.rs:378`, `http/proxy.rs:375`.
- **Do:** resend on a new connection when the body was not consumed, without
  counting a failure.
- **Done when:** tests with GET and POST against a backend that sends `GOAWAY`.

### [x] T16. UDP replies leave from the wrong address `[run]`

- **Problem:** with `listen = "0.0.0.0:PORT"`, a request to `127.0.0.2` is answered
  from `127.0.0.1`. Connected clients (DNS, WireGuard, games) drop the reply. It
  affects any host with several addresses.
- **Where:** `crates/server/src/udp.rs:237`, bind at `server.rs:294`.
- **Do:** use `IP_PKTINFO` / `IPV6_RECVPKTINFO` on wildcard listeners, and key
  sessions by client and local address.

### [x] T17. One container with a busy port blocks every provider route `[run]`

- **Problem:** if a label asks for a port in use, no route of any container is
  updated until it goes away: moved containers keep their old address and new
  ones get `404`. The docs promise that others are not affected.
- **Where:** `follow_docker`, `crates/server/src/daemon.rs:830-862`; `plan`,
  `crates/server/src/docker.rs:839`.
- **Do:** drop the route that cannot bind, report it as ignored, and apply the
  rest. Depends on T04.

### [x] T18. Pools of different tenants merge `[run]` for Kubernetes, `[audit]` for the rest

- **Problem:** pool names are joined with `-`. Namespace `team` with service
  `a-web` and namespace `team-a` with service `web` become one pool, and each
  host gets the other tenant's pods. Compose projects do the same. Nomad ignores
  the namespace.
- **Where:** `kubernetes.rs:444`, `docker.rs:630` and `:781`, `catalog.rs:142` and
  `:186`, all in `crates/server/src`.
- **Do:** group by a structured key, and use a separator that cannot appear in the
  parts. Keep merging when `rxh.pool` is explicit.

### [x] T19. 1024 idle clients block a server `[run]`

- **Problem:** `max_connections` defaults to 1024 and counts idle keep-alive
  connections, which live 5 minutes. With 1024 open, new clients hang with no
  error and no log line; only `rxh status` shows it.
- **Do:** raise the default (for example from the descriptor limit), close the
  oldest idle connections when the limit is reached, log it (rate limited) and
  add a metric.
- **Done when:** a new client is served with the limit filled by idle ones.

### [x] T20. `rxh start` as root trusts `/tmp/rxh` `[run]` for the symlink, `[code]` for the attack

- **Problem:** the default PID file is `/tmp/rxh/rxh.pid`, with the log next to
  it. Another local user can create `/tmp/rxh` first and put a symlink there: the
  log follows it, so root appends to any file. A forged PID file could make
  `rxh stop` signal another process.
- **Where:** `crates/cli/src/cli.rs:50`, `daemonize` in `crates/cli/src/process.rs`.
- **Do:** default to `/run/rxh` for root and `$XDG_RUNTIME_DIR/rxh` otherwise.
  Create the directory `0700`, refuse one owned by somebody else, and open the
  files with `O_NOFOLLOW`. Keep finding a daemon started with the old path.

### [x] T21. `rxh adapt` puts the catch-all before the protected route `[run]`

- **Problem:** in a Caddyfile with `handle { A }` and then
  `handle @admin { basic_auth ... }`, the output has the catch-all first, so
  `/admin` is served without a password. No warning, exit code 0. Also, `route`
  blocks are reordered although Caddy keeps their order.
- **Where:** `crates/cli/src/adapt/caddyfile.rs:393-400`.
- **Do:** sort blocks without a matcher last, count named matchers as specific,
  and do not sort inside `route`.

### [x] T22. `rxh adapt` drops access control and exits 0 `[run]`

- **Problem:** these are dropped with only a generic "not converted" line, and the
  route stays open. Caddy: `basic_auth` with a path, `forward_auth`,
  `respond 403`. nginx: `auth_basic`, `allow`/`deny`, `ssl_verify_client`,
  `return 403`.
- **Where:** `adapt/caddyfile.rs:456`, `:472`; `adapt/nginx.rs:114`, `:327`,
  `:520`, `:591`.
- **Do:** convert them: RXH has `basic_auth`, `forward_auth`, `ip_allow`,
  `ip_deny` and `client_auth`. When one cannot be converted, leave out the route
  it protects and exit with an error, unless a flag accepts the risk.

### [x] T23. ACME wastes certificates and waits too long `[audit]`

Four problems in `crates/server/src/acme.rs`. Separate commits or agents are fine,
in this order:

- [x] `:848` The order is made before checking that `storage` is writable. The
      certificate is issued and lost: 4 restarts, 4 certificates, none served.
      Check first, and serve from memory if saving fails.
- [x] `:120` The backoff is only in memory, so a restart loop calls the CA every
      time. Save the last failure in `storage`.
- [x] `:835` If the CA cannot be reached at start, the next try is an hour later.
      Retry connection errors after 30s, growing to 10 minutes.
- [x] `:804` Names are ordered one by one: two stuck ones delayed a good one by
      130s. Run a few in parallel.

### [x] T24. Provider routes are down during upgrade and after start `[audit]`

- **Problem:** the daemon says it is ready before listing the containers. With an
  API that takes 2s, `rxh upgrade` refused connections for 2s, and `rxh health`
  said ok with the port closed.
- **Where:** `crates/server/src/daemon.rs:559`.
- **Do:** wait for the first listing, with a limit, before reporting ready.

### [x] T25. A stalled upload holds its connections forever `[run]`

- **Problem:** since the fix of T06, `response_header_timeout` does not run while
  RXH waits for the client. A client that sends part of a body and stops is never
  cut unless `read_timeout` is set, and `rxh stop` waits for it. Before, the 60s
  default ended it.
- **Reproduce:** `POST` with `Content-Length: 100`, send 3 bytes, wait.
- **Do:** limit the time without progress of a request body, 60s by default.
  Answer `408` and count no backend failure. Do with T37.

### [x] T26. `redirect = "{path}..."` can lead to another site `[run]`

- **Problem:** `GET //evil.com/` on a route with `redirect = "{path}x"` answers
  `Location: //evil.com/x`, which browsers follow to `evil.com`. The same applies
  to `{uri}`.
- **Do:** never start a `Location` built from the request path with more than one
  slash, or with a backslash. Check `handle_response` redirects too.

### [x] T27. A `udp` server accepts `https://` backends and sends plain text `[run]`

- **Problem:** `protocol = "udp"` with `forward = "https://host:port"` validates,
  and datagrams go out unencrypted.
- **Do:** reject it in validation, for inline and named pools, for a `tls` table on
  those pools, and for backends added live.

---

## P2: bugs

- [x] **T30. Relative links break in directories.** `[run]` `GET /files/app` serves
      `app/index.html` with `200` and no redirect to `/files/app/`, so
      `<script src="app.js">` asks for `/files/app.js`. `files.rs`, `transfer`.
      Answer `308` to the path with `/`, keep the query, and never produce a
      `//host` location.
- [x] **T31. Reload forgets health and counters.** `[run]` `Registry::inherit`
      copies the drain state but not passive failures or counters. An ejected
      backend comes back on every reload, and Prometheus counters restart. Check
      the circuit breaker and active health too. Carry them over for unchanged
      members.
- [x] **T32. `rxh status | head` panics.** `[run]` `failed printing to stdout:
      Broken pipe`. Affects every command that prints. Handle `EPIPE` in one place
      and exit quietly.
- [x] **T33. The backend's HTTP version leaks to the client.** `[run]` A backend
      that answers `HTTP/1.0` makes RXH answer `HTTP/1.0` to an HTTP/1.1 client,
      losing chunked encoding. Set the version in `prepare_response`, after `Via`.
- [x] **T34. UDP sessions stay on dead backends.** `[run]` for unhealthy, `[audit]`
      for removed. `udp.rs:92` reuses the session without checking. Move the
      session unless the backend is only draining. `[code]` `udp.rs:114` resolves
      DNS inside the receive loop and can stall every client: fix it here.
- [x] **T35. `read_timeout` cuts active uploads.** `[run]` `timeout.rs:91` and
      `tcp.rs:123` ignore progress in the other direction. Do with T06.
- [x] **T36. Early TCP answers are lost.** `[run]` When the backend answers and
      closes during an upload, the client got 0 bytes in about 4 of 10 tries, and
      long responses were cut but ended as if complete. `tcp.rs:120`: `try_join!`
      cancels the other direction. Drain it, and pass a reset on as a reset.
- [x] **T37. Clients that stop reading are never cut.** `[run]` No write limit
      towards the client (`server.rs:1173`). Add a `send_timeout` key.
- [x] **T38. No TCP keepalive.** `[run]` No socket sets `SO_KEEPALIVE`, and `tcp`
      servers have no `idle_timeout` by default, so vanished clients hold
      connections forever `[code]`. Enable it on accepted and dialed sockets.
- [x] **T39. Health checks.** Four problems in `health.rs`, one agent:
  - [x] `[run]` `:140` `health.uri` on an `h2c` pool speaks HTTP/1.1, so an
        HTTP/2-only backend is always down.
  - [x] `[run]` `:49` One hung backend delays the checks of the whole pool (4s
        between checks instead of 0.3s).
  - [x] `[run]` `:106` `health` without `uri` on a UDP pool tries TCP and takes the
        service down. Reject it in validation, or require `port`.
  - [x] `[run]` `:177` A relative `Location` fails with `follow_redirects`.
- [x] **T40. `rxh validate` accepts configurations that cannot work.** `[run]` All
      of these say `OK`:
  - errors: certificate or key file missing, `uri = "api"` without `/` (never
    matches), health `uri` without `/`, `serve` directory missing;
  - warnings: pool with no backends and no `dynamic`, route hidden by an earlier
    one, two servers with the same `listen` and `host` (the second never gets
    traffic, and a container can take another's host this way), pool never used,
    `cache = { ttl_seconds = 30 }` without `enabled`, `passive` without
    `fail_duration`, health `timeout` above `interval`.
  - Checking files must be possible to skip, for CI on another machine.
- [x] **T41. `listen` errors say nothing useful.** `[run]` `listen = "8080"`,
      `":8080"` and `"localhost:8080"` give `data did not match any variant of
      untagged enum OneOrMany`. Fix `one_or_many` (`core/src/config.rs:5697`) for
      every key that uses it. Accept `:8080` as all addresses, also in `--listen`,
      `--from` and `--to`.
- [x] **T42. Placeholders in header rules are sent as text.** `[run]`
      `request.headers.set = { X-Real-IP = "{remote_ip}" }` sends the literal
      `{remote_ip}` with no warning. Support `{client_ip}`, `{remote_ip}`,
      `{host}`, `{path}`, `{uri}`, `{query}`, `{scheme}`, `{request_id}`; make
      unknown ones an error. Define how to write a literal brace.
- [x] **T43. HTTP/1.1 trailers and `103 Early Hints` are dropped.** `[run]`
      `Trailer` is removed as hop-by-hop, so hyper does not write them. HTTP/2
      clients do get trailers. Informational responses are lost for everybody.
      Trailers done. `103` waits for hyper, whose server cannot send it.
- [x] **T44. `Expect: 100-continue` is answered by RXH.** `[run]` The client gets
      `100` and uploads everything even when the backend would reject it at once.
      Wait for the backend, or document it.
- [x] **T45. `bytes_sent` in the access log is not what was sent.** `[run]` It is
      the `Content-Length`: a response cut after 5 bytes logged 1000 with status
      `200`, and streamed ones log `null`. `duration_ms` stops at the headers.
      Write the line when the body ends, with the real count and whether it was
      cut.
- [x] **T46. `rxh adapt` for nginx loses directives silently.** `[run]` for
      `ssl_protocols`, `[audit]` for the rest. `ssl_protocols TLSv1.3` still allows
      1.2; `try_files` is ignored, which breaks single-page apps. `IGNORED` in
      `adapt/nginx.rs:16`. Map the first to `tls_options.min_version`, warn about
      the others.
- [x] **T47. `proxy_pass http://unix:/run/app.sock` becomes `forward = "unix:"`.**
      `[audit]` `adapt/nginx.rs:572`. Produce `unix//run/app.sock`.
- [x] **T48. A hung HTTP/2 connection is reused forever.** `[audit]`
      `transport.rs:182`. 15 requests in a row got `504` though a new connection
      worked. Use HTTP/2 keep-alive pings, or drop it after a timeout.
- [x] **T49. One bad catalog entry freezes the catalog.** `[audit]`, Nomad `[code]`.
      `catalog.rs:371`, `:128`, `:142`. Skip and report that entry.
- [x] **T50. A silent Docker API is not noticed.** `[audit]` `docker.rs:928`. Add a
      timeout and list again every 30 to 60s.
- [x] **T51. The API writes the wrong file after a symlink change.** `[audit]`
      `daemon.rs:468` resolves the path once. After pointing `rxh.toml` to `v2` and
      reloading, saves go to `v1` and answer `saved: true`.
- [x] **T52. `rxh stop` fails when the file has a syntax error.** `[audit]`
      `commands.rs:74`. Fall back to the PID file, and mention `--admin`.
- [x] **T53. The CLI cannot use a remote HTTPS admin API.** `[audit]` `client.rs`
      always speaks plain HTTP, so it sends the token in clear text and then
      prints `unknown error (308)`. Support `--admin https://host:port` with a CA
      option, and never send the token unencrypted to another machine.
- [x] **T54. TOML errors show secrets.** `[audit]` The source line, with the token,
      goes to the log and to the answer of `POST /reload` (`admin.rs:1304`,
      `daemon.rs:752`). Use `without_source` in `Daemon::reload`.

## P3: small bugs

- [x] **T60.** `[run]` `Host: a.test.` (final dot) gives `404`. Ignore it in
      `HostPattern::matches` and SNI.
- [x] **T61.** `[run]` More than 100 headers gives `431`, or `502` when they come
      from the backend. Raise or expose the limit.
- [x] **T62.** `[run]` `CONNECT` and `OPTIONS *` give `404`. Use `405` or `501` for
      the first.
- [x] **T63.** `[run]` The `lb` cookie has no `HttpOnly`, and no `SameSite` over
      HTTP. Add `HttpOnly`.
- [x] **T64.** `[run]` Port 0 is accepted as a backend.
- [x] **T65.** `[run]` `.webmanifest` and `.yaml` are served as
      `application/octet-stream`.
- [x] **T66.** `[run]` Requests without a route use the metric label
      `127.0.0.1:80 (web)` and the others `web`.
- [x] **T67.** `[run]` A self-signed certificate in `tls.ca` fails with
      `Other(OtherError(CaUsedAsEndEntity))`. Explain it, or accept an exact match.
      `[code]` `stream.rs:317` names the certificate when the key is wrong.
- [x] **T68.** `[audit]` If only the A lookup fails, IPv4 members are removed
      (`dynamic.rs:102`).
- [x] **T69.** `[audit]` HTTP/3 accepts `connection` and `transfer-encoding`, which
      RFC 9114 section 4.2 calls malformed.
- [x] **T70.** Admin API: `[run]` a body too large gives `400`, not `413`
      (`config_api.rs:680`); `[audit]` `?address=` is not percent-decoded
      (`admin.rs:914`); `[audit]` saving `[admin]` does not say that a restart is
      needed, so a new token looks active when it is not.
- [x] **T71.** `[audit]` `rxh upstream add` after `--no-save` saves, then fails with
      `409`. Treat "already applied" as success, also in `rm`.
- [x] **T72.** `[audit]` Metrics of removed servers are kept forever
      (`metrics.rs:38`): 40 short-lived containers left 600 series.
- [x] **T73.** `[audit]` A wrong `[cluster]` secret is silent (`cluster.rs:340`). Log
      it and count it.
- [x] **T74.** `[code]` Packages install `/etc/rxh/rxh.toml` as `0644`, and it can
      hold tokens. Use `0640 root:rxh`.
- [x] **T75.** `[audit]` Route planning clones and validates everything per route
      (`docker.rs:839`): 0.31s at 600 routes. `[code]` `docker.rs:932` never forgets
      removed containers.
- [x] **T76.** `[run]` Reloading a file with an unknown key prints every valid key.
      Suggest the closest one. A top-level key placed after a table gets the same
      list; say that it must go before the first table.
- [x] **T77.** `[run]` File server: `If-Range` with an `ETag` is ignored, and
      directory listings are not sorted.
- [x] **T78.** `[run]` A client that closes its sending side after the request gets
      no response. Decide whether to support it, and document it.
      Not supported, and documented: such a client looks like one that left.
- [x] **T79.** `[run]` Docs and output: the docs say `TE` is removed, but
      `te: trailers` is forwarded; the listener count of `rxh validate` leaves out
      the redirect listener.

---

## Improvements: how it works

- [x] **T80. Strip a path prefix.** The most useful missing feature. Neither
      `rewrite` nor `uri` can turn `/api/users` into `/users`, which Caddy
      (`handle_path`), nginx and Traefik all do. Add `strip_prefix = "/api"`, send
      `X-Forwarded-Prefix`, and use it in `rxh adapt`, which today only warns.
- [x] **T81. Fail over without configuration.** With default settings,
      one dead backend of two gives `502` to half of the requests. A refused
      connection never reached the backend, so any method can go to another one.
      Do that by default, as nginx does, and consider a default for `passive`.
- [x] **T82. No wait before trying a different backend.** Every request to a pool
      whose first backend is down takes 250ms more (`try_interval`). Wait only
      before repeating the same one.
- [x] **T83. Retry after a header timeout.** `[code]` A GET that times out gets
      `504` even with `retries` and healthy backends left.
- [x] **T84. Whole path segments in `uri`.** `uri = "/old"` also matches
      `/oldfoo`. Match `/old` and `/old/...` only, with a migration note.
- [x] **T85. Request identifier.** The JSON log has a random `request_id` that
      nobody else sees. Send it as `X-Request-Id` to the backend and the client,
      and keep the one from a trusted proxy.
- [x] **T86. Cache.** Do after T02. Store responses without `Content-Length`, add
      `Age` and a hit or miss header, answer `304` to conditional requests, limit
      total memory (today up to 1 GiB per route), and join simultaneous misses.
- [x] **T87. `backup` backends**, as in nginx: used only when the others are down.
- [x] **T88. `response.headers` on files and redirects.** Today only proxied
      responses get them, so `Cache-Control` cannot be set on static files.
- [x] **T89. `try_files` for single-page apps:** serve the file if it exists, else
      `/index.html`.
- [x] **T90. Regular expressions in `path`,** with captures for `rewrite`.
- [x] **T93. Case-insensitive paths.** `[run]` Caddy ignores the case of paths and RXH
      does not: after `rxh adapt`, `/ADMIN/x` gets past a rule for `/admin/*`. The
      command reports it and exits 1 for most Caddyfiles that protect a path. Add
      an option to the matcher, use it in the adapter, and drop the failure. Same
      for nginx `location ~*`.
- [x] **T94. `rxh cert renew NAME`.** `[code]` The wait after a failed order now
      survives a restart. After fixing the cause, the only way to try at once is
      to delete `failed.json` and restart. Add a command and an admin endpoint.
- [x] **T95. DNS-01 records left behind.** `[run]` Stopping rxh in the middle of a
      DNS-01 order leaves its TXT record at the provider. Delete it before the
      process ends, within `grace_period`.
- [x] **T91. JSON for every log line.** With `format = "json"`, dial errors, health
      changes and most daemon messages are still plain text on stderr. Add levels.
- [x] **T92. Limit password guessing in `basic_auth`.** 200 wrong passwords cost 3s
      of every CPU. Limit bcrypt runs at once and attempts per client.

## Improvements: how it is used

- [x] **T100. Safe file server defaults.** `rxh file-server` and `serve`
      publish `.env` and `.git/config`, and list directories. Hide dotfiles except
      `.well-known`, turn `browse` off by default in `serve`, and add `--hide`.
- [x] **T101. Say "unchecked", not "healthy".** `rxh status` and the dashboard show
      a backend that refuses every connection as healthy when no check is
      configured. Show the last dial error too.
- [x] **T102. Clearer CLI messages.** `daemon is not reachable` should give the
      address tried and the configuration used, and say when the `-c` file does not
      exist. `rxh stop` should warn when `grace_period` is unset and connections
      are open: it waits 30s in silence.
- [x] **T103. `rxh service rm ADDR`** removes every virtual host on that address
      without listing them. Print the names and ask when there are several.
      `rxh user add` and `passwd` should confirm what they did.
- [x] **T104. Dashboard hosts table.** At 1280px the Delete button is cut off
      behind a horizontal scroll bar. Hide or join columns.
- [x] **T105. Repair a broken file from the dashboard.** `PUT /config/files/{index}`
      answers `500` when the stored file is not valid TOML.
- [x] **T106. `--from` optional** in `rxh reverse-proxy`, with the default of
      `file-server`.
- [x] **T107. Default error bodies.** They have no final newline, and the file server
      answers HTML while the rest is plain text. Follow `Accept`.
- [x] **T108. Log rotation.** Document `rxh reload` in a `logrotate` example, or
      reopen the file when it is moved.

---

## Checked and correct

Do not spend time here without a new reason.

- HTTP/1.1 smuggling: both lengths, repeated lengths, broken `Transfer-Encoding`,
  spaces before the colon, folded headers, missing or repeated `Host`.
- WebSocket over HTTP and TLS, server-sent events, large bodies over HTTP/2 and
  HTTP/3, slow header clients (cut at 30s), cancelling the backend request when
  the client leaves.
- File server: `..`, encoded dots, symlinks out of the root, `hide`, ranges,
  conditional requests.
- 340 requests during 8 reloads without an error, when no connection is held.
- PROXY protocol, split ClientHello, HTTP/2 rapid reset and CONTINUATION floods.
- Admin: `Host` and `Origin` checks, roles on encoded paths, login limits,
  concurrent edits.
- Port ranges in backends (`host:3000-3002`) expand as documented.

## Not tested

Real Docker, Kubernetes, Consul, etcd, Nomad and Let's Encrypt (only stand-ins),
OpenID Connect sign-in, OCSP stapling, gRPC-Web, GeoIP, DNS-01, systemd socket
activation, image and package builds, other architectures, macOS, comparison
with other proxies, and using the dashboard forms (only looked at).
