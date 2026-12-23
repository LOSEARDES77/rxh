//! File server: streaming, ranges, conditional requests, hiding, precompressed
//! files and on the fly compression.

mod util;

use std::net::SocketAddr;

use async_compression::tokio::bufread::GzipDecoder;
use bytes::Bytes;
use http_body_util::Empty;
use hyper::{HeaderMap, Method, Request, StatusCode};
use rxh_test_util::{Fault, FlakyBackend};
use tokio::io::AsyncReadExt;

async fn request(
    address: SocketAddr,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    util::send(address, builder.body(Empty::new()).expect("valid request")).await
}

async fn get(
    address: SocketAddr,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    request(address, Method::GET, uri, headers).await
}

fn serve(dir: &tempfile::TempDir) -> SocketAddr {
    let text = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nserve = '{}'\n",
        dir.path().display()
    );
    util::spawn(&text)[0]
}

fn serve_table(table: &str, dir: &tempfile::TempDir) -> SocketAddr {
    let text = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nserve = {{ root = '{}', {table} }}\n",
        dir.path().display()
    );
    util::spawn(&text)[0]
}

async fn gunzip(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    GzipDecoder::new(data)
        .read_to_end(&mut out)
        .await
        .expect("valid gzip");
    out
}

#[tokio::test]
async fn ranges() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "0123456789").expect("write");
    let address = serve(&dir);

    let (status, headers, body) = get(address, "/f.txt", &[("range", "bytes=2-4")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], "bytes 2-4/10");
    assert_eq!(headers["content-length"], "3");
    assert_eq!(&body[..], b"234");

    let (status, headers, body) = get(address, "/f.txt", &[("range", "bytes=7-")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], "bytes 7-9/10");
    assert_eq!(&body[..], b"789");

    let (status, _, body) = get(address, "/f.txt", &[("range", "bytes=-2")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&body[..], b"89");

    let (status, headers, _) = get(address, "/f.txt", &[("range", "bytes=10-20")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers["content-range"], "bytes */10");

    let (status, _, body) = get(address, "/f.txt", &[("range", "bytes=0-1,4-5")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"0123456789");

    let (_, headers, _) = get(address, "/f.txt", &[]).await;
    assert_eq!(headers["accept-ranges"], "bytes");
    assert!(headers.contains_key("last-modified"));
}

#[tokio::test]
async fn conditional_requests() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "hello").expect("write");
    let address = serve(&dir);

    let (_, headers, _) = get(address, "/f.txt", &[]).await;
    let etag = headers["etag"].to_str().expect("etag").to_owned();
    let modified = headers["last-modified"].to_str().expect("date").to_owned();
    assert!(etag.starts_with('"'), "a strong tag: {etag}");

    let (status, headers, body) = get(address, "/f.txt", &[("if-none-match", &etag)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(headers["etag"], etag.as_str());
    assert!(body.is_empty());

    let (status, _, body) = get(address, "/f.txt", &[("if-none-match", "W/\"other\"")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"hello");

    let (status, _, _) = get(address, "/f.txt", &[("if-modified-since", &modified)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn head_has_no_body() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "hello").expect("write");
    let address = serve(&dir);

    let (status, headers, body) = request(address, Method::HEAD, "/f.txt", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], "5");
    assert!(body.is_empty());
}

#[tokio::test]
async fn browse_false_and_index() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("empty")).expect("mkdir");
    std::fs::create_dir(dir.path().join("site")).expect("mkdir");
    std::fs::write(dir.path().join("site/home.htm"), "home").expect("write");
    let address = serve_table("browse = false, index = [\"home.htm\"]", &dir);

    let (status, _, _) = get(address, "/empty/", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, body) = get(address, "/site/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"home");
}

#[tokio::test]
async fn hide_patterns() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join(".git")).expect("mkdir");
    std::fs::write(dir.path().join(".git/config"), "x").expect("write");
    std::fs::write(dir.path().join("key.pem"), "x").expect("write");
    std::fs::write(dir.path().join("ok.txt"), "ok").expect("write");
    let address = serve_table(
        "browse = true, dotfiles = true, hide = [\".git\", \"*.pem\"]",
        &dir,
    );

    for uri in ["/.git/config", "/key.pem", "/%2egit/config"] {
        assert_eq!(
            get(address, uri, &[]).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    assert_eq!(get(address, "/ok.txt", &[]).await.0, StatusCode::OK);
    let (_, _, listing) = get(address, "/", &[]).await;
    let listing = String::from_utf8_lossy(&listing);
    assert!(listing.contains("ok.txt"));
    assert!(!listing.contains(".git") && !listing.contains("key.pem"));
}

#[tokio::test]
async fn precompressed_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("app.js"), "plain").expect("write");
    std::fs::write(dir.path().join("app.js.gz"), "pretend gzip").expect("write");
    let address = serve_table("precompressed = [\"gzip\"]", &dir);

    let (status, headers, body) = get(address, "/app.js", &[("accept-encoding", "gzip")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers["vary"], "Accept-Encoding");
    assert!(
        headers["content-type"]
            .to_str()
            .expect("type")
            .starts_with("text/javascript")
    );
    assert_eq!(&body[..], b"pretend gzip");

    let (_, headers, body) = get(address, "/app.js", &[("accept-encoding", "br")]).await;
    assert!(!headers.contains_key("content-encoding"));
    assert_eq!(&body[..], b"plain");
}

#[tokio::test]
async fn encode_compresses_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let text = "compress me ".repeat(1000);
    std::fs::write(dir.path().join("a.txt"), &text).expect("write");
    std::fs::write(dir.path().join("b.png"), &text).expect("write");
    let config = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nserve = '{}'\nencode = [\"zstd\", \"gzip\"]\n",
        dir.path().display()
    );
    let address = util::spawn(&config)[0];

    let (_, headers, body) = get(address, "/a.txt", &[("accept-encoding", "gzip")]).await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers["vary"], "Accept-Encoding");
    assert!(!headers.contains_key("content-length"));
    assert_eq!(gunzip(&body).await, text.as_bytes());

    let (_, headers, body) = get(address, "/a.txt", &[("accept-encoding", "identity")]).await;
    assert!(!headers.contains_key("content-encoding"));
    assert_eq!(&body[..], text.as_bytes());

    let (_, headers, _) = get(address, "/b.png", &[("accept-encoding", "gzip")]).await;
    assert!(!headers.contains_key("content-encoding"));

    let (status, headers, _) = get(
        address,
        "/a.txt",
        &[("accept-encoding", "gzip"), ("range", "bytes=0-9")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert!(!headers.contains_key("content-encoding"));
}

#[tokio::test]
async fn large_file_streams() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state: u32 = 12345;
    let data: Vec<u8> = (0..8 * 1024 * 1024)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    std::fs::write(dir.path().join("big.bin"), &data).expect("write");
    let address = serve(&dir);

    let (status, headers, body) = get(address, "/big.bin", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], data.len().to_string().as_str());
    assert!(body[..] == data[..], "body differs from the file");

    let (status, _, body) = get(address, "/big.bin", &[("range", "bytes=1000000-1000099")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&body[..], &data[1_000_000..1_000_100]);
}

