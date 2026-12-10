# Caddy feature parity

This file tracks how RXH compares with [Caddy](https://caddyserver.com) v2:
which Caddy features RXH supports today, which ones are partial or missing,
and what RXH adds on top. The goal is to support at least everything Caddy
does for reverse proxying and load balancing, then go further, especially at
layer 4.

Run [`rxh-bench`](crates/bench/README.md) to check the load balancing rows
against a real Caddy. It runs the same scenarios on both and reports
correctness and performance side by side. CI runs `rxh-bench --quick` as a
correctness gate for RXH; the Caddy results there are for information only.

Legend: ✅ done · 🟡 partial · ❌ missing · ➕ RXH extension (Caddy has no
equivalent in its core)

Caddy references: [`reverse_proxy`](https://caddyserver.com/docs/caddyfile/directives/reverse_proxy),
[admin API](https://caddyserver.com/docs/api), [CLI](https://caddyserver.com/docs/command-line),
[caddy-l4](https://github.com/mholt/caddy-l4).

## Upstreams

| Caddy | RXH | Status | Notes |
|---|---|---|---|
| Static upstreams `host:port` | `backends = ["host:port"]` | ✅ | Host names are resolved on every dial. |
| Port ranges `host:8001-8006` | same syntax | ✅ | |
| `h2c://` upstreams | `h2c = true`, `http2_conns_per_host` | ✅ ➕ | Multiplexed HTTP/2 connections shared by all clients: one per backend by default, `http2_conns_per_host` of them used in turn (Caddy keeps one). |
| `https://` upstreams, `transport http { tls }` | `https://host[:port]`, `[upstream.NAME.tls]` | ✅ | `server_name`, `insecure_skip_verify`, `ca` (extra roots on top of webpki-roots), `client_cert`/`client_key`. `Host` is the backend host unless set. Also used by L4 and health checks. Pools cannot mix `https://` and plain backends. |
| `unix//path` upstreams | `unix//run/app.sock` | ✅ | HTTP, TCP and health checks. Not for UDP. |
| `dynamic srv`, `dynamic a` | `[upstream.NAME.dynamic]` with `srv`/`a`, `refresh`, `resolvers`, `versions` | ✅ | Periodic DNS refresh feeding the pool; health state and counters of unchanged members survive. `a` needs `tls.server_name` with TLS. `dynamic multi` is not implemented. |
| Change upstreams at runtime | `rxh upstream add/rm`, `POST/DELETE /pools/{name}/upstreams` | ✅ ➕ | Caddy needs a full config patch; RXH changes one pool in place and keeps health state and counters of the other members. |
| Named, reusable upstream groups | `[upstream.NAME]`, `forward = "@NAME"` | ➕ | Caddy repeats the upstream list in every `reverse_proxy`. |

## Load balancing policies (`lb_policy`)

| Caddy | RXH `policy` | Status | Notes |
|---|---|---|---|
| `random` | `random` | ✅ | |
| `random_choose <n>` | `random_choose` + `choose = n` | ✅ | |
| `first` | `first` | ✅ | |
| `round_robin` | `round_robin` | ✅ | |
| `weighted_round_robin <weights...>` | `weighted_round_robin` + per backend `weight` | ✅ | Smooth (nginx style) interleaving. Weight 0 disables new picks, like Caddy. Default policy in RXH; Caddy defaults to `random`. |
| `least_conn` | `least_conn` | ✅ | Ties broken randomly. Counts requests in flight (HTTP) or open connections (TCP/UDP). |
| `ip_hash` | `ip_hash` | ✅ | Rendezvous (HRW) hashing, like Caddy. |
| `client_ip_hash` | `client_ip_hash` | ✅ | Uses `trusted_proxies`. |
| `uri_hash` | `uri_hash` | ✅ | |
| `query [key]` | `query` + `key` | ✅ | |
| `header [field]` | `header` + `key` | ✅ | |
| `cookie [name [secret]]` | `cookie` + `key`, `secret` | ✅ | HMAC-SHA256 of the backend address. `Secure; SameSite=None` on TLS listeners. |
| `fallback <policy>` | `fallback` | ✅ | Policy name or a table with its own `key`, `secret`, `choose` and a nested `fallback`. |
| Layer 4 policies (caddy-l4) | same policy names on `tcp`/`udp` servers | ✅ | HTTP-only policies are rejected for L4 at load time. |

## Retries

| Caddy | RXH | Status | Notes |
|---|---|---|---|
| `lb_retries` | `retries` | ✅ | |
| `lb_try_duration` | `try_duration` | ✅ | Wins over `retries` when both are set, like Caddy. |
| `lb_try_interval` | `try_interval` | ✅ | Default 250ms. |
| Dial failures always retried | same | ✅ | |
| Round-trip failures retried for `GET` by default | `GET`, `HEAD`, `OPTIONS` without body | ✅ | |
| `lb_retry_match` | `retry_match = { method, status }` | ✅ | `method` lists methods retried after a failed round trip (default GET, HEAD, OPTIONS, bodyless only); `status` drops matching responses and retries another backend. |
| Stale pooled connection transparently replaced | same | ✅ | |

## Active health checks

| Caddy | RXH `[upstream.X.health]` | Status | Notes |
|---|---|---|---|
| `health_uri` | `uri` | ✅ | |
| `health_upstream` | `upstream` | ✅ | |
| `health_port` | `port` | ✅ | |
| `health_interval` | `interval` | ✅ | Default 30s. |
| `health_timeout` | `timeout` | ✅ | Default 5s. |
| `health_passes` / `health_fails` | `passes` / `fails` | ✅ | |
| `health_method` | `method` | ✅ | |
| `health_status` | `status` (`200`, `2xx`) | ✅ | Default `2xx`. |
| `health_body` | `body` (regex) | ✅ | |
| `health_request_body` | `request_body` | ✅ | `{env.NAME}` and `{file.PATH}` are replaced when the configuration loads, like in every string value. |
| `health_headers` | `headers` | ✅ | |
| `health_follow_redirects` | `follow_redirects` | 🟡 | Follows the path of `Location` on the same target. |
| TCP connect checks | `health` without `uri` | ➕ | For TCP/UDP pools and non-HTTP backends. |
| `healthy` / `unhealthy` events | log lines, `hooks` (`command`, `webhook`) | ✅ | Per pool. Command gets `RXH_*` variables, webhook a JSON `POST`. Active checks only. |

## Passive health checks

| Caddy | RXH `[upstream.X.passive]` | Status | Notes |
|---|---|---|---|
| `fail_duration` | `fail_duration` | ✅ | Default 30s once the table exists. |
| `max_fails` | `max_fails` | ✅ | |
| `unhealthy_status` | `unhealthy_status` (`503`, `5xx`) | ✅ | |
| `unhealthy_latency` | `unhealthy_latency` | ✅ | Time to response headers. |
| `unhealthy_request_count` | `unhealthy_request_count` | ✅ | |
| Dial failures count as failures | same | ✅ | Also UDP ICMP refusals. |

## HTTP proxying

| Caddy | RXH | Status | Notes |
|---|---|---|---|
| HTTP/1.1 and HTTP/2 clients | same, `http2 = true` | ✅ | h2 over TLS through ALPN, h2c in cleartext. |
| HTTP/3 | `http3` (on by default for `http` servers with `tls`) | 🟡 | QUIC and HTTP/3 on the UDP port of each `listen` address, `Alt-Svc: h3=":<port>"; ma=86400` over HTTP/1.1 and HTTP/2, same routes, limits, client certificates and log as TCP. Gaps: no 0-RTT, no HTTP/3 to backends, no WebSockets over HTTP/3, no `Alt-Svc` override (Caddy has `protocols` and `alt_svc` options). A client that cancels a request after sending it whole (a `GET`) and before the response starts is not noticed: the backend request runs to its end. A request without `Content-Length` whose end arrives after forwarding started goes to an HTTP/1.1 backend with `Transfer-Encoding: chunked` if its method takes a body; a `GET` or `HEAD` goes without its late body. Invalid `Content-Length` is `400`; a body that does not match it resets the stream (`H3_MESSAGE_ERROR`) and aborts the backend request. Flow control: 1 MiB per stream, 8 MiB per connection (fixed). `idle_timeout` as over TCP (no request in flight); QUIC PINGs every 10 s, silent peers dropped after 30 s. Retry for every new client with `max_connections_per_ip`. Header section limited to 16 KiB, as for HTTP/2. Reloads keep the UDP socket; open connections get a GOAWAY covering the requests already sent, finish them and close; requests are cut only when `grace_period` runs out or the UDP port goes to a `udp` server. `rxh upgrade` does not hand the UDP socket over: requests in flight fail, and with systemd socket activation the new process runs without HTTP/3. |
| WebSockets and other upgrades | same | ✅ | |
| Hop-by-hop headers removed | same | ✅ | Including headers listed in `Connection`. `TE: trailers` kept. |
| `X-Forwarded-For/Proto/Host` | same | ✅ | Client values kept only from `trusted_proxies`. |
| `trusted_proxies` (+ `private_ranges`) | per server `trusted_proxies` | ✅ | |
| `Forwarded` (RFC 7239) and `Via` | `request.headers.forwarded`, `response.headers.via` | ➕ | |
| `header_up` / `header_down` set, add, delete, replace | `request.headers.set/add/remove/replace`, `response.headers.set/add/remove/replace` | ✅ | Plus `add` (Caddy `+`), regex `replace` and `x-prefix-*` wildcard delete. Order: remove, replace, set, add. |
| Upstream keep-alive pool | `keepalive`, `keepalive_idle_conns_per_host` | ✅ | |
| `dial_timeout` | `dial_timeout` | ✅ | Default 3s. |
| `read_timeout`, `write_timeout`, `response_header_timeout` | same names | ✅ | Unset by default. `response_header_timeout` gives `504`; read and write timeouts also apply to idle pooled connections and tunnels. |
| `max_conns_per_host` | `max_conns_per_host` | ✅ | HTTP/1.1 connections per backend, idle ones included; requests over the limit wait for a free connection, like Caddy. Upgraded tunnels count. Not applied to `h2c` (see `http2_conns_per_host`) or to `tcp`/`udp` servers. |
| `proxy_protocol v1/v2` on HTTP transport | `proxy_protocol = "v1"` or `"v2"` on the server | 🟡 | Server level option, shared with `tcp` servers. Sent before the upstream TLS handshake; like Caddy, upstream keep-alive connections are kept per client connection. Not with `h2c` pools (rejected); active health checks send no header. |
| `flush_interval` | `flush_interval` on a pool | ✅ | Unset streams immediately (Caddy's `-1`, so `-1` itself is not accepted). Like Caddy, server-sent events and responses without `Content-Length` are never batched. |
| `request_buffers`, `response_buffers` | same names | ✅ | Bytes or a size (`"64KiB"`). A body that fits is sent with a `Content-Length`; the rest of a larger one is streamed. No `-1` (unlimited); buffered request bodies are not replayed on retries. |
| `request_body { max_size }` | `request.max_body_size` on a route | ✅ | `413`, from `Content-Length` before dialing, or while streaming a body without one. |
| `stream_timeout` | `stream_timeout` on the server | 🟡 | Server level option, also caps `tcp` connections. |
| `stream_close_delay` | `stream_close_delay` on the server | 🟡 | Server level option, like `stream_timeout`. Unset keeps tunnels open across reloads (Caddy closes them at once, set `"0s"` for that). Not applied to `tcp` connections, which follow `grace_period`. |
| `rewrite`, `method` | `rewrite`, `request.method` on a route | ✅ | `rewrite` is a path (optionally with a query) with `{host}`, `{path}`, `{query}` and `{uri}` placeholders; the query is kept unless the rewrite has one. Applied after routing (routes are not matched again), also on `serve` routes. No regex, `strip_prefix` or `replace`. |
| `redir` | `redirect` on a route (`"target"` or `{ to, status }`) | ✅ | Same placeholders; `302` by default, `301`, `303`, `307` and `308` allowed. No `html` redirects. |
| `handle_response`, `replace_status`, `copy_response` | `handle_response` list on a route, with `replace_status`, `copy_response`, `serve` + `rewrite` or `redirect` per entry | ✅ | Matchers: `status` (codes, classes) and `header`; first match wins. `{status}` and `{header.NAME}` placeholders cover error pages and `X-Accel-Redirect`. Handlers are a file or a redirect, not arbitrary routes: no `respond`, no second `forward`, no `copy_response_headers`. |
| `transport fastcgi` | | ❌ | |
| Response cache | `cache` per route | ➕ | Core Caddy needs the cache-handler plugin. |

## Server, routing and files

| Caddy | RXH | Status | Notes |
|---|---|---|---|
| Multiple sites and listeners | `[[server]]`, `listen = [...]` | ✅ | |
| Path matchers | `uri` prefix, `path` patterns | ✅ | Exact, prefix, suffix and middle `*`. Case sensitive, `*` also crosses `/`. |
| Host matchers (virtual hosts) | `host`, server level `host` | ✅ | Exact and `*.domain`. HTTP servers on the same `listen` address share one socket. |
| Header, method, query, remote IP matchers | `header`, `method`, `query`, `remote_ip` | ✅ | AND across matchers, OR inside lists. No regex or percent decoding. |
| Automatic HTTP to HTTPS redirect | `https_redirect` on a TLS server | ✅ | On by default with `tls = "auto"`, opt in with certificate files. `308` to `https://{host}{uri}` from `[acme] http_port` on the addresses of the TLS server, for its `host` names, after the routes of plain `http` servers on that port. |
| Manual TLS certificates | `tls = { cert, key }` | ✅ | Files read again when their contents change (checked every 5 s, like Traefik's file provider watch), without a restart; a pair that fails to load keeps the previous certificate. `rxh cert reload` forces it (Caddy and Nginx need a config reload). |
| Automatic HTTPS (ACME) | `tls = "auto"`, `[acme]` (`email`, `ca`, `ca_root`, `storage`, `renew_before`, `http_port`, `challenge`), `[acme.dns]` | 🟡 | HTTP-01, TLS-ALPN-01 with `challenge = "tls-alpn-01"` (answered by the TLS listener itself on port 443, no HTTP port) or DNS-01 with `challenge = "dns-01"` (TXT record through Cloudflare, Route 53 or RFC 2136 with TSIG, built in instead of Caddy's plugins; allows wildcard names); one type per configuration, no fallback, with any ACME CA (Let's Encrypt by default), one certificate per `host` name, stored as PEM per CA (switching `ca` obtains new certificates), loaded on start, renewed in the background (daily check, `renew_before` 30 days, one-hour backoff per name that survives reloads) and swapped in without restart. Challenge-only listener (no `SO_REUSEPORT`) when nothing uses `http_port`. One DNS provider per configuration, a fixed `propagation_wait` instead of a propagation check, no `_acme-challenge` CNAME delegation. No on-demand TLS, no ZeroSSL fallback, EAB or ARI. |
| SNI with many certificates, mTLS | `tls` and `client_auth` per server on a shared address | ✅ | Certificate picked by SNI against `host` (exact beats wildcard, the first loaded certificate is the default and only the first TLS server on an address may omit `host`, except for `tls = "auto"` names, whose handshakes fail until their certificate exists). mTLS with `client_auth` (`mode`, `ca`, `header`), one policy per listen address. |
| `file_server` with `browse`, `index`, `hide` | `serve` (string or table: `browse`, `index`, `hide`) | ✅ | Index files and directory listing. `hide` takes names and `*` globs matched per path component. |
| Range requests, ETag, conditional requests | `serve` | ✅ | Streamed files, weak ETag, `Last-Modified`, `If-None-Match`, `If-Modified-Since`, `If-Range`, one range (several send the whole file). |
| `file_server precompressed` | `serve.precompressed` | ✅ | `.zst`, `.br`, `.gz` next to the file. |
| `encode zstd br gzip` | `encode` on a route | ✅ | Files and proxied responses; no minimum length or custom type list. |
| `grace_period` | `grace_period` | ✅ | Default waits forever, like Caddy. Idle keep-alive connections close at once. |
| Connection limit | `max_connections` | ➕ | |
| Structured access logs | `[log]` `format = "json"`, `output`, `access`, `status`, `min_duration`, `sample_ratio` | ✅ | Text or JSON lines on stdout, stderr or a file; no field selection or rotation. |
| Prometheus metrics | `GET /metrics` on the admin API | ✅ | Requests, latency histogram, L4 connections, per upstream requests, failures, responses, 5xx responses, summed time to headers, in flight and health. `rxh top` shows them live per pool. |

## Layer 4 (Caddy needs the caddy-l4 plugin)

| caddy-l4 | RXH | Status | Notes |
|---|---|---|---|
| TCP proxy | `protocol = "tcp"` | ✅ | |
| Server timeouts | `read_header_timeout`, `idle_timeout`, `stream_timeout` | ✅ | `read_header_timeout` defaults to 30s and also bounds the TLS handshake (10s when unset) and the first request of a connection, HTTP/2 included; the others are unset by default. `idle_timeout` also closes idle `tcp` connections. |
| UDP proxy | `protocol = "udp"` | ✅ | Per client sessions, `udp_idle_timeout`. |
| TLS termination | `tls` on a `tcp` server | ✅ | |
| PROXY protocol to upstreams | `proxy_protocol = "v1"` or `"v2"` | ✅ | Before the TLS handshake of TLS backends. |
| Load balancing and health checks | same pools as HTTP | ✅ | Active TCP checks, passive dial failures. |
| Matchers (SNI, HTTP, SSH, ...) and routing | `match = [{ sni, alpn, protocol, http_host, remote_ip, regexp, forward }]` on `tcp` servers | 🟡 | TLS passthrough by SNI/ALPN, `protocol` `tls`/`http`/`ssh`/`postgres`, HTTP/1 `Host`, `remote_ip` (CIDR list), `regexp` + `regexp_count` on the first bytes; first match wins, replayed bytes, `match_timeout`. `postgres` only recognizes the first message: no user or database matching. No `not`, `local_ip`, `remote_ip_list`, `proxy_protocol`, `socks`, `rdp`, `quic`, `xmpp`, `dns`, `openvpn`, `wireguard` or `winbox` matchers; `regexp` covers the simple ones. |
| `subroute` handler | `subroute = [...]` in a `match` entry of a `tcp` server | ✅ | Nested entries are tried on the connections the outer entry matches; when none matches, the outer list goes on. Any depth. Shares the server's `match_timeout`, no `matching_timeout` per subroute. |
| Receiving PROXY protocol | `proxy_protocol_in = true` (`http` and `tcp`) | ✅ | v1 and v2, gated by `trusted_proxies`; the source address is the client everywhere. |

## Operations: daemon, CLI and admin API

| Caddy | RXH | Status | Notes |
|---|---|---|---|
| `caddy run` | `rxh run` (or plain `rxh`) | ✅ | `runtime = "per_core"` runs one single-threaded runtime per CPU with `SO_REUSEPORT` listeners instead of the shared work-stealing one (Caddy has the Go scheduler only). |
| `caddy start` | `rxh start` | ✅ | Unix only, PID file and log file. The PID file is locked: a second `rxh start` with the same file fails. |
| `caddy stop` | `rxh stop` | ✅ | Admin API, falls back to the PID file. |
| `caddy reload` | `rxh reload`, `SIGHUP` | ✅ | Zero downtime (`SO_REUSEPORT`); an invalid file keeps the running config. |
| `caddy upgrade` | `rxh upgrade`, `SIGUSR2`, `POST /upgrade` | 🟡 | Linux only. Replaces the running process with the binary on disk without closing a listening socket, like Nginx's `USR2`: the new process inherits the TCP, UDP and admin sockets, reports when it serves, and the old one drains and exits (Caddy restarts through its service manager, closing the sockets). A new process that fails leaves the old one running. Does not download the binary (install it first). Starts from the configuration file: runtime only state (admin API changes, drain states, counters, rate limit and sticky tables) is not carried over; with `[cluster]` the new process gets the rate limit tokens the peers take from then on. The `[cluster]` UDP port is bound with `SO_REUSEPORT`, so both processes hold it while they overlap. |
| `caddy validate` | `rxh validate` | ✅ | Also warns about deprecated keys and values, with their replacement ([migration](docs/migration.md)). |
| `caddy fmt` | `rxh fmt [--check] [FILE...]` | ✅ | Rewrites in place by default (Caddy prints unless `--overwrite`); `--check` lists unformatted files and fails, like `caddy fmt --diff` in CI but without the diff. Whitespace only, comments kept; arrays and inline tables kept as written. |
| `caddy adapt` | `rxh adapt FILE [--adapter caddyfile\|nginx]` | 🟡 | Caddyfile and nginx to RXH TOML (Caddy adapts to its JSON). Common directives only; the rest is listed on stderr and as comments in the output. No snippets, `import` or `include`, regex locations, nginx variables beyond the request URI and host; response headers on proxied routes only. |
| JSON schema of the configuration for editors (Caddy's JSON config has community schemas only) | `rxh schema`, `docs/rxh.schema.json` | ➕ | Draft 07, generated from the parser's types with their doc comments: keys, enums, durations, sizes and one-or-many lists; unknown keys rejected. Cross-key rules stay in `rxh validate`. |
| `caddy reverse-proxy` | `rxh reverse-proxy --from --to... [--policy] [--protocol] [--host]` | ✅ | Foreground, no file, admin disabled. `rxh service add --to` persists instead. |
| `caddy file-server` | `rxh file-server [--listen] [--root] [--no-browse] [--encode]` | ✅ | Foreground, no file, admin disabled. `rxh service add --serve` persists instead. |
| Admin API on `localhost:2019` | `[admin] listen` (same default) | ✅ | Without `[admin] token` a request from the machine is an administrator, so RXH refuses to proxy to its own admin API (Caddy does not). |
| Admin origin / host checks | same | ✅ | Blocks DNS rebinding from browsers. Without a token the connection must also come from the machine itself (peer address, not headers), to a `listen` on loopback or a unix socket: on any other address nobody is an administrator by position. |
| `GET /config/` | `GET /config` | 🟡 | Read only, JSON, includes live pool members. |
| `POST /load`, `PATCH /config/...` | `POST /load`, `PATCH /config/upstream/{name}`, `PATCH /config/server/{name or index}` | 🟡 | `/load` takes the whole configuration as TOML or JSON; `PATCH` is a JSON merge patch (RFC 7396) of one pool or server, where Caddy replaces the value at any path. Validated and swapped like a reload, rolled back on failure. In memory only: no autosave, the next reload or restart reads the file again. No `POST`/`PUT`/`DELETE` on `/config/...`, no `@id` paths. `POST /reload` reloads the file. |
| `GET /reverse_proxy/upstreams` | same path and fields | ✅ | Plus `GET /pools` with health details. |
| `POST /stop` | same | ✅ | |
| Admin over a unix socket (`admin unix//path`) | `[admin] listen = "unix//run/rxh/admin.sock"`, `[admin] socket` | ✅ | Mode `0600`, stale sockets replaced, removed on shutdown; no `|0660` permission suffix. The CLI takes `--admin unix//path`. `[admin] socket` serves a second socket besides `listen`, mode `0660` with the group of the daemon, which the CLI finds in the configuration file; with it a TCP connection from the machine signs in. The packaged systemd service runs as root with `Group=rxh` and the socket in `/run/rxh`, so members of `rxh` manage it without `sudo` (Caddy's service runs as the `caddy` user and does not write its configuration). |
| Remote admin (`remote_admin` with mTLS identities) | `[admin] token`, `[admin] tls`, accounts of `[admin] users` | 🟡 | Bearer token on every request, or a session of an account (name and password over HTTPS) whose roles say what it may do; a non-loopback `listen` needs `token` or `[admin] tls = { cert, key }`, HTTPS on the admin listener (plain HTTP stays for connections from the machine, which need the token there too). Caddy's `access_control` lists paths and methods per identity; RXH roles grant View, Modify, Create and Delete on groups of hosts, everything else is for administrators. Sign-in through one OpenID Connect provider (`[admin.oidc]`): roles from the groups claim of the ID token. No client certificates on the admin listener, no ACME for it. |
| Live per pool traffic in the terminal (like `nginxtop`, `ctop`) | `rxh top [--interval 1s] [--count N]` | ➕ | Requests per second, errors per second and share (failed connections plus 5xx), mean time to headers, requests in flight and healthy backends of every pool, computed from two scrapes of `GET /metrics`. Plain text redrawn in place on a terminal, appended frames when piped; no sorting or keys, Ctrl-C quits. Counters reset by a reload are taken from zero. |
| CLI to manage pools, peers and services | `rxh upstream`, `rxh pool`, `rxh service` | ➕ | Edits the TOML keeping comments, validates, applies live. |
| Split configuration (Nginx `include`) | `include = ["conf.d/*.toml"]` | ➕ | Included files hold `upstream` and `server` only; the CLI edits the defining file; `--file PATH` on `pool add` and `service add`. |
| Environment variables in the config (`{$VAR}`, `{env.*}`, `{file.*}`) | `{env.NAME}`, `{file.PATH}` in any string value | 🟡 | Replaced when the file loads and on every reload, in the main and included files; secret files relative to the file that names them, trailing newlines dropped. An unset variable or unreadable file is an error: no `{$VAR:default}`. Not replaced in `POST /load` uploads, and not at request time. |
| Effective config | `rxh config show [--json]` | ➕ | Daemon `/config` when reachable, else the merged files. |
| Live status table | `rxh status` | ➕ | |
| `caddy completion`, `caddy manpage` | `rxh completions SHELL`, `rxh man [--dir DIR]` | ✅ | Generated from the clap definition: bash, zsh, fish, elvish, PowerShell (no nushell); `rxh man` prints rxh(1), `--dir` writes it plus one page per subcommand. |
| systemd `Type=notify`, socket activation (`fd/N`, `fdgram/N` addresses) | `NOTIFY_SOCKET`, `LISTEN_FDS`; `dist/rxh.service`, `dist/rxh.socket` | ✅ | `READY=1`, `RELOADING=1` with `MONOTONIC_USEC` and `STOPPING=1`, so the unit is `Type=notify-reload` (Caddy's is `Type=notify` with `ExecReload`); a failed reload shows in `STATUS=`. Passed sockets are matched to `listen` addresses (TCP, UDP, and a unix or TCP admin socket) instead of naming descriptors, and are kept across reloads. No watchdog, no `LISTEN_FDNAMES`. |
| Certificate list with expiry | `rxh cert list [--json]`, `GET /certificates`; `rxh cert reload`, `POST /certificates/reload` | ➕ | Every certificate of every TLS listener (files and ACME): names, hosts, expiry, days left, source file, OCSP staple. Traefik shows certificates in its dashboard only. |

## Next steps

The full plan, by milestone, is in [ROADMAP.md](ROADMAP.md). The only ❌ row
left is `transport fastcgi`.

## Roadmap beyond Caddy

Features from other reverse proxies and load balancers (Traefik, Nginx,
Nginx Proxy Manager, HAProxy, Envoy) that RXH should grow into after Caddy
parity. Grouped by area, roughly in priority order inside each group.

### Security and access control

| Feature | Inspired by | Notes |
|---|---|---|
| mTLS on listeners: require and verify client certificates | Traefik TLS options `clientAuth`, Nginx `ssl_verify_client` | Done: per server `client_auth = { mode, ca, header }`, modes like Traefik (`request`, `require`, `verify_if_given`, `require_and_verify`, the default). `header` passes the subject of the verified client certificate to the backends (Traefik `PassTLSClientCert` passes more: the PEM and other fields). Servers sharing an address must have the same `client_auth`, where Traefik picks TLS options by SNI. |
| TLS options: minimum version, cipher suites, curves | Traefik TLS options, Nginx `ssl_protocols` | Done: per server `tls_options = { min_version, cipher_suites, curves }`. `min_version` `"1.2"` (default) or `"1.3"`; rustls has no TLS 1.0/1.1, so there is no `maxVersion` either. `cipher_suites` by IANA name among the nine AEAD suites of rustls (TLS 1.3 ones included, which Traefik cannot restrict; no CBC or RSA key exchange suites). `curves` among `X25519MLKEM768`, `X25519`, `secp256r1`, `secp384r1` (no `secp521r1`); the client's preference decides among the suites and curves listed, not the order of the lists as in Traefik. Servers sharing an address must have the same `tls_options`, where Traefik picks TLS options by SNI. |
| OCSP stapling | Nginx, HAProxy, Caddy (core) | Done: on by default like Caddy, `tls_options = { ocsp_stapling = false }` turns it off. For file and ACME certificates that name an `http://` OCSP responder and come with their issuer: fetched in the background when the listener starts (the first handshakes may go without), refreshed halfway through the validity, kept until it expires when the responder fails. Only `good` answers are stapled. Not cached on disk across restarts (Caddy does), and the signature of the response is left for the clients to verify (like Nginx without `ssl_stapling_verify`). |
| ACME DNS-01 challenge and wildcard certificates | Traefik, Caddy (plugins) | Done: `[acme] challenge = "dns-01"` and `[acme.dns]`, providers Cloudflare, Route 53 and RFC 2136. |
| IP allow and deny lists | Traefik `IPAllowList`, Nginx `allow`/`deny` | Done: `ip_allow` and `ip_deny` on servers (`http`, `tcp`, `udp`) and on `match` entries of `http` servers, deny winning over allow (Nginx checks its rules in order instead). HTTP takes the client IP from `X-Forwarded-For` when the peer is in `trusted_proxies` (left-most entry, no Traefik `ipStrategy.depth`) and answers `403`; `tcp` closes the connection, `udp` drops the datagram. No `"private_ranges"` shorthand in the lists. |
| Rate limiting (requests per second, burst) per client IP, header or route | Traefik `RateLimit`, Nginx `limit_req`, HAProxy stick tables | Done: `rate_limit = { rate, per, burst, key }` on `http` servers and on their `match` entries, a token bucket per client IP (`X-Forwarded-For` of `trusted_proxies`) or per value of a header (`key = "header:X-Api-Key"`); `429` with `Retry-After`. In memory, shared by the runtimes of one process and emptied by a reload; shared between instances only with `[cluster]` (see the clustering row), no delaying of requests (Nginx `limit_req` without `nodelay`), no rate limit on `tcp` or `udp` servers. |
| Concurrent connection limit per client IP | Traefik `InFlightReq`, Nginx `limit_conn` | Done: `max_connections_per_ip` on `http` and `tcp` servers; connections over the limit are closed on accept. It counts connections of the peer (or of the PROXY header source), not requests in flight: no `X-Forwarded-For`, and one HTTP/2 connection counts once. Not on `udp` servers. |
| Basic auth with hashed passwords | Traefik `BasicAuth`, Nginx, NPM access lists | Done: `basic_auth = { users, realm }` on `http` servers and on their `match` entries (a route's replaces the server's), `401` with `WWW-Authenticate`. bcrypt hashes only (no MD5 `apr1`, SHA-1 or crypt), inline in the configuration (no `htpasswd` file, Traefik `usersFile`); `rxh hash-password` makes them. Verified credentials are remembered in memory, like Caddy. The `Authorization` header goes to the backend as it is (no Traefik `removeHeader` or `headerField`). |
| Forward auth (delegate auth to an external service) | Traefik `ForwardAuth`, Nginx `auth_request` | Done: `forward_auth = { url, copy_headers, timeout }` on `http` servers and on their `match` entries, with Traefik's protocol (`GET` with the request headers and `X-Forwarded-Method`, `-Proto`, `-Host`, `-Uri`, `-For`; `2xx` passes, any other answer goes to the client), which Authelia, Authentik and oauth2-proxy speak; examples for the three in the documentation. `copy_headers` is Traefik `authResponseHeaders` (no regex form). Every request header is sent (no `authRequestHeaders` filter), never the body (no `forwardBody`), `Set-Cookie` of a `2xx` answer is dropped (no `addAuthCookiesToResponse`), one new connection per check, default CAs only for `https://` services. `502`/`504` when the service fails, where Traefik answers `500`. |
| Security headers presets (HSTS, CSP, frame options), CORS | Traefik `Headers` middleware, NPM | Done: `security_headers` (`"basic"`, `"strict"` or `"off"`) and `cors = { origins, methods, headers, expose_headers, credentials, max_age }` on `http` servers and on their `match` entries (a route's replaces the server's). Presets only fill headers the response lacks (Traefik overwrites); HSTS on TLS servers only, never `preload`; individual values are changed with `response.headers.set` rather than one key per header as in Traefik (no `contentSecurityPolicyReportOnly`, `sslRedirect` is `https_redirect`). CORS origins exact, `https://*.example.com` or `*`, no regex (Traefik `accessControlAllowOriginListRegex`); preflights are always answered by RXH (`204`, before auth, never forwarded), the backend's `Access-Control-Allow-Origin`/`-Credentials`/`-Expose-Headers` are replaced, `Vary: Origin` added (Traefik `addVaryHeader`). Unset `headers` allows what the preflight asks for. |
| Request body size limit | Nginx `client_max_body_size`, Traefik `Buffering` | Done: `request.max_body_size`, with `request_buffers` for buffering. |
| Accounts, roles and permissions per host for the admin API and the dashboard | Nginx Proxy Manager users and permissions | Done: local accounts in `[admin] users` (bcrypt, `0600`), sessions by cookie over HTTPS (`[admin] tls`) or from the machine on a loopback or unix socket listener, first administrator created on first run (from the machine on such a listener, with the token, or with a one-time setup code from the log), roles granting View, Modify, Create and Delete on `groups` of hosts (also `rxh.groups` from Docker, Podman, Swarm, Consul, Nomad and etcd) or on single hosts, enforced on every route; users without `admin` set only the keys of a host that route its traffic. Users tab in the dashboard, `/users` and `/roles` routes, `rxh user list\|add\|passwd\|rm`. The token and the CLI keep working. Sign-in through one OpenID Connect provider (`[admin.oidc]`, authorization code flow with PKCE, groups claim mapped to roles, 12 hour sessions with the roles of sign-in time; no single sign-out, no refresh, ID token signature not checked as OpenID Connect Core 3.1.3.7 allows for a token read from the token endpoint over TLS; tested against a stand-in provider only). Not yet: more than one provider, sessions that survive a restart, two-factor codes, Kubernetes hosts in groups. Limits in [Accounts](docs/configuration.md#accounts-and-permissions-step-by-step). |
| GeoIP allow/deny (MaxMind database) | Nginx GeoIP2, HAProxy | |

### Service discovery and configuration providers

| Feature | Inspired by | Notes |
|---|---|---|
| Docker provider: discover containers and route by labels | Traefik Docker provider | Done: `[docker]` (`endpoint`, `listen`) routes to the running containers labelled `rxh.enable=true` from `rxh.http.host`, `rxh.http.port`, `rxh.tcp.listen`, `rxh.tcp.port`, `rxh.pool` and `rxh.policy`, and follows the `start` and `die` events of the Docker API (unix socket or plain TCP). Containers are dynamic members of their pool: replicas come and go without touching the listeners, which are swapped like a reload only when a pool or its hosts, address or policy change. Opt-in only (no `exposedByDefault`), a container is HTTP or TCP, and unlike Traefik there are no labels for TLS, middlewares, path rules, weights or the network to use (first network by name); the generated routes are plain HTTP on one address. No TLS to the Docker API, no UDP routes. |
| Docker image and Compose examples with tags | Traefik images (`traefik:v3`, `v3.x`) | Done: the `Images` workflow builds [`dist/Dockerfile`](dist/Dockerfile) on native amd64 and arm64 runners for every `v*` tag (checked against the workspace version) and publishes multi-platform `latest`, `0.x`, `0.x.y` (Debian slim), `-alpine` (static musl) and `-distroless` tags on `ghcr.io/loseardes77/rxh`, and on Docker Hub when the `DOCKERHUB_IMAGE` variable is set. Images run as UID 65532 with the configuration at `/etc/rxh/rxh.toml`. Pre-releases only get their own tag. No Compose examples beyond the ones of the Docker provider, no image signing or SBOM beyond the default BuildKit provenance, and a release tag of an older line pushed after a newer one moves `latest` back. |
| Distribution packages (static binaries, `.deb`, `.rpm`, AUR, Homebrew) | Caddy (`.deb`/`.rpm` repositories, AUR, Homebrew), Traefik release archives | Done: the `Release` workflow builds on native runners for every `v*` tag and attaches to the GitHub release static musl archives (x86_64, aarch64), macOS archives (x86_64, aarch64), `.deb` and `.rpm` from [`dist/nfpm.yaml`](dist/nfpm.yaml), the `rxh-bin` `PKGBUILD` and the `rxh.rb` Homebrew formula, with `SHA256SUMS`. Packages ship the systemd units, man pages, completions and a default configuration with only the admin API. The AUR and a Homebrew tap are pushed for releases when the repository has their credentials. No apt or dnf repository, no package signing, no Windows build. |
| Docker Swarm and Podman providers | Traefik Swarm provider, Traefik Docker provider on the Podman socket | Done: `[docker] provider = "podman"` uses the same labels through the Docker compatible API of Podman, and reaches a container at the host port it publishes (wildcard addresses on loopback) before its network address, so rootless containers work. `provider = "swarm"` routes to the running tasks of the services labelled `rxh.enable=true`, from the service labels, at the task address on the first non-ingress network; the pool defaults to the service name and the port to the single published target port. Swarm is polled every `refresh` (default 15s, like Traefik's `refreshSeconds`) since the events of other nodes do not reach a node. No `lbswarm` (routing to the service virtual IP) and no `network` label; Podman pods are not handled apart from their containers. Several replicas of rxh in a Swarm service share their rate limits and passive health through `[cluster]` with `peers = ["tasks.STACK_SERVICE:7946"]`. |
| Kubernetes Ingress / Gateway API providers | Traefik | First cut: `[kubernetes]` (`endpoint`, `token`, `ingress_class`, `listen`, `refresh`) routes the hosts of the Ingresses and of the Gateway API HTTPRoutes (v1, skipped when not installed) to the ready EndpointSlice addresses of their Service port, one pool `NAMESPACE-SERVICE-PORT` per port, listed every `refresh` (default 15s) instead of watched. Missing, unlike Traefik: TLS to the API, in-cluster service account and kubeconfig (plain HTTP only, meant for a `kubectl proxy` sidecar); path, header, query and method rules, filters, weighted `backendRefs`, `defaultBackend` and hostless rules (reported and left out); Gateway, GatewayClass, `parentRefs` and `ReferenceGrant` (every HTTPRoute with `hostnames` is served); `spec.tls` and Secrets; status updates; namespace selection; annotations; GRPCRoute, TLSRoute, TCPRoute; `ExternalName` Services. Several replicas of rxh share their rate limits and passive health through `[cluster]` and a headless Service (`docs/guides/cluster.md`). |
| Consul, etcd and Nomad service discovery | Traefik, HAProxy | Done: `[consul]`, `[etcd]` and `[nomad]` route to the service instances of the catalog with the `rxh.*` options of the Docker labels (servers named `consul-POOL`...), listed every `refresh` (default 15s, like Traefik's `refreshInterval`) instead of Consul blocking queries or etcd watches. Consul: services tagged `rxh.enable=true` (Traefik `exposedByDefault = false`), only instances with passing checks. Nomad: native service discovery, every namespace, no health status. etcd: keys `PREFIX/SERVICE/INSTANCE/OPTION` through the v3 JSON gateway, unlike Traefik's KV layout of the dynamic configuration. Plain `http://` endpoints only (no TLS, no Unix socket), no etcd authentication, no Consul Connect, datacenter or namespace selection, and instance addresses must be IPs. |
| File provider watch: reload automatically when the config file changes | Traefik file provider `watch = true` | Done: top level `watch = true` reloads when the main file or an included file changes (files added to or removed from an `include` pattern too), with the same validation and rollback as `rxh reload`. Contents polled every 500 ms and applied once stable for one poll, instead of inotify/kqueue (no new dependency, works on network file systems); a rejected edit is not retried until the files change again. Not a CLI flag (Traefik `--providers.file.watch`), and turning it on needs one manual reload. |
| Upload a full configuration through the admin API (`POST /load`) | Caddy, Traefik API | |

### Traffic management

| Feature | Inspired by | Notes |
|---|---|---|
| Traffic splitting and canary releases between pools (weighted services) | Traefik weighted services, Envoy | Done: `forward = [{ pool = "v1", weight = 90 }, { pool = "v2", weight = 10 }]` on `http` (per request) and `tcp` (per connection) servers, in smooth weighted round robin order like Traefik's WRR service. A pool with no available member gives its turn to the next one, like Traefik's `healthCheck` on weighted services. Unlike Traefik: no sticky cookie, no nesting of splits, no UDP, and the targets are named pools only. |
| Request mirroring (shadow traffic) | Traefik mirroring, Nginx `mirror`, Envoy | Done: `mirror = { pool = "shadow", percent = 10, max_body_size = "1MiB" }` (or a list) on `forward` routes of `http` servers, like Traefik's `mirrors` with `percent` and `maxBodySize`. Copies go out in the background and their responses are dropped. Unlike Traefik: bodies without a `Content-Length` are not copied, the default body limit is 1 MiB instead of unlimited, the share is spread evenly instead of random, and no `mirrorBody = false`. |
| Circuit breaker on error ratio or latency | Traefik `CircuitBreaker`, Envoy outlier detection | Done: `circuit_breaker = { error_ratio = 0.3, latency = "500ms", latency_ratio = 0.5, window = "10s", min_requests = 20, open_duration = "30s" }` on a pool, with closed, open and half open states. Per backend like Envoy's outlier detection (an open backend is skipped, `503` only when none is left) instead of per service like Traefik. `error_ratio` covers Traefik's `NetworkErrorRatio()` and `ResponseCodeRatio()` (statuses in `error_status`), `latency` + `latency_ratio` its `LatencyAtQuantileMS()`. Unlike Traefik: no expression language, one trial request when half open instead of a `recoveryDuration` ramp, fixed instead of sliding windows, and the answer of an open pool is always `503`. |
| Slow start for recovered or new backends | Nginx Plus `slow_start`, HAProxy `slowstart` | Done: `slow_start = "30s"` on a pool. The share of a backend grows linearly from nothing to full after it joins at runtime (admin API, DNS, Docker and other discovery) or recovers from active or passive health checks or an open circuit breaker, like Nginx Plus. Applies to `round_robin`, `weighted_round_robin`, `random`, `random_choose`, `least_conn` and `first`; hash and `cookie` policies ignore it, as in Nginx Plus. Unlike HAProxy: no ramp for backends listed in the configuration at start or reload, and no ramp of `maxconn`. |
| Backend drain and maintenance states through CLI and admin API | HAProxy runtime API (`set server state drain`) | Done: `rxh upstream drain\|maintenance\|ready POOL ADDRESS` and `PUT /pools/{name}/upstreams/state` with `ready`, `drain` and `maintenance`, like HAProxy's `ready`, `drain` and `maint`. Drain keeps the `cookie` sticky sessions and takes no new ones; maintenance takes nothing; requests in flight finish in both. Runtime only like HAProxy without `server-state-file`, but kept across reloads. Unlike HAProxy: health checks keep running in maintenance and there is no drain through `set weight 0`. Applies to HTTP, TCP and UDP pools. |
| Consistent hashing with bounded loads, Maglev | Envoy, HAProxy `hash-type consistent` | Done: `hash_type = "maglev"` on a pool maps the keys of the hash policies (`ip_hash`, `client_ip_hash`, `uri_hash`, `query`, `header`) through a Maglev table of 65537 entries (the default of Envoy) instead of rendezvous hashing, and `hash_balance_factor = 125` bounds the load of each backend to that percentage of the average, like HAProxy `hash-balance-factor` and Envoy `hash_balance_factor`, with either hash type. Unlike HAProxy and Envoy: no ketama ring (rendezvous hashing is the consistent hash and moves the same keys), the table size is fixed, weights are ignored by hash policies, and the keys of an unavailable or full backend go to the next one in rendezvous order instead of rebuilding the table. |
| Retry budgets and hedged requests | Envoy | Done: `retry_budget = { percent = 20, min_retries = 3 }` on a pool bounds the requests retrying at the same time to a percentage of the requests in flight, with a floor, like Envoy `retry_budget` (`budget_percent`, `min_retry_concurrency`, same defaults); over it a request is not retried and the failed attempt is the answer. `hedge_delay = "100ms"` sends a retryable HTTP request (no body, method of `retry_match.method`) without response headers after the delay to a second backend too, the first response wins and the other request is cancelled, like Envoy `hedge_policy` with `hedge_on_per_try_timeout`. Hedges count against the budget. Unlike Envoy: the budget covers connect, round trip and status retries of HTTP and connect retries of `tcp` alike and is counted per process; a request holds its place in the budget until it ends, not per attempt; the hedge has its own delay instead of the per try timeout, at most one hedge per request, only on a different backend (so not with hash policies or `cookie` sessions), and no `initial_requests` or `additional_request_chance`. |
| Per backend connection limits and queueing | HAProxy `maxconn` + queue | Done: `max_connections` on a pool caps the requests in flight (connections on `tcp` servers, sessions on `udp`) of each backend, like HAProxy `maxconn`; a backend at its limit is skipped by every policy. When all usable backends are at the limit, up to `queue_size` requests wait in one queue per pool (HAProxy `maxqueue`, but per pool, not per server) for at most `queue_timeout` (default 5s, HAProxy `timeout queue`), then get `503` (`tcp`: the connection is closed). Without `queue_size`, and when every backend is down, the answer is immediate. One value for all the backends of a pool (no per backend `maxconn`), counted per process; requests arriving while others wait may take a free slot first (no strict order, no priorities); a `cookie` session whose backend is full goes to another backend instead of waiting for its own; `udp` datagrams are dropped, not queued. |
| Redirect and rewrite rules with regex | Nginx `rewrite`, Traefik `RedirectRegex`/`ReplacePath` | HTTP to HTTPS, `redirect` and `rewrite` with placeholders exist; regex captures do not. |
| Custom error pages per status | Traefik `Errors`, Nginx `error_page`, NPM | Done: `error_pages = { "404" = "404.html", "5xx" = "50x.html" }` on an `http` server replaces the body of the errors RXH answers itself (no route, IP lists, rate limits, basic auth, body size, `502`/`503`/`504` without a backend, file server errors), status and headers kept, an exact code before its class, like Nginx `error_page` with a file. Upstream errors keep going through `handle_response` (Nginx `proxy_intercept_errors`, Traefik `Errors`). Unlike Nginx and Traefik: per server, not per route; pages are static files read at start and reload, not a URI handled by a route or another service; no status change (`error_page 404 =200`); no `{status}` placeholders in the page. |
| gRPC health checks and gRPC-Web | Envoy, Traefik | Done: `health.grpc = true` (with an optional `health.grpc_service`) checks backends with `grpc.health.v1.Health/Check` over HTTP/2 and passes on `SERVING`, like Envoy `grpc_health_check` and Traefik `healthCheck.mode = grpc`. `grpc_web = true` on an `h2c` pool translates `application/grpc-web` and `application/grpc-web-text` requests to gRPC and the responses back, trailers as the last body frame, like the Envoy `grpc_web` filter. Missing: the streaming `Watch` call (checks poll), per-check TLS settings (the pool's are used), and CORS options of its own (`cors` on the route covers browsers). |
| Splice/zero-copy for layer 4 on Linux | HAProxy | Done: `splice(2)` on `tcp` servers when both sides are plain TCP; buffered copy with TLS, `unix/` backends and on other systems. Always on, no option like `nosplice`. |

### Observability and operations

| Feature | Inspired by | Notes |
|---|---|---|
| OpenTelemetry tracing (W3C trace context propagation) | Traefik, Envoy | Done: `[tracing]` sends one server span per HTTP request over OTLP/HTTP JSON and continues or starts the `traceparent` sent to backends, with parent-based ratio sampling (`sample_ratio`). No OTLP/gRPC, no collector headers, no per-attempt client spans, no layer 4 spans. |
| Dashboard web UI and management UI | Traefik dashboard, Nginx Proxy Manager | Done: `GET /dashboard` on the admin API is a web UI embedded in the binary (Svelte, compiled files committed, no external resource, no Bun or Node to build RXH). Overview with one hour of requests per second by status class, latency p50/p95/p99, errors, requests in flight and healthy backends, per pool and per server (`GET /stats/history`, one sample every 5 seconds, in memory); Hosts, Pools, Certificates and Settings with a form field for every configuration key, generated from the JSON schema, and a TOML view of every table and file. A save is written to the configuration file (comments outside the edited table kept), validated, applied with a reload and rolled back when either fails (`/config/files`, `/config/entities`). Drain, maintenance and ready per backend; reload, certificate reload, upgrade and stop. Secrets show as `***`. The page signs in with the accounts of `[admin] users` (name and password, a session cookie), creates the first user on first run, shows a user without the `admin` role the Overview and Hosts tabs with the buttons its permissions on each host allow, and gives an administrator a Users tab to manage users, roles and their grants; with `[admin] token` the token can be given instead and is kept for the browser tab; with `[admin.oidc]` a "Sign in with" button signs in through the provider. Not done: certificate upload or issuing from the page (certificate files and ACME are configured through their forms), a log viewer, history beyond one hour (Prometheus scrapes `/metrics`), editing what Docker, Consul, etcd, Nomad or Kubernetes generate (shown read only). |
| Access log filters and sampling | Traefik access logs | Done: `[log]` `status` and `min_duration` always write the matching lines (any filter matching is enough, like Traefik), `sample_ratio` writes a random share of the others. No `retryAttempts` filter, no per-server filters, no field selection. |
| Documentation site with a guide per use case | Caddy, Traefik documentation | Done: mdBook site built from `docs/` (`mdbook build docs`, published to GitHub Pages by `.github/workflows/docs.yml`) with guides for an HTTP load balancer, a TLS gateway, Docker and layer 4, next to the configuration reference. Every `toml` block of the guides is a complete configuration validated by the tests, and links between pages are checked. No versioned docs per release; links from the reference to files outside `docs/` (examples, `dist/`) work on GitHub, not on the site. |
| Health check events to webhooks | Caddy events, HAProxy agent checks | |
| Plugin or WASM middleware | Traefik plugins, Envoy WASM | |
| State shared between instances (clustering) | HAProxy `peers` (stick tables), Traefik Enterprise distributed rate limit, Envoy global rate limit | Done: `[cluster]` (`listen`, `peers`, `secret`, `interval`). Every `interval` (1s) each instance sends its peers, over UDP, the rate limit tokens it took per client and the passive health failures of its backends; a peer takes those tokens from its own buckets and counts those failures as its own, and sends neither on. Peers are `host:port` names resolved on every send, so Docker Swarm `tasks.SERVICE` and a Kubernetes headless Service find every replica (guide with a stack file and manifests: `docs/guides/cluster.md`). Datagrams of at most 1200 bytes signed with HMAC-SHA256, with a sender id, sequence and time against tampering and replays; clients only appear as keyed hashes; not encrypted. The `cookie` and hash policies already agree between instances with the same configuration. Unlike HAProxy peers and Envoy: eventually consistent within one `interval` (a burst can pass `burst` by the requests of one interval on each other instance), no full resync for a new instance (it starts with full buckets), no stick tables, and no external store (Redis). Not shared: active health checks, drain and maintenance states, circuit breakers, the cache. `[cluster]` changes need a restart. |
