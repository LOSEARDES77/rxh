# Roadmap

Where RXH is going: a reverse proxy and load balancer for any protocol, run
as a daemon and managed from an easy CLI, with at least Caddy's load
balancing features and then the best ideas from NGINX, Traefik, HAProxy and
Envoy.

This file orders the work into milestones. The detail lives elsewhere:

- [PARITY.md](PARITY.md): feature by feature status against Caddy, and the
  tables of features taken from other proxies (config sketches, sources).
- [docs/benchmarks.md](docs/benchmarks.md): how RXH compares with Caddy,
  NGINX and Traefik today.
- [docs/profiling.md](docs/profiling.md): where the HTTP hot path spends CPU
  time and allocations.
- [docs/test-coverage.md](docs/test-coverage.md): coverage numbers and the
  list of untested code.

Milestones are ordered by value, not by date. Version numbers are a plan,
not a promise. An item moves to [CHANGELOG.md](CHANGELOG.md) when it ships.

## Where RXH is today (0.4.0-rc.2)

- HTTP/1.1, HTTP/2, HTTP/3, WebSocket, TCP and UDP proxying with one pool model.
- Every Caddy load balancing policy (with nested `fallback`), retries with
  `retry_match`, active and passive health checks with event hooks and
  webhooks, dynamic upstreams from DNS, TLS and unix socket upstreams,
  `max_conns_per_host`, request and response buffering, `flush_interval`.
- Virtual hosts, request matchers, SNI certificates, automatic HTTPS with
  ACME HTTP-01 and HTTP to HTTPS redirects.
- Routes with `rewrite`, `redirect`, `handle_response`, header rules, body
  size limits, `encode` (zstd, br, gzip), a file server with ranges, ETag
  precompressed files and `try_files`, and a response cache with a memory
  limit and request joining.
- Layer 4 routing by SNI, ALPN, protocol and HTTP host; PROXY protocol in on
  `http` and `tcp` servers and out to backends on both.
- Caddy's timeouts, Prometheus metrics on the admin API and JSON or text
  access logs.
- Daemon with zero downtime reloads, admin API, `include` files and a CLI
  that edits the configuration file and applies changes live, plus
  `rxh file-server` and `rxh reverse-proxy` quick commands.
- A web dashboard on the admin API with local accounts, first-run setup,
  roles per group of hosts and sign-in through an OIDC provider.
- In the benchmark (measured with 0.2.0) RXH passes every scenario and is
  faster than Caddy, but clearly slower than NGINX. See docs/benchmarks.md
  for the numbers.
- 92% line coverage without the benchmark tool (measured 2026-11-18);
  docs/test-coverage.md has the details and how to re-measure.

## 0.3: finish Caddy parity for load balancing

The remaining rows of PARITY.md that a load balancer needs every day.

- [x] Timeouts: `read_timeout`, `write_timeout`, `response_header_timeout`,
      `stream_timeout`.
- [x] Per route timeout overrides.
- [x] Prometheus metrics on the admin listener: requests, latency
      histograms, in-flight, health state per backend, per pool and per
      server.
- [x] A retry counter in the metrics.
- [x] JSON access logs with a stable field set, log rotation left to the
      system.
- [x] `lb_retry_match`, nested `fallback`, header `+` (add), regex replace
      and wildcard delete.
- [x] `max_conns_per_host`, request and response buffering, body size
      limit.
- [x] `rewrite`, `method`, redirects and HTTP to HTTPS redirect.
- [x] `handle_response`, `replace_status` and `copy_response` on proxy
      routes.
- [x] `encode gzip zstd`; range requests, ETag and precompressed files in
      the file server.
- [x] Health check events (`healthy`, `unhealthy`) as hooks, not only log
      lines.
- [x] `stream_close_delay` and a configurable `flush_interval`.

## 0.4: performance

NGINX serves more than twice the requests of RXH in the same scenarios. The
goal of this milestone is to close most of that gap and to keep it closed.

