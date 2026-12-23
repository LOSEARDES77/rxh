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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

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

/// Backend that reads the head of each request and leaves the answer to
/// `answer`, which gets the number of the request. Returns its count too.
async fn raw_origin<F, Fut>(answer: F) -> (SocketAddr, Arc<AtomicUsize>)
where
    F: Fn(usize, TcpStream) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let requests = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&requests);
    tokio::task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (answer, served) = (answer.clone(), Arc::clone(&served));
            tokio::task::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await?);
                }
                answer(served.fetch_add(1, Ordering::SeqCst), stream).await
            });
        }
    });
    (address, requests)
}

/// `body` as the whole of a chunked response with `headers`.
fn chunked(headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\n{headers}\r\n\
         {:x}\r\n{body}\r\n0\r\n\r\n",
        body.len()
    )
}

#[tokio::test]
async fn responses_without_a_length_are_stored() {
    let (backend, requests) = raw_origin(async |number, mut stream: TcpStream| {
        let response = chunked("", &format!("answer {number}"));
        stream.write_all(response.as_bytes()).await
    })
    .await;
    let proxy = cached(backend, "");
    let (headers, first) = get(proxy, &[]).await;
    assert_eq!(headers["cache-status"], "rxh; fwd=miss; stored");
    assert_eq!(&first[..], b"answer 0");
    let (headers, second) = get(proxy, &[]).await;
    assert_eq!(headers["cache-status"], "rxh; hit");
    assert_eq!(headers["content-length"], "8");
    assert!(headers.contains_key("age"));
    assert_eq!(second, first);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bodies_over_the_limit_stream_and_are_not_stored() {
    let gate = Arc::new(Semaphore::new(0));
    let open = Arc::clone(&gate);
    let (backend, requests) = raw_origin(move |_, mut stream| {
        let gate = Arc::clone(&open);
        async move {
            let head = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
            let part = format!("{head}40\r\n{}\r\n", "a".repeat(64));
            stream.write_all(part.as_bytes()).await?;
            // Only goes on once the client has the first part.
            gate.acquire().await.expect("open").forget();
            stream.write_all(b"3\r\nend\r\n0\r\n\r\n").await
        }
    })
    .await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n\
         cache = {{ enabled = true, max_body_bytes = 65 }}"
    ))[0];
    for number in 1..=2 {
        let mut client = TcpStream::connect(proxy).await.expect("connect");
        let request = b"GET /page HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
        client.write_all(request).await.expect("send");
        let mut received = Vec::new();
        while !received.windows(64).any(|part| part == [b'a'; 64]) {
            received.push(client.read_u8().await.expect("streamed"));
        }
        gate.add_permits(1);
        client.read_to_end(&mut received).await.expect("rest");
        assert!(received.ends_with(b"3\r\nend\r\n0\r\n\r\n"));
        assert_eq!(requests.load(Ordering::SeqCst), number);
    }
}

#[tokio::test]
async fn bodies_that_may_be_cut_are_not_stored() {
    for response in [
        // Broken off, and one whose end cannot be told from that.
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n",
        "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nhello",
    ] {
        let (backend, requests) = raw_origin(async move |_, mut stream: TcpStream| {
            stream.write_all(response.as_bytes()).await
        })
        .await;
        let proxy = cached(backend, "");
        for number in 1..=2 {
            let mut client = TcpStream::connect(proxy).await.expect("connect");
            let request = b"GET /page HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";
            client.write_all(request).await.expect("send");
            let mut received = Vec::new();
            let _ = client.read_to_end(&mut received).await;
            assert!(String::from_utf8_lossy(&received).contains("hello"));
            assert_eq!(requests.load(Ordering::SeqCst), number, "{response}");
        }
    }
}

