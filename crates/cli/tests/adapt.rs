//! `rxh adapt`: Caddyfile and nginx files converted, then served by the daemon.

#![allow(clippy::unwrap_used)]

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::Response;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rxh_test_util::free_address;
use tokio::net::{TcpListener, TcpStream};

const RXH: &str = env!("CARGO_BIN_EXE_rxh");

/// A backend answering `tag`.
async fn backend(tag: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::task::spawn(async move {
                let service = service_fn(move |_| async move {
                    Ok::<_, Infallible>(Response::new(Full::<Bytes>::from(tag)))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    address
}

async fn try_get(address: SocketAddr, path: &str) -> Option<String> {
    let stream = TcpStream::connect(address).await.ok()?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .ok()?;
    tokio::task::spawn(connection);
    let request = hyper::Request::get(path)
        .header("host", "localhost")
        .body(Empty::<Bytes>::new())
        .ok()?;
    let response = sender.send_request(request).await.ok()?;
    let body = response.into_body().collect().await.ok()?.to_bytes();
    Some(String::from_utf8_lossy(&body).into_owned())
}

async fn wait_for_body(address: SocketAddr, path: &str, expected: &str) {
    for _ in 0..250 {
        if try_get(address, path).await.as_deref() == Some(expected) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{address}{path} never answered {expected:?}");
}

fn adapt(directory: &Path, args: &[&str]) -> Output {
    Command::new(RXH)
        .current_dir(directory)
        .arg("adapt")
        .args(args)
        .env_remove("RXH_CONFIG")
        .output()
        .unwrap()
}

fn stdout_and_stderr(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the daemon on the configuration `toml`.
fn run(directory: &Path, toml: &str) -> Daemon {
    fs::write(directory.join("rxh.toml"), toml).unwrap();
    Daemon(
        Command::new(RXH)
            .current_dir(directory)
            .args(["run", "--config", "rxh.toml"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn converted_caddyfile_is_served() {
    let api = backend("api").await;
    let web = backend("web").await;
    let admin = free_address();
    let listen = free_address();
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    fs::write(
        dir.join("Caddyfile"),
        format!(
            "{{\n\tadmin {admin}\n}}\n\nhttp://{listen} {{\n\t@api path /api/*\n\
             \treverse_proxy @api {api}\n\treverse_proxy {web}\n\ttry_files {{path}}\n}}\n"
        ),
    )
    .unwrap();

    let output = adapt(dir, &["Caddyfile"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(stderr, "rxh: not converted: line 9: directive try_files\n");
    assert!(toml.starts_with("# Converted from Caddyfile by rxh adapt.\n"));
    assert!(toml.contains("# Not converted: line 9: directive try_files\n"));

    let _daemon = run(dir, &toml);
    wait_for_body(listen, "/api/users", "api").await;
    assert_eq!(try_get(listen, "/").await.as_deref(), Some("web"));
}

#[tokio::test(flavor = "multi_thread")]
async fn converted_nginx_configuration_is_served() {
    let first = backend("pool").await;
    let static_backend = backend("static").await;
    let tcp_backend = backend("tcp").await;
    let listen = free_address();
    let tcp = free_address();
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    // No `.conf` name: detected from the `;` at the end of lines.
    fs::write(
        dir.join("site"),
        format!(
            "events {{ worker_connections 64; }}\nhttp {{\n  upstream app {{ server {first}; }}\n\
             server {{\n    listen {listen};\n    location / {{ proxy_pass http://app; }}\n\
             location /static/ {{ proxy_pass http://{static_backend}; }}\n\
             location ~ \\.php$ {{ fastcgi_pass 127.0.0.1:9000; }}\n  }}\n}}\n\
             stream {{\n  server {{ listen {tcp}; proxy_pass {tcp_backend}; }}\n}}\n"
        ),
    )
    .unwrap();

    let output = adapt(dir, &["site"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr,
        "rxh: not converted: line 8: fastcgi_pass: answered with a plain 403\n"
    );

    let _daemon = run(dir, &format!("{toml}\n[admin]\nenabled = false\n"));
    wait_for_body(listen, "/", "pool").await;
    assert_eq!(
        try_get(listen, "/static/a.css").await.as_deref(),
        Some("static")
    );
    wait_for_body(tcp, "/", "tcp").await;
}

/// The status of a `GET`, with the headers given.
async fn status(address: SocketAddr, path: &str, headers: &[(&str, &str)]) -> u16 {
    let stream = TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::task::spawn(connection);
    let mut request = hyper::Request::get(path).header("host", "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Empty::<Bytes>::new()).unwrap();
    sender
        .send_request(request)
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// `bob:secret`.
const HASH: &str = "$2b$12$zYwRNQ5yfu2.vbYGui6GVecaGz/UhVjY0P8f9vhSMmGZ0KATk8rUm";
const BOB: (&str, &str) = ("authorization", "Basic Ym9iOnNlY3JldA==");

#[tokio::test(flavor = "multi_thread")]
async fn converted_caddyfile_keeps_its_access_control() {
    let web = backend("web").await;
    let admin = backend("admin").await;
    let listen = free_address();
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let caddyfile = format!(
        "{{\n\tadmin off\n}}\nhttp://{listen} {{\n\thandle {{\n\t\treverse_proxy {web}\n\t}}\n\
         \thandle @admin {{\n\t\tbasic_auth {{\n\t\t\tbob {HASH}\n\t\t}}\n\
         \t\treverse_proxy {admin}\n\t}}\n\t@admin path /1/*\n\
         \thandle /3/* {{\n\t\trespond 403\n\t}}\n}}\n"
    );
    fs::write(dir.join("Caddyfile"), &caddyfile).unwrap();

    let output = adapt(dir, &["Caddyfile"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(output.status.success(), "{stderr}");
    let _daemon = run(dir, &toml);
    wait_for_body(listen, "/", "web").await;
    assert_eq!(status(listen, "/1/x", &[]).await, 401);
    assert_eq!(status(listen, "/%31/x", &[]).await, 401);
    assert_eq!(status(listen, "/1/x", &[BOB]).await, 200);
    assert_eq!(status(listen, "/3/x", &[]).await, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn converted_nginx_configuration_keeps_its_access_control() {
    let web = backend("web").await;
    let listen = free_address();
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    fs::write(dir.join("users"), format!("bob:{HASH}\n")).unwrap();
    fs::write(
        dir.join("nginx.conf"),
        format!(
            "server {{\n  listen {listen};\n  location / {{ proxy_pass http://{web}; }}\n\
             location /far/ {{ allow 192.0.2.0/24; deny all; proxy_pass http://{web}; }}\n\
             location /near/ {{ allow 127.0.0.0/8; deny all; proxy_pass http://{web}; }}\n\
             location /gone/ {{ return 403; }}\n  location ~ /\\.ht {{ deny all; }}\n\
             location /staff/ {{ auth_basic Staff; auth_basic_user_file users; \
             proxy_pass http://{web}; }}\n}}\n"
        ),
    )
    .unwrap();

    let output = adapt(dir, &["nginx.conf"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(stderr, "");
    let _daemon = run(dir, &format!("{toml}\n[admin]\nenabled = false\n"));
    wait_for_body(listen, "/", "web").await;
    for (path, expected) in [
        ("/far/", 403),
        ("/near/", 200),
        ("/gone/x", 403),
        ("/a/.htpasswd", 403),
        ("/staff/", 401),
    ] {
        assert_eq!(status(listen, path, &[]).await, expected, "{path}");
    }
    assert_eq!(status(listen, "/staff/", &[BOB]).await, 200);
}

/// Answers with the path and the `X-Forwarded-Prefix` it got.
async fn path_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::task::spawn(async move {
                let service = service_fn(|request: hyper::Request<Incoming>| async move {
                    let prefix = request.headers().get("x-forwarded-prefix");
                    let prefix = prefix.map_or("-", |value| value.to_str().unwrap());
                    let text = format!("{} {prefix}", request.uri());
                    Ok::<_, Infallible>(Response::new(Full::<Bytes>::from(text)))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    address
}

#[tokio::test(flavor = "multi_thread")]
async fn converted_files_match_paths_like_the_original() {
    let backend = path_backend().await;
    let caddy = |listen: SocketAddr| {
        format!(
            "{{\n\tadmin off\n}}\nhttp://{listen} {{\n\trespond /admin* 403\n\
             \thandle_path /api/* {{\n\t\treverse_proxy {backend}\n\t}}\n\
             \treverse_proxy {backend}\n}}\n"
        )
    };
    let nginx = |listen: SocketAddr| {
        format!(
            "server {{\n  listen {listen};\n  location ~* ^/admin {{ return 403; }}\n\
             location /api/ {{ proxy_pass http://{backend}/; }}\n\
             location /v1/ {{ proxy_pass http://{backend}/v2/; }}\n\
             location / {{ proxy_pass http://{backend}; }}\n}}\n"
        )
    };
    for name in ["Caddyfile", "nginx.conf"] {
        let is_caddy = name == "Caddyfile";
        let listen = free_address();
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let text = if is_caddy {
            caddy(listen)
        } else {
            nginx(listen)
        };
        fs::write(dir.join(name), text).unwrap();
        let output = adapt(dir, &[name]);
        let (toml, stderr) = stdout_and_stderr(&output);
        assert!(output.status.success(), "{name}: {stderr}");
        assert_eq!(stderr, "", "{name}");
        let toml = if is_caddy {
            toml
        } else {
            format!("{toml}\n[admin]\nenabled = false\n")
        };

        let _daemon = run(dir, &toml);
        wait_for_body(listen, "/x?a=1", "/x?a=1 -").await;
        for path in ["/admin", "/ADMIN/x", "/Admin.json", "/%41dmin"] {
            assert_eq!(status(listen, path, &[]).await, 403, "{name} {path}");
        }
        wait_for_body(listen, "/api/a/b?c=1", "/a/b?c=1 /api").await;
        if is_caddy {
            wait_for_body(listen, "/API/a", "/a /api").await;
        } else {
            wait_for_body(listen, "/API/a", "/API/a -").await;
            wait_for_body(listen, "/v1/a", "/v2/a /v1").await;
        }
    }
}

#[test]
fn lost_access_control_fails_unless_accepted() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    fs::write(
        dir.join("Caddyfile"),
        ":80 {\n\tauthorize with policy\n\treverse_proxy :3000\n}\n",
    )
    .unwrap();

    let output = adapt(dir, &["Caddyfile"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(!output.status.success());
    assert!(stderr.contains("line 2: access control: directive authorize"));
    assert!(stderr.contains("--allow-open"), "{stderr}");
    assert!(toml.contains("# Not converted: line 2: access control"));
    assert!(!toml.contains("forward"), "{toml}");

    let output = adapt(dir, &["--allow-open", "Caddyfile"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("directive authorize"), "still reported");
    assert!(toml.contains("forward = \"127.0.0.1:3000\""), "{toml}");
}

#[test]
fn adapter_flag_overrides_the_file_name() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    fs::write(
        dir.join("Caddyfile"),
        "server { listen 8080; return 301 https://a.b; }\n",
    )
    .unwrap();

    let output = adapt(dir, &["Caddyfile"]);
    let (_, stderr) = stdout_and_stderr(&output);
    assert!(
        !output.status.success(),
        "parsed as a Caddyfile: {output:?}"
    );
    assert!(stderr.contains("directive listen"), "{stderr}");
    assert!(
        stderr.contains("rxh: access control could not be converted"),
        "{stderr}"
    );

    let output = adapt(dir, &["--adapter", "nginx", "Caddyfile"]);
    let (toml, stderr) = stdout_and_stderr(&output);
    assert!(output.status.success(), "{stderr}");
    assert!(toml.contains("listen = \"0.0.0.0:8080\""), "{toml}");
    assert!(
        toml.contains("redirect = { to = \"https://a.b\", status = 301 }"),
        "{toml}"
    );
}

#[test]
fn failures_name_the_file_and_the_problem() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();

    let output = adapt(dir, &["missing.conf"]);
    let (_, stderr) = stdout_and_stderr(&output);
    assert!(!output.status.success());
    assert!(stderr.contains("cannot read missing.conf"), "{stderr}");

    fs::write(dir.join("Caddyfile"), ":80 {\n\treverse_proxy :3000\n").unwrap();
    let output = adapt(dir, &["Caddyfile"]);
    let (stdout, stderr) = stdout_and_stderr(&output);
    assert!(!output.status.success());
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("Caddyfile: line 1: block not closed"),
        "{stderr}"
    );

    // Converted, but RXH rejects the result: printed anyway, with the reason.
    fs::write(
        dir.join("Caddyfile"),
        ":80 {\n\tredir /a /b?m={http.request.method}\n}\n",
    )
    .unwrap();
    let output = adapt(dir, &["Caddyfile"]);
    let (stdout, stderr) = stdout_and_stderr(&output);
    assert!(!output.status.success());
    assert!(
        stdout.contains("redirect = \"/b?m={http.request.method}\""),
        "{stdout}"
    );
    assert!(
        stderr.contains("the converted configuration needs changes by hand")
            && stderr.contains("http.request.method"),
        "{stderr}"
    );
}
