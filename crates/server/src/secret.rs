//! Secret values of a configuration document: masked as [`MASK`] before the
//! document leaves the daemon, and put back from the stored document when a
//! [`MASK`] comes back.

use std::fmt;

use rxh_core::config::Config;
use serde_json::Value as Json;
use toml_edit::{Decor, DocumentMut, Item, Value};

/// What a secret reads as outside the daemon.
pub(crate) const MASK: &str = "***";

/// Paths of secret strings; `*` matches one key or every element of an array,
/// `**` matches zero or more of them (fallback chains, inline pools of
/// `forward` and `subroute` entries nest without limit).
pub(crate) const PATHS: &[&[&str]] = &[
    &["admin", "token"],
    &["admin", "oidc", "client_secret"],
    &["consul", "token"],
    &["etcd", "token"],
    &["nomad", "token"],
    &["kubernetes", "token"],
    &["cluster", "secret"],
    &["acme", "eab_hmac_key"],
    &["acme", "dns", "api_token"],
    &["acme", "dns", "secret_access_key"],
    &["acme", "dns", "tsig_secret"],
    &["upstream", "*", "secret"],
    &["upstream", "*", "**", "fallback", "secret"],
    &["server", "*", "**", "forward", "secret"],
    &["server", "*", "**", "forward", "**", "fallback", "secret"],
    // Health check headers carry credentials (`Authorization`).
    &["upstream", "*", "**", "health", "headers", "*"],
    &[
        "server", "*", "**", "forward", "**", "health", "headers", "*",
    ],
];

/// Replaces every secret of `document` written as a literal string with
/// [`MASK`]. A value with a placeholder (`{env.NAME}`, `{file.PATH}`) only
/// names where the secret is, and is left as written.
pub(crate) fn mask(document: &mut DocumentMut) {
    let secrets: Vec<Vec<Step>> = secrets(document.as_item(), |text| {
        !text.contains("{env.") && !text.contains("{file.")
    });
    for steps in secrets {
        replace(document.as_item_mut(), &steps, MASK);
    }
}

/// Puts the secret of `stored` wherever `edited` has [`MASK`].
///
/// Returns a message naming the path when `edited` has [`MASK`] where
/// `stored` has no secret.
pub(crate) fn restore(edited: &mut DocumentMut, stored: &DocumentMut) -> Result<(), String> {
    let masked: Vec<Vec<Step>> = secrets(edited.as_item(), |text| text == MASK);
    for steps in masked {
        let secret: Option<&str> = get(stored.as_item(), &steps).and_then(Item::as_str);
        match secret {
            Some(secret) => replace(edited.as_item_mut(), &steps, secret),
            None => {
                return Err(format!(
                    "{} is {MASK} but no value is stored",
                    dotted(&steps)
                ));
            }
        }
    }
    Ok(())
}

/// [`restore`] for a file the client sent back whole. The servers of a file
/// have no key but their position, so a [`MASK`] in a server is restored only
/// when that server is still the stored one at its position: same `name`, or
/// same `listen` without a name, and no other server of either document with
/// that name or address. The secret of a server that moved, or that cannot
/// be told from another, must be typed again.
pub(crate) fn restore_file(edited: &mut DocumentMut, stored: &DocumentMut) -> Result<(), String> {
    let edited_servers: Vec<Option<String>> = identities(edited);
    let stored_servers: Vec<Option<String>> = identities(stored);
    for steps in secrets(edited.as_item(), |text| text == MASK) {
        same_server(&steps, &edited_servers, &stored_servers)?;
    }
    restore(edited, stored)
}

/// Fails when the secret at `steps` is in a server that is not the stored
/// server at its position, see [`restore_file`]. `edited` and `stored` are
/// the identities of the servers of both documents.
fn same_server(
    steps: &[Step],
    edited: &[Option<String>],
    stored: &[Option<String>],
) -> Result<(), String> {
    let [Step::Key(key), Step::Index(index), ..] = steps else {
        return Ok(());
    };
    if key != "server" {
        return Ok(());
    }
    let identity: Option<&Option<String>> = edited.get(*index);
    if identity != stored.get(*index) {
        return Err(format!(
            "server {index} is not the server stored at that position, type its secret again \
             instead of {MASK}"
        ));
    }
    let is_unique = |servers: &[Option<String>]| {
        servers
            .iter()
            .filter(|other| Some(*other) == identity)
            .count()
            == 1
    };
    if !is_unique(edited) || !is_unique(stored) {
        return Err(format!(
            "server {index} has the name or the address of another server, type its secret \
             again instead of {MASK}"
        ));
    }
    Ok(())
}

