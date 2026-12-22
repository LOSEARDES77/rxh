//! What a user limited to one group may not do to the hosts of another: take
//! their requests, or send the credentials of a table somewhere else.

mod util;

use std::fs;
use std::net::SocketAddr;

use hyper::{Method, StatusCode, header};
use rxh_server::access::{Access, Grant, Permission, Role, Target, User};
use rxh_test_util::{DockerApi, free_address};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use util::admin::{call, call_with_cookie, session_cookie, sign_in, start};

const TOKEN: &str = "s3cret-admin-token-4567";
const HEALTH_SECRET: &str = "Bearer health-secret";

// Keys of the servers of the fixture, `FILE:POSITION`. The ones of file 0
// are in the group `web` and go first.
const SHOP: &str = "0:0";
const STICKY: &str = "0:1";
const PLAIN: &str = "0:2";
const ELSEWHERE: &str = "0:3";
const WIDE: &str = "0:4";
const FRONT: &str = "0:5";
const LAST: &str = "1:4";

struct Fixture {
    admin: SocketAddr,
    /// Where most hosts are.
    shared: SocketAddr,
    /// Where a server of `fin` without `host` answers, after `elsewhere`.
    site: SocketAddr,
    /// Where a server without `host` and without groups answers.
    fallback: SocketAddr,
    directory: TempDir,
    cookie: String,
    _docker: DockerApi,
    _daemon: JoinHandle<Result<(), rxh_server::Error>>,
}

impl Fixture {
    /// `eva` has every permission on the group `web` and none on `fin`.
    async fn start() -> Self {
        let [admin, shared, site, fallback] = [(); 4].map(|()| free_address());
        let directory = tempfile::tempdir().expect("temporary directory");
        let users = directory.path().join("users.toml");
        let access = Access {
            user: vec![User {
                name: "eva".to_owned(),
                password: bcrypt::hash("password-eva", 4).expect("hash"),
                roles: vec!["web-edit".to_owned()],
            }],
            role: vec![Role {
                name: "web-edit".to_owned(),
                grant: vec![Grant {
                    target: Target::Group("web".to_owned()),
                    allow: vec![
                        Permission::View,
                        Permission::Modify,
                        Permission::Create,
                        Permission::Delete,
                    ],
                }],
            }],
        };
        access.save(&users).expect("write the users file");
        // A host of `fin` that is in no file.
        let docker = DockerApi::start().await;
        let container = json!([{
            "Id": "box",
            "Names": ["/box"],
            "Labels": { "rxh.enable": "true", "rxh.http.host": "box.example", "rxh.groups": "fin" },
            "Ports": [{ "PrivatePort": 9, "Type": "tcp" }],
            "HostConfig": { "NetworkMode": "bridge" },
            "NetworkSettings": { "Networks": { "bridge": { "IPAddress": "127.0.0.1" } } },
        }]);
        docker.publish(&container.to_string(), "start", "box");
        let main = format!(
            r#"include = ["conf.d/*.toml"]
[admin]
listen = "{admin}"
users = {users:?}
token = "{TOKEN}"

[docker]
endpoint = "{docker}"
listen = "{shared}"

[[server]]
name = "shop"
listen = "{shared}"
host = "shop.test"
groups = ["web"]
[server.forward]
backends = ["127.0.0.1:9"]
health = {{ uri = "/up", interval = "1h", headers = {{ Authorization = "{HEALTH_SECRET}" }} }}

[[server]]
name = "sticky"
listen = "{shared}"
host = "sticky.test"
groups = ["web"]
[[server.match]]
uri = "/a"
forward = {{ backends = ["127.0.0.1:9"], policy = "cookie", secret = "cookie-secret" }}
[[server.match]]
forward = {{ backends = ["127.0.0.1:9"], policy = "random", fallback = {{ policy = "cookie", secret = "other-secret" }} }}

[[server]]
name = "plain"
listen = "{shared}"
host = "plain.test"
groups = ["web"]
forward = "127.0.0.1:9"

[[server]]
name = "elsewhere"
listen = "{site}"
host = "payroll.test"
groups = ["web"]
forward = "127.0.0.1:9"

[[server]]
name = "wide"
listen = "{shared}"
host = "*.wide.test"
uri = "/a"
groups = ["web"]
forward = "127.0.0.1:9"

[[server]]
name = "front"
listen = "{fallback}"
host = "front.test"
groups = ["web"]
forward = "127.0.0.1:9"
"#,
            docker = docker.endpoint()
        );
        let included = format!(
            r#"[[server]]
name = "payroll"
listen = "{shared}"
host = ["payroll.test", "*.fin.test", "bücher.test", "in.wide.test"]
groups = ["fin"]
forward = "127.0.0.1:9"

[[server]]
name = "ledger"
listen = "{shared}"
groups = ["fin"]
[[server.match]]
host = "ledger.test"
forward = "127.0.0.1:9"

[[server]]
name = "site"
listen = "{site}"
groups = ["fin"]
forward = "127.0.0.1:9"

[[server]]
name = "default"
listen = "{fallback}"
forward = "127.0.0.1:9"

[[server]]
name = "last"
listen = "{shared}"
host = "*.test"
uri = "/z"
groups = ["web"]
forward = "127.0.0.1:9"
"#
        );
        let conf = directory.path().join("conf.d");
        fs::create_dir(&conf).expect("create the directory");
        fs::write(conf.join("fin.toml"), included).expect("write the included file");
        let config_path = directory.path().join("rxh.toml");
        fs::write(&config_path, main).expect("write the configuration");
        let daemon = start(&config_path, admin).await;
        let (status, headers, json) = sign_in(admin, "eva", "password-eva").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{json}");
        Self {
            admin,
            shared,
            site,
            fallback,
            directory,
            cookie: session_cookie(&headers),
            _docker: docker,
            _daemon: daemon,
        }
    }

