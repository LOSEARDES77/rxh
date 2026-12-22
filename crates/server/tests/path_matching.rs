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

#[tokio::test]
async fn uri_matches_whole_segments() {
    let (old, rest) = (util::backend("old").await, util::backend("rest").await);
    let route = |matcher: &str| {
        util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
             {{ {matcher}, forward = \"{old}\" }},\n{{ forward = \"{rest}\" }},\n]\n"
        ))[0]
    };
    for (matcher, inside, outside) in [
        (
            "uri = \"/old\"",
            &["/old", "/old/", "/old/a", "/old?q=1", "/old;v=1/a"][..],
            &["/oldfoo", "/old.html", "/ol", "/OLD", "/x/old"][..],
        ),
        (
            "uri = \"/old/\"",
            &["/old/", "/old/a"],
            &["/old", "/oldfoo"],
        ),
        ("path = \"/old*\"", &["/old", "/old/a", "/oldfoo"], &["/ol"]),
    ] {
        let proxy = route(matcher);
        for path in inside {
            assert_eq!(util::get(proxy, path).await.2, "old", "{matcher}: {path}");
        }
        for path in outside {
            assert_eq!(util::get(proxy, path).await.2, "rest", "{matcher}: {path}");
        }
    }
}

/// A backend may take the character after `/admin` for the end of the
/// segment: no such request reaches the route without the rule.
#[tokio::test]
async fn a_rule_for_a_segment_holds_for_what_backends_take_for_it() {
    let backend = echo_target().await;
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
         {{ uri = \"/admin\", ip_deny = [\"127.0.0.0/8\"], forward = \"{backend}\" }},\n\
         {{ forward = \"{backend}\" }},\n]\n"
    ))[0];
    for (path, expected) in [
        ("/admin;x=1", StatusCode::FORBIDDEN),
        ("/admin;x=1/users", StatusCode::FORBIDDEN),
        ("/admin%3Bx/users", StatusCode::FORBIDDEN),
        ("/admin//users", StatusCode::FORBIDDEN),
        ("/admin%2Fusers", StatusCode::BAD_REQUEST),
        ("/admin%5Cusers", StatusCode::BAD_REQUEST),
        ("/administrators", StatusCode::OK),
    ] {
        assert_eq!(util::get(proxy, path).await.0, expected, "{path}");
    }
}

#[tokio::test]
async fn ignore_case_holds_for_every_case() {
    let backend = echo_target().await;
    for admin in [
        "uri = \"/Admin\"",
        "path = \"/admin/*\"",
        "path = \"~^/admin/\"",
    ] {
        let proxy = util::spawn(&format!(
            "[[server]]\nlisten = \"127.0.0.1:0\"\nmatch = [\n\
             {{ {admin}, ignore_case = true, ip_deny = [\"127.0.0.0/8\"], \
                forward = \"{backend}\" }},\n{{ forward = \"{backend}\" }},\n]\n"
        ))[0];
        for path in ["/admin/x", "/ADMIN/x", "/%41dMIN/x", "//Admin/x"] {
            assert_eq!(
                util::get(proxy, path).await.0,
                StatusCode::FORBIDDEN,
                "{admin}: {path}"
            );
        }
        assert_eq!(
            util::get(proxy, "/x/..%2FADMIN/x").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(util::get(proxy, "/Public").await.2, "/Public");
    }
}

#[tokio::test]
async fn ignore_case_serves_the_files_of_a_mount() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a").unwrap();
    let proxy = util::spawn(&format!(
        "[[server]]\nlisten = \"127.0.0.1:0\"\nuri = \"/files\"\nignore_case = true\nserve = '{}'\n",
        root.path().display()
    ))[0];
    assert_eq!(util::get(proxy, "/Files/a.txt").await.2, "a");
    // The names of the files are those of the file system.
    assert_eq!(
        util::get(proxy, "/files/A.txt").await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn regular_expressions_and_their_captures() {
    let backend = echo_target().await;
    let proxy = util::spawn(&format!(
        r#"[[server]]
listen = "127.0.0.1:0"
match = [
    {{ path = ['~^/user/(\d+)(?:/(?P<tab>[a-z]+))?$', "/me"], rewrite = "/profile?id={{re.1}}&tab={{re.tab}}", forward = "{backend}" }},
    {{ path = '~^/blog/(.+)$', redirect = "https://blog.test/{{re.1}}" }},
    {{ path = '~^/files/(.*)$', rewrite = "/public/{{re.1}}", forward = "{backend}" }},
]
"#
    ))[0];
    for (path, target) in [
        ("/user/42", "/profile?id=42&tab="),
        ("/user/42/posts", "/profile?id=42&tab=posts"),
        ("/%75ser//42", "/profile?id=42&tab="),
        // Without a regular expression there are no captures.
        ("/me", "/profile?id=&tab="),
        ("/files/a%20b%3Fc?q=1", "/public/a%20b%3Fc?q=1"),
    ] {
        assert_eq!(util::get(proxy, path).await.2, target, "{path}");
    }
    assert_eq!(util::get(proxy, "/user/x").await.0, StatusCode::NOT_FOUND);
    let (_, headers, _) = util::get(proxy, "/blog/2024/hello").await;
    assert_eq!(headers["location"], "https://blog.test/2024/hello");
    assert_eq!(
        util::get(proxy, "/files/x%2F..%2F..%2Fsecret").await.0,
        StatusCode::BAD_REQUEST
    );
}