/// `config` as JSON with every secret masked, see [`mask_json`]: what leaves
/// the daemon in `GET /config` and what `rxh config show` prints.
///
/// # Errors
///
/// Fails if `config` cannot be serialized.
pub fn masked_config(config: &Config) -> serde_json::Result<Json> {
    let mut json: Json = serde_json::to_value(config)?;
    mask_json(&mut json);
    Ok(json)
}

/// Replaces every secret string of a configuration serialized as JSON with
/// [`MASK`], placeholders or not: the values of a running configuration have
/// their placeholders replaced already.
pub(crate) fn mask_json(config: &mut Json) {
    for steps in json_secrets(config, |_| true) {
        if let Some(secret) = config.pointer_mut(&pointer(&steps)) {
            *secret = Json::from(MASK);
        }
    }
}

/// [`restore_file`] for a whole configuration serialized as JSON, such as
/// `GET /config` hands out: puts the secret of `stored` wherever `edited`
/// has [`MASK`]. Returns whether it put back any.
///
/// Fails, naming the path, when `edited` has [`MASK`] where `stored` has no
/// secret, or in a server that is not the stored one at its position.
pub(crate) fn restore_json(edited: &mut Json, stored: &Json) -> Result<bool, String> {
    let json_identities = |config: &Json| -> Vec<Option<String>> {
        let servers: &[Json] = config
            .get("server")
            .and_then(Json::as_array)
            .map_or(&[], Vec::as_slice);
        servers
            .iter()
            .map(|server| {
                let named = server.get("name").filter(|name| !name.is_null());
                Some(named.or_else(|| server.get("listen"))?.to_string())
            })
            .collect()
    };
    let (edited_servers, stored_servers) = (json_identities(edited), json_identities(stored));
    let masked: Vec<Vec<Step>> = json_secrets(edited, |text| text == MASK);
    for steps in &masked {
        same_server(steps, &edited_servers, &stored_servers)?;
        let pointer: String = pointer(steps);
        let Some(secret) = stored.pointer(&pointer).filter(|secret| secret.is_string()) else {
            return Err(format!(
                "{} is {MASK} but no value is stored",
                dotted(steps)
            ));
        };
        if let Some(slot) = edited.pointer_mut(&pointer) {
            slot.clone_from(secret);
        }
    }
    Ok(!masked.is_empty())
}

/// Whether `server`, the table of a server, holds a secret written as a
/// literal string.
pub(crate) fn in_server(server: &Json) -> bool {
    let config = serde_json::json!({ "server": [server] });
    !json_secrets(&config, |text| !text.is_empty()).is_empty()
}

/// The JSON pointer (RFC 6901) of `steps`.
fn pointer(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|step| {
            format!(
                "/{}",
                step.to_string().replace('~', "~0").replace('/', "~1")
            )
        })
        .collect()
}

/// `steps` as `a.b.0.c`.
fn dotted(steps: &[Step]) -> String {
    let names: Vec<String> = steps.iter().map(Step::to_string).collect();
    names.join(".")
}

/// What tells each server of `document` from the others: its `name`, else
/// its `listen` as written.
fn identities(document: &DocumentMut) -> Vec<Option<String>> {
    let Some(servers) = document.get("server") else {
        return Vec::new();
    };
    children(servers)
        .into_iter()
        .map(|(_, server)| {
            let value: &Value = server
                .get("name")
                .or_else(|| server.get("listen"))?
                .as_value()?;
            Some(value.to_string().trim().to_owned())
        })
        .collect()
}

