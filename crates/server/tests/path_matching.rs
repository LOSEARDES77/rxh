//! Path rules hold for every spelling of a path, see `rxh_core::path`.

#![allow(clippy::unwrap_used)]

mod util;

use std::fs;
use std::net::SocketAddr;

use bytes::Bytes;
use http_body_util::Full;
use hyper::{Response, StatusCode};

/// Backend that answers with the request target it received.
async fn echo_target() -> SocketAddr {
    util::backend_with(|request| async move {
        Response::new(Full::from(Bytes::from(request.uri().to_string())))
    })
    .await
}

#[tokio::test]
async fn ip_deny_holds_for_every_spelling_of_the_path() {
    let backend = echo_target().await;
    for admin in ["uri = \"/admin\"", "path = \"/admin*\""] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
             {{ {admin}, ip_deny = [\"127.0.0.0/8\"], forward = \"{backend}\" }},\n\
             {{ uri = \"/\", forward = \"{backend}\" }},\n]\n"
        ))[0];
        for path in [
            "/admin",
            "/%61dmin",
            "/%61%64%6D%69%6e/users",
            "//admin",
            "/./admin",
            "/%2e/admin?x=1",
        ] {
            assert_eq!(
                util::get(proxy, path).await.0,
                StatusCode::FORBIDDEN,
                "{admin}: {path}"
            );
        }
        for path in [
            "/x/../admin",
            "/x%2F..%2Fadmin",
            "/%2Fadmin",
            "/x/%2e%2e/admin",
        ] {
            assert_eq!(
                util::get(proxy, path).await.0,
                StatusCode::BAD_REQUEST,
                "{admin}: {path}"
            );
        }
        // The backend gets the path as the client wrote it.
        for path in ["/%70ublic//a%2Fb?q=%61", "/a/../b"] {
            let (status, _, body) = util::get(proxy, path).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(body, path);
        }
    }
}

#[tokio::test]
async fn query_rules_hold_for_every_spelling() {
    let backend = echo_target().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
         {{ query = {{ debug = \"on\" }}, ip_deny = [\"127.0.0.0/8\"], forward = \"{backend}\" }},\n\
         {{ uri = \"/\", forward = \"{backend}\" }},\n]\n"
    ))[0];
    for query in ["debug=on", "%64ebug=on", "debug=%6Fn"] {
        let target = format!("/?{query}");
        assert_eq!(util::get(proxy, &target).await.0, StatusCode::FORBIDDEN);
    }
    assert_eq!(util::get(proxy, "/?debug=off").await.0, StatusCode::OK);
}

#[tokio::test]
async fn files_are_served_and_protected_under_every_spelling() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("secret")).unwrap();
    fs::write(root.path().join("secret/key"), "key").unwrap();
    fs::write(root.path().join("a b.txt"), "ab").unwrap();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
         {{ uri = \"/files/secret\", ip_deny = [\"127.0.0.0/8\"], serve = '{root}' }},\n\
         {{ uri = \"/files\", serve = '{root}' }},\n]\n",
        root = root.path().display()
    ))[0];
    for path in [
        "/files/a%20b.txt",
        "/%66iles/%61%20b.txt",
        "//files//a%20b.txt",
    ] {
        let (status, _, body) = util::get(proxy, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, "ab", "{path}");
    }
    for path in [
        "/files/secret/key",
        "/files/%73ecret/key",
        "/files//secret/key",
    ] {
        assert_eq!(
            util::get(proxy, path).await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    for path in [
        "/files/x/../secret/key",
        "/files/x%2F..%2Fsecret/key",
        "/files%2Fsecret/key",
    ] {
        let status = util::get(proxy, path).await.0;
        assert!(status.is_client_error(), "{path}: {status}");
    }
}

#[tokio::test]
async fn a_path_does_not_leave_the_prefix_of_its_rewrite() {
    let backend = echo_target().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nrewrite = \"/public{{path}}\"\nforward = \"{backend}\"\n"
    ))[0];
    assert_eq!(util::get(proxy, "/a%2Fb").await.2, "/public/a%2Fb");
    for path in ["/../secret", "/%2e%2e/secret", "/x%2F..%2F..%2Fsecret"] {
        assert_eq!(
            util::get(proxy, path).await.0,
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_error_page_named_after_the_path_stays_in_its_directory() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("errors")).unwrap();
    fs::write(root.path().join("errors/a"), "page").unwrap();
    fs::write(root.path().join("secret"), "secret").unwrap();
    let backend = util::status_backend(500).await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n\
         handle_response = [{{ status = \"5xx\", serve = '{}', rewrite = \"/errors{{path}}\" }}]\n",
        root.path().display()
    ))[0];
    assert_eq!(util::get(proxy, "/a").await.2, "page");
    for path in ["/../secret", "/%2e%2e%2Fsecret"] {
        let (status, _, body) = util::get(proxy, path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_ne!(body, "secret", "{path}");
    }
}

#[tokio::test]
async fn forward_auth_gets_the_canonical_path() {
    let auth = util::backend_with(|request| async move {
        let uri = request.headers()["x-forwarded-uri"].to_str().unwrap();
        let mut response = Response::new(Full::default());
        if uri.starts_with("/admin") {
            *response.status_mut() = StatusCode::FORBIDDEN;
        }
        response
    })
    .await;
    let backend = echo_target().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nforward = \"{backend}\"\n\
         forward_auth = {{ url = \"http://{auth}/verify\" }}\n"
    ))[0];
    for path in ["/admin", "/%61dmin?a=%62", "//admin", "/./admin"] {
        assert_eq!(
            util::get(proxy, path).await.0,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    assert_eq!(
        util::get(proxy, "/%70ublic?a=%62").await.2,
        "/%70ublic?a=%62"
    );
    // The service and the backend could take it for different resources.
    for path in ["/admin/../public", "/x/../admin", "/public%2F..%2Fadmin"] {
        assert_eq!(
            util::get(proxy, path).await.0,
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
}