#[tokio::test]
async fn encode_compresses_proxied_responses() {
    use http_body_util::Full;
    use hyper::Response;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let backend = listener.local_addr().expect("address");
    tokio::task::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let service = service_fn(|_| async {
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from_static(b"{\"proxied\":true}")))
                        .expect("response"),
                )
            });
            tokio::task::spawn(
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    let config = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\nencode = [\"gzip\"]\n"
    );
    let address = util::spawn(&config)[0];

    let (_, headers, body) = get(address, "/", &[("accept-encoding", "gzip")]).await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(gunzip(&body).await, b"{\"proxied\":true}");
}

/// Root `outer/root` with `outer/secret.txt` next to it.
fn jail() -> (tempfile::TempDir, std::path::PathBuf) {
    let outer = tempfile::tempdir().expect("tempdir");
    let root = outer.path().join("root");
    std::fs::create_dir(&root).expect("mkdir");
    std::fs::write(outer.path().join("secret.txt"), "secret").expect("write");
    std::fs::write(root.join("ok.txt"), "ok").expect("write");
    (outer, root)
}

fn serve_path(root: &std::path::Path, extra: &str) -> SocketAddr {
    let text = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nserve = {{ root = '{}'{extra} }}\n",
        root.display()
    );
    util::spawn(&text)[0]
}