/// One key of a table or one index of an array.
#[derive(Debug, Clone, PartialEq)]
enum Step {
    Key(String),
    Index(usize),
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Key(key) => f.write_str(key),
            Step::Index(index) => write!(f, "{index}"),
        }
    }
}

/// Where the strings of [`PATHS`] that `wanted` accepts are, each once.
fn secrets(root: &Item, wanted: impl Fn(&str) -> bool) -> Vec<Vec<Step>> {
    found(root, children, Item::as_str, wanted)
}

/// [`secrets`] in a configuration serialized as JSON.
fn json_secrets(root: &Json, wanted: impl Fn(&str) -> bool) -> Vec<Vec<Step>> {
    found(root, json_children, Json::as_str, wanted)
}

/// Where the strings of [`PATHS`] that `wanted` accepts are in the tree
/// `root`, each once. `children` lists the entries of a node and `text`
/// reads a string.
fn found<T>(
    root: &T,
    children: fn(&T) -> Vec<(Step, &T)>,
    text: fn(&T) -> Option<&str>,
    wanted: impl Fn(&str) -> bool,
) -> Vec<Vec<Step>> {
    let mut found: Vec<Vec<Step>> = Vec::new();
    for path in PATHS {
        walk(root, path, &mut Vec::new(), children, &mut |item, steps| {
            if text(item).is_some_and(&wanted) && !found.iter().any(|seen| seen == steps) {
                found.push(steps.to_vec());
            }
        });
    }
    found
}

/// Calls `visit` with every node `path` reaches from `item`, and its steps.
fn walk<T>(
    item: &T,
    path: &[&str],
    steps: &mut Vec<Step>,
    children: fn(&T) -> Vec<(Step, &T)>,
    visit: &mut dyn FnMut(&T, &[Step]),
) {
    let Some((&segment, rest)) = path.split_first() else {
        visit(item, steps);
        return;
    };
    if segment == "**" {
        walk(item, rest, steps, children, visit);
    }
    for (step, child) in children(item) {
        let next: &[&str] = match segment {
            "**" => path,
            "*" => rest,
            _ if step == Step::Key(segment.to_owned()) => rest,
            _ => continue,
        };
        steps.push(step);
        walk(child, next, steps, children, visit);
        steps.pop();
    }
}

/// The entries of an object, or the elements of an array.
fn json_children(value: &Json) -> Vec<(Step, &Json)> {
    match value {
        Json::Object(object) => object
            .iter()
            .map(|(key, child)| (Step::Key(key.clone()), child))
            .collect(),
        Json::Array(values) => values
            .iter()
            .enumerate()
            .map(|(index, child)| (Step::Index(index), child))
            .collect(),
        _ => Vec::new(),
    }
}

/// The entries of a table of any layout, or the elements of an array.
fn children(item: &Item) -> Vec<(Step, &Item)> {
    if let Some(table) = item.as_table_like() {
        return table
            .iter()
            .map(|(key, child)| (Step::Key(key.to_owned()), child))
            .collect();
    }
    let len: usize = match item {
        Item::ArrayOfTables(tables) => tables.len(),
        Item::Value(Value::Array(array)) => array.len(),
        _ => 0,
    };
    (0..len)
        .filter_map(|index| Some((Step::Index(index), item.get(index)?)))
        .collect()
}

fn get<'d>(mut item: &'d Item, steps: &[Step]) -> Option<&'d Item> {
    for step in steps {
        item = match step {
            Step::Key(key) => item.get(key)?,
            Step::Index(index) => item.get(index)?,
        };
    }
    Some(item)
}

