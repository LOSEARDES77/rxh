//! What the response cache stores, for how long, and who gets it (RFC 9111,
//! as a shared cache).

mod util;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{Empty, Full};
use hyper::body::Incoming;
use hyper::{HeaderMap, Request, Response, StatusCode};

const ALICE: (&str, &str) = ("authorization", "Basic YWxpY2U6c2VjcmV0");
const BOB: (&str, &str) = ("authorization", "Basic Ym9iOnNlY3JldA==");
const CACHE: &str = "cache = { enabled = true, ttl_seconds = 60 }";

/// Backend that answers every request with `headers` and the number of the
/// request, so equal bodies mean that the second one came from the cache.
async fn origin(headers: &'static [(&'static str, &'static str)]) -> SocketAddr {
    let served = Arc::new(AtomicUsize::new(0));
    util::backend_with(move |_: Request<Incoming>| {
        let number = served.fetch_add(1, Ordering::SeqCst);
        async move {
            let mut response = Response::new(Full::<Bytes>::from(number.to_string()));
            for (name, value) in headers {
                let value = value.parse().expect("valid");
                response.headers_mut().append(*name, value);
            }
            response
        }
    })
    .await
}

/// Proxy to `backend` with the cache on and `extra` server keys.
fn cached(backend: SocketAddr, extra: &str) -> SocketAddr {
    util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n{CACHE}\n{extra}"
    ))[0]
}