#[tokio::test]
async fn cache_status_tells_hits_from_misses() {
    let status = async |proxy, request: &[(&str, &str)]| {
        let (headers, _) = get(proxy, request).await;
        let values = headers.get_all("cache-status").iter();
        let values: Vec<String> = values
            .map(|value| value.to_str().expect("text").to_owned())
            .collect();
        values.join(", ")
    };
    let proxy = cached(origin(&[]).await, "");
    assert_eq!(status(proxy, &[]).await, "rxh; fwd=miss; stored");
    assert_eq!(status(proxy, &[]).await, "rxh; hit");
    let fresh = [("cache-control", "no-cache")];
    assert_eq!(status(proxy, &fresh).await, "rxh; fwd=request; stored");
    assert_eq!(status(proxy, &[ALICE]).await, "rxh; fwd=miss");

    // A cache behind this one tells its part first.
    let behind = origin(&[
        ("cache-status", "origin; hit"),
        ("cache-control", "private"),
    ])
    .await;
    let proxy = cached(behind, "");
    assert_eq!(status(proxy, &[]).await, "origin; hit, rxh; fwd=miss");

    let proxy = cached(
        origin(&[]).await,
        "response.headers.remove = [\"cache-status\"]",
    );
    assert_eq!(status(proxy, &[]).await, "");
    assert_eq!(status(proxy, &[]).await, "");

    // Without the cache nothing is said.
    let backend = origin(&[]).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n"
    ))[0];
    assert_eq!(status(proxy, &[]).await, "");
}

#[tokio::test]
async fn hits_answer_conditional_requests() {
    const DATE: &str = "Thu, 01 Jan 2026 00:00:00 GMT";
    const OLDER: &str = "Wed, 31 Dec 2025 00:00:00 GMT";
    let backend = origin(&[("etag", "\"v1\""), ("last-modified", DATE), ("vary", "x-a")]).await;
    let proxy = cached(backend, "");
    let ask = async |headers: &[(&str, &str)]| {
        let mut request = Request::get("/page").header("host", "localhost");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        util::send(proxy, request.body(Empty::new()).expect("request")).await
    };
    let (_, first) = get(proxy, &[]).await;
    for headers in [
        &[("if-none-match", "\"v1\"")][..],
        &[("if-none-match", "\"v0\", W/\"v1\"")],
        &[("if-none-match", "*")],
        &[("if-modified-since", DATE)],
    ] {
        let (status, answer, body) = ask(headers).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{headers:?}");
        assert_eq!(answer["etag"], "\"v1\"");
        assert_eq!(answer["vary"], "x-a");
        assert_eq!(answer["cache-status"], "rxh; hit");
        assert!(answer.contains_key("age") && !answer.contains_key("content-length"));
        assert!(body.is_empty());
    }
    for headers in [
        &[("if-none-match", "\"v0\"")][..],
        // The tag decides alone when both are there.
        &[("if-none-match", "\"v0\""), ("if-modified-since", DATE)],
        &[("if-modified-since", OLDER)],
        &[("if-modified-since", "yesterday")],
    ] {
        let (status, _, body) = ask(headers).await;
        assert_eq!((status, &body), (StatusCode::OK, &first), "{headers:?}");
    }
}

#[tokio::test]
async fn stored_responses_fit_in_max_total_bytes() {
    let served = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&served);
    let backend = util::backend_with(move |_: Request<Incoming>| {
        count.fetch_add(1, Ordering::SeqCst);
        async { Response::new(Full::from("x".repeat(3000))) }
    })
    .await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n\
         cache = {{ enabled = true, max_total_bytes = 8000 }}"
    ))[0];
    let requests = async |uris: &[&str]| {
        for uri in uris {
            assert_eq!(util::get(proxy, uri).await.2.len(), 3000);
        }
        served.load(Ordering::SeqCst)
    };
    assert_eq!(requests(&["/a", "/b", "/a", "/b"]).await, 2);
    // The third one takes the place of the oldest.
    assert_eq!(requests(&["/c", "/c", "/b"]).await, 3);
    assert_eq!(requests(&["/a"]).await, 4);
}

/// `count` requests for the page at once, each with the headers of its number.
fn crowd(
    proxy: SocketAddr,
    count: usize,
    headers: fn(usize) -> Vec<(&'static str, &'static str)>,
) -> JoinSet<Bytes> {
    let mut crowd = JoinSet::new();
    for number in 0..count {
        crowd.spawn(async move { get(proxy, &headers(number)).await.1 });
    }
    crowd
}

