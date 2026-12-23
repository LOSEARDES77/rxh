//! Prometheus metrics on the admin API and JSON access logs.

mod util;

use std::fs;

use hyper::StatusCode;
use rxh_server::Daemon;
use rxh_test_util::free_address;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test(flavor = "multi_thread")]
async fn metrics_and_json_access_log() {
    let web_backend = util::backend("hello").await;
    let echo = util::tcp_echo("e:").await;
    let (admin, web, raw) = (free_address(), free_address(), free_address());
    let directory = tempfile::tempdir().expect("temp dir");
    let log_path = directory.path().join("access.log");
    let config_path = directory.path().join("rxh.toml");
    fs::write(
        &config_path,
        format!(
            r#"
[admin]
listen = "{admin}"

[log]
format = "json"
output = '{log}'

[[server]]
name = "obs-web"
listen = "{web}"
[[server.match]]
uri = "/missing"
serve = "/nonexistent-rxh-dir"
[[server.match]]
forward = "{web_backend}"

[[server]]
name = "obs-raw"
listen = "{raw}"
protocol = "tcp"
forward = "{echo}"
"#,
            log = log_path.display()
        ),
    )
    .expect("write config");
    tokio::task::spawn(Daemon::new(&config_path).run());
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;

    for _ in 0..2 {
        let (status, _, body) = util::get(web, "/hello").await;
        assert_eq!((status, &body[..]), (StatusCode::OK, &b"hello"[..]));
    }
    let (status, ..) = util::get(web, "/missing/file").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut stream = TcpStream::connect(raw).await.expect("connect");
    stream.write_all(b"hi").await.expect("write");
    let mut reply = [0; 4];
    stream.read_exact(&mut reply).await.expect("read");
    drop(stream);

    let (status, headers, body) = util::get(admin, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; version=0.0.4");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    for expected in [
        "rxh_build_info{version=\"".to_owned(),
        "rxh_http_requests_total{server=\"obs-web\",code=\"200\"} 2".to_owned(),
        "rxh_http_requests_total{server=\"obs-web\",code=\"404\"} 1".to_owned(),
        "rxh_http_request_duration_seconds_count{server=\"obs-web\"} 3".to_owned(),
        "rxh_http_request_duration_seconds_bucket{server=\"obs-web\",le=\"+Inf\"} 3".to_owned(),
        "rxh_l4_connections_total{server=\"obs-raw\",protocol=\"tcp\"} 1".to_owned(),
        format!("rxh_upstream_requests_total{{pool=\"obs-web#1\",upstream=\"{web_backend}\"}} 2"),
        format!("rxh_upstream_failures_total{{pool=\"obs-web#1\",upstream=\"{web_backend}\"}} 0"),
        format!("rxh_upstream_responses_total{{pool=\"obs-web#1\",upstream=\"{web_backend}\"}} 2"),
        format!(
            "rxh_upstream_server_errors_total{{pool=\"obs-web#1\",upstream=\"{web_backend}\"}} 0"
        ),
        format!(
            "rxh_upstream_response_seconds_total{{pool=\"obs-web#1\",upstream=\"{web_backend}\"}} "
        ),
        format!("rxh_upstream_healthy{{pool=\"obs-web#1\",upstream=\"{web_backend}\"}} 1"),
    ] {
        assert!(text.contains(&expected), "missing {expected} in\n{text}");
    }

    util::eventually(async || {
        fs::read_to_string(&log_path).is_ok_and(|log| log.lines().count() >= 4)
    })
    .await;
    let log = fs::read_to_string(&log_path).expect("log");
    let lines: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();

    let hello = lines
        .iter()
        .find(|line| line["uri"] == "/hello")
        .expect("proxied request logged");
    assert_eq!(hello["server"], "obs-web");
    assert_eq!(hello["method"], "GET");
    assert_eq!(hello["proto"], "HTTP/1.1");
    assert_eq!(hello["status"], 200);
    assert_eq!(hello["upstream"], web_backend.to_string());
    assert_eq!(hello["client_ip"], "127.0.0.1");
    assert!(
        hello["remote"]
            .as_str()
            .is_some_and(|remote| remote.starts_with("127.0.0.1:"))
    );
    assert!(hello["duration_ms"].is_number());
    assert!(
        hello["ts"]
            .as_str()
            .is_some_and(|ts| ts.ends_with('Z') && ts.len() == 24)
    );

    let missing = lines
        .iter()
        .find(|line| line["uri"] == "/missing/file")
        .expect("file request logged");
    assert_eq!(missing["status"], 404);
    assert!(missing["upstream"].is_null());

    let tcp = lines
        .iter()
        .find(|line| line["protocol"] == "tcp")
        .expect("tcp connection logged");
    assert_eq!(tcp["server"], "obs-raw");
    assert_eq!(tcp["upstream"], echo.to_string());
    assert_eq!(tcp["bytes_sent"], 2);
    assert_eq!(tcp["bytes_received"], 4);
    assert!(tcp["remote"].is_string() && tcp["duration_ms"].is_number() && tcp["ts"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn l4_connections_ending_any_way_write_one_json_record() {
    let echo = util::tcp_echo("e:").await;
    let udp = util::udp_echo("u:").await;
    let dead = util::dead_address();
    let (admin, idle, broken, datagrams) = (
        free_address(),
        free_address(),
        free_address(),
        free_address(),
    );
    let directory = tempfile::tempdir().expect("temp dir");
    let log_path = directory.path().join("l4.log");
    let config_path = directory.path().join("rxh.toml");
    fs::write(
        &config_path,
        format!(
            r#"
[admin]
listen = "{admin}"

[log]
format = "json"
output = '{log}'

[[server]]
name = "l4-idle"
listen = "{idle}"
protocol = "tcp"
forward = "{echo}"
idle_timeout = "200ms"

[[server]]
name = "l4-broken"
listen = "{broken}"
protocol = "tcp"
forward = "{dead}"

[[server]]
name = "l4-udp"
listen = "{datagrams}"
protocol = "udp"
forward = "{udp}"
udp_idle_timeout = "300ms"
"#,
            log = log_path.display()
        ),
    )
    .expect("write config");
    tokio::task::spawn(Daemon::new(&config_path).run());
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;

    // Idle timeout after some traffic: the proxy closes the connection and
    // still logs the bytes moved.
    let mut stream = TcpStream::connect(idle).await.expect("connect");
    stream.write_all(b"hi").await.expect("write");
    let mut reply = [0; 4];
    stream.read_exact(&mut reply).await.expect("echo");
    let mut rest = Vec::new();
    stream
        .read_to_end(&mut rest)
        .await
        .expect("closed by idle timeout");

    // Failed dial.
    let mut stream = TcpStream::connect(broken).await.expect("connect");
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest).await;

    // UDP session that ends by idle timeout.
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind");
    socket.send_to(b"abc", datagrams).await.expect("send");
    let mut reply = [0; 16];
    let (len, _) = socket.recv_from(&mut reply).await.expect("reply");
    assert_eq!(&reply[..len], b"u:abc");

    let read = || -> Vec<serde_json::Value> {
        fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is JSON"))
            .collect()
    };
    util::eventually(async || read().len() >= 3).await;
    let lines = read();
    assert_eq!(lines.len(), 3, "one record per connection: {lines:?}");

    let by_server = |name: &str| {
        lines
            .iter()
            .find(|line| line["server"] == name)
            .expect(name)
    };
    let idle_line = by_server("l4-idle");
    assert_eq!(idle_line["protocol"], "tcp");
    assert_eq!(idle_line["upstream"], echo.to_string());
    assert_eq!(idle_line["bytes_sent"], 2);
    assert_eq!(idle_line["bytes_received"], 4);
    let broken_line = by_server("l4-broken");
    assert!(broken_line["upstream"].is_null());
    assert_eq!(broken_line["protocol"], "tcp");
    let udp_line = by_server("l4-udp");
    assert_eq!(udp_line["protocol"], "udp");
    assert_eq!(udp_line["upstream"], udp.to_string());
    assert_eq!(udp_line["bytes_sent"], 3);
    assert_eq!(udp_line["bytes_received"], 5);

    let (_, _, body) = util::get(admin, "/metrics").await;
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    for expected in [
        "rxh_l4_connections_total{server=\"l4-udp\",protocol=\"udp\"} 1",
        "rxh_l4_connections_total{server=\"l4-idle\",protocol=\"tcp\"} 1",
        "rxh_l4_connections_total{server=\"l4-broken\",protocol=\"tcp\"} 1",
    ] {
        assert!(text.contains(expected), "missing {expected} in\n{text}");
    }
}

/// One `server` label for all the requests of a listener, also those no route
/// takes.
#[tokio::test(flavor = "multi_thread")]
async fn requests_without_a_route_count_for_their_server() {
    let backend = util::backend("hello").await;
    let (admin, web) = (free_address(), free_address());
    let directory = tempfile::tempdir().expect("temp dir");
    let config_path = directory.path().join("rxh.toml");
    let log_path = directory.path().join("access.log");
    fs::write(
        &config_path,
        format!(
            "[admin]\nlisten = \"{admin}\"\n[log]\nformat = \"json\"\noutput = '{log}'\n\
             [[server]]\nname = \"no-route\"\nlisten = \"{web}\"\nuri = \"/a\"\n\
             forward = \"{backend}\"\n",
            log = log_path.display()
        ),
    )
    .expect("write config");
    tokio::task::spawn(Daemon::new(&config_path).run());
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;
    assert_eq!(util::get(web, "/a").await.0, StatusCode::OK);
    assert_eq!(util::get(web, "/b").await.0, StatusCode::NOT_FOUND);

    let (_, _, body) = util::get(admin, "/metrics").await;
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    for code in ["200", "404"] {
        let expected = format!("rxh_http_requests_total{{server=\"no-route\",code=\"{code}\"}} 1");
        assert!(text.contains(&expected), "missing {expected} in\n{text}");
    }
    util::eventually(async || {
        fs::read_to_string(&log_path).is_ok_and(|log| log.lines().count() == 2)
    })
    .await;
    let log = fs::read_to_string(&log_path).expect("log");
    for line in log.lines() {
        let line: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
        assert_eq!(line["server"], "no-route", "{line}");
    }
}

#[tokio::test]
async fn a_moved_log_file_is_opened_again() {
    let backend = util::backend("hello").await;
    let [admin, web] = [free_address(), free_address()];
    let directory = tempfile::tempdir().expect("temp dir");
    let logs = directory.path().join("logs");
    fs::create_dir(&logs).expect("mkdir");
    let log = logs.join("access.log");
    let config_path = directory.path().join("rxh.toml");
    let config = format!(
        "[admin]\nlisten = \"{admin}\"\n[log]\noutput = '{}'\n\
         [[server]]\nlisten = \"{web}\"\nforward = \"{backend}\"\n",
        log.display()
    );
    fs::write(&config_path, config).expect("write config");
    tokio::task::spawn(Daemon::new(&config_path).run());
    util::eventually(async || TcpStream::connect(web).await.is_ok()).await;
    let logged = |path: &std::path::Path, uri: &str| {
        fs::read_to_string(path).is_ok_and(|text| text.contains(uri))
    };
    // Every request is another chance to notice the change.
    let reaches = async |uri: &str| {
        util::eventually(async || {
            assert_eq!(util::get(web, uri).await.0, StatusCode::OK);
            logged(&log, uri)
        })
        .await;
    };

    reaches("/before").await;
    let rotated = logs.join("access.log.1");
    fs::rename(&log, &rotated).expect("rotate");
    reaches("/after-rename").await;
    assert!(logged(&rotated, "/before"));

    // logrotate can put an empty file in its place at once.
    fs::rename(&log, logs.join("access.log.2")).expect("rotate");
    fs::write(&log, "").expect("create");
    reaches("/after-create").await;

    // Emptied in place (`copytruncate`).
    fs::File::create(&log).expect("truncate");
    reaches("/after-truncate").await;
    assert!(!fs::read(&log).expect("log").contains(&0));

    // Requests are answered while the file cannot be opened.
    fs::rename(&logs, directory.path().join("gone")).expect("rename");
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert_eq!(util::get(web, "/lost").await.0, StatusCode::OK);
    fs::create_dir(&logs).expect("mkdir");
    reaches("/back").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reload_forgets_the_counters_of_removed_servers_only() {
    let (admin, stays, goes, raw) = (
        free_address(),
        free_address(),
        free_address(),
        free_address(),
    );
    let echo = util::tcp_echo("e:").await;
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("rxh.toml");
    let web = |name: &str, listen| {
        format!("[[server]]\nname = \"{name}\"\nlisten = \"{listen}\"\nredirect = \"/x\"\n")
    };
    let kept = format!("[admin]\nlisten = \"{admin}\"\n{}", web("obs-stays", stays));
    let removed = format!(
        "{}[[server]]\nname = \"obs-goes-raw\"\nlisten = \"{raw}\"\nprotocol = \"tcp\"\n\
         forward = \"{echo}\"\n",
        web("obs-goes", goes)
    );
    let metrics = async || {
        let (_, _, body) = util::get(admin, "/metrics").await;
        String::from_utf8(body.to_vec()).expect("utf8")
    };
    let reload = async |config: &str| {
        fs::write(&path, config).expect("write config");
        let (status, body) = util::admin::send(admin, hyper::Method::POST, "/reload", "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    };

    fs::write(&path, format!("{kept}{removed}")).expect("write config");
    tokio::task::spawn(Daemon::new(&path).run());
    util::eventually(async || TcpStream::connect(admin).await.is_ok()).await;
    util::get(stays, "/").await;
    util::get(goes, "/").await;
    let mut stream = TcpStream::connect(raw).await.expect("connect");
    stream.write_all(b"hi").await.expect("write");
    let mut reply = [0; 4];
    stream.read_exact(&mut reply).await.expect("read");
    let text = metrics().await;
    assert!(text.contains("server=\"obs-goes\"") && text.contains("server=\"obs-goes-raw\""));

    reload(&kept).await;
    util::eventually(async || !metrics().await.contains("server=\"obs-goes\"")).await;
    // Its last connection is open: it is still one of the servers.
    assert!(metrics().await.contains("server=\"obs-goes-raw\""));
    drop(stream);
    util::eventually(async || !metrics().await.contains("obs-goes")).await;
    util::get(stays, "/").await;
    let count = "rxh_http_request_duration_seconds_count";
    let line = format!("{count}{{server=\"obs-stays\"}} 2\n");
    util::eventually(async || metrics().await.contains(&line)).await;

    // One that comes back starts at zero.
    reload(&format!("{kept}{removed}")).await;
    assert!(!metrics().await.contains("server=\"obs-goes\""));
    util::get(goes, "/").await;
    let line = format!("{count}{{server=\"obs-goes\"}} 1\n");
    util::eventually(async || metrics().await.contains(&line)).await;
}