    /// The text of both files.
    fn text(&self) -> String {
        let read = |path: &str| fs::read_to_string(self.directory.path().join(path));
        read("rxh.toml").expect("main file") + &read("conf.d/fin.toml").expect("included file")
    }

    async fn files(&self) -> Value {
        let uri = "/config/files";
        let (status, _, json) =
            call_with_cookie(self.admin, &self.cookie, Method::GET, uri, "").await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json
    }

    /// `POST` of a new server by `eva`, in file `file`.
    async fn create(&self, file: usize, value: Value) -> (StatusCode, Value) {
        let body = json!({ "value": value, "file": file }).to_string();
        let uri = "/config/entities/server";
        let (status, _, json) =
            call_with_cookie(self.admin, &self.cookie, Method::POST, uri, &body).await;
        (status, json)
    }

    /// `PUT` of `content` (`value` or `toml`) for the server `key` by `eva`.
    async fn put(&self, key: &str, mut content: Value) -> (StatusCode, Value) {
        let file: usize = key[..1].parse().expect("one digit");
        content["revision"] = self.files().await["files"][file]["revision"].clone();
        let uri = format!("/config/entities/server/{key}");
        let body = content.to_string();
        let (status, _, json) =
            call_with_cookie(self.admin, &self.cookie, Method::PUT, &uri, &body).await;
        (status, json)
    }

    /// `change` applied to the server `key` as `eva` sees it, sent back as a
    /// form and as the text of the table. Both must be answered the same,
    /// and `false` must leave the files as they were.
    async fn change(&self, key: &str, change: impl Fn(&mut Value), is_allowed: bool) {
        let files = self.files().await;
        let entities = files["entities"].as_array().expect("entities");
        let entity = entities.iter().find(|entity| entity["key"] == key);
        let mut value = entity.expect("the server is listed")["value"].clone();
        change(&mut value);
        // As the page writes it, with the headers under `server`.
        let toml = toml::to_string(&value)
            .expect("a TOML table")
            .replace("\n[[", "\n[[server.")
            .replace("\n[", "\n[server.")
            .replace("\n[server.[server.", "\n[[server.");
        let before = self.text();
        for content in [json!({ "value": value }), json!({ "toml": toml })] {
            let (status, answer) = self.put(key, content.clone()).await;
            if is_allowed {
                assert_eq!(status, StatusCode::OK, "{content}: {answer}");
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{content}: {answer}");
                assert_eq!(self.text(), before, "{content}");
            }
        }
    }

