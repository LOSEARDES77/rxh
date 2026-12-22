//! Placeholders in the `set` and `add` header rules.

mod util;

use std::net::SocketAddr;

use bytes::Bytes;
use http_body_util::{Empty, Full};
use hyper::{HeaderMap, Request, Response};

/// Backend that answers with the head it got: the URI in `x-got-uri` and
/// every `x-` header as it came.
async fn mirror() -> SocketAddr {
    util::backend_with(|request: Request<hyper::body::Incoming>| async move {
        let mut response = Response::new(Full::<Bytes>::from("ok"));
        for (name, value) in request.headers() {
            if name.as_str().starts_with("x-") {
                response.headers_mut().append(name.clone(), value.clone());
            }
        }
        let uri = request.uri().to_string().parse().expect("valid value");
        response.headers_mut().insert("x-got-uri", uri);
        response
    })
    .await
}

async fn get(proxy: SocketAddr, uri: &str, headers: &[(&str, &str)]) -> HeaderMap {
    let mut request = Request::get(uri).header("host", "a.test:8080");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Empty::<Bytes>::new()).expect("valid request");
    util::send(proxy, request).await.1
}

#[tokio::test]
async fn request_rules_are_filled_from_the_request() {
    let backend = mirror().await;
    let proxy = util::spawn(&format!(
        r#"
[[server]]
listen = "127.0.0.1:0"
forward = "{backend}"
rewrite = "/inner{{path}}"
request.headers.set = {{ X-Real-IP = "{{remote_ip}}", X-Url = "{{scheme}}://{{host}}{{uri}}", X-Parts = "{{path}} {{query}}", X-Text = '{{"a":{{"b":1}}}} {{{{host}}}}' }}
request.headers.add = {{ X-Id = "id-{{request_id}}" }}
"#
    ))[0];

    let headers = get(
        proxy,
        "/a%0d%0aX-Evil:%201?q=%0a",
        &[("x-real-ip", "6.6.6.6"), ("x-id", "own")],
    )
    .await;
    assert_eq!(headers["x-real-ip"], "127.0.0.1");
    assert_eq!(headers.get_all("x-real-ip").iter().count(), 1);
    // The URI the client sent, not the rewritten one, still encoded.
    assert_eq!(headers["x-got-uri"], "/inner/a%0d%0aX-Evil:%201?q=%0a");
    assert_eq!(headers["x-url"], "http://a.test/a%0d%0aX-Evil:%201?q=%0a");
    assert_eq!(headers["x-parts"], "/a%0d%0aX-Evil:%201 q=%0a");
    assert!(!headers.contains_key("x-evil"));
    assert_eq!(headers["x-text"], r#"{"a":{"b":1}} {host}"#);
    let ids: Vec<&str> = headers
        .get_all("x-id")
        .iter()
        .map(|value| value.to_str().expect("text"))
        .collect();
    assert_eq!(ids[0], "own");
    assert!(
        ids[1].len() > "id-".len() && ids[1] != "id-{request_id}",
        "{ids:?}"
    );
}

#[tokio::test]
async fn client_ip_follows_trusted_proxies() {
    let backend = mirror().await;
    let config = |trusted: &str| {
        format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n{trusted}\n\
             request.headers.set = {{ X-Client = \"{{client_ip}}\", X-Peer = \"{{remote_ip}}\" }}\n"
        )
    };
    let chain = [("x-forwarded-for", "6.6.6.6, 1.2.3.4")];

    let trusting = util::spawn(&config("trusted_proxies = [\"127.0.0.0/8\"]"))[0];
    let headers = get(trusting, "/", &chain).await;
    assert_eq!(headers["x-client"], "1.2.3.4");
    assert_eq!(headers["x-peer"], "127.0.0.1");

    let direct = util::spawn(&config(""))[0];
    let headers = get(direct, "/", &chain).await;
    assert_eq!(headers["x-client"], "127.0.0.1", "not a trusted peer");
}

#[tokio::test]
async fn a_cached_response_has_the_values_of_each_request() {
    let backend = mirror().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n\
         trusted_proxies = [\"127.0.0.0/8\"]\n\
         cache = {{ enabled = true, ttl_seconds = 60 }}\n\
         response.headers.set = {{ X-You = \"{{client_ip}}\", X-Fixed = \"1\" }}\n\
         response.headers.add = {{ X-You = \"and more\" }}\n"
    ))[0];
    for (client, hit) in [("1.1.1.1", false), ("2.2.2.2", true)] {
        let headers = get(proxy, "/", &[("x-forwarded-for", client)]).await;
        assert_eq!(headers.contains_key("age"), hit);
        let you: Vec<_> = headers.get_all("x-you").iter().collect();
        assert_eq!(you, [client, "and more"]);
        assert_eq!(headers["x-fixed"], "1");
    }
}