- [x] Profile the HTTP hot path (flamegraphs, allocation counts) and write
      down the findings before changing code: docs/profiling.md. A request
      costs 14 µs of CPU with one worker and 41 µs with 32, makes 84
      allocator calls, and the access log takes 13% of the CPU.
- [x] One runtime per core with `SO_REUSEPORT` listeners, instead of one
      work-stealing runtime, if profiling shows contention: opt in with
      `runtime = "per_core"`. 3% to 96% more requests per second in the
      `throughput` scenario (24% more on 32 CPUs), and 25.6 µs of CPU per
      request instead of 31.8: docs/profiling.md.
- [x] Fewer allocations per request: reuse header maps and buffers, avoid
      cloning addresses and host names on every pick. 84 allocator calls per
      request down to 26, and 7% more requests per second in the
      `throughput` scenario: docs/profiling.md.
- [x] `splice` zero copy for TCP on Linux, when both sides are plain TCP;
      buffered copy otherwise and on other systems.
- [x] Upstream HTTP/2 connection pool with more than one connection per
      backend: `http2_conns_per_host`.
- [x] More benchmark scenarios: TLS termination, HTTP/2 clients, large
      bodies, WebSocket, UDP, thousands of idle connections, and memory use
      per connection.
- [x] Benchmark history: run `rxh-bench --docker` on a fixed machine for
      every release and keep the JSON, so regressions are visible:
      `crates/bench/release.sh`, docs/bench/history.
- [x] Criterion micro benchmarks for the policies in `rxh-core`:
      `crates/core/benches/policies.rs`, docs/benchmarks.md.

## 0.5: TLS and security

- [x] Automatic HTTPS with ACME HTTP-01, certificate storage and renewal.
- [x] ACME TLS-ALPN-01.
- [x] ACME DNS-01 and wildcard certificates (Cloudflare, Route53,
      RFC 2136).
- [x] mTLS on listeners with the four Traefik modes, and the client
      certificate subject passed to backends.
- [x] TLS options: minimum version, cipher suites, curves. OCSP stapling.
- [x] Certificate reload without restart, and `rxh cert` commands to list
      certificates and expiry dates.
- [x] IP allow and deny lists on servers and routes (`ip_allow`, `ip_deny`).
- [x] Rate limiting (`rate_limit`), concurrent connection limit per client
      (`max_connections_per_ip`).
- [x] Basic auth (`basic_auth`), forward auth (`forward_auth`: Authelia,
      Authentik, oauth2-proxy).
- [x] Security header presets and CORS.
- [x] Admin API over a unix socket, and optional token authentication for
      remote admin.
- [x] HTTP/3 over QUIC (`http3`), announced with `Alt-Svc`. No 0-RTT, no
      HTTP/3 to backends, no WebSockets over HTTP/3.

## 0.6: discovery and deployment

- [x] Docker provider: route to containers from `rxh.*` labels and follow
      start and stop events live (`[docker]`).
- [x] Official images (`rxh:latest`, `rxh:0.x`, `-alpine`, distroless) for
      amd64 and arm64, published from CI on release tags.
- [x] File watch: reload when the configuration file changes.
- [x] `POST /load` to upload a full configuration, and `PATCH` for one
      pool or server.
- [x] Environment variable placeholders and secret files in the
      configuration.
- [x] Packages: static musl binaries, `.deb`, `.rpm`, AUR and Homebrew,
      built by CI.
- [x] Shell completions and man pages from clap.
- [x] systemd integration: `sd_notify` readiness, socket activation.
- [x] Docker Swarm and Podman providers.
- [x] Consul, etcd and Nomad providers.
- [x] Kubernetes Ingress and Gateway API (first cut: whole hosts over plain HTTP, see
  `docs/configuration.md` for what is missing).

## 0.7: traffic management