/// Sets the string at `steps`, which must exist, keeping its formatting.
fn replace(mut item: &mut Item, steps: &[Step], text: &str) {
    for step in steps {
        item = match step {
            Step::Key(key) => item.get_mut(key),
            Step::Index(index) => item.get_mut(index),
        }
        .expect("the steps come from a walk of this document");
    }
    let value: &mut Value = item.as_value_mut().expect("the walk only keeps strings");
    let decor: Decor = value.decor().clone();
    *value = Value::from(text);
    *value.decor_mut() = decor;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Map;

    use super::*;
    use crate::entity::{self, Entity, Kind};

    fn parse(text: &str) -> DocumentMut {
        text.parse().unwrap()
    }

    fn masked(text: &str) -> DocumentMut {
        let mut document: DocumentMut = parse(text);
        mask(&mut document);
        document
    }

    #[test]
    fn masks_literals_not_placeholders() {
        let document: DocumentMut = masked(
            r#"
[admin]
token = "s3cret-token-of-the-admin-api"
listen = "127.0.0.1:9000"

[acme]
eab_kid = "kid-1"
eab_hmac_key = "c2VjcmV0"

[acme.dns]
provider = "cloudflare"
api_token = "{env.CF_TOKEN}"
tsig_key = "rxh-key"
tsig_secret = "{file./run/secrets/tsig}"
secret_access_key = "aws-secret"
"#,
        );
        assert_eq!(document["admin"]["token"].as_str(), Some(MASK));
        assert_eq!(document["admin"]["listen"].as_str(), Some("127.0.0.1:9000"));
        assert_eq!(document["acme"]["eab_hmac_key"].as_str(), Some(MASK));
        assert_eq!(document["acme"]["eab_kid"].as_str(), Some("kid-1"));
        assert_eq!(
            document["acme"]["dns"]["api_token"].as_str(),
            Some("{env.CF_TOKEN}")
        );
        assert_eq!(
            document["acme"]["dns"]["tsig_secret"].as_str(),
            Some("{file./run/secrets/tsig}")
        );
        assert_eq!(
            document["acme"]["dns"]["tsig_key"].as_str(),
            Some("rxh-key")
        );
        assert_eq!(
            document["acme"]["dns"]["secret_access_key"].as_str(),
            Some(MASK)
        );
    }

    #[test]
    fn masks_inline_tables_and_dotted_keys() {
        let document: DocumentMut = masked(
            r#"
admin = { token = "inline-secret" }
consul.token = "dotted-secret"
cluster = { peers = ["tasks.rxh:7946"], secret = "cluster-secret-key" }
upstream.api = { backends = ["127.0.0.1:8080"], policy = "cookie", secret = "pool" }
"#,
        );
        let text: String = document.to_string();
        assert!(!text.contains("inline-secret"), "{text}");
        assert!(!text.contains("dotted-secret"), "{text}");
        assert!(!text.contains("cluster-secret-key"), "{text}");
        assert!(!text.contains("\"pool\""), "{text}");
        assert!(
            text.contains(r#"admin = { token = "***" }"#),
            "formatting must be kept: {text}"
        );
    }

    #[test]
    fn restore_puts_back_the_stored_secret() {
        let text: &str = r#"
# The token of the admin API.
[admin]
token = "s3cret-token-of-the-admin-api" # rotated monthly

[upstream.api]
backends = ["127.0.0.1:8080"]
policy = "cookie"
secret = "cookie-hmac"
"#;
        let stored: DocumentMut = parse(text);
        let mut edited: DocumentMut = masked(text);
        restore(&mut edited, &stored).unwrap();
        assert_eq!(edited.to_string(), text);
    }

    #[test]
    fn the_oidc_client_secret_is_masked_and_restored() {
        let text: &str = r#"
[admin]
public_url = "https://rxh.example.com"

[admin.oidc]
issuer = "https://id.example.com"
client_id = "rxh"
client_secret = "oidc-client-secret" # from the provider
"#;
        let stored: DocumentMut = parse(text);
        let mut document: DocumentMut = masked(text);
        // The section `admin` as the editing routes list it, sub-table included.
        let admin: Entity = entity::list(0, &document)
            .into_iter()
            .find(|entity| entity.kind == Kind::Section && entity.key == "admin")
            .expect("the admin section is listed");
        assert_eq!(admin.value["oidc"]["client_secret"], MASK);
        assert_eq!(admin.value["oidc"]["client_id"], "rxh");
        assert!(!admin.toml.contains("oidc-client-secret"), "{}", admin.toml);

        // Saved back as listed, the stored secret is put back.
        let value: &Map<String, Json> = admin.value.as_object().expect("a section is a table");
        entity::replace_value(&mut document, Kind::Section, "admin", value).unwrap();
        restore(&mut document, &stored).unwrap();
        assert_eq!(document.to_string(), text);

        // Saved as TOML, too.
        let mut document: DocumentMut = masked(text);
        entity::replace_toml(&mut document, Kind::Section, "admin", &admin.toml).unwrap();
        restore(&mut document, &stored).unwrap();
        assert_eq!(
            document["admin"]["oidc"]["client_secret"].as_str(),
            Some("oidc-client-secret")
        );
    }

    #[test]
    fn restore_keeps_a_newly_typed_secret() {
        let stored: DocumentMut = parse("[admin]\ntoken = \"old-token-of-the-admin\"\n");
        let mut edited: DocumentMut = parse("[admin]\ntoken = \"new-token-of-the-admin\"\n");
        restore(&mut edited, &stored).unwrap();
        assert_eq!(
            edited["admin"]["token"].as_str(),
            Some("new-token-of-the-admin")
        );
    }

    #[test]
    fn mask_without_stored_value_is_an_error() {
        let stored: DocumentMut = parse("[admin]\nlisten = \"127.0.0.1:9000\"\n");
        let mut edited: DocumentMut = parse("[admin]\ntoken = \"***\"\n");
        assert_eq!(
            restore(&mut edited, &stored),
            Err("admin.token is *** but no value is stored".to_owned())
        );

        let stored: DocumentMut = parse("[[server]]\nlisten = \"127.0.0.1:80\"\n");
        let mut edited: DocumentMut = parse(
            "[[server]]\nlisten = \"127.0.0.1:80\"\nforward = { backends = [\"127.0.0.1:8080\"], \
             secret = \"***\" }\n",
        );
        assert_eq!(
            restore(&mut edited, &stored),
            Err("server.0.forward.secret is *** but no value is stored".to_owned())
        );
    }

    #[test]
    fn a_file_restores_a_server_only_at_its_own_position() {
        let server = |name: &str, secret: &str| {
            format!(
                "[[server]]\nname = \"{name}\"\nlisten = \"127.0.0.1:80\"\nforward = {{ backends = \
                 [\"127.0.0.1:1\"], policy = \"cookie\", secret = \"{secret}\" }}\n"
            )
        };
        let text: String = server("a", "secret-of-a") + &server("b", "secret-of-b");
        let stored: DocumentMut = parse(&text);

        let mut same_order: DocumentMut = masked(&text);
        restore_file(&mut same_order, &stored).unwrap();
        assert_eq!(same_order.to_string(), text);

        let mut swapped: DocumentMut = parse(&(server("b", MASK) + &server("a", MASK)));
        let err: String = restore_file(&mut swapped, &stored).unwrap_err();
        assert!(err.contains("server 0"), "{err}");
        assert!(
            !swapped.to_string().contains("secret-of"),
            "nothing restored"
        );

        // Without names the listen address tells them apart.
        let unnamed = |listen: &str, secret: &str| {
            format!(
                "[[server]]\nlisten = \"{listen}\"\nforward = {{ backends = [\"127.0.0.1:1\"], \
                 secret = \"{secret}\" }}\n"
            )
        };
        let stored: DocumentMut = parse(&unnamed("127.0.0.1:80", "secret-of-80"));
        let mut moved: DocumentMut = parse(&unnamed("127.0.0.1:81", MASK));
        assert!(restore_file(&mut moved, &stored).is_err());
        let mut kept: DocumentMut = parse(&unnamed("127.0.0.1:80", MASK));
        restore_file(&mut kept, &stored).unwrap();
        assert!(kept.to_string().contains("secret-of-80"));

        // Two servers on one address cannot be told apart, in place or swapped.
        let twins: String = unnamed("127.0.0.1:80", "secret-of-first")
            + &unnamed("127.0.0.1:80", "secret-of-second");
        let stored_twins: DocumentMut = parse(&twins);
        let mut masked_twins: DocumentMut = masked(&twins);
        let err: String = restore_file(&mut masked_twins, &stored_twins).unwrap_err();
        assert!(err.contains("of another server"), "{err}");
        assert!(
            !masked_twins.to_string().contains("secret-of"),
            "nothing restored"
        );
        // One in the edited file only is enough to refuse.
        let mut doubled: DocumentMut =
            parse(&(unnamed("127.0.0.1:80", MASK) + &unnamed("127.0.0.1:80", "typed")));
        assert!(restore_file(&mut doubled, &stored).is_err());
        // Typed secrets need no stored server.
        let mut typed_twins: DocumentMut =
            parse(&(unnamed("127.0.0.1:80", "x") + &unnamed("127.0.0.1:80", "y")));
        restore_file(&mut typed_twins, &stored_twins).unwrap();

        // A new secret typed in a server that moved is fine.
        let mut typed: DocumentMut = parse(&unnamed("127.0.0.1:81", "typed-again"));
        restore_file(&mut typed, &stored).unwrap();
    }

    #[test]
    fn wildcards_reach_every_pool_and_server() {
        let text: &str = r#"
kubernetes = { token = "k8s" }

[upstream.a]
backends = ["127.0.0.1:8080"]
secret = "pool-a"
fallback = { policy = "cookie", secret = "fallback-1", fallback = { policy = "cookie", secret = "fallback-2" } }

[upstream.b]
backends = ["127.0.0.1:8081"]
secret = "pool-b"

[[server]]
listen = "127.0.0.1:80"
forward = { backends = ["127.0.0.1:8080"], policy = "cookie", secret = "server-0" }

[[server]]
listen = "127.0.0.1:81"
protocol = "tcp"
match = [
    { subroute = [{ forward = { backends = ["127.0.0.1:8080"], secret = "nested" } }] },
]
"#;
        let document: DocumentMut = masked(text);
        let masked_text: String = document.to_string();
        for secret in [
            "k8s",
            "pool-a",
            "pool-b",
            "fallback-1",
            "fallback-2",
            "server-0",
            "nested",
        ] {
            assert!(
                !masked_text.contains(&format!("\"{secret}\"")),
                "{secret}: {masked_text}"
            );
        }
        let mut edited: DocumentMut = document;
        restore(&mut edited, &parse(text)).unwrap();
        assert_eq!(edited.to_string(), text);

        let array: DocumentMut = masked(
            r#"server = [{ listen = "127.0.0.1:80", forward = { backends = ["127.0.0.1:1"], secret = "arr" } }]"#,
        );
        assert_eq!(array["server"][0]["forward"]["secret"].as_str(), Some(MASK));
    }

    /// A running configuration with a secret at every kind of path, and the
    /// secrets.
    fn running_with_secrets() -> (Json, [&'static str; 16]) {
        let text: &str = r#"
consul = { token = "consul-token" }
etcd = { token = "etcd-token" }
nomad = { token = "nomad-token" }
kubernetes = { token = "kubernetes-token" }

[upstream.a]
backends = ["127.0.0.1:8080"]
policy = "cookie"
secret = "pool-secret-a"
health = { uri = "/up", headers = { Authorization = "Bearer from-a-file", Host = "a.example" } }
fallback = { policy = "cookie", secret = "fallback-secret" }

[cluster]
secret = "cluster-secret-0123456789"
peers = ["127.0.0.1:7946"]

[acme.dns]
provider = "cloudflare"
api_token = "dns-api-token"
secret_access_key = "dns-secret-access-key"
tsig_secret = "dns-tsig-secret"

[admin]
token = "admin-token-0123456789"
public_url = "https://rxh.example.com:2019"

[admin.oidc]
issuer = "https://id.example.com"
client_id = "rxh"
client_secret = "oidc-client-secret"

[[server]]
name = "web"
listen = "127.0.0.1:80"
forward = { backends = ["127.0.0.1:8080"], policy = "cookie", secret = "server-secret {env.NOT_A_PLACEHOLDER}" }

[[server]]
listen = "127.0.0.1:81"
forward = { backends = ["127.0.0.1:8080"], health = { uri = "/", headers = { "X-Key" = "inline-key" } } }
"#;
        // Not validated: no DNS provider takes all three of its secrets.
        let config: Config = toml::from_str(text).unwrap();
        let secrets = [
            "pool-secret-a",
            "Bearer from-a-file",
            "a.example",
            "fallback-secret",
            "cluster-secret-0123456789",
            "dns-api-token",
            "admin-token-0123456789",
            "server-secret {env.NOT_A_PLACEHOLDER}",
            "inline-key",
            "consul-token",
            "etcd-token",
            "nomad-token",
            "kubernetes-token",
            "dns-secret-access-key",
            "dns-tsig-secret",
            "oidc-client-secret",
        ];
        (serde_json::to_value(config).unwrap(), secrets)
    }

    #[test]
    fn the_json_of_a_running_configuration_has_every_secret_masked() {
        let (mut json, secrets) = running_with_secrets();
        let before: String = json.to_string();
        for secret in secrets {
            assert!(before.contains(secret), "{secret} is in the JSON: {before}");
        }
        mask_json(&mut json);
        let after: String = json.to_string();
        for secret in secrets {
            assert!(!after.contains(secret), "{secret}: {after}");
        }
        assert_eq!(json["upstream"]["a"]["secret"], MASK);
        assert_eq!(json["upstream"]["a"]["health"]["uri"], "/up");
        assert_eq!(json["server"][0]["name"], "web");
    }

    #[test]
    fn a_masked_json_configuration_gets_its_secrets_back() {
        let (stored, secrets) = running_with_secrets();
        let mut edited: Json = stored.clone();
        mask_json(&mut edited);
        assert_eq!(restore_json(&mut edited, &stored), Ok(true));
        assert_eq!(edited, stored);
        let mut plain: Json = stored.clone();
        assert_eq!(restore_json(&mut plain, &stored), Ok(false));

        // A secret typed again is kept.
        let mut typed: Json = edited.clone();
        mask_json(&mut typed);
        typed["upstream"]["a"]["secret"] = Json::from("typed-again");
        restore_json(&mut typed, &stored).unwrap();
        assert_eq!(typed["upstream"]["a"]["secret"], "typed-again");
        assert_eq!(typed["upstream"]["a"]["fallback"]["secret"], secrets[3]);

        // A server that moved does not get the secret of another one.
        let mut swapped: Json = stored.clone();
        mask_json(&mut swapped);
        swapped["server"].as_array_mut().unwrap().swap(0, 1);
        let err: String = restore_json(&mut swapped, &stored).unwrap_err();
        assert!(
            err.contains("not the server stored at that position"),
            "{err}"
        );

        // A mask where nothing is stored is refused.
        let mut new_pool: Json = stored.clone();
        new_pool["upstream"]["b"] =
            serde_json::json!({ "backends": ["127.0.0.1:1"], "secret": MASK });
        let err: String = restore_json(&mut new_pool, &stored).unwrap_err();
        assert_eq!(err, "upstream.b.secret is *** but no value is stored");
    }

    #[test]
    fn every_secret_field_of_the_schema_is_listed() {
        const SECRET_NAMES: [&str; 7] = [
            "token",
            "client_secret",
            "secret",
            "api_token",
            "secret_access_key",
            "tsig_secret",
            "password",
        ];
        fn collect(json: &Json, names: &mut BTreeSet<String>) {
            match json {
                Json::Object(object) => {
                    if let Some(Json::Object(properties)) = object.get("properties") {
                        names.extend(properties.keys().cloned());
                    }
                    for value in object.values() {
                        collect(value, names);
                    }
                }
                Json::Array(values) => {
                    for value in values {
                        collect(value, names);
                    }
                }
                _ => {}
            }
        }
        let mut names: BTreeSet<String> = BTreeSet::new();
        collect(Config::json_schema().as_value(), &mut names);
        let secrets: Vec<&String> = names
            .iter()
            .filter(|name| SECRET_NAMES.contains(&name.as_str()))
            .collect();
        assert!(
            !secrets.is_empty(),
            "the schema walk must find the known secrets"
        );
        for name in secrets {
            assert!(
                PATHS.iter().any(|path| path.last() == Some(&name.as_str())),
                "{name} is a secret of the schema, it must be masked"
            );
        }
    }
}
