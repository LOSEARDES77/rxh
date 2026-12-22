//! `X-Request-Id`: one identifier for the client, the backend, the access log
//! and the `{request_id}` placeholder.

#![allow(clippy::unwrap_used)]

mod util;

use std::fs;
use std::net::SocketAddr;

use bytes::Bytes;
use http_body_util::Empty;
use hyper::{HeaderMap, Request, StatusCode};

async fn get(proxy: SocketAddr, uri: &str, fields: &[(&str, &str)]) -> (StatusCode, HeaderMap) {
    let mut request = Request::get(uri).header("host", "a.test");
    for (name, value) in fields {
        request = request.header(*name, *value);
    }
    let request = request.body(Empty::<Bytes>::new()).unwrap();
    let (status, headers, _) = util::send(proxy, request).await;
    (status, headers)
}

#[tokio::test]
async fn the_client_the_backend_and_the_log_have_the_same_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("access.log");
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        "[log]\nformat = \"json\"\noutput = {log:?}\n\
         [[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
         {{ uri = \"/app\", request.headers.set = {{ X-Copy = \"{{request_id}}\" }}, \
            forward = \"{backend}\" }},\n]\n"
    ))[0];

    // The backend is told even if the client asks to drop the field.
    let (_, headers) = get(proxy, "/app", &[("connection", "x-request-id")]).await;
    let seen = requests.recv().await.unwrap();
    let first = headers["x-request-id"].clone();
    assert_eq!(first.len(), 16, "{first:?}");
    assert_eq!(seen.headers["x-request-id"], first);
    assert_eq!(seen.headers["x-copy"], first);

    // Answers of the proxy itself have one too, another for each request.
    let (status, headers) = get(proxy, "/none", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let second = headers["x-request-id"].clone();
    assert_ne!(first, second);

    let mut logged: Vec<String> = Vec::new();
    util::eventually(async || {
        logged = fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["request_id"].as_str().unwrap().to_owned()
            })
            .collect();
        logged.len() == 2
    })
    .await;
    assert_eq!(logged, [first.to_str().unwrap(), second.to_str().unwrap()]);
}

#[tokio::test]
async fn only_a_trusted_proxy_chooses_it() {
    let (backend, mut requests) = util::interceptor().await;
    let mut config = format!("[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n");
    let direct = util::spawn(&config)[0];
    config.push_str("trusted_proxies = [\"127.0.0.1\"]\n");
    let trusting = util::spawn(&config)[0];

    let own = "0b7c-Edge_1.2:3/4+5=";
    let long = "a".repeat(129);
    for (proxy, sent, is_kept) in [
        (trusting, &[("x-request-id", own)][..], true),
        (trusting, &[("x-request-id", &long[1..])], true),
        (direct, &[("x-request-id", own)], false),
        (trusting, &[("x-request-id", &long)], false),
        (trusting, &[("x-request-id", "")], false),
        (trusting, &[("x-request-id", "a b\"")], false),
        (
            trusting,
            &[("x-request-id", "a"), ("x-request-id", "b")],
            false,
        ),
    ] {
        let (_, headers) = get(proxy, "/", sent).await;
        let id = headers["x-request-id"].to_str().unwrap();
        assert_eq!(id == sent[0].1, is_kept, "{sent:?} gave {id:?}");
        assert!(!id.is_empty());
        let seen = requests.recv().await.unwrap();
        let seen: Vec<_> = seen.headers.get_all("x-request-id").iter().collect();
        assert_eq!(seen, [id], "{sent:?}");
    }
}

#[tokio::test]
async fn header_rules_have_the_last_word() {
    let (backend, mut requests) = util::interceptor().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n\
         request.headers.remove = [\"X-Request-*\"]\n\
         response.headers.remove = [\"x-request-id\"]\n"
    ))[0];
    let (_, headers) = get(proxy, "/", &[]).await;
    assert!(!headers.contains_key("x-request-id"));
    let seen = requests.recv().await.unwrap();
    assert!(!seen.headers.contains_key("x-request-id"));
}