- [x] Weighted pools for canary releases and traffic splitting.
- [x] Request mirroring.
- [x] Circuit breaker on error ratio or latency.
- [x] Slow start for new and recovered backends.
- [x] Drain and maintenance states: `rxh upstream drain web 10.0.0.1:80`.
- [x] Consistent hashing with bounded loads, Maglev.
- [x] Per backend connection limits with a queue.
- [x] Retry budgets and hedged requests.
- [x] Custom error pages. Upstream errors can already be replaced with
      `handle_response`; errors RXH generates itself cannot.
- [x] gRPC health checks and gRPC-Web.
- [x] Layer 4 matchers (SNI, HTTP, SSH) and routing; receiving PROXY
      protocol; PROXY protocol on the HTTP transport.
- [x] More layer 4 matchers (`remote_ip`, `regexp`, PostgreSQL) and
      subroutes.

## 0.8: observability and UI

- [x] OpenTelemetry tracing with W3C trace context.
- [x] Access log filters and sampling.
- [x] Health events to webhooks.
- [x] `rxh top`: live requests per second, latency and errors per pool in
      the terminal, built on the metrics endpoint.
- [x] Read only web dashboard on top of the admin API: hosts,
      certificates, live health.
- [x] Management in the dashboard, like Nginx Proxy Manager: edit hosts and
      certificates, access lists. Forms for every key, saved to the
      configuration file. No certificate upload: certificate files and ACME
      are configured, the files get on disk another way.
- [x] Accounts on the admin API and the dashboard: local users with
      passwords, first-run setup of the first administrator, roles with
      View, Modify, Create and Delete on groups of hosts and on single
      hosts, HTTPS on the admin listener (`[admin] tls`), the Users tab and
      `rxh user`. The bearer token and the CLI keep working.
- [x] Sign-in through one OIDC provider (`[admin.oidc]`), roles from a
      claim of the provider.
- [x] The packaged service writes its own configuration: root in a systemd
      sandbox, the dashboard on port 81, and `rxh` commands of the group
      `rxh` sent to the daemon over `[admin] socket`.
- [x] Manual certificate renewal (`rxh cert renew`), the `unchecked` state and
      last connection error of backends, repair of a broken configuration file
      from the dashboard.
- [x] JSON for every line of the daemon, metrics without series of removed
      servers.

## 1.0: stable

A release people can run without reading the source.

- [x] Configuration format frozen, with a documented migration path for
      every later change and `rxh validate` warnings for deprecated keys
      (`docs/migration.md`).
- [x] `rxh fmt` and a JSON schema for the TOML file, for editor
      completion (`rxh schema`, `docs/rxh.schema.json`).
- [x] `rxh adapt` to convert a Caddyfile or a simple `nginx.conf` into RXH
      TOML.
- [x] Documentation site with a guide per use case (load balancer, TLS
      gateway, Docker, layer 4).
- [x] Hot binary upgrade: a new process takes over the listening sockets
      (`rxh upgrade`, `SIGUSR2`, `POST /upgrade`; Linux).
- [x] Security policy (`SECURITY.md`), `cargo audit` and `cargo deny` in CI
      (`.github/workflows/audit.yml`, policy in `deny.toml`).
- [ ] External review of the TLS and admin surface.

## Quality, in every milestone

- [x] Coverage of 85% or more without the benchmark tool, enforced in CI
      with `cargo llvm-cov --fail-under-lines` (the `coverage` job of
      `.github/workflows/ci.yml`; 92% measured). The remaining gaps are listed in
      docs/test-coverage.md; daemon signals, reload rollback and the admin
      API are covered.
- [x] Fuzzing with `cargo fuzz`: configuration parser, PROXY protocol,
      matchers, cache keys (`fuzz/`, docs/fuzzing.md; the `fuzz` CI job runs
      each target for 60 seconds). The first run found colliding cache keys.
