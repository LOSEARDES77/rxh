//! `rxh adapt`: converts a Caddyfile or an nginx configuration into RXH
//! TOML. What has no RXH equivalent is left out and reported.

mod caddyfile;
mod directive;
mod guard;
mod nginx;
mod output;

use std::path::Path;

use crate::cli::Adapter;

/// A converted file.
pub(crate) struct Adapted {
    pub toml: String,
    /// What was left out, with the line it comes from.
    pub warnings: Vec<String>,
    /// No server could be converted.
    pub is_empty: bool,
    /// Access control was lost, and nobody accepted that.
    pub is_unsafe: bool,
}

/// Converts `text`, read from `source`, with `adapter`. Requests whose access
/// control has no equivalent are refused, or left open with `allow_open`.
pub(crate) fn adapt(
    text: &str,
    adapter: Adapter,
    source: &str,
    allow_open: bool,
) -> Result<Adapted, String> {
    let mut out = output::Output {
        allow_open,
        ..output::Output::default()
    };
    match adapter {
        Adapter::Caddyfile => caddyfile::convert(text, &mut out)?,
        Adapter::Nginx => nginx::convert(text, Path::new(source), &mut out)?,
    }
    out.sort_servers();
    out.warnings.sort_by_key(|(line, _)| *line);
    Ok(Adapted {
        toml: out.to_toml(source),
        is_empty: out.servers.is_empty(),
        is_unsafe: out.is_unsafe,
        warnings: out
            .warnings
            .iter()
            .map(|(line, warning)| format!("line {line}: {warning}"))
            .collect(),
    })
}

/// The adapter for a file: from its name (`Caddyfile`, `nginx.conf`,
/// `*.conf`), else nginx when a line ends with `;`.
pub(crate) fn detect(path: &Path, text: &str) -> Adapter {
    let name: String = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.contains("caddyfile") {
        return Adapter::Caddyfile;
    }
    if name.contains("nginx") || name.ends_with(".conf") {
        return Adapter::Nginx;
    }
    let nginx: bool = text.lines().any(|line| {
        let code: &str = line.split('#').next().unwrap_or_default();
        code.trim_end().ends_with(';')
    });
    if nginx {
        Adapter::Nginx
    } else {
        Adapter::Caddyfile
    }
}

#[cfg(test)]
mod tests {
    use rxh_core::config::Config;
    use rxh_core::placeholder::{self, Lookup};
    use toml::{Table, Value};

    use super::*;

    /// The converted document, checked by RXH's own parser, and the warnings.
    fn convert(text: &str, adapter: Adapter) -> (Table, Vec<String>) {
        let adapted: Adapted = adapt(text, adapter, "test", /* allow_open= */ false).unwrap();
        let expanded = placeholder::expand(&adapted.toml, |lookup| match lookup {
            Lookup::Env(name) => Ok(format!("{}.test:80", name.to_ascii_lowercase())),
            Lookup::File(path) => Err(format!("{path} is not read in tests")),
        });
        if let Err(err) = Config::from_toml(&expanded.unwrap()) {
            panic!("{err}\n{}", adapted.toml);
        }
        let document: Table = adapted.toml.parse().unwrap();
        (document, adapted.warnings)
    }

    fn servers(document: &Table) -> &[Value] {
        document["server"].as_array().unwrap()
    }

    fn routes(server: &Value) -> &[Value] {
        server["match"].as_array().unwrap()
    }

    fn has_warning(warnings: &[String], line: usize, text: &str) -> bool {
        warnings
            .iter()
            .any(|warning| warning.starts_with(&format!("line {line}: ")) && warning.contains(text))
    }

    fn value(toml: &str) -> Value {
        toml::from_str::<Table>(&format!("v = {toml}")).unwrap()["v"].clone()
    }