async fn get(proxy: SocketAddr, headers: &[(&str, &str)]) -> (HeaderMap, Bytes) {
    let mut request = Request::get("/page").header("host", "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Empty::<Bytes>::new()).expect("request");
    let (status, headers, body) = util::send(proxy, request).await;
    assert_eq!(status, StatusCode::OK);
    (headers, body)
}

/// Whether the second of two requests gets the response of the first.
async fn shares(proxy: SocketAddr, first: &[(&str, &str)], second: &[(&str, &str)]) -> bool {
    get(proxy, first).await.1 == get(proxy, second).await.1
}

/// Whether a response with `headers` is stored.
async fn stores(headers: &'static [(&'static str, &'static str)]) -> bool {
    shares(cached(origin(headers).await, ""), &[], &[]).await
}

#[tokio::test]
async fn plain_responses_are_stored() {
    assert!(stores(&[]).await);
    assert!(stores(&[("cache-control", "max-age=60")]).await);
    // Directive names are whole tokens, not parts of the text.
    assert!(stores(&[("cache-control", "x-private, community=\"no-store\"")]).await);
}

#[tokio::test]
async fn responses_that_forbid_it_are_not_stored() {
    for headers in [
        &[("cache-control", "no-store")][..],
        &[("cache-control", "max-age=60, Private")],
        &[("cache-control", "no-cache")],
        &[("cache-control", "private=\"x-user, x-id\", max-age=60")],
        &[
            ("cache-control", "max-age=60"),
            ("cache-control", "no-store"),
        ],
        &[("cache-control", "max-age=0")],
        &[("cache-control", "max-age=60, s-maxage=0")],
        &[("cache-control", "max-age=soon")],
        &[("expires", "0")],
        &[("expires", "Thu, 01 Jan 1970 00:00:00 GMT")],
        &[("vary", "*")],
        &[("vary", "accept, *")],
        &[("set-cookie", "id=1")],
        // Spent before it got here.
        &[("cache-control", "max-age=60"), ("age", "60")],
    ] {
        assert!(!stores(headers).await, "{headers:?}");
    }
}

#[tokio::test]
async fn responses_to_authorization_are_not_shared() {
    let proxy = cached(origin(&[]).await, "");
    assert!(!shares(proxy, &[ALICE], &[BOB]).await);
    assert!(!shares(proxy, &[ALICE], &[]).await);
    // Nor is one stored for an anonymous client given to a user.
    let proxy = cached(origin(&[]).await, "");
    assert!(!shares(proxy, &[], &[ALICE]).await);
}

#[tokio::test]
async fn public_and_s_maxage_allow_sharing_despite_authorization() {
    for headers in [
        &[("cache-control", "public")][..],
        &[("cache-control", "s-maxage=60")],
    ] {
        let proxy = cached(origin(headers).await, "");
        assert!(shares(proxy, &[ALICE], &[BOB]).await, "{headers:?}");
    }
}

#[tokio::test]
async fn authenticated_routes_do_not_share_responses() {
    // The auth service accepts everybody; the client is known by a cookie,
    // so the request itself carries no `Authorization`.
    let auth = util::backend("ok").await;
    let forward_auth = format!("forward_auth = {{ url = \"http://{auth}/check\" }}");
    let proxy = cached(origin(&[]).await, &forward_auth);
    assert!(
        !shares(
            proxy,
            &[("cookie", "user=alice")],
            &[("cookie", "user=bob")]
        )
        .await
    );

    let proxy = cached(origin(&[("cache-control", "public")]).await, &forward_auth);
    assert!(
        shares(
            proxy,
            &[("cookie", "user=alice")],
            &[("cookie", "user=bob")]
        )
        .await
    );
}

#[tokio::test]
async fn vary_keeps_one_response_per_variant() {
    let proxy = cached(origin(&[("vary", "Accept-Language, X-Plan")]).await, "");
    let spanish = [("accept-language", "es")];
    let english = [("accept-language", "en")];
    let (_, first) = get(proxy, &spanish).await;
    let (_, second) = get(proxy, &english).await;
    assert_ne!(first, second);
    // Both variants stay stored.
    assert_eq!(get(proxy, &spanish).await.1, first);
    assert_eq!(get(proxy, &english).await.1, second);
    // Every header listed counts, and a missing one is a value of its own.
    let paid = [("accept-language", "es"), ("x-plan", "paid")];
    assert_ne!(get(proxy, &paid).await.1, first);
    assert_ne!(get(proxy, &[]).await.1, first);
}

#[tokio::test]
async fn lifetime_comes_from_the_response_before_ttl_seconds() {
    for headers in [
        &[("cache-control", "max-age=1")][..],
        &[("cache-control", "max-age=60, s-maxage=1")],
        &[("cache-control", "max-age=60"), ("age", "59")],
        &[
            ("date", "Thu, 01 Jan 2026 00:00:00 GMT"),
            ("expires", "Thu, 01 Jan 2026 00:00:01 GMT"),
        ],
    ] {
        let proxy = cached(origin(headers).await, "");
        let (_, first) = get(proxy, &[]).await;
        assert_eq!(get(proxy, &[]).await.1, first, "{headers:?} is stored");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_ne!(get(proxy, &[]).await.1, first, "{headers:?} expired");
    }
}

#[tokio::test]
async fn hits_carry_their_age() {
    let proxy = cached(
        origin(&[("cache-control", "max-age=60"), ("age", "20")]).await,
        "",
    );
    get(proxy, &[]).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (headers, _) = get(proxy, &[]).await;
    assert_eq!(headers["age"], "21");
}

#[tokio::test]
async fn clients_can_ask_for_a_fresh_response() {
    for fresh in ["no-cache", "max-age=0", "no-store"] {
        let proxy = cached(origin(&[]).await, "");
        assert!(
            !shares(proxy, &[], &[("cache-control", fresh)]).await,
            "{fresh}"
        );
    }

    // The answer to `no-cache` replaces the stored response.
    let proxy = cached(origin(&[]).await, "");
    get(proxy, &[]).await;
    let (_, fresh) = get(proxy, &[("cache-control", "no-cache")]).await;
    assert_eq!(get(proxy, &[]).await.1, fresh);

    // The answer to `no-store` is not kept.
    let proxy = cached(origin(&[]).await, "");
    assert!(!shares(proxy, &[("cache-control", "no-store")], &[]).await);
}