#[tokio::test]
async fn traversal_is_refused() {
    let (_outer, root) = jail();
    std::fs::create_dir(root.join(".git")).expect("mkdir");
    std::fs::write(root.join(".git/config"), "x").expect("write");
    let address = serve_path(&root, ", dotfiles = true, hide = [\".git\"]");

    for uri in [
        "/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/%2E%2E%2Fsecret.txt",
        "/.git%2fconfig",
        "/%2egit%2Fconfig",
    ] {
        assert_eq!(
            get(address, uri, &[]).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    assert_eq!(
        get(address, "/ok.txt%00", &[]).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(get(address, "/%00", &[]).await.0, StatusCode::BAD_REQUEST);
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_out_of_root_are_refused() {
    let (outer, root) = jail();
    std::os::unix::fs::symlink(outer.path().join("secret.txt"), root.join("link.txt"))
        .expect("symlink");
    std::fs::create_dir(root.join("site")).expect("mkdir");
    std::os::unix::fs::symlink(
        outer.path().join("secret.txt"),
        root.join("site/index.html"),
    )
    .expect("symlink");
    std::os::unix::fs::symlink(outer.path(), root.join("dir")).expect("symlink");
    let address = serve_path(&root, ", browse = false");

    for uri in ["/link.txt", "/site/", "/site/index.html", "/dir/secret.txt"] {
        assert_eq!(
            get(address, uri, &[]).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    assert_eq!(get(address, "/ok.txt", &[]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn method_not_allowed() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "x").expect("write");
    let address = serve(&dir);

    let (status, headers, _) = request(address, Method::POST, "/f.txt", &[]).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers["allow"], "GET, HEAD");
}

#[tokio::test]
async fn if_range_and_empty_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "0123456789").expect("write");
    std::fs::write(dir.path().join("empty.txt"), "").expect("write");
    let address = serve(&dir);

    let (_, headers, _) = get(address, "/f.txt", &[]).await;
    let modified = headers["last-modified"].to_str().expect("date").to_owned();
    let (status, _, body) = get(
        address,
        "/f.txt",
        &[("range", "bytes=0-1"), ("if-range", &modified)],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&body[..], b"01");
    let stale = "Thu, 01 Jan 1970 00:00:00 GMT";
    let (status, _, body) = get(
        address,
        "/f.txt",
        &[("range", "bytes=0-1"), ("if-range", stale)],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"0123456789");

    for range in ["bytes=0-", "bytes=0-0", "bytes=-1"] {
        let (status, headers, _) = get(address, "/empty.txt", &[("range", range)]).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
        assert_eq!(headers["content-range"], "bytes */0");
    }
    assert_eq!(get(address, "/empty.txt", &[]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn listing_links_are_percent_encoded() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("a#b%41 c?.txt"), "odd").expect("write");
    let address = serve_table("browse = true", &dir);

    let (_, _, listing) = get(address, "/", &[]).await;
    let listing = String::from_utf8_lossy(&listing);
    assert!(
        listing.contains("href=\"/a%23b%2541%20c%3F.txt\""),
        "{listing}"
    );
    let (status, _, body) = get(address, "/a%23b%2541%20c%3F.txt", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"odd");
}

#[tokio::test]
async fn not_modified_keeps_vary_for_encoded_routes() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("a.txt"), "text").expect("write");
    let config = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nserve = '{}'\nencode = [\"gzip\"]\n",
        dir.path().display()
    );
    let address = util::spawn(&config)[0];
    let (_, headers, _) = get(address, "/a.txt", &[]).await;
    let etag = headers["etag"].to_str().expect("etag").to_owned();
    let (status, headers, _) = get(
        address,
        "/a.txt",
        &[("if-none-match", &etag), ("accept-encoding", "gzip")],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(headers["vary"], "Accept-Encoding");
}

#[tokio::test]
async fn encode_does_not_hide_upstream_truncation() {
    use tokio::io::AsyncWriteExt;

    let backend = FlakyBackend::spawn(Fault::TruncatedBody).await.address();
    let config = format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\nencode = [\"gzip\"]\n"
    );
    let address = util::spawn(&config)[0];

    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream
        .write_all(
            b"GET / HTTP/1.1\r\nhost: x\r\naccept-encoding: gzip\r\nconnection: close\r\n\r\n",
        )
        .await
        .expect("send");
    let mut received = Vec::new();
    let _ = stream.read_to_end(&mut received).await;
    assert!(
        !received.ends_with(b"0\r\n\r\n"),
        "a truncated upstream body must not end as a complete chunked body"
    );
}

#[tokio::test]
async fn directories_without_their_slash_are_redirected() {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["app", "listed", "evil.example", "inner/sub/app"] {
        std::fs::create_dir_all(dir.path().join(name)).expect("mkdir");
    }
    for name in ["app/index.html", "evil.example/index.html", "file.txt"] {
        std::fs::write(dir.path().join(name), "page").expect("write");
    }
    let root = dir.path().display();
    let listed = format!("{{ root = '{root}', browse = true }}");
    let address = util::spawn(&format!(
        r#"
[[server]]
listen = "127.0.0.1:0"
match = [
  {{ uri = "/files", serve = {listed} }},
  {{ uri = "/quiet", serve = '{root}' }},
  {{ path = ["/sub/*"], rewrite = "/inner{{uri}}", serve = {listed} }},
  {{ uri = "/home", rewrite = "/home/app", serve = '{root}' }},
  {{ path = ["/listed"], serve = {listed} }},
  {{ serve = '{root}' }},
]
"#
    ))[0];
    let location = async |method: Method, uri: &str| {
        let (status, headers, _) = request(address, method, uri, &[]).await;
        let location = headers
            .get("location")
            .map(|value| value.to_str().expect("text").to_owned());
        assert_eq!(
            status == StatusCode::PERMANENT_REDIRECT,
            location.is_some(),
            "{uri}: {status}"
        );
        location.unwrap_or_else(|| status.as_str().to_owned())
    };

    for (uri, expected) in [
        ("/files/app", "/files/app/"),
        (
            "/files/app?q=1&next=//evil.example",
            "/files/app/?q=1&next=//evil.example",
        ),
        ("/files/%61pp", "/files/%61pp/"),
        ("/files", "/files/"),
        ("/files/listed", "/files/listed/"),
        ("/files/app/", "200"),
        ("/files/listed/", "200"),
        ("/files/file.txt", "200"),
        ("/files/none", "404"),
        // A listing nobody may see is not given away.
        ("/quiet/listed", "404"),
        ("/quiet/app", "/quiet/app/"),
        // Never another host.
        ("//evil.example", "/evil.example/"),
        ("///evil.example?q", "/evil.example/?q"),
        // To the path the client asked for, not the rewritten one.
        ("/sub/app?q=1", "/sub/app/?q=1"),
        ("/sub/app/", "200"),
        // The rewrite chose the directory.
        ("/home", "200"),
        // The path with the slash belongs to another route.
        ("/listed", "200"),
    ] {
        assert_eq!(location(Method::GET, uri).await, expected, "{uri}");
    }
    assert_eq!(location(Method::HEAD, "/files/app").await, "/files/app/");
}

/// Root with files whose names start with a dot next to visible ones.
fn dotted() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in [".git", ".well-known", "sub/.ssh", "app"] {
        std::fs::create_dir_all(dir.path().join(name)).expect("mkdir");
    }
    for name in [
        ".env",
        ".env.gz",
        ".git/config",
        ".well-known/security.txt",
        ".well-known/.draft",
        "sub/.ssh/id",
        "sub/seen.txt",
        "app/.index",
        "page.html",
    ] {
        std::fs::write(dir.path().join(name), "contents").expect("write");
    }
    dir
}

#[tokio::test]
async fn dotfiles_are_hidden() {
    let dir = dotted();
    let address = serve_table(
        "browse = true, index = [\".index\"], precompressed = [\"gzip\"]",
        &dir,
    );
    for uri in [
        "/.env",
        "/%2eenv",
        "/%2Eenv",
        "/.env.gz",
        "/./.env",
        "/.git",
        "/.git/",
        "/.git/config",
        "/.git%2fconfig",
        "/sub/.ssh/id",
        "/sub/.ssh",
        "/.well-known/.draft",
        "/app/.index",
    ] {
        let (status, _, _) = get(address, uri, &[("accept-encoding", "gzip")]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    for uri in ["/.well-known/security.txt", "/page.html", "/sub/seen.txt"] {
        assert_eq!(get(address, uri, &[]).await.0, StatusCode::OK, "{uri}");
    }
    let (_, _, root) = get(address, "/", &[]).await;
    let root = String::from_utf8_lossy(&root);
    assert!(root.contains("page.html") && root.contains(".well-known"));
    assert!(!root.contains(".env") && !root.contains(".git"), "{root}");
    let (_, _, sub) = get(address, "/sub/", &[]).await;
    assert!(!String::from_utf8_lossy(&sub).contains(".ssh"));
    // The index file is hidden too: a listing instead.
    let (_, _, app) = get(address, "/app/", &[]).await;
    assert_ne!(&app[..], b"contents");
}

#[tokio::test]
async fn dotfiles_are_served_when_asked_for() {
    let dir = dotted();
    let address = serve_table("browse = true, dotfiles = true, hide = [\".git\"]", &dir);
    for uri in ["/.env", "/sub/.ssh/id", "/.well-known/.draft"] {
        assert_eq!(get(address, uri, &[]).await.0, StatusCode::OK, "{uri}");
    }
    let (_, _, root) = get(address, "/", &[]).await;
    assert!(String::from_utf8_lossy(&root).contains(".env"));
    // `hide` still counts.
    assert_eq!(
        get(address, "/.git/config", &[]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_do_not_uncover_dotfiles() {
    use std::os::unix::fs::symlink;

    let dir = dotted();
    symlink(".env", dir.path().join("env.txt")).expect("symlink");
    symlink("../.env", dir.path().join("sub/page.js.gz")).expect("symlink");
    std::fs::write(dir.path().join("sub/page.js"), "plain").expect("write");
    // Kubernetes mounts a ConfigMap like this.
    std::fs::create_dir(dir.path().join("..2026_01")).expect("mkdir");
    std::fs::write(dir.path().join("..2026_01/key.txt"), "mounted").expect("write");
    symlink("..2026_01", dir.path().join("..data")).expect("symlink");
    symlink("..data/key.txt", dir.path().join("key.txt")).expect("symlink");
    let address = serve_table("browse = true, precompressed = [\"gzip\"]", &dir);

    for uri in ["/env.txt", "/..data/key.txt", "/..2026_01/key.txt"] {
        assert_eq!(
            get(address, uri, &[]).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let (_, _, body) = get(address, "/sub/page.js", &[("accept-encoding", "gzip")]).await;
    assert_eq!(&body[..], b"plain");
    let (status, _, body) = get(address, "/key.txt", &[]).await;
    assert_eq!((status, &body[..]), (StatusCode::OK, &b"mounted"[..]));
    let (_, _, root) = get(address, "/", &[]).await;
    let root = String::from_utf8_lossy(&root);
    assert!(root.contains("key.txt"));
    assert!(
        !root.contains("env.txt") && !root.contains("..data"),
        "{root}"
    );
}

#[tokio::test]
async fn directories_are_listed_only_with_browse() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("report.txt"), "x").expect("write");
    for address in [serve(&dir), serve_table("hide = []", &dir)] {
        let (status, _, body) = get(address, "/", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8_lossy(&body).contains("report.txt"));
    }
}

#[tokio::test]
async fn if_range_takes_the_etag() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "0123456789").expect("write");
    std::fs::write(dir.path().join("f.txt.gz"), "compressed").expect("write");
    let address = serve_table("precompressed = [\"gzip\"]", &dir);

    let (_, headers, _) = get(address, "/f.txt", &[]).await;
    let etag = headers["etag"].to_str().expect("etag").to_owned();
    let (_, headers, _) = get(address, "/f.txt", &[("accept-encoding", "gzip")]).await;
    assert_ne!(headers["etag"], etag.as_str(), "another representation");

    let ranged = async |if_range: &str| {
        let headers = [("range", "bytes=2-4"), ("if-range", if_range)];
        let (status, _, body) = get(address, "/f.txt", &headers).await;
        (status, body)
    };
    let (status, body) = ranged(&etag).await;
    assert_eq!(
        (status, &body[..]),
        (StatusCode::PARTIAL_CONTENT, &b"234"[..])
    );
    // Another version, and a weak tag, which cannot vouch for bytes.
    for stale in ["\"other\"", &format!("W/{etag}")] {
        let (status, body) = ranged(stale).await;
        assert_eq!((status, &body[..]), (StatusCode::OK, &b"0123456789"[..]));
    }
}

#[tokio::test]
async fn listings_are_sorted() {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["c.txt", "B.txt", "a.txt", "e.txt", "d.txt"] {
        std::fs::write(dir.path().join(name), "x").expect("write");
    }
    for name in ["zoo", "Bar"] {
        std::fs::create_dir(dir.path().join(name)).expect("mkdir");
    }
    let address = serve_table("browse = true", &dir);
    let (_, _, listing) = get(address, "/", &[]).await;
    let listing = String::from_utf8_lossy(&listing);
    let positions: Vec<Option<usize>> =
        ["Bar/", "zoo/", "a.txt", "B.txt", "c.txt", "d.txt", "e.txt"]
            .iter()
            .map(|name| listing.find(&format!("href=\"/{name}\"")))
            .collect();
    assert!(positions.iter().all(Option::is_some), "{listing}");
    assert!(positions.is_sorted(), "{positions:?}");
}

#[tokio::test]
async fn content_types_of_manifests_and_yaml() {
    let dir = tempfile::tempdir().expect("tempdir");
    let address = serve(&dir);
    for (name, expected) in [
        ("app.webmanifest", "application/manifest+json"),
        ("openapi.yaml", "application/yaml"),
        ("openapi.YML", "application/yaml"),
        ("font.otf", "font/otf"),
        ("data.bin", "application/octet-stream"),
    ] {
        std::fs::write(dir.path().join(name), "x").expect("write");
        let (_, headers, _) = get(address, &format!("/{name}"), &[]).await;
        assert_eq!(headers["content-type"], expected, "{name}");
    }
}

/// Single-page app with an `index.html`, an asset and a secret.
fn single_page_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in ["assets", "docs"] {
        std::fs::create_dir(dir.path().join(name)).expect("mkdir");
    }
    for (name, contents) in [
        ("index.html", "app"),
        ("about.html", "about"),
        ("docs/index.html", "docs"),
        ("assets/app.js", "code"),
        (".env", "secret"),
        ("key.pem", "secret"),
    ] {
        std::fs::write(dir.path().join(name), contents).expect("write");
    }
    dir
}

#[tokio::test]
async fn try_files_falls_back_to_the_app() {
    let dir = single_page_app();
    let address = serve_table(
        "hide = [\"*.pem\"], try_files = [\"{path}\", \"{path}.html\", \"/index.html\"]",
        &dir,
    );
    for (uri, expected) in [
        ("/", "app"),
        ("/users/7?tab=a", "app"),
        ("/assets/app.js", "code"),
        ("/assets/none.js", "app"),
        ("/about", "about"),
        ("/docs/", "docs"),
        // A directory only answers with its final slash.
        ("/docs", "app"),
    ] {
        let (status, _, body) = get(address, uri, &[]).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::OK, expected.as_bytes()),
            "{uri}"
        );
    }
    // Hidden and unlisted paths are not turned into the app.
    for uri in ["/.env", "/%2eenv", "/key.pem", "/x/.git/config", "/assets/"] {
        assert_eq!(
            get(address, uri, &[]).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let (_, headers, _) = get(address, "/users/7", &[]).await;
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    let etag = headers["etag"].to_str().expect("etag").to_owned();
    let (status, _, _) = get(address, "/users/8", &[("if-none-match", &etag)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(
        request(address, Method::POST, "/users/7", &[]).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[cfg(unix)]
#[tokio::test]
async fn try_files_protects_every_candidate() {
    let (outer, root) = jail();
    std::os::unix::fs::symlink(outer.path().join("secret.txt"), root.join("link.html"))
        .expect("symlink");
    for name in [".hidden.html", "key.pem"] {
        std::fs::write(root.join(name), "secret").expect("write");
    }
    let address = serve_path(
        &root,
        ", hide = [\"*.pem\"], try_files = [\"{path}.html\", \"{path}.pem\", \"{path}.txt\", \
         \"/link.html\", \"/.hidden.html\", \"/key.pem\"]",
    );
    for uri in ["/link", "/key", "/..%2fsecret", "/%2e%2e/secret", "/none"] {
        let (status, _, body) = get(address, uri, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body:?}");
    }
    assert_eq!(&get(address, "/ok", &[]).await.2[..], b"ok");
}

#[tokio::test]
async fn try_files_redirects_directories_and_honors_uri() {
    let dir = single_page_app();
    let address = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nuri = \"/app\"\n\
         serve = {{ root = '{}', try_files = [\"{{path}}\", \"{{path}}/\", \"/docs/\"] }}\n",
        dir.path().display()
    ))[0];
    let (status, headers, _) = get(address, "/app/docs?q=1", &[]).await;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers["location"], "/app/docs/?q=1");
    // The fallback is relative to the root, and no reason to redirect.
    let (status, _, body) = get(address, "/app/none", &[]).await;
    assert_eq!((status, &body[..]), (StatusCode::OK, &b"docs"[..]));
}

#[tokio::test]
async fn response_headers_apply_to_files_and_redirects() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("f.txt"), "0123456789").expect("write");
    let address = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\n\
         match = [\n\
           {{ uri = \"/old\", redirect = \"/new\", response.headers.set = {{ X-Route = \"{{path}}\" }} }},\n\
           {{ uri = \"/denied\", ip_deny = [\"127.0.0.0/8\"], redirect = \"/\", \
              response.headers.set = {{ X-Route = \"no\", Cache-Control = \"max-age=60\" }} }},\n\
           {{ serve = '{}', response.headers = {{ server = {{ version = false }}, \
              remove = [\"Last-*\", \"Content-*\"], \
              set = {{ Cache-Control = \"max-age=60\", X-Path = \"{{path}}\", \
                       Content-Length = \"3\", Content-Type = \"text/x-test\" }} }} }},\n\
         ]\n",
        dir.path().display()
    ))[0];

    let (status, headers, body) = get(address, "/f.txt", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&body[..], b"0123456789");
    assert_eq!(headers["cache-control"], "max-age=60");
    assert_eq!(headers["x-path"], "/f.txt");
    assert_eq!(headers["content-type"], "text/x-test");
    assert_eq!(headers["server"], "rxh");
    assert!(!headers.contains_key("last-modified"));
    // What frames the body is not for rules to change.
    assert_eq!(headers.get_all("content-length").iter().count(), 1);
    assert_eq!(headers["content-length"], "10");
    let etag = headers["etag"].to_str().expect("etag").to_owned();

    let (status, headers, body) = get(address, "/f.txt", &[("range", "bytes=2-4")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], "bytes 2-4/10");
    assert_eq!(headers["content-length"], "3");
    assert_eq!(&body[..], b"234");

    let (status, headers, body) = get(address, "/f.txt", &[("if-none-match", &etag)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(headers["cache-control"], "max-age=60");
    assert!(body.is_empty());

    let (status, headers, body) = request(address, Method::HEAD, "/f.txt", &[]).await;
    assert_eq!((status, body.len()), (StatusCode::OK, 0));
    assert_eq!(headers["content-length"], "10");

    let (status, headers, _) = get(address, "/old", &[]).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(headers["location"], "/new");
    assert_eq!(headers["x-route"], "/old");

    // Errors too, but nobody may keep one for as long as the file.
    for (uri, status, name) in [
        ("/none", StatusCode::NOT_FOUND, "x-path"),
        ("/denied", StatusCode::FORBIDDEN, "x-route"),
    ] {
        let (found, headers, _) = get(address, uri, &[]).await;
        assert_eq!(found, status);
        assert!(headers.contains_key(name), "{uri}");
        assert!(!headers.contains_key("cache-control"), "{uri}");
    }
}