/// Origin whose first request waits for the semaphore before `first` runs;
/// the others are answered at once with their number.
async fn held_origin(
    headers: &'static str,
    first: Option<&'static str>,
) -> (SocketAddr, Arc<AtomicUsize>, Arc<Semaphore>) {
    let gate = Arc::new(Semaphore::new(0));
    let open = Arc::clone(&gate);
    let (backend, requests) = raw_origin(move |number, mut stream| {
        let gate = Arc::clone(&open);
        async move {
            if number == 0 {
                gate.acquire().await.expect("open").forget();
                let Some(first) = first else {
                    return Ok(());
                };
                return stream.write_all(chunked(headers, first).as_bytes()).await;
            }
            let response = chunked(headers, &number.to_string());
            stream.write_all(response.as_bytes()).await
        }
    })
    .await;
    (backend, requests, gate)
}

/// Status of the page that [`get`] asks for.
async fn page(proxy: SocketAddr) -> StatusCode {
    let request = Request::get("/page").header("host", "localhost");
    let request = request.body(Empty::<Bytes>::new()).expect("request");
    util::send(proxy, request).await.0
}

async fn until_asked(requests: &AtomicUsize) {
    util::eventually(async || requests.load(Ordering::SeqCst) >= 1).await;
}

#[tokio::test]
async fn simultaneous_misses_share_one_request() {
    let (backend, requests, gate) = held_origin("", Some("shared")).await;
    let proxy = cached(backend, "");
    let crowd = crowd(proxy, 20, |_| Vec::new());
    until_asked(&requests).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.add_permits(1);
    for body in crowd.join_all().await {
        assert_eq!(&body[..], b"shared");
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn joined_requests_get_no_response_that_is_not_theirs() {
    // Private responses, and variants, are one for each request.
    for (kind, distinct) in [("cache-control: private\r\n", 8), ("vary: x-user\r\n", 2)] {
        let (backend, requests, gate) = held_origin(kind, Some("0")).await;
        let proxy = cached(backend, "");
        let crowd = crowd(proxy, 8, |number| {
            vec![("x-user", ["alice", "bob"][number % 2])]
        });
        until_asked(&requests).await;
        // Nobody waits for the answer to somebody else's credentials.
        let (_, alone) = get(proxy, &[ALICE]).await;
        assert_ne!(&alone[..], b"0", "{kind}");
        gate.add_permits(1);
        let mut bodies = crowd.join_all().await;
        bodies.sort();
        bodies.dedup();
        assert!(bodies.len() >= distinct, "{kind}: {bodies:?}");
    }
}

#[tokio::test]
async fn others_go_on_when_the_first_request_fails() {
    let (backend, requests, gate) = held_origin("", None).await;
    let proxy = cached(backend, "");
    let first = tokio::task::spawn(page(proxy));
    until_asked(&requests).await;
    let crowd = crowd(proxy, 10, |_| Vec::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1, "the others wait");
    gate.add_permits(1);
    assert_eq!(first.await.expect("answer"), StatusCode::BAD_GATEWAY);
    // `get` checks that each one got its 200.
    assert_eq!(crowd.join_all().await.len(), 10);
}

#[tokio::test]
async fn others_go_on_when_the_first_client_leaves() {
    let (backend, requests, _gate) = held_origin("", Some("never")).await;
    let proxy = cached(backend, "");
    let mut client = TcpStream::connect(proxy).await.expect("connect");
    let request = b"GET /page HTTP/1.1\r\nhost: localhost\r\n\r\n";
    client.write_all(request).await.expect("send");
    until_asked(&requests).await;
    let crowd = crowd(proxy, 10, |_| Vec::new());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1, "the others wait");
    drop(client);
    // Before the limit of the wait.
    let bodies = tokio::time::timeout(Duration::from_secs(4), crowd.join_all()).await;
    assert_eq!(bodies.expect("nobody hangs").len(), 10);
}

#[tokio::test]
async fn others_do_not_wait_for_a_slow_first_request_forever() {
    let (backend, requests, _gate) = held_origin("", Some("never")).await;
    let proxy = cached(backend, "");
    let _first = tokio::task::spawn(page(proxy));
    until_asked(&requests).await;
    let bodies = tokio::time::timeout(
        Duration::from_secs(20),
        crowd(proxy, 3, |_| Vec::new()).join_all(),
    );
    assert_eq!(bodies.await.expect("nobody hangs").len(), 3);
}
