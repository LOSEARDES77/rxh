//! HTTP reverse proxy behaviour: forwarding, headers, upgrades, cache, h2.

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU16;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::header::{self, HeaderName};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rxh_test_util::{Fault, FlakyBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[tokio::test]
async fn forwards_requests_to_the_backend() {
    let backend = util::backend("Hello world").await;
    let proxy = util::spawn(&format!(
        "[admin]\nenabled = false\n[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];

    let (status, headers, body) = util::get(proxy, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "Hello world");
    assert!(
        headers[header::SERVER]
            .to_str()
            .unwrap()
            .starts_with("rxh/")
    );
}

#[tokio::test]
async fn unknown_prefix_is_404() {
    let backend = util::backend("unused").await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nuri = \"/prefix\"\nforward = \"{backend}\""
    ))[0];

    for uri in ["/unknown", "/invalid", "/test/longer"] {
        assert_eq!(util::get(proxy, uri).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(util::get(proxy, "/prefix/x").await.0, StatusCode::OK);
}

#[tokio::test]
async fn dead_backend_is_502_and_empty_pool_is_503() {
    let dead = FlakyBackend::spawn(Fault::Refuse).await.address();
    let proxies = util::spawn(&format!(
        r#"
        [upstream.empty]
        backends = []

        [[server]]
        listen = "127.0.0.1:0"
        forward = "{dead}"

        [[server]]
        listen = "127.0.0.1:0"
        forward = "@empty"
        "#
    ));

    assert_eq!(util::get(proxies[0], "/").await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(
        util::get(proxies[1], "/").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn backend_closing_without_answer_is_502() {
    let backend = FlakyBackend::spawn(Fault::AcceptThenClose).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{}\"",
        backend.address()
    ))[0];

    assert_eq!(util::get(proxy, "/").await.0, StatusCode::BAD_GATEWAY);
    assert!(backend.connections() >= 1, "the proxy reached the backend");
}

#[tokio::test]
async fn forwarding_headers_follow_rfc_7239_and_caddy() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        r#"
        [[server]]
        listen = "127.0.0.1:0"
        name = "edge-proxy"
        forward = "{backend}"
        request.headers.set = {{ "x-added" = "ok" }}
        request.headers.remove = ["x-remove-me"]
        response.headers.via = {{ extend = true }}
        response.headers.server = {{ version = false }}
        response.headers.set = {{ "x-response-added" = "yes" }}
        response.headers.remove = ["x-response-remove"]
        "#
    ))[0];

    let request = Request::get("/path?q=1")
        .header(header::HOST, "example.com")
        .header("x-remove-me", "delete")
        .header("x-forwarded-for", "6.6.6.6")
        .header(header::CONNECTION, "keep-alive, x-hop")
        .header("x-hop", "secret")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let (status, headers, _) = util::send(proxy, request).await;
    let upstream = requests.recv().await.unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.uri, "/path?q=1");
    assert_eq!(upstream.headers[header::HOST], "example.com");
    assert_eq!(upstream.headers["x-added"], "ok");
    assert!(!upstream.headers.contains_key("x-remove-me"));
    assert!(
        !upstream.headers.contains_key("x-hop"),
        "hop-by-hop headers must not leak"
    );
    assert_eq!(
        upstream.headers["x-forwarded-for"], "127.0.0.1",
        "untrusted XFF is replaced"
    );
    assert_eq!(upstream.headers["x-forwarded-proto"], "http");
    assert_eq!(upstream.headers["x-forwarded-host"], "example.com");
    let forwarded = upstream.headers[header::FORWARDED].to_str().unwrap();
    assert!(forwarded.starts_with("for=\"127.0.0.1:"), "{forwarded}");
    assert!(
        forwarded.ends_with(";by=edge-proxy;host=example.com;proto=http"),
        "{forwarded}"
    );
    assert_eq!(upstream.headers[header::VIA], "1.1 edge-proxy");

    assert_eq!(headers[header::SERVER], "rxh");
    assert_eq!(headers[header::VIA], "1.1 edge-proxy");
    assert_eq!(headers["x-response-added"], "yes");
    assert!(!headers.contains_key("x-response-remove"));
}

#[tokio::test]
async fn upstream_connections_are_kept_alive() {
    let (backend, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];

    for _ in 0..20 {
        assert_eq!(util::get(proxy, "/").await.0, StatusCode::OK);
    }

    assert_eq!(counters.requests(), 20);
    assert_eq!(
        counters.connections(),
        1,
        "sequential requests must reuse one connection"
    );
}