    fn host(&self, listen: SocketAddr, host: &Value) -> Value {
        json!({ "listen": listen, "host": host, "groups": ["web"], "forward": "127.0.0.1:9" })
    }
}

/// Names that take requests of the hosts of `fin`.
const TAKEN: &[&str] = &[
    "payroll.test",
    "PayRoll.TEST",
    "payroll.test.",
    "*.test",
    "*.TEST.",
    "a.fin.test",
    "*.a.fin.test",
    "*.fin.test",
    "bücher.test",
    "BÜCHER.test",
    "xn--bcher-kva.test",
    "ledger.test",
    "box.example",
];

#[tokio::test(flavor = "multi_thread")]
async fn a_new_host_does_not_take_the_name_of_another_group() {
    let fixture = Fixture::start().await;
    let before = fixture.text();
    for name in TAKEN {
        let host = fixture.host(fixture.shared, &json!(["free.test", name]));
        let mut entry = fixture.host(fixture.shared, &json!("free.test"));
        entry.as_object_mut().expect("table").remove("forward");
        entry["match"] = json!([
            { "uri": "/x", "forward": "127.0.0.1:9" },
            { "host": name, "forward": "127.0.0.1:9" },
        ]);
        for value in [host, entry] {
            for file in [0, 1] {
                let (status, json) = fixture.create(file, value.clone()).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{file} {value}: {json}");
                assert_eq!(fixture.text(), before, "{file} {value}");
            }
        }
    }
    // Docker would not route to a container whose server has a name in use.
    let mut value = fixture.host(fixture.shared, &json!("free.test"));
    value["name"] = json!("docker-box");
    let (status, json) = fixture.create(0, value).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    // Next to those names, and one of them where `fin` does not listen.
    for (listen, name) in [
        (fixture.shared, "free.test"),
        (fixture.shared, "fin.test"),
        (fixture.shared, "payroll.test.example"),
        (fixture.fallback, "payroll.test"),
    ] {
        let value = fixture.host(listen, &json!(name));
        let (status, json) = fixture.create(0, value).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {json}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_does_not_take_the_name_of_another_group() {
    let fixture = Fixture::start().await;
    for name in ["payroll.test", "PAYROLL.test.", "*.test", "a.fin.test"] {
        let host = |value: &mut Value| value["host"] = json!(["plain.test", name]);
        fixture.change(PLAIN, host, false).await;
        let entry = |value: &mut Value| {
            value.as_object_mut().expect("table").remove("forward");
            value["match"] = json!([{ "host": name, "forward": "127.0.0.1:9" }]);
        };
        fixture.change(PLAIN, entry, false).await;
    }
    // A name that is fine where it is, moved to the listener of `fin`.
    let shared = fixture.shared;
    let listen = |value: &mut Value| value["listen"] = json!(shared);
    fixture.change(ELSEWHERE, listen, false).await;
    let both = |value: &mut Value| value["listen"] = json!([value["listen"], shared]);
    fixture.change(ELSEWHERE, both, false).await;

    // The hosts of the user are still theirs to change.
    let host = |value: &mut Value| value["host"] = json!(["plain.test", "more.test"]);
    fixture.change(PLAIN, host, true).await;
    let forward = |value: &mut Value| value["forward"] = json!("127.0.0.1:10");
    for key in [PLAIN, ELSEWHERE, WIDE, FRONT, LAST] {
        fixture.change(key, forward, true).await;
    }
    let host = |value: &mut Value| value["host"] = json!("renamed.test");
    fixture.change(FRONT, host, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_an_administrator_shared_does_not_take_more_requests() {
    let fixture = Fixture::start().await;
    // `*.wide.test` goes before `in.wide.test` of `fin`, for `/a` only.
    fixture
        .change(WIDE, |value| value["uri"] = json!("/"), false)
        .await;
    let remove = |value: &mut Value| {
        value.as_object_mut().expect("table").remove("uri");
    };
    fixture.change(WIDE, remove, false).await;
    let narrower = |value: &mut Value| value["host"] = json!("mine.wide.test");
    fixture.change(WIDE, narrower, true).await;

    // `*.test` of the last server gets what the ones of `fin` leave.
    fixture
        .change(LAST, |value| value["uri"] = json!("/"), true)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_host_keeps_its_requests_when_it_is_of_a_group() {
    let fixture = Fixture::start().await;
    let value = fixture.host(fixture.site, &json!("new.test"));
    // In front of `site`, in the main file.
    let (status, json) = fixture.create(0, value.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    let host = |value: &mut Value| value["host"] = json!("new.test");
    fixture.change(ELSEWHERE, host, false).await;
    // Behind it.
    let (status, json) = fixture.create(1, value).await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
    // The server without `host` and without groups is the page for names
    // nobody has.
    let value = fixture.host(fixture.fallback, &json!("new.test"));
    let (status, json) = fixture.create(0, value).await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_administrator_may_use_any_name() {
    let fixture = Fixture::start().await;
    let bearer = format!("Bearer {TOKEN}");
    let headers = [(header::AUTHORIZATION, bearer.as_str())];
    let value = fixture.host(fixture.shared, &json!("*.test"));
    let body = json!({ "value": value }).to_string();
    let uri = "/config/entities/server";
    let (status, _, json) = call(fixture.admin, Method::POST, uri, &body, &headers).await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_masked_secret_stays_with_its_backend() {
    let fixture = Fixture::start().await;
    let files = fixture.files().await.to_string();
    assert!(!files.contains("health-secret") && files.contains("***"));

    let mine = "127.0.0.1:10";
    fixture
        .change(SHOP, |v| v["forward"]["backends"] = json!([mine]), false)
        .await;
    let add = |v: &mut Value| v["forward"]["backends"] = json!(["127.0.0.1:9", mine]);
    fixture.change(SHOP, add, false).await;
    fixture
        .change(SHOP, |v| v["forward"] = json!(mine), false)
        .await;
    fixture
        .change(SHOP, |v| v["forward"]["health"]["port"] = json!(10), false)
        .await;
    for entry in [0, 1] {
        let backends = |v: &mut Value| v["match"][entry]["forward"]["backends"] = json!([mine]);
        fixture.change(STICKY, backends, false).await;
    }
    let add = |v: &mut Value| {
        let entries = v["match"].as_array_mut().expect("entries");
        entries.push(json!({ "uri": "/new", "forward": mine }));
    };
    fixture.change(STICKY, add, false).await;

    // The rest of the host changes, and the secret is still in the file.
    fixture
        .change(SHOP, |v| v["host"] = json!("shop-2.test"), true)
        .await;
    fixture
        .change(SHOP, |v| v["forward"]["retries"] = json!(2), true)
        .await;
    assert!(fixture.text().contains(HEALTH_SECRET));

    // A copy has no secret of its own to put back.
    let files = fixture.files().await;
    let mut copy = files["entities"][0]["value"].clone();
    assert_eq!(copy["name"], "shop");
    copy["name"] = json!("copy");
    copy["host"] = json!("copy.test");
    copy["forward"]["backends"] = json!([mine]);
    let (status, json) = fixture.create(0, copy).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(fixture.text().matches(HEALTH_SECRET).count(), 1);
}