- [x] Property tests for the policies: weights respected, hashing stable
      when a backend leaves, no pick of an unhealthy backend
      (`crates/core/tests/policy_properties.rs`).
- [x] A reusable flaky backend for tests: refuse, accept then close, slow
      headers, truncated body.
- [x] `rxh-bench --quick` as a correctness gate in CI for RXH, with the
      other proxies as information only.
- [x] Audit of the proxy, admin API, pools, defaults, operations and
      dashboard for bugs a production proxy cannot have (request
      smuggling, plain HTTP on TLS listeners, secrets in `GET /config`,
      unbounded idle waits, weights that hang the daemon); fixed with
      regression tests.
- [x] Follow-ups of that audit: structured operational logs (`op_json`
      events for start/stop/reload), more access log fields
      (`upstream_latency_ms`, `bytes_sent`, `request_id`), ACME EAB
      (`eab_kid` / `eab_hmac_key`) and ARI (`ari = true`), strict SNI
      (`tls_options.strict_sni`), `rxh health` command for container
      `HEALTHCHECK`s, ACME order status in the dashboard (`GET /acme`).
- [x] Second audit, against real processes (`TASKS.md`), first part: TLS to
      every `https://` backend, normalized path matching, response cache by
      RFC 9111, client errors that no longer count against backends, reloads
      that never wait for open connections, tunnels drained on stop and
      upgrade, provider pools that do not merge tenants, access control kept by
      `rxh adapt`, hosts and secrets protected between users, a bounded admin
      API, limits for clients that stop sending or reading
      (`read_body_timeout`, `send_timeout`), ACME orders that survive reloads,
      restarts and a storage that cannot be written, placeholders in header
      rules, access lines with what was really sent, a stricter `rxh validate`,
      the CLI over HTTPS, reloads that keep the health of the backends,
      `strip_prefix`, paths by whole segments, by regular expression and in any
      case, `X-Request-Id`, hidden dotfiles, `try_files`, a cache that shares
      misses, failover by default, `backup` backends, room for new clients at
      the connection limit, limits for wrong passwords.

## Near future plans

- [x] GeoIP rules.
- [x] Docker integration: HTTPS, health checks, weights and the network
      from container labels (`rxh.http.tls`, `rxh.health.*`, `rxh.weight`,
      `rxh.network`, `[docker] tls_listen`).
- [x] State shared between several RXH instances, for clustering:
      `[cluster]` sends rate limit tokens and passive health failures to
      the peers over signed UDP, found by DNS (Docker Swarm `tasks.*`,
      Kubernetes headless Services; `docs/guides/cluster.md`). Sticky
      tables are not needed: the `cookie` and hash policies already agree.
- [x] Profile Guided optimizations (PGO)
- [x] Start without a configuration file and configure everything from the
      dashboard, like Nginx Proxy Manager (`--init-admin`, `RXH_INIT_ADMIN`
      in the images).
- [] FastCGI transport.
- [] Scripting to transform requests
  - Plugin system, with no need to recompile the project
- [] Beat Nginx in performance
- [] Move the web UI tooling to Bun 1.5 (released 2026-12-18). Only the tooling:
  its native compiler (`bun compile`) makes server programs, and the UI runs in
  the browser from inside the Rust binary, so there is nothing to compile.
  - Pin 1.5 instead of 1.4.2 in `ci.yml` and `dist/Dockerfile`. Tried with
    1.5.0: `vite build` writes the same `dist/`, byte for byte.
  - `bun test` in place of `vitest`, and `bun check` in place of
    `svelte-check`: fewer dependencies, and no Node.js in CI. Not a drop-in:
    `bun test` does not read the Vitest configuration, and 30 of 41 tests fail
    until the Svelte plugin and jsdom are set up for it.
  - Measure `bun build` against Vite: `app.js` is 170 kB (55 kB with gzip).

## Far future

- [] An application server. RXH serves static files and proxies; it does not
  run PHP, Python or Node itself.