#[tokio::test]
async fn upgraded_connections_are_tunneled() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    tokio::task::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = [0; 4096];
        let read = stream.read(&mut head).await.unwrap();
        let request = String::from_utf8_lossy(&head[..read]).to_ascii_lowercase();
        assert!(request.contains("upgrade: testproto"), "{request}");
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: testproto\r\n\r\n",
            )
            .await
            .unwrap();
        let mut buffer = [0; 1024];
        let read = stream.read(&mut buffer).await.unwrap();
        stream.write_all(&buffer[..read]).await.unwrap();
    });

    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];
    let mut stream = TcpStream::connect(proxy).await.unwrap();
    stream
        .write_all(
            b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: testproto\r\n\r\n",
        )
        .await
        .unwrap();

    let mut head = [0; 4096];
    let read = stream.read(&mut head).await.unwrap();
    let response = String::from_utf8_lossy(&head[..read]).to_ascii_lowercase();
    assert!(response.starts_with("http/1.1 101"), "{response}");
    assert!(response.contains("upgrade: testproto"));

    stream.write_all(b"Test String").await.unwrap();
    let mut buffer = [0; 1024];
    let read = stream.read(&mut buffer).await.unwrap();
    assert_eq!(&buffer[..read], b"Test String");
}

#[tokio::test]
async fn cache_serves_repeated_gets() {
    let (backend, counters) = util::counting_backend(Arc::new(AtomicU16::new(200))).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\ncache = {{ enabled = true, ttl_seconds = 60 }}"
    ))[0];

    let (_, _, first) = util::get(proxy, "/cached").await;
    let (_, _, second) = util::get(proxy, "/cached").await;
    util::get(proxy, "/other").await;

    assert_eq!(first, second);
    assert_eq!(counters.requests(), 2);
}

#[tokio::test]
async fn cache_keeps_host_and_uri_apart() {
    let backend = util::backend_with(|request: Request<hyper::body::Incoming>| async move {
        let host = request.headers()[header::HOST].to_str().unwrap().to_owned();
        hyper::Response::new(http_body_util::Full::new(Bytes::from(format!(
            "{host} {}",
            request.uri()
        ))))
    })
    .await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\ncache = {{ enabled = true, ttl_seconds = 60 }}"
    ))[0];

    // Both requests read `h|/a|/b` when host and URI are joined with `|`.
    let get = async |host: &str, uri: &str| {
        let mut stream = TcpStream::connect(proxy).await.unwrap();
        let request = format!("GET {uri} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    };
    let first = get("h|/a", "/b").await;
    assert!(first.ends_with("h|/a /b"), "{first}");
    let second = get("h", "/a|/b").await;
    assert!(
        second.ends_with("h /a|/b"),
        "cache served another request: {second}"
    );
}

#[tokio::test]
async fn http2_clients_reach_http1_backends() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\""
    ))[0];

    let stream = TcpStream::connect(proxy).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::task::spawn(connection);

    let request = Request::get("http://example.com:8080/h2?x=1")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        "intercepted"
    );

    let upstream = requests.recv().await.unwrap();
    assert_eq!(upstream.version, http::Version::HTTP_11);
    assert_eq!(upstream.uri, "/h2?x=1");
    assert_eq!(upstream.headers[header::HOST], "example.com:8080");
}

#[tokio::test]
async fn http2_head_requests_get_no_body_of_generated_responses() {
    let proxy = util::spawn(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nuri = \"/api\"\nforward = \"127.0.0.1:1\"",
    )[0];
    let stream = TcpStream::connect(proxy).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::task::spawn(connection);

    let request = Request::head("http://example.com/none")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let length = response.headers()[header::CONTENT_LENGTH].to_str().unwrap();
    assert_ne!(length, "0", "the size a GET would have");
    let body = response.into_body().collect().await.expect("no error");
    assert_eq!(body.to_bytes(), "");
}