    #[test]
    fn caddyfile_site_with_a_load_balanced_reverse_proxy() {
        let text = "example.com www.example.com {\n\
                    \treverse_proxy 10.0.0.1:3000 10.0.0.2 {\n\
                    \t\tlb_policy least_conn\n\t\tlb_retries 2\n\t\thealth_uri /health\n\
                    \t\theader_up X-Origin rxh\n\t}\n}\n";
        let (document, warnings) = convert(text, Adapter::Caddyfile);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            document["upstream"]["example_com"],
            value(
                "{ policy = \"least_conn\", backends = [\"10.0.0.1:3000\", \"10.0.0.2:80\"], \
                 retries = 2, health = { uri = \"/health\" } }"
            )
        );
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        assert_eq!(server["listen"].as_str(), Some("0.0.0.0:443"));
        assert_eq!(
            server["host"],
            value("[\"example.com\", \"www.example.com\"]")
        );
        assert_eq!(server["tls"].as_str(), Some("auto"));
        assert_eq!(
            routes(server),
            [value(
                "{ forward = \"@example_com\", request = { headers = { set = { X-Origin = \
                 \"rxh\" } } } }"
            )]
        );
    }

    #[test]
    fn caddyfile_routes_follow_caddy_directive_order() {
        let text = ":8080 {\n\tencode gzip\n\theader -Server\n\tfile_server\n\
                    \treverse_proxy /api/* :3000\n\thandle_path /static/* {\n\
                    \t\troot * /srv/static\n\t\tfile_server browse\n\t}\n\
                    \tredir /old /new permanent\n}\n";
        let (document, warnings) = convert(text, Adapter::Caddyfile);
        assert!(warnings.is_empty(), "{warnings:?}");
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        assert_eq!(server["listen"].as_str(), Some("0.0.0.0:8080"));
        assert!(server.get("tls").is_none());
        assert_eq!(
            routes(server),
            [
                value(
                    "{ path = [\"/old\"], redirect = { to = \"/new\", status = 301 }, response = \
                     { headers = { remove = [\"Server\"] } }, ignore_case = true }"
                ),
                value(
                    "{ path = [\"/static/*\"], uri = \"/static\", serve = { root = \"/srv/static\", \
                     browse = true, dotfiles = true }, encode = [\"gzip\"], response = { headers = \
                     { remove = [\"Server\"] } }, ignore_case = true }"
                ),
                value(
                    "{ path = [\"/api/*\"], forward = \"127.0.0.1:3000\", response = { headers \
                     = { remove = [\"Server\"] } }, encode = [\"gzip\"], ignore_case = true }"
                ),
                value(
                    "{ serve = { root = \".\", browse = false, dotfiles = true }, encode = \
                     [\"gzip\"], response = { headers = { remove = [\"Server\"] } } }"
                ),
            ]
        );
    }

    #[test]
    fn caddyfile_global_options_tls_files_and_basic_auth() {
        let text = "{\n\temail ops@example.com\n\tadmin off\n\thttp_port 8080\n\
                    \tauto_https disable_redirects\n\tgrace_period 10s\n}\n\
                    a.example.com {\n\ttls /certs/a.pem /certs/a.key\n\
                    \tbasic_auth {\n\t\tbob $2b$12$gy7i8SeTmMJhASGF0qP8AOC5Z4MtS8GfD3Vm9DlcQNsqkF2qdwBtO\n\t}\n\treverse_proxy localhost:3000\n}\n\
                    b.example.com {\n\treverse_proxy localhost:4000\n}\n";
        let (document, warnings) = convert(text, Adapter::Caddyfile);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(document["grace_period"].as_str(), Some("10s"));
        assert_eq!(document["admin"], value("{ enabled = false }"));
        assert_eq!(
            document["acme"],
            value("{ email = \"ops@example.com\", http_port = 8080 }")
        );
        let [a, b] = servers(&document) else {
            panic!("two servers expected");
        };
        assert_eq!(
            a["tls"],
            value("{ cert = \"/certs/a.pem\", key = \"/certs/a.key\" }")
        );
        // disable_redirects applies to certificate files too.
        assert_eq!(a["https_redirect"].as_bool(), Some(false));
        assert_eq!(
            routes(a)[0]["basic_auth"],
            value(
                "{ users = { bob = \"$2b$12$gy7i8SeTmMJhASGF0qP8AOC5Z4MtS8GfD3Vm9DlcQNsqkF2qdwBtO\" } }"
            )
        );
        assert_eq!(b["tls"].as_str(), Some("auto"));
        assert_eq!(b["https_redirect"].as_bool(), Some(false));
    }

    #[test]
    fn caddyfile_single_site_without_braces_and_placeholders() {
        let text = "localhost:2015\n\nreverse_proxy {$BACKEND} {$OTHER:127.0.0.1:9}\n\
                    redir /docs https://docs.example.com{http.request.uri.path}\n";
        let (document, warnings) = convert(text, Adapter::Caddyfile);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(has_warning(&warnings, 1, "internal CA on 127.0.0.1:2015"));
        assert!(has_warning(
            &warnings,
            3,
            "default value of {$OTHER:127.0.0.1:9}"
        ));
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        assert_eq!(server["listen"].as_str(), Some("127.0.0.1:2015"));
        assert!(server.get("tls").is_none());
        assert_eq!(
            routes(server),
            [
                value(
                    "{ path = [\"/docs\"], redirect = \"https://docs.example.com{path}\", \
                     ignore_case = true }"
                ),
                value("{ forward = [\"{env.BACKEND}\", \"{env.OTHER}\"] }"),
            ]
        );
    }

    #[test]
    fn caddyfile_reports_what_it_leaves_out() {
        let text = "(common) {\n\tencode gzip\n}\n\n:80 {\n\t@bot expression {http.agent}\n\
                    \treverse_proxy @bot :1\n\tphp_fastcgi :9000\n\treverse_proxy :3000 {\n\
                    \t\tlb_policy fancy\n\t}\n}\n:81 {\n\timport common\n}\n";
        let (document, warnings) = convert(text, Adapter::Caddyfile);
        for (line, text) in [
            (1, "snippet (common)"),
            (6, "expression matcher of @bot"),
            (8, "directive php_fastcgi"),
            (10, "lb_policy fancy"),
            (13, "nothing rxh can serve"),
            (14, "directive import"),
        ] {
            assert!(has_warning(&warnings, line, text), "{text}: {warnings:?}");
        }
        let [server] = servers(&document) else {
            panic!("only the :80 site can be served");
        };
        assert_eq!(routes(server), [value("{ forward = \"127.0.0.1:3000\" }")]);
    }

    #[test]
    fn caddyfile_syntax_errors_are_errors() {
        let err = adapt(
            "a.com {\n\treverse_proxy :1\n",
            Adapter::Caddyfile,
            "x",
            false,
        )
        .err()
        .unwrap();
        assert!(err.contains("line 1"), "{err}");
    }

    #[test]
    fn nginx_upstream_and_tls_server() {
        let text = "events { worker_connections 1024; }\nhttp {\n\
                    upstream app {\n least_conn;\n server 10.0.0.1:8080 weight=3;\n\
                    server 10.0.0.2 max_fails=2 fail_timeout=30;\n server 10.0.0.3 backup;\n keepalive 16;\n}\n\
                    server {\n listen 443 ssl;\n server_name example.com .example.org;\n\
                    ssl_certificate /etc/ssl/cert.pem;\n ssl_certificate_key /etc/ssl/key.pem;\n\
                    location / {\n  proxy_pass http://app;\n  proxy_set_header Host $host;\n\
                    proxy_set_header X-Team web;\n }\n}\n}\n";
        let (document, warnings) = convert(text, Adapter::Nginx);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            document["upstream"]["app"],
            value(
                "{ policy = \"least_conn\", keepalive_idle_conns_per_host = 16, backends = \
                 [{ address = \"10.0.0.1:8080\", weight = 3 }, \"10.0.0.2:80\", \
                 { address = \"10.0.0.3:80\", backup = true }], \
                 passive = { max_fails = 2, fail_duration = \"30s\" } }"
            )
        );
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        assert_eq!(server["listen"].as_str(), Some("0.0.0.0:443"));
        assert_eq!(
            server["host"],
            value("[\"example.com\", \"example.org\", \"*.example.org\"]")
        );
        assert_eq!(
            server["tls"],
            value("{ cert = \"/etc/ssl/cert.pem\", key = \"/etc/ssl/key.pem\" }")
        );
        // nginx does not redirect to HTTPS on its own.
        assert_eq!(server["https_redirect"].as_bool(), Some(false));
        assert_eq!(
            routes(server),
            [value(
                "{ forward = \"@app\", request = { headers = { set = { X-Team = \"web\" } } } }"
            )]
        );
    }

    #[test]
    fn nginx_locations_in_nginx_order_with_inherited_settings() {
        let text = "server {\n listen 127.0.0.1:8080;\n root /srv/www;\n index index.html;\n\
                    gzip on;\n client_max_body_size 10m;\n add_header X-Site www;\n\
                    location /api/ {\n  proxy_pass http://127.0.0.1:3000;\n }\n\
                    location /api/v2/ {\n  proxy_pass https://v2.internal;\n\
                    add_header X-Api v2;\n }\n\
                    location = /old {\n  return 308 https://$server_name/new?$args;\n }\n\
                    location /files/ {\n  alias /srv/files/;\n  autoindex on;\n }\n\
                    server_name example.com;\n}\n";
        let (document, warnings) = convert(text, Adapter::Nginx);
        assert!(warnings.is_empty(), "{warnings:?}");
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        assert_eq!(server["listen"].as_str(), Some("127.0.0.1:8080"));
        assert!(server.get("tls").is_none());
        let common = "encode = [\"gzip\"], request = { max_body_size = \"10MiB\" }";
        let site = "response = { headers = { set = { X-Site = \"www\" } } }";
        assert_eq!(
            routes(server),
            [
                value(
                    "{ path = \"/old\", redirect = { to = \"https://example.com/new?{query}\", \
                     status = 308 }, request = { max_body_size = \"10MiB\" }, response = \
                     { headers = { set = { X-Site = \"www\" } } } }"
                ),
                value(&format!(
                    "{{ path = \"/api/v2/*\", forward = \"https://v2.internal\", {common}, \
                     response = {{ headers = {{ set = {{ X-Api = \"v2\" }} }} }} }}"
                )),
                value(&format!(
                    "{{ path = \"/files/*\", uri = \"/files\", serve = {{ root = \"/srv/files/\", browse = true, \
                     dotfiles = true, index = [\"index.html\"] }}, {common}, {site} }}"
                )),
                value(&format!(
                    "{{ path = \"/api/*\", forward = \"127.0.0.1:3000\", {common}, {site} }}"
                )),
                value(&format!(
                    "{{ serve = {{ root = \"/srv/www\", browse = false, dotfiles = true, \
                     index = [\"index.html\"] }}, {common}, {site} }}"
                )),
            ]
        );
    }

    /// The `try_files` of the last route, and the warnings.
    fn converted_try_files(text: &str, adapter: Adapter) -> (Option<Value>, Vec<String>) {
        let (document, warnings) = convert(text, adapter);
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        let route = routes(server).last().unwrap();
        let files = route.get("serve").and_then(|serve| serve.get("try_files"));
        (files.cloned(), warnings)
    }

    #[test]
    fn caddyfile_try_files_of_a_file_server() {
        let site = |body: &str| format!(":80 {{\n\troot * /srv\n{body}}}\n");
        for (body, expected) in [
            (
                "\ttry_files {path} /index.html\n\tfile_server\n",
                "[\"{path}\", \"/index.html\"]",
            ),
            (
                "\ttry_files {http.request.uri.path} {path}.html {path}/ =404\n\tfile_server\n",
                "[\"{path}\", \"{path}.html\", \"{path}/\"]",
            ),
            (
                "\thandle {\n\t\ttry_files {path} /app.html\n\t\tfile_server\n\t}\n",
                "[\"{path}\", \"/app.html\"]",
            ),
            (
                "\ttry_files {path} /index.html\n\trespond /1/* 403\n\tfile_server\n",
                "[\"{path}\", \"/index.html\"]",
            ),
        ] {
            let (files, warnings) = converted_try_files(&site(body), Adapter::Caddyfile);
            assert!(warnings.is_empty(), "{body}: {warnings:?}");
            assert_eq!(files, Some(value(expected)), "{body}");
        }
        // Forms with another meaning, or another reader of the new path.
        for body in [
            "\ttry_files {path} /index.php?{query}\n\tfile_server\n",
            "\ttry_files {path} /index.html {\n\t\tpolicy most_recently_modified\n\t}\n\tfile_server\n",
            "\ttry_files {path} /*.html\n\tfile_server\n",
            "\ttry_files {path} /index.html\n\tfile_server {\n\t\troot /other\n\t}\n",
            "\ttry_files {path} /index.html\n\tfile_server /static/*\n",
            "\ttry_files {path} /index.html\n\treverse_proxy :3000\n",
            // Caddy refuses these files under any name.
            "\ttry_files {path} /Admin/a.html\n\trespond /admin/* 403\n\tfile_server\n",
            "\ttry_files {path} {path}.html\n\trespond /admin.html 403\n\tfile_server\n",
        ] {
            let (files, warnings) = converted_try_files(&site(body), Adapter::Caddyfile);
            assert!(
                has_warning(&warnings, 3, "directive try_files"),
                "{body}: {warnings:?}"
            );
            assert_eq!(files, None, "{body}");
        }
    }

    #[test]
    fn nginx_try_files_of_a_location() {
        let site = |body: &str| format!("server {{\nlisten 80;\nroot /srv;\n{body}}}\n");
        for (body, expected) in [
            (
                "location / {\ntry_files $uri $uri/ /index.html;\n}\n",
                "[\"{path}\", \"{path}/\", \"/index.html\"]",
            ),
            (
                "try_files $uri $uri/ /index.html;\n",
                "[\"{path}\", \"{path}/\", \"/index.html\"]",
            ),
            (
                "location / {\ntry_files $uri $uri.html $uri/ =404;\n}\n",
                "[\"{path}\", \"{path}.html\", \"{path}/\"]",
            ),
            // The pattern does not match the fallback.
            (
                "location ~ /\\. {\ndeny all;\n}\n\
                 location / {\ntry_files $uri $uri/ /index.html;\n}\n",
                "[\"{path}\", \"{path}/\", \"/index.html\"]",
            ),
        ] {
            let (files, warnings) = converted_try_files(&site(body), Adapter::Nginx);
            assert!(warnings.is_empty(), "{body}: {warnings:?}");
            assert_eq!(files, Some(value(expected)), "{body}");
        }
        for body in [
            "location / {\ntry_files $uri $uri/ /index.php?$args;\n}\n",
            "location / {\ntry_files $uri $uri/ =403;\n}\n",
            "location / {\ntry_files $uri $uri/ @app;\n}\n",
            // Another location answers the fallback.
            "location / {\ntry_files $uri $uri/ /app/index.html;\n}\n\
             location /app/ {\nproxy_pass http://127.0.0.1:1;\n}\n",
            "location / {\ntry_files $uri $uri/ /index.php;\n}\n\
             location ~ \\.php$ {\nproxy_pass http://127.0.0.1:1;\n}\n",
            "location /app/ {\ntry_files $uri $uri/ /index.html;\n}\n",
        ] {
            let (files, warnings) = converted_try_files(&site(body), Adapter::Nginx);
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("try_files $uri")),
                "{body}: {warnings:?}"
            );
            assert_eq!(files, None, "{body}");
        }
    }

    #[test]
    fn nginx_redirect_server_and_stream_block() {
        let text = "http {\n server {\n  listen 80;\n  server_name a.example.com;\n\
                    return 301 https://$host$request_uri;\n }\n}\n\
                    stream {\n upstream db { server 10.0.0.5:5432; }\n\
                    server {\n  listen 5432;\n  proxy_pass db;\n  proxy_timeout 1m;\n }\n\
                    server {\n  listen 53 udp;\n  listen 53;\n  proxy_pass 10.0.0.53:53;\n }\n}\n";
        let (document, warnings) = convert(text, Adapter::Nginx);
        assert!(warnings.is_empty(), "{warnings:?}");
        let [web, db, dns_tcp, dns_udp] = servers(&document) else {
            panic!("four servers expected");
        };
        assert_eq!(web["host"].as_str(), Some("a.example.com"));
        assert_eq!(
            routes(web),
            [value(
                "{ redirect = { to = \"https://{host}{uri}\", status = 301 } }"
            )]
        );
        assert_eq!(
            db,
            &value(
                "{ listen = \"0.0.0.0:5432\", protocol = \"tcp\", forward = \"@db\", \
                 idle_timeout = \"1m\" }"
            )
        );
        assert_eq!(dns_tcp["protocol"].as_str(), Some("tcp"));
        assert_eq!(
            dns_udp,
            &value("{ listen = \"0.0.0.0:53\", protocol = \"udp\", forward = \"10.0.0.53:53\" }")
        );
    }

    #[test]
    fn nginx_reports_what_it_leaves_out() {
        let text = "include mime.types;\nserver {\n listen 80;\n\
                    location ~ \\.php$ { fastcgi_pass unix:/run/php.sock; }\n\
                    location /x { proxy_pass http://$backend; }\n\
                    location /y { return 200 ok; }\n\
                    location / { proxy_pass http://127.0.0.1:3000/app/; \
                    proxy_set_header X-Real-IP $remote_addr; }\n}\n";
        let (document, warnings) = convert(text, Adapter::Nginx);
        for (line, text) in [
            (1, "include"),
            (4, "fastcgi_pass: answered with a plain 403"),
            (5, "with variables"),
            (6, "return 200 ok: answered with a plain 403"),
            (7, "variable $remote_addr"),
        ] {
            assert!(has_warning(&warnings, line, text), "{text}: {warnings:?}");
        }
        let [server] = servers(&document) else {
            panic!("one server expected");
        };
        // nginx would not have sent those requests to another location.
        assert_eq!(
            routes(server),
            [
                denied("path = \"*.php\""),
                denied("path = \"/x*\""),
                denied("path = \"/y*\""),
                value("{ forward = \"127.0.0.1:3000\", rewrite = \"/app{path}\" }")
            ]
        );
    }

    const HASH: &str = "$2b$12$gy7i8SeTmMJhASGF0qP8AOC5Z4MtS8GfD3Vm9DlcQNsqkF2qdwBtO";

    /// The route that answers `403` to the requests of `matchers`.
    fn denied(matchers: &str) -> Value {
        let comma = if matchers.is_empty() { "" } else { ", " };
        value(&format!(
            "{{ {matchers}{comma}ip_deny = [\"0.0.0.0/0\", \"::/0\"], redirect = \"/\" }}"
        ))
    }

    /// The routes of the only server of `text`, and whether the conversion
    /// counts as unsafe.
    fn converted(text: &str, adapter: Adapter, allow_open: bool) -> (Vec<Value>, bool) {
        let adapted: Adapted = adapt(text, adapter, "test", allow_open).unwrap();
        if let Err(err) = Config::from_toml(&adapted.toml) {
            panic!("{err}\n{}", adapted.toml);
        }
        let document: Table = adapted.toml.parse().unwrap();
        let [server] = servers(&document) else {
            panic!("one server expected: {}", adapted.toml);
        };
        (routes(server).to_vec(), adapted.is_unsafe)
    }

    fn caddy(body: &str) -> (Vec<Value>, bool) {
        converted(&format!(":80 {{\n{body}\n}}\n"), Adapter::Caddyfile, false)
    }

    fn nginx(body: &str) -> (Vec<Value>, bool) {
        converted(
            &format!("server {{\nlisten 80;\n{body}\n}}\n"),
            Adapter::Nginx,
            false,
        )
    }

    /// Paths without letters, so that the difference in case does not count.
    #[test]
    fn caddyfile_catch_all_handle_goes_last() {
        for matcher in ["@admin path /1/*", "@admin {\npath /1/*\nmethod GET\n}"] {
            let (routes, is_unsafe) = caddy(&format!(
                "handle {{\nreverse_proxy :1\n}}\nhandle @admin {{\nbasic_auth {{\nbob {HASH}\n}}\n\
                 reverse_proxy :2\n}}\n{matcher}"
            ));
            assert!(!is_unsafe);
            assert_eq!(routes.len(), 2);
            assert_eq!(routes[0]["forward"].as_str(), Some("127.0.0.1:2"));
            assert!(routes[0].get("basic_auth").is_some());
            assert_eq!(routes[1], value("{ forward = \"127.0.0.1:1\" }"));
        }
    }

    #[test]
    fn caddyfile_route_keeps_its_order() {
        let (routes, _) = caddy("route {\nreverse_proxy /1/* :1\nredir * /login\n}");
        assert_eq!(
            routes,
            [
                value("{ path = [\"/1/*\"], forward = \"127.0.0.1:1\" }"),
                value("{ redirect = \"/login\" }"),
            ]
        );
        // The password comes after the first proxy, as written.
        let (routes, _) = caddy(&format!(
            "route {{\nreverse_proxy /1/* :1\nbasic_auth {{\nbob {HASH}\n}}\nreverse_proxy :2\n}}"
        ));
        assert!(routes[0].get("basic_auth").is_none());
        assert!(routes[1].get("basic_auth").is_some());
    }

    #[test]
    fn caddyfile_guards_follow_the_requests_they_match() {
        let auth = format!("basic_auth /1/* {{\nbob {HASH}\n}}");
        let users = format!("basic_auth = {{ users = {{ bob = \"{HASH}\" }} }}");
        // A guard with a path covers the part of each route it matches.
        let (routes, is_unsafe) = caddy(&format!(
            "{auth}\nreverse_proxy /1/2/* :1\nreverse_proxy /3/* :3\nreverse_proxy :2"
        ));
        assert!(!is_unsafe);
        assert_eq!(
            routes,
            [
                value(&format!(
                    "{{ path = [\"/1/2/*\"], forward = \"127.0.0.1:1\", {users} }}"
                )),
                value("{ path = [\"/3/*\"], forward = \"127.0.0.1:3\" }"),
                value(&format!(
                    "{{ path = [\"/1/*\"], forward = \"127.0.0.1:2\", {users} }}"
                )),
                value("{ forward = \"127.0.0.1:2\" }"),
            ]
        );
        // One in a `handle` without an action covers what runs after it.
        let (routes, _) = caddy(&format!(
            "handle /1/* {{\nbasic_auth {{\nbob {HASH}\n}}\n}}\nreverse_proxy :2"
        ));
        assert_eq!(
            routes,
            [
                value(&format!(
                    "{{ path = [\"/1/*\"], forward = \"127.0.0.1:2\", {users} }}"
                )),
                value("{ forward = \"127.0.0.1:2\" }"),
            ]
        );
        // Inside `handle_path`, paths have no prefix in Caddy.
        let (routes, _) = caddy(&format!("handle_path /9/* {{\n{auth}\nfile_server\n}}"));
        assert_eq!(routes[0]["path"], value("[\"/9/1/*\"]"));
        assert!(routes[0].get("basic_auth").is_some());
        assert!(routes[1].get("basic_auth").is_none());
    }

    #[test]
    fn caddyfile_forward_auth_and_refused_requests() {
        let (routes, is_unsafe) = caddy(
            "forward_auth auth:9091 {\nuri /verify?rd=1\ncopy_headers Remote-User {\nRemote-Groups\n}\n}\n\
             @outside not remote_ip 10.0.0.0/8 private_ranges\n\
             @bad remote_ip 192.0.2.0/24\nrespond @bad 403\nrespond /1/* 403\n\
             respond @outside 403\nreverse_proxy :1",
        );
        assert!(!is_unsafe);
        assert_eq!(routes[0], denied("remote_ip = [\"192.0.2.0/24\"]"));
        assert_eq!(routes[1], denied("path = [\"/1/*\"]"));
        assert_eq!(
            routes[2]["forward_auth"],
            value(
                "{ url = \"http://auth:9091/verify?rd=1\", copy_headers = [\"Remote-User\", \
                 \"Remote-Groups\"] }"
            )
        );
        assert_eq!(routes[2]["ip_allow"].as_array().unwrap().len(), 8);
        assert_eq!(routes.len(), 3);

        // A refused `handle` does not let its requests reach the next one.
        let (routes, _) = caddy("handle /1/* {\nrespond 403\n}\nhandle {\nreverse_proxy :1\n}");
        assert_eq!(routes[0], denied("path = [\"/1/*\"]"));
        let (routes, _) = caddy(
            "@in remote_ip 10.0.0.1\nhandle /1/* {\nreverse_proxy @in :2\n}\nhandle {\nreverse_proxy :1\n}",
        );
        assert_eq!(routes[1], denied("path = [\"/1/*\"]"));
    }

    #[test]
    fn caddyfile_access_control_without_an_equivalent_is_refused() {
        for body in [
            "@x expression {http.auth.user.id}\nrespond @x 403\nreverse_proxy :1",
            "@x path_regexp ^/1\nhandle @x {\nbasic_auth {\nbob HASH\n}\n}\nreverse_proxy :1",
            "forward_auth unix//run/auth.sock {\nuri /\n}\nreverse_proxy :1",
            "forward_auth auth:1 {\nuri /\ncopy_headers A>B\n}\nreverse_proxy :1",
            "authorize with policy\nreverse_proxy :1",
            // Clients from elsewhere would get to the second one.
            "@out not remote_ip 10.0.0.0/8\nreverse_proxy @out :2\nreverse_proxy :1",
            "@out expression `!remote_ip('10.0.0.0/8')`\nhandle @out {\nreverse_proxy :2\n}\n\
             reverse_proxy :1",
            "import sso\nreverse_proxy :1",
            "basic_auth {\nbob HASH\n}\nbasic_auth /1/* {\neve HASH\n}\nreverse_proxy /1/* :1",
        ] {
            let body = body.replace("HASH", HASH);
            let (routes, is_unsafe) = caddy(&body);
            assert!(is_unsafe, "{body}");
            assert!(
                routes.iter().all(|route| route.get("ip_deny").is_some()),
                "{body}: {routes:?}"
            );

            // With the risk accepted, the route is there, and no error.
            let text = format!(":80 {{\n{body}\n}}\n");
            let (routes, is_unsafe) = converted(&text, Adapter::Caddyfile, true);
            assert!(!is_unsafe, "{body}");
            assert!(routes.iter().any(|route| route.get("forward").is_some()));
        }
    }

    #[test]
    fn caddyfile_paths_ignore_case() {
        for path in ["/admin/*", "/ADMIN", "/\u{e9}"] {
            let (routes, is_unsafe) = caddy(&format!("respond {path} 403\nreverse_proxy :1"));
            assert!(!is_unsafe, "{path}");
            assert_eq!(
                routes,
                [
                    denied(&format!("path = [\"{path}\"], ignore_case = true")),
                    value("{ forward = \"127.0.0.1:1\" }"),
                ]
            );
        }
        let (routes, _) = caddy("respond /1/* 403\nreverse_proxy :1");
        assert!(routes[0].get("ignore_case").is_none(), "no letters");
        // Another difference between the paths of both still counts.
        assert!(!caddy("respond /a/*/b 403\nreverse_proxy :1").1);
        assert!(
            caddy(&format!(
                "route {{\nreverse_proxy /a/*/b :2\nbasic_auth {{\nbob {HASH}\n}}\nreverse_proxy :1\n}}"
            ))
            .1
        );
    }

    #[test]
    fn caddyfile_handle_path_strips_the_prefix() {
        let site = |body: &str| convert(&format!(":80 {{\n{body}\n}}\n"), Adapter::Caddyfile);
        let (document, warnings) = site(
            "handle_path /1/2/* {\nredir https://b.test{uri}\n}\n\
             handle_path /1/* {\nhandle_path /3/* {\nreverse_proxy :1\n}\n}",
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            routes(&servers(&document)[0]),
            [
                value(
                    "{ path = [\"/1/2/*\"], strip_prefix = \"/1/2\", redirect = \"https://b.test{uri}\" }"
                ),
                value(
                    "{ path = [\"/1/3/*\"], strip_prefix = \"/1/3\", forward = \"127.0.0.1:1\" }"
                ),
            ]
        );

        // `/12` is not inside `/1`: files do not have it, and no other route
        // gets it.
        let (document, warnings) =
            site("handle_path /1* {\nfile_server\n}\nhandle {\nreverse_proxy :1\n}");
        assert!(has_warning(&warnings, 3, "whole path segments"));
        let routes = routes(&servers(&document)[0]);
        assert_eq!(routes[0]["uri"].as_str(), Some("/1"));
        assert_eq!(routes[1], denied("path = [\"/1*\"]"));
        assert_eq!(routes[2], value("{ forward = \"127.0.0.1:1\" }"));
    }

    #[test]
    fn nginx_uri_of_proxy_pass_replaces_the_location() {
        let (document, warnings) = convert(
            "server {\nlisten 80;\n\
             location /a/ { proxy_pass http://h:1/; }\n\
             location /b/c/ { proxy_pass http://h:1/v2/; }\n\
             location = /d { proxy_pass http://h:1/e; }\n\
             location /files { alias /srv; }\n\
             location / { proxy_pass http://h:1/app/; }\n}\n",
            Adapter::Nginx,
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(has_warning(&warnings, 6, "only start with /files"));
        assert_eq!(
            routes(&servers(&document)[0]),
            [
                value("{ path = \"/d\", forward = \"h:1\", rewrite = \"/e\" }"),
                value(
                    "{ path = \"/files*\", uri = \"/files\", serve = { root = \"/srv\", browse = false, dotfiles = true } }"
                ),
                denied("path = \"/files*\""),
                value(
                    "{ path = \"/b/c/*\", forward = \"h:1\", strip_prefix = \"/b/c\", \
                     rewrite = \"/v2{path}\" }"
                ),
                value("{ path = \"/a/*\", forward = \"h:1\", strip_prefix = \"/a\" }"),
                value("{ forward = \"h:1\", rewrite = \"/app{path}\" }"),
            ]
        );

        // Not whole segments on both sides: `/xy` would become `/y`.
        for (location, uri) in [
            ("/x", "/"),
            ("/x/", "/y"),
            ("/x", "/y"),
            ("/x/", "/?a=1&b=/"),
        ] {
            let (document, warnings) = convert(
                &format!(
                    "server {{\nlisten 80;\nlocation {location} {{ proxy_pass http://h:1{uri}; }}\n}}\n"
                ),
                Adapter::Nginx,
            );
            assert!(has_warning(
                &warnings,
                3,
                "forwards the request path unchanged"
            ));
            let route = &routes(&servers(&document)[0])[0];
            assert!(route.get("strip_prefix").is_none() && route.get("rewrite").is_none());
        }

        // What refuses everybody has no use for it.
        let (routes, _) = nginx(
            "location /a/ { proxy_pass http://h:1/b/; return 403; }\n\
             location /b/ { auth_basic x; proxy_pass http://h:1/b/; }",
        );
        assert_eq!(
            routes,
            [denied("path = \"/a/*\""), denied("path = \"/b/*\"")]
        );
    }

    #[test]
    fn caddyfile_removed_request_headers_stay_removed() {
        for matcher in ["", "/1/* "] {
            let (routes, _) = caddy(&format!(
                "request_header {matcher}-Remote-User\nreverse_proxy :1"
            ));
            assert_eq!(
                routes[0]["request"]["headers"]["remove"],
                value("[\"Remote-User\"]"),
                "{matcher:?}"
            );
        }
    }

    #[test]
    fn caddyfile_header_placeholders_become_those_of_rxh() {
        let text = ":80 {\n\treverse_proxy :1 {\n\
                    \t\theader_up X-Real-IP {http.request.remote.host}\n\
                    \t\theader_up X-Url {http.request.scheme}://{host}{http.request.uri}\n\
                    \t\theader_up X-Region {$REGION}\n\
                    \t\theader_up X-User {http.auth.user.id}\n\t}\n}\n";
        let (document, warnings) = convert(text, Adapter::Caddyfile);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            has_warning(&warnings, 6, "unknown placeholder {http.auth.user.id}"),
            "{warnings:?}"
        );
        let set = &routes(&servers(&document)[0])[0]["request"]["headers"]["set"];
        assert_eq!(
            set,
            &value(
                "{ X-Real-IP = \"{remote_ip}\", X-Url = \"{scheme}://{host}{uri}\", \
                 X-Region = \"{env.REGION}\" }"
            )
        );
    }

    #[test]
    fn caddyfile_php_sources_are_not_served() {
        let (routes, _) = caddy("root * /srv\nphp_fastcgi unix//run/php.sock\nfile_server");
        assert_eq!(
            routes[0],
            denied("path = [\"*.php\", \"*.php/*\"], ignore_case = true")
        );
        assert!(routes[1].get("serve").is_some());
    }

    #[test]
    fn caddyfile_client_certificates_bind_and_site_order() {
        let site = |tls: &str| {
            format!(
                "*.example.com {{\ntls /c /k\nreverse_proxy :1\n}}\nadmin.example.com {{\nbind 127.0.0.1 ::1\n\
                 tls {{\n{tls}\n}}\nreverse_proxy :2\n}}\n"
            )
        };
        let text = site("protocols tls1.3\nclient_auth {\ntrust_pool file /ca.pem\n}");
        let (document, warnings) = convert(&text, Adapter::Caddyfile);
        assert!(warnings.is_empty(), "{warnings:?}");
        let [admin, wildcard] = servers(&document) else {
            panic!("two servers expected");
        };
        assert_eq!(wildcard["host"].as_str(), Some("*.example.com"));
        assert_eq!(admin["listen"], value("[\"127.0.0.1:443\", \"[::1]:443\"]"));
        assert_eq!(
            admin["client_auth"],
            value("{ mode = \"require_and_verify\", ca = [\"/ca.pem\"] }")
        );
        assert_eq!(admin["tls_options"], value("{ min_version = \"1.3\" }"));

        // Without the check of the certificate there is no site.
        let text = site("client_auth {\nverifier leaf file /a.pem\n}");
        let adapted = adapt(&text, Adapter::Caddyfile, "test", false).unwrap();
        assert!(adapted.is_unsafe);
        assert!(
            !adapted.toml.contains("admin.example.com"),
            "{}",
            adapted.toml
        );
    }

    #[test]
    fn caddyfile_nested_routes_that_multiply_are_an_error() {
        let mut body = String::from("reverse_proxy :1\n");
        for index in 0..30 {
            body =
                format!("@{index} header X-{index} 1\nroute @{index} {{\nencode gzip\n}}\n{body}");
        }
        let text = format!(":80 {{\n{body}}}\n");
        let err = adapt(&text, Adapter::Caddyfile, "x", false).err().unwrap();
        assert!(err.contains("too many"), "{err}");
    }

    #[test]
    fn nginx_addresses_and_fixed_answers() {
        let (routes, is_unsafe) = nginx(
            "location /a/ { allow 10.0.0.0/8; deny all; proxy_pass http://h:1; }\n\
             location /b/ { deny 10.0.0.1; allow 10.0.0.0/8; deny all; proxy_pass http://h:1; }\n\
             location /c/ { deny 192.0.2.1; proxy_pass http://h:1; }\n\
             location /d/ { deny all; }\nlocation /e/ { return 403; }\n\
             location /f/ { internal; proxy_pass http://h:1; }\n\
             location ~ /\\.ht { deny all; }\n\
             location / { proxy_pass http://h:2; }",
        );
        assert!(!is_unsafe);
        let forward = "forward = \"h:1\"";
        assert_eq!(
            routes,
            [
                denied("path = \"*/.ht*\""),
                value(&format!(
                    "{{ path = \"/a/*\", {forward}, ip_allow = [\"10.0.0.0/8\"] }}"
                )),
                value(&format!(
                    "{{ path = \"/b/*\", {forward}, ip_allow = [\"10.0.0.0/8\"], \
                     ip_deny = [\"10.0.0.1\"] }}"
                )),
                value(&format!(
                    "{{ path = \"/c/*\", {forward}, ip_deny = [\"192.0.2.1\"] }}"
                )),
                denied("path = \"/d/*\""),
                denied("path = \"/e/*\""),
                denied("path = \"/f/*\""),
                value("{ forward = \"h:2\" }"),
            ]
        );
        // A `return` of the server answers before any location.
        let (routes, _) = nginx("return 403;\nlocation / { proxy_pass http://h:1; }");
        assert_eq!(routes, [denied("")]);
    }

    #[test]
    fn nginx_order_of_prefixes_and_regular_expressions() {
        let (routes, _) = nginx(
            "location ^~ /a/ { proxy_pass http://h:1; }\n\
             location /a/b/ { proxy_pass http://h:2; }\n\
             location ~ \\.(php|inc)$ { deny all; }\n\
             location / { proxy_pass http://h:3; }",
        );
        assert_eq!(
            routes,
            [
                denied("path = [\"/a/b/*.php\", \"/a/b/*.inc\"]"),
                value("{ path = \"/a/b/*\", forward = \"h:2\" }"),
                value("{ path = \"/a/*\", forward = \"h:1\" }"),
                denied("path = [\"*.php\", \"*.inc\"]"),
                value("{ forward = \"h:3\" }"),
            ]
        );
    }

    #[test]
    fn nginx_servers_go_by_name() {
        let server = |line: &str, port: u16| {
            format!(
                "server {{ listen 443 ssl; {line} ssl_certificate /c; ssl_certificate_key /k;\n\
                 location / {{ proxy_pass http://h:{port}; }} }}\n"
            )
        };
        let text = server("server_name *.a.test;", 1)
            + &server("server_name _; return 444;", 2)
            + &server("server_name .b.a.test;", 3);
        let (document, _) = convert(&text, Adapter::Nginx);
        let order: Vec<(&str, &str)> = servers(&document)
            .iter()
            .map(|server| {
                (
                    server["host"].as_str().unwrap(),
                    routes(server)[0]["forward"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            order,
            [
                ("b.a.test", "h:3"),
                ("*.b.a.test", "h:3"),
                ("*.a.test", "h:1")
            ]
        );

        // It would answer to every name instead of a few.
        let text = server("server_name ~^admin;", 1) + &server("server_name b.test;", 2);
        let adapted = adapt(&text, Adapter::Nginx, "test", false).unwrap();
        assert!(adapted.is_unsafe);
        assert!(!adapted.toml.contains("h:1"), "{}", adapted.toml);
    }

    #[test]
    fn nginx_passwords_come_from_the_user_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nginx.conf");
        let text = "server { listen 80; auth_basic Staff; auth_basic_user_file users;\n\
                    location / { proxy_pass http://h:1; }\n\
                    location /open/ { auth_basic off; proxy_pass http://h:2; } }";
        let run = || adapt(text, Adapter::Nginx, path.to_str().unwrap(), false).unwrap();

        std::fs::write(
            directory.path().join("users"),
            format!("# staff\nbob:{HASH}:note\neve:$apr1$x$y\n"),
        )
        .unwrap();
        let adapted = run();
        assert!(!adapted.is_unsafe, "{:?}", adapted.warnings);
        assert!(has_warning(&adapted.warnings, 2, "user eve of users"));
        let document: Table = adapted.toml.parse().unwrap();
        let [open, all] = routes(&servers(&document)[0]) else {
            panic!("two routes expected");
        };
        assert!(open.get("basic_auth").is_none());
        assert_eq!(
            all["basic_auth"],
            value(&format!(
                "{{ realm = \"Staff\", users = {{ bob = \"{HASH}\" }} }}"
            ))
        );

        // No password rxh can check: nobody gets in.
        std::fs::write(directory.path().join("users"), "eve:$apr1$x$y\n").unwrap();
        let adapted = run();
        assert!(adapted.is_unsafe);
        let document: Table = adapted.toml.parse().unwrap();
        assert_eq!(routes(&servers(&document)[0])[1], denied(""));
    }

    #[test]
    fn nginx_access_control_without_an_equivalent_is_refused() {
        for body in [
            "auth_request /auth;\nlocation / { proxy_pass http://h:1; }",
            "location / { auth_request /auth; proxy_pass http://h:1; }",
            "location / { if ($http_x = 1) { return 403; } proxy_pass http://h:1; }",
            "location / { limit_except GET { deny all; } proxy_pass http://h:1; }",
            "include snippets/sso.conf;\nlocation / { proxy_pass http://h:1; }",
            "location ~ ^/a[0-9]+ { deny all; }\nlocation / { proxy_pass http://h:1; }",
            "set_real_ip_from 10.0.0.1;\nlocation / { deny 1.2.3.4; proxy_pass http://h:1; }",
        ] {
            let (routes, is_unsafe) = nginx(body);
            assert!(is_unsafe, "{body}");
            assert_eq!(routes, [denied("")], "{body}");
            let text = format!("server {{ listen 80;\n{body}\n}}");
            let (routes, is_unsafe) = converted(&text, Adapter::Nginx, true);
            assert!(!is_unsafe, "{body}");
            assert!(routes.iter().any(|route| route.get("forward").is_some()));
        }
    }

    #[test]
    fn nginx_case_insensitive_locations() {
        let (routes, is_unsafe) = nginx(
            "location ~* \\.bak$ { deny all; }\nlocation ~ \\.old$ { deny all; }\n\
             location ~* \\.key$ { proxy_pass http://h:2; internal; }\n\
             location / { proxy_pass http://h:1; }",
        );
        assert!(!is_unsafe);
        assert_eq!(routes[0], denied("path = \"*.bak\", ignore_case = true"));
        assert_eq!(routes[1], denied("path = \"*.old\""));
        assert_eq!(routes[2], denied("path = \"*.key\", ignore_case = true"));
    }

    #[test]
    fn nginx_client_certificates_tls_versions_and_streams() {
        let text = "http { ssl_protocols TLSv1.3; ssl_client_certificate /ca.pem;\n\
                    server { listen 443 ssl; server_name a.test; ssl_certificate /c; \
                    ssl_certificate_key /k; ssl_verify_client on;\n\
                    location / { proxy_pass http://h:1; } } }\n\
                    stream { deny 192.0.2.1; server { listen 1000; proxy_pass h:2; }\n\
                    server { listen 1001; allow 10.0.0.0/8; deny all; proxy_pass unix:/run/s; } }";
        let (document, warnings) = convert(text, Adapter::Nginx);
        assert!(warnings.is_empty(), "{warnings:?}");
        let [web, first, second] = servers(&document) else {
            panic!("three servers expected");
        };
        assert_eq!(
            web["client_auth"],
            value("{ mode = \"require_and_verify\", ca = \"/ca.pem\" }")
        );
        assert_eq!(web["tls_options"], value("{ min_version = \"1.3\" }"));
        assert_eq!(first["ip_deny"], value("[\"192.0.2.1\"]"));
        assert_eq!(second["ip_allow"], value("[\"10.0.0.0/8\"]"));
        assert!(second.get("ip_deny").is_none());
        assert_eq!(second["forward"].as_str(), Some("unix//run/s"));

        // Both versions: what rxh accepts anyway.
        let both = text.replace("TLSv1.3;", "TLSv1.2 TLSv1.3;");
        let (document, warnings) = convert(&both, Adapter::Nginx);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(servers(&document)[0].get("tls_options").is_none());

        // The CA is missing: the server is left out.
        let text = text.replace("ssl_client_certificate /ca.pem;", "");
        let adapted = adapt(&text, Adapter::Nginx, "test", false).unwrap();
        assert!(adapted.is_unsafe);
        assert!(!adapted.toml.contains("a.test"), "{}", adapted.toml);
    }

    #[test]
    fn nginx_unix_sockets_and_lost_directives() {
        let text = "server {\nlisten 80;\nroot /srv;\n\
                    location /g/ { proxy_pass http://unix:/run/app.sock; }\n\
                    location /h/ { proxy_pass http://unix:/run/app.sock:/api/; }\n\
                    location / { try_files $uri /index.html; }\n\
                    location /s/ { try_files $uri $uri/ =404; }\n\
                    ssl_protocols TLSv1.2;\nssl_ciphers HIGH;\nproxy_redirect off;\n\
                    http2 off;\nproxy_redirect http://a/ /;\ncharset utf-8;\n}\n";
        let (document, warnings) = convert(text, Adapter::Nginx);
        let server = &servers(&document)[0];
        for route in &routes(server)[..2] {
            assert_eq!(route["forward"].as_str(), Some("unix//run/app.sock"));
        }
        for (line, text) in [
            (6, "try_files $uri /index.html"),
            (8, "ssl_protocols without TLSv1.3"),
            (9, "directive ssl_ciphers"),
            (11, "directive http2"),
            (12, "directive proxy_redirect"),
            (13, "directive charset"),
        ] {
            assert!(has_warning(&warnings, line, text), "{text}: {warnings:?}");
        }
        assert_eq!(warnings.len(), 6, "{warnings:?}");
    }

    #[test]
    fn nginx_syntax_errors_are_errors() {
        let err = adapt("server { listen 80;", Adapter::Nginx, "x", false)
            .err()
            .unwrap();
        assert!(err.contains("not closed"), "{err}");
    }

    #[test]
    fn detects_the_format_from_the_name_then_the_content() {
        let caddy = "example.com {\n\treverse_proxy :3000\n}\n";
        let nginx = "server {\n\tlisten 80; # port\n}\n";
        assert_eq!(
            detect(Path::new("/etc/caddy/Caddyfile"), nginx),
            Adapter::Caddyfile
        );
        assert_eq!(
            detect(Path::new("site.caddyfile"), nginx),
            Adapter::Caddyfile
        );
        assert_eq!(
            detect(Path::new("/etc/nginx/nginx.conf"), caddy),
            Adapter::Nginx
        );
        assert_eq!(detect(Path::new("app.conf"), caddy), Adapter::Nginx);
        assert_eq!(detect(Path::new("site"), nginx), Adapter::Nginx);
        assert_eq!(detect(Path::new("site"), caddy), Adapter::Caddyfile);
    }
}