#[tokio::test]
async fn routes_by_host_method_and_header() {
    let a = util::backend("a").await;
    let b = util::backend("b").await;
    let c = util::backend("c").await;
    let d = util::backend("d").await;
    let address = util::spawn(&format!(
        r#"
[[server]]
listen = "127.0.0.1:0"
match = [
    {{ host = "a.test", forward = "{a}" }},
    {{ host = "*.b.test", forward = "{b}" }},
    {{ host = "c.test", method = "POST", forward = "{c}" }},
    {{ host = "c.test", header = {{ x-beta = "*" }}, forward = "{d}" }},
]
"#
    ))[0];

    let send = async |method: &str, host: &str, extra: &[(&str, &str)]| {
        let mut request = Request::builder()
            .method(method)
            .uri("/")
            .header("host", host);
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        let (status, _, body) = util::send(address, request.body(Empty::new()).unwrap()).await;
        (status, String::from_utf8(body.to_vec()).unwrap())
    };

    assert_eq!(send("GET", "a.test", &[]).await.1, "a");
    assert_eq!(send("GET", "A.TEST:8080", &[]).await.1, "a");
    assert_eq!(send("GET", "x.b.test", &[]).await.1, "b");
    assert_eq!(send("POST", "c.test", &[]).await.1, "c");
    assert_eq!(send("GET", "c.test", &[("x-beta", "1")]).await.1, "d");
    assert_eq!(send("GET", "c.test", &[]).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        send("GET", "unknown.test", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_final_dot_in_the_host_is_ignored() {
    let backend = util::backend("site").await;
    for host in ["a.test", "*.test", "a.test."] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nhost = \"{host}\"\nforward = \"{backend}\"\n"
        ))[0];
        for (sent, status) in [
            ("a.test.", StatusCode::OK),
            ("A.test.:80", StatusCode::OK),
            ("a.test", StatusCode::OK),
            ("a.test..", StatusCode::NOT_FOUND),
        ] {
            let request = Request::get("/")
                .header("host", sent)
                .body(Empty::<Bytes>::new())
                .unwrap();
            assert_eq!(util::send(proxy, request).await.0, status, "{host}: {sent}");
        }
    }
}

/// Sends `text` on a new connection, and returns the answer up to its end.
async fn raw(proxy: SocketAddr, text: &str) -> String {
    let mut stream = TcpStream::connect(proxy).await.expect("connect");
    stream.write_all(text.as_bytes()).await.expect("write");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.expect("read");
    answer
}

#[tokio::test]
async fn connect_is_not_implemented_and_options_star_is_answered() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n"
    ))[0];
    let answer = raw(
        proxy,
        "CONNECT b.test:443 HTTP/1.1\r\nHost: b.test:443\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 501 "), "{answer}");
    let answer = raw(
        proxy,
        "OPTIONS * HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert!(
        answer.to_lowercase().contains("content-length: 0"),
        "{answer}"
    );
    let answer = raw(
        proxy,
        "GET * HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 404 "), "{answer}");
    assert!(requests.try_recv().is_err(), "nothing reaches the backend");
}

#[tokio::test]
async fn more_than_a_hundred_headers_go_both_ways() {
    let backend = util::backend_with(|request| async move {
        let mut response = Response::new(Full::from(request.headers().len().to_string()));
        for index in 0..200 {
            let name = format!("x-down-{index}").parse::<HeaderName>().unwrap();
            response.headers_mut().insert(name, "1".parse().unwrap());
        }
        response
    })
    .await;
    for http2 in [true, false] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nhttp2 = {http2}\n\
             match = [{{ uri = \"/none\", redirect = \"/\" }}, {{ forward = \"{backend}\" }}]\n"
        ))[0];
        // The backend of the test takes 100, with those the proxy adds.
        let mut request = Request::get("/").header("host", "a.test");
        for index in 0..80 {
            request = request.header(format!("x-up-{index}"), "1");
        }
        let request = request.body(Empty::<Bytes>::new()).unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
            .max_headers(300)
            .handshake(TokioIo::new(TcpStream::connect(proxy).await.unwrap()))
            .await
            .unwrap();
        tokio::spawn(connection);
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "http2 = {http2}");
        assert!(response.headers().len() > 200);

        let head: String = (0..200).map(|index| format!("x-{index}: 1\r\n")).collect();
        let answer = raw(
            proxy,
            &format!("GET /none HTTP/1.1\r\nHost: a.test\r\nConnection: close\r\n{head}\r\n"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 302 "), "{answer}");
        let head: String = (0..300).map(|index| format!("x-{index}: 1\r\n")).collect();
        let answer = raw(
            proxy,
            &format!("GET / HTTP/1.1\r\nHost: a.test\r\n{head}\r\n"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
    }
}
