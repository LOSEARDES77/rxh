//! Routes of the configuration editor. Reading: the JSON schema of the
//! configuration, and the files on disk with their tables as entities,
//! secrets masked. Writing: a whole file or one entity, saved to the file,
//! validated and reloaded; a change that is not valid or does not reload
//! leaves every file as it was.
//!
//! No answer holds a secret. Errors about a file on disk give the place and
//! not the text, and errors of the validation and of the reload lose the
//! lines of the file a TOML error quotes.
//!
//! A caller without the `admin` role reads and writes hosts only, and only
//! as far as [`Scope::allowed`] says for the `name` and the `groups` of each:
//! see [`Listed::of`] for what it reads, and [`viewed_host`],
//! [`check_changed`], [`check_created`], [`check_table`] and
//! [`check_claims`] for what it writes. Those checks
//! run on the file that is being written, while it is locked.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use rxh_core::address;
use rxh_core::config::Config;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use toml_edit::DocumentMut;

use crate::access::{Host, Permission, Scope};
use crate::admin::{self, AdminState, Caller, Control};
use crate::edit::{self, ConfigFile, Edit, SaveError};
use crate::entity::{self, Body, Entity, Kind};
use crate::host_claims;
use crate::host_keys;
use crate::secret;

/// Status and message of a request that failed.
type Failure = (StatusCode, String);

/// One file of the configuration, masked. Only an administrator gets its
/// path and its text.
#[derive(Serialize)]
struct File {
    index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    /// SHA-256 of the text on disk, before masking.
    revision: String,
    /// Absent too when the file is not valid TOML: its secrets cannot be
    /// told from the rest.
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

#[derive(Serialize)]
struct Files {
    editable: bool,
    /// Why the files do not load, for an administrator to repair them. What
    /// `entities` lists is then not all there is.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    files: Vec<File>,
    entities: Vec<Listed>,
}

/// An entity as a caller gets it.
#[derive(Serialize)]
#[serde(untagged)]
enum Listed {
    /// A server, with what the caller may do with it.
    Server {
        #[serde(flatten)]
        entity: Entity,
        permissions: Vec<Permission>,
    },
    /// A pool or a section, for an administrator.
    Whole(Entity),
    /// A pool for anybody else: its name, to choose it in the form of a host.
    Name { kind: Kind, key: String },
}

impl Listed {
    /// What a caller with `scope` gets of `entity`: the servers it views,
    /// the names of the pools, and no section. An administrator gets all.
    fn of(entity: Entity, scope: &Scope) -> Option<Self> {
        match entity.kind {
            Kind::Server => {
                // A table that is not a host yet is for administrators.
                let host: Host = host_of(&entity.value).unwrap_or_default();
                let permissions: Vec<Permission> = scope.allowed(&host);
                permissions
                    .contains(&Permission::View)
                    .then_some(Self::Server {
                        entity,
                        permissions,
                    })
            }
            Kind::Upstream | Kind::Section if scope.is_admin() => Some(Self::Whole(entity)),
            Kind::Upstream => Some(Self::Name {
                kind: entity.kind,
                key: entity.key,
            }),
            Kind::Section => None,
        }
    }
}

/// The `name` and the `groups` of the table of a server, `None` when they
/// are not a string and a list of strings.
fn host_of(value: &Json) -> Option<Host> {
    Host::deserialize(value).ok()
}

/// The table of the server `key` (`FILE:POSITION`) of file `index`, and
/// its host: `None` when there is no such server or it is not a host.
fn host_at(document: &DocumentMut, index: usize, key: &str) -> Option<(Host, Json)> {
    let server: Entity = entity::list(index, document)
        .into_iter()
        .find(|entity| entity.kind == Kind::Server && entity.key == key)?;
    Some((host_of(&server.value)?, server.value))
}

/// The addresses `table` listens on, `None` when one is not an address.
fn listens(table: &Json) -> Option<Vec<SocketAddr>> {
    let texts: Vec<&Json> = match table.get("listen") {
        Some(Json::Array(texts)) => texts.iter().collect(),
        Some(text) => vec![text],
        None => Vec::new(),
    };
    texts
        .into_iter()
        .map(|text| address::parse_listen(text.as_str()?).ok())
        .collect()
}

/// Whether `table` has no `host` matcher of its own: none, or only blank
/// names.
fn has_no_host(table: &Json) -> bool {
    let is_name = |name: &Json| name.as_str().is_some_and(|name| !name.trim().is_empty());
    match table.get("host") {
        Some(Json::Array(names)) => !names.iter().any(is_name),
        Some(name) => !is_name(name),
        None => true,
    }
}

/// What a caller without the `admin` role may put in the table of a host,
/// besides what its grants say: the keys of [`host_keys::ALLOWED`], on the
/// addresses in `running` (the ones the servers that run listen on), under
/// a `host` of its own. `before` is the stored table, `None` for a new one.
fn check_table(before: Option<&Json>, after: &Json, running: &[SocketAddr]) -> Result<(), Failure> {
    host_keys::check(before, after).map_err(|message| forbidden(&message))?;
    let kept: Vec<SocketAddr> = before.and_then(listens).unwrap_or_default();
    let shared = |address: &SocketAddr| {
        kept.contains(address) || (address.port() != 0 && running.contains(address))
    };
    let is_kept = before.is_some_and(|before| before.get("listen") == after.get("listen"));
    if !is_kept && !listens(after).is_some_and(|addresses| addresses.iter().all(shared)) {
        return Err(forbidden(
            "this needs the admin role: listen takes only addresses another server listens on",
        ));
    }
    if has_no_host(after) && !before.is_some_and(has_no_host) {
        return Err(forbidden(
            "this needs the admin role: host must name what the host answers for",
        ));
    }
    Ok(())
}

/// Whether a caller with `scope` may write the server `key` of `file`, the
/// file `index`, as it is now in there: it takes no requests from a host the
/// caller may not modify, see [`host_claims::check`]. `is_new` for a server
/// that the file on disk does not have.
fn check_claims(
    state: &AdminState,
    scope: &Scope,
    file: &ConfigFile,
    index: usize,
    key: &str,
    is_new: bool,
) -> Result<(), Failure> {
    let main: PathBuf = main_path(state)?;
    let text: String = file.text();
    let preview = |expand: bool, edited: Option<(&Path, &str)>| {
        crate::daemon::preview_config(&main, expand, edited)
            .map_err(|err| bad_request(format!("the change would break the configuration: {err}")))
    };
    let edited: Option<(&Path, &str)> = Some((file.path(), &text));
    let after: Config = preview(/* expand= */ true, edited)?;
    // The grants go by the names as they are written.
    let written: Config = preview(/* expand= */ false, edited)?;
    let before: Option<Config> = if is_new {
        None
    } else {
        Some(preview(/* expand= */ true, None)?)
    };
    let mut position: usize = key
        .split_once(':')
        .and_then(|(_, position)| position.parse().ok())
        .ok_or_else(not_a_host)?;
    for path in paths(&main).map_err(internal)?.iter().take(index) {
        let servers = entity::list(index, open(path)?.document());
        position += servers
            .iter()
            .filter(|entity| entity.kind == Kind::Server)
            .count();
    }
    let provided = {
        let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&current.provided)
    };
    // A provider does not route to a container whose server would have the
    // name of another one.
    let name: Option<&String> = after.servers.get(position).and_then(|s| s.name.as_ref());
    if is_new && name.is_some() && provided.iter().any(|server| server.name.as_ref() == name) {
        return Err(forbidden("this name is reserved"));
    }
    let change = host_claims::Change {
        before: before.as_ref(),
        after: &after,
        index: position,
        provided: &provided,
    };
    let may_modify = |owner: usize| {
        let server = written.servers.iter().chain(&*provided).nth(owner);
        server.is_some_and(|server| scope.allowed(&server.into()).contains(&Permission::Modify))
    };
    host_claims::check(&change, may_modify).map_err(|message| forbidden(&message))
}

/// The addresses the running servers listen on.
fn running_listens(state: &AdminState) -> Vec<SocketAddr> {
    let current = state.current.read().unwrap_or_else(PoisonError::into_inner);
    let servers = current.config.servers.iter();
    servers.flat_map(|server| server.listen.clone()).collect()
}

/// Answer to a caller without the `admin` role about a host it does not
/// view, which is the answer about a host that does not exist.
const NO_HOST: &str = "no such host";

/// Answer to a save that names another revision than the one of the file.
const FILE_CHANGED: &str = "the file changed, read it again";

/// What a caller without the `admin` role is told instead of
/// [`FILE_CHANGED`].
const CONFIGURATION_CHANGED: &str = "the configuration changed, read it again";

fn forbidden(message: &str) -> Failure {
    (StatusCode::FORBIDDEN, message.to_owned())
}

fn bad_request(message: String) -> Failure {
    (StatusCode::BAD_REQUEST, message)
}

fn not_a_host() -> Failure {
    bad_request(String::from(
        "`name` must be a string and `groups` a list of strings",
    ))
}

/// Pools, sections and whole files are for administrators.
fn check_kind(scope: &Scope, kind: Kind) -> Result<(), Failure> {
    if scope.is_admin() || kind == Kind::Server {
        Ok(())
    } else {
        Err(forbidden(admin::NEEDS_ADMIN))
    }
}

/// The stored host at `key`, for a caller without the `admin` role that
/// wants to do `needed` with it: `404` unless the caller views it, `403`
/// with `refusal` unless it may do that.
fn viewed_host(
    scope: &Scope,
    stored: &DocumentMut,
    index: usize,
    key: &str,
    needed: Permission,
    refusal: &str,
) -> Result<(Host, Json), Failure> {
    let (host, table) = host_at(stored, index, key)
        .filter(|(host, _)| scope.views(host))
        .ok_or((StatusCode::NOT_FOUND, String::from(NO_HOST)))?;
    if scope.allowed(&host).contains(&needed) {
        Ok((host, table))
    } else {
        Err(forbidden(refusal))
    }
}

/// Whether a caller without the `admin` role may turn the host `before`
/// into `after`: the name stays, each added group is one it may create in,
/// and the result is still a host it may change.
fn check_changed(scope: &Scope, before: &Host, after: &Host) -> Result<(), Failure> {
    if after.name != before.name {
        return Err(forbidden(
            "changing the name of a host needs the admin role",
        ));
    }
    let added: Vec<String> = after
        .groups
        .iter()
        .filter(|group| !before.groups.contains(group))
        .cloned()
        .collect();
    if !added.is_empty() && !scope.may_create(&added) {
        return Err(forbidden(
            "adding a group to a host needs create on that group",
        ));
    }
    if !scope.allowed(after).contains(&Permission::Modify) {
        return Err(forbidden(
            "the groups left must still let you change the host",
        ));
    }
    Ok(())
}

/// Whether a caller without the `admin` role may create `host`. `reserved`
/// says whether a grant of any role targets a name: it is asked only of who
/// may create, so the others do not learn which names are reserved.
fn check_created(
    scope: &Scope,
    host: &Host,
    reserved: impl Fn(&str) -> bool,
) -> Result<(), Failure> {
    if !scope.may_create(&host.groups) {
        return Err(forbidden(
            "creating a host needs create on each of its groups, and at least one group",
        ));
    }
    if host.name.as_deref().is_some_and(reserved) {
        return Err(forbidden("this name is reserved"));
    }
    Ok(())
}

/// What a caller with `scope` is told of a save that failed. Without the
/// `admin` role: nothing about what changed in a file, about a key or a
/// file that does not exist, or about the files on disk.
fn told(scope: &Scope, failure: Failure) -> Failure {
    if scope.is_admin() {
        return failure;
    }
    match failure {
        (StatusCode::NOT_FOUND, _) => (StatusCode::NOT_FOUND, String::from(NO_HOST)),
        (StatusCode::CONFLICT, message) if message == FILE_CHANGED => {
            (StatusCode::CONFLICT, String::from(CONFIGURATION_CHANGED))
        }
        (StatusCode::INTERNAL_SERVER_ERROR, _) => internal("the configuration could not be saved"),
        other => other,
    }
}

/// `GET /schema`: the JSON schema of the configuration, as `rxh schema`
/// prints it.
pub(crate) fn schema() -> Response<Full<Bytes>> {
    admin::json_response(StatusCode::OK, &Config::json_schema())
}

/// `GET /config/files`: the main file then the included ones, and their
/// entities. Without a configuration file nothing is editable. A caller
/// without the `admin` role gets the revision of each file, the servers it
/// views and the names of the pools.
pub(crate) async fn files(state: &AdminState, caller: &Caller) -> Response<Full<Bytes>> {
    let scope: Scope = caller.scope();
    let is_admin: bool = scope.is_admin();
    let Some(path) = state.config_path.clone() else {
        let none = Files {
            editable: false,
            error: None,
            files: Vec::new(),
            entities: Vec::new(),
        };
        return admin::json_response(StatusCode::OK, &none);
    };
    match tokio::task::spawn_blocking(move || read(&path, &scope)).await {
        Ok(Ok(files)) => admin::json_response(StatusCode::OK, &files),
        Ok(Err(message)) if is_admin => admin::error(StatusCode::INTERNAL_SERVER_ERROR, &message),
        // The message names a file and a place in it.
        Ok(Err(_)) => admin::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the configuration files could not be read",
        ),
        Err(err) => admin::error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// SHA-256 of `text` in lowercase hex.
pub(crate) fn revision(text: &str) -> String {
    crate::dns01::hex(&Sha256::digest(text.as_bytes()))
}

/// The main file and the files it includes.
fn paths(main: &Path) -> Result<Vec<PathBuf>, String> {
    crate::config_files(main).map_err(|err| format!("{}: {err}", main.display()))
}

/// [`paths`], also of files that do not load, with the reason.
fn paths_to_repair(main: &Path) -> Result<(Vec<PathBuf>, Option<String>), String> {
    match paths(main) {
        Ok(paths) => Ok((paths, None)),
        Err(reason) => match crate::daemon::files_to_repair(main) {
            Ok(paths) => Ok((paths, Some(reason))),
            Err(_) => Err(reason),
        },
    }
}

fn read(path: &Path, scope: &Scope) -> Result<Files, String> {
    let is_admin: bool = scope.is_admin();
    let (paths, error) = if is_admin {
        paths_to_repair(path)?
    } else {
        (paths(path)?, None)
    };
    let mut files: Vec<File> = Vec::new();
    let mut entities: Vec<Listed> = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        let text = fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        let revision = revision(&text);
        let mut document: DocumentMut = match edit::parse(&path, &text) {
            Ok(document) => document,
            Err(_) if error.is_some() => {
                files.push(File {
                    index,
                    path: Some(path),
                    revision,
                    text: None,
                });
                continue;
            }
            Err(err) => return Err(err),
        };
        secret::mask(&mut document);
        for entity in entity::list(index, &document) {
            entities.extend(Listed::of(entity, scope));
        }
        files.push(File {
            index,
            path: is_admin.then_some(path),
            revision,
            text: is_admin.then(|| document.to_string()),
        });
    }
    Ok(Files {
        editable: true,
        error,
        files,
        entities,
    })
}

#[derive(Deserialize)]
struct FileBody {
    text: String,
    revision: String,
}

#[derive(Deserialize)]
struct EntityBody {
    value: Option<Map<String, Json>>,
    toml: Option<String>,
    /// Name of a new pool or section.
    key: Option<String>,
    /// File a new entity goes to, the main one by default.
    #[serde(default)]
    file: usize,
    revision: Option<String>,
}

/// What a client sends as an entity.
enum Content {
    Value(Map<String, Json>),
    Toml(String),
}

impl Content {
    fn of(value: Option<Map<String, Json>>, toml: Option<String>) -> Result<Self, Failure> {
        match (value, toml) {
            (Some(value), None) => Ok(Self::Value(value)),
            (None, Some(toml)) => Ok(Self::Toml(toml)),
            _ => Err((
                StatusCode::BAD_REQUEST,
                String::from("the body takes either `value` or `toml`"),
            )),
        }
    }

    fn body(&self) -> Body<'_> {
        match self {
            Self::Value(value) => Body::Value(value),
            Self::Toml(toml) => Body::Toml(toml),
        }
    }
}

/// `POST /config/edit`: applies an [`Edit`] of the CLI to the files and
/// answers `{"message", "reloaded"}`, what was done. With `?reload=true` it
/// reloads too, and puts the files back if that fails; without it the CLI
/// changes the running pool itself. For administrators.
pub(crate) async fn edit(
    state: &Arc<AdminState>,
    caller: &Caller,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let edited = async {
        if !caller.is_admin() {
            return Err(forbidden(admin::NEEDS_ADMIN));
        }
        let reload = request.uri().query() == Some("reload=true");
        let change: Edit = json_body(request).await?;
        let state: Arc<AdminState> = Arc::clone(state);
        // A task of its own, as in [`save`].
        let saved = tokio::task::spawn(async move {
            let main: PathBuf = main_path(&state)?;
            let _saving = state.saving.lock().await;
            let (message, files) = blocking(move || {
                change.save(&main).map_err(|err| match err {
                    SaveError::Invalid(message) => bad_request(message),
                    SaveError::Io(message) => internal(message),
                })
            })
            .await?;
            if reload {
                reload_or_restore(&state, files)
                    .await
                    .map_err(|(status, message)| {
                        (
                            status,
                            format!("the reload failed, the files were put back: {message}"),
                        )
                    })?;
            }
            Ok((message, reload))
        });
        saved
            .await
            .unwrap_or_else(|err| Err(internal(err.to_string())))
    };
    match edited.await {
        Ok((message, reloaded)) => {
            println!("Admin => {message}");
            let mut answer = json!({ "message": message, "reloaded": reloaded });
            if reloaded {
                answer = with_restart(answer, state, caller);
            }
            admin::json_response(StatusCode::OK, &answer)
        }
        Err((status, message)) => admin::error(status, &message),
    }
}

/// `PUT /config/files/{index}`: replaces the text of one file, which may be
/// one that does not load. For administrators.
pub(crate) async fn put_file(
    state: &Arc<AdminState>,
    caller: &Caller,
    index: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let saved = async {
        if !caller.is_admin() {
            return Err(forbidden(admin::NEEDS_ADMIN));
        }
        let index: usize = file_index(index)?;
        let body: FileBody = json_body(request).await?;
        let replace = move |file: &mut ConfigFile| {
            let stored: DocumentMut = file.document().clone();
            file.set_text(&body.text).map_err(bad_request)?;
            let is_broken: bool = file.is_broken();
            secret::restore_file(file.document_mut(), &stored).map_err(|err| {
                bad_request(if is_broken {
                    format!(
                        "{err}: the stored file is not valid TOML, so its secrets cannot be \
                         kept; type them again"
                    )
                } else {
                    err
                })
            })
        };
        let revision: Option<&str> = Some(&body.revision);
        save_file(state, index, revision, Target::Repair, replace).await
    };
    answer(saved.await.map(|()| saved_answer(state, caller)))
}

/// `POST /config/entities/{kind}`: adds a pool, a server or a section. A
/// caller without the `admin` role adds a server, see [`check_created`].
pub(crate) async fn create(
    state: &Arc<AdminState>,
    caller: &Caller,
    kind: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let scope: Scope = caller.scope();
    let created = async {
        let kind: Kind = kind_of(kind)?;
        check_kind(&scope, kind)?;
        let body: EntityBody = json_body(request).await?;
        let content = Content::of(body.value, body.toml)?;
        let index: usize = body.file;
        let (key_found, key) = oneshot::channel();
        let users: Arc<AdminState> = Arc::clone(state);
        let scope: Scope = scope.clone();
        save(state, index, None, move |file| {
            let stored: DocumentMut = file.document().clone();
            let key: String = entity::create(
                file.document_mut(),
                kind,
                body.key.as_deref(),
                content.body(),
            )
            .map_err(bad_request)?;
            secret::restore(file.document_mut(), &stored).map_err(bad_request)?;
            let key: String = match kind {
                Kind::Server => format!("{index}:{key}"),
                Kind::Upstream | Kind::Section => key,
            };
            if !scope.is_admin() {
                let (host, table) = host_at(file.document(), index, &key).ok_or_else(not_a_host)?;
                check_created(&scope, &host, |name| users.access.reserved_host(name))?;
                check_table(None, &table, &running_listens(&users))?;
                check_claims(&users, &scope, file, index, &key, /* is_new= */ true)?;
            }
            let _ = key_found.send(key);
            Ok(())
        })
        .await?;
        key.await
            .map_err(|_| internal("the saved entity has no key"))
    };
    match created.await.map_err(|failure| told(&scope, failure)) {
        Ok(key) => {
            let created = with_restart(json!({ "key": key }), state, caller);
            admin::json_response(StatusCode::CREATED, &created)
        }
        Err((status, message)) => admin::error(status, &message),
    }
}

/// `PUT /config/entities/{kind}/{key}`: replaces one entity. A caller
/// without the `admin` role replaces a server it may change, see
/// [`check_changed`].
pub(crate) async fn replace(
    state: &Arc<AdminState>,
    caller: &Caller,
    kind: &str,
    key: &str,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let scope: Scope = caller.scope();
    let saved = async {
        let kind: Kind = kind_of(kind)?;
        check_kind(&scope, kind)?;
        let body: EntityBody = json_body(request).await?;
        let content = Content::of(body.value, body.toml)?;
        let revision: String = body.revision.ok_or_else(revision_required)?;
        let listed: String = key.to_owned();
        let (index, key) = position_of(state, &scope, kind, key).await?;
        let scope: Scope = scope.clone();
        let users: Arc<AdminState> = Arc::clone(state);
        save(state, index, Some(&revision), move |file| {
            let stored: DocumentMut = file.document().clone();
            let before: Option<(Host, Json)> = if scope.is_admin() {
                None
            } else {
                let refusal = "changing this host needs modify on it";
                let needed = Permission::Modify;
                Some(viewed_host(
                    &scope, &stored, index, &listed, needed, refusal,
                )?)
            };
            let document: &mut DocumentMut = file.document_mut();
            match &content {
                Content::Value(value) => entity::replace_value(document, kind, &key, value),
                Content::Toml(toml) => entity::replace_toml(document, kind, &key, toml),
            }
            .map_err(bad_request)?;
            // The other tables are the stored ones, so this only reaches the
            // entity that was written.
            secret::restore(document, &stored).map_err(bad_request)?;
            if let Some((before, stored)) = before {
                // The table as it will be written, secrets put back.
                let (after, table) = host_at(document, index, &listed).ok_or_else(not_a_host)?;
                check_changed(&scope, &before, &after)?;
                check_table(Some(&stored), &table, &running_listens(&users))?;
                check_claims(
                    &users, &scope, file, index, &listed, /* is_new= */ false,
                )?;
            }
            Ok(())
        })
        .await
    };
    let saved = saved.await.map_err(|failure| told(&scope, failure));
    answer(saved.map(|()| saved_answer(state, caller)))
}

/// `DELETE /config/entities/{kind}/{key}?revision=...`: deletes one entity.
/// A caller without the `admin` role deletes a server it may delete.
pub(crate) async fn remove(
    state: &Arc<AdminState>,
    caller: &Caller,
    kind: &str,
    key: &str,
    query: Option<&str>,
) -> Response<Full<Bytes>> {
    let scope: Scope = caller.scope();
    let saved = async {
        let kind: Kind = kind_of(kind)?;
        check_kind(&scope, kind)?;
        let revision: &str = query
            .and_then(|query| {
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("revision="))
            })
            .ok_or_else(revision_required)?;
        let listed: String = key.to_owned();
        let (index, key) = position_of(state, &scope, kind, key).await?;
        let scope: Scope = scope.clone();
        save(state, index, Some(revision), move |file| {
            if !scope.is_admin() {
                let refusal = "deleting this host needs delete on it";
                let needed = Permission::Delete;
                viewed_host(&scope, file.document(), index, &listed, needed, refusal)?;
            }
            entity::remove(file.document_mut(), kind, &key).map_err(bad_request)
        })
        .await
    };
    let saved = saved.await.map_err(|failure| told(&scope, failure));
    answer(saved.map(|()| saved_answer(state, caller)))
}

fn answer(outcome: Result<Json, Failure>) -> Response<Full<Bytes>> {
    match outcome {
        Ok(body) => admin::json_response(StatusCode::OK, &body),
        Err((status, message)) => admin::error(status, &message),
    }
}

/// `{"saved": true}`, see [`with_restart`].
fn saved_answer(state: &AdminState, caller: &Caller) -> Json {
    with_restart(json!({ "saved": true }), state, caller)
}

/// `answer` to a change that was reloaded, with `restart` when a part of the
/// configuration only takes effect after one. Not for a caller without the
/// `admin` role, who cannot see those parts.
fn with_restart(mut answer: Json, state: &AdminState, caller: &Caller) -> Json {
    if caller.is_admin()
        && let Some(message) = admin::pending_restart(state)
    {
        answer["restart"] = Json::from(message);
    }
    answer
}

fn internal(message: impl Into<String>) -> Failure {
    (StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

fn revision_required() -> Failure {
    (
        StatusCode::BAD_REQUEST,
        String::from("`revision` of the file is required"),
    )
}

fn kind_of(segment: &str) -> Result<Kind, Failure> {
    Kind::from_segment(segment).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            format!("no kind of entity named {segment}"),
        )
    })
}

fn file_index(segment: &str) -> Result<usize, Failure> {
    segment.parse().map_err(|_| no_file(segment))
}

fn no_file(index: impl std::fmt::Display) -> Failure {
    (
        StatusCode::NOT_FOUND,
        format!("no configuration file {index}"),
    )
}

fn main_path(state: &AdminState) -> Result<PathBuf, Failure> {
    state.config_path.clone().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            String::from("the daemon runs without a configuration file, nothing can be saved"),
        )
    })
}

async fn json_body<T: DeserializeOwned>(request: Request<Incoming>) -> Result<T, Failure> {
    let body: Bytes = admin::read_body(request, admin::MAX_CONFIG_BODY)
        .await
        .map_err(|response| match response.status() {
            status @ StatusCode::REQUEST_TIMEOUT => {
                (status, String::from("the body did not arrive in time"))
            }
            status @ StatusCode::PAYLOAD_TOO_LARGE => (
                status,
                format!("the body is larger than {} bytes", admin::MAX_CONFIG_BODY),
            ),
            _ => bad_request(String::from("could not read the body")),
        })?;
    serde_json::from_slice(&body)
        .map_err(|err| (StatusCode::BAD_REQUEST, format!("invalid JSON body: {err}")))
}

/// Runs file system work off the runtime threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|err| Err(internal(err.to_string())))
}

/// Opens a file for a change. An error says where the file is broken.
fn open(path: &Path) -> Result<ConfigFile, Failure> {
    ConfigFile::open(path).map_err(internal)
}

/// [`locate`] for an administrator. For anybody else, who writes servers
/// only, the file and the position the key names, without a look at the
/// files: whether the key exists is told by the checks of the save, which
/// answer the same for a host that is not viewed.
async fn position_of(
    state: &AdminState,
    scope: &Scope,
    kind: Kind,
    key: &str,
) -> Result<(usize, String), Failure> {
    if scope.is_admin() {
        return locate(state, kind, key).await;
    }
    key.split_once(':')
        .and_then(|(file, position)| Some((file.parse().ok()?, position.to_owned())))
        .ok_or((StatusCode::NOT_FOUND, String::from(NO_HOST)))
}

/// File that defines the entity, the first one for a pool or a section, and
/// the key of the entity in that file: a server loses its file index.
async fn locate(state: &AdminState, kind: Kind, key: &str) -> Result<(usize, String), Failure> {
    let main: PathBuf = main_path(state)?;
    let key: String = key.to_owned();
    blocking(move || {
        for (index, path) in paths(&main).map_err(internal)?.iter().enumerate() {
            let file: ConfigFile = open(path)?;
            let defined = entity::list(index, file.document())
                .iter()
                .any(|entity| entity.kind == kind && entity.key == key);
            if defined {
                let local: &str = match kind {
                    Kind::Server => key.split_once(':').map_or(key.as_str(), |(_, at)| at),
                    Kind::Upstream | Kind::Section => &key,
                };
                return Ok((index, local.to_owned()));
            }
        }
        Err((
            StatusCode::NOT_FOUND,
            format!("{key} is not defined in the configuration files"),
        ))
    })
    .await
}

/// Opens the files, checks `revision` of file `index`, applies `change`
/// (which restores the masked secrets of what it writes and checks what its
/// caller may write), saves, reloads, and puts the file back if the reload
/// fails.
async fn save(
    state: &Arc<AdminState>,
    index: usize,
    revision: Option<&str>,
    change: impl FnOnce(&mut ConfigFile) -> Result<(), Failure> + Send + 'static,
) -> Result<(), Failure> {
    save_file(state, index, revision, Target::Edit, change).await
}

/// What a save does with the file it writes.
#[derive(Debug, Clone, Copy)]
enum Target {
    /// Changes a part of it: the files must load.
    Edit,
    /// Replaces all of it: it may be what keeps the files from loading.
    Repair,
}

/// [`save`] for `target`.
async fn save_file(
    state: &Arc<AdminState>,
    index: usize,
    revision: Option<&str>,
    target: Target,
    change: impl FnOnce(&mut ConfigFile) -> Result<(), Failure> + Send + 'static,
) -> Result<(), Failure> {
    let state: Arc<AdminState> = Arc::clone(state);
    let revision: Option<String> = revision.map(str::to_owned);
    // A task of its own: a client that hangs up drops its request, which must
    // not happen between writing the file and reloading it.
    let saved = tokio::task::spawn(async move {
        let main: PathBuf = main_path(&state)?;
        let _saving = state.saving.lock().await;
        let file: ConfigFile =
            blocking(move || write(&main, index, revision.as_deref(), target, change)).await?;
        let path: PathBuf = file.path().to_owned();
        reload_or_restore(&state, vec![file]).await?;
        println!("Admin => Saved {}", path.display());
        Ok(())
    });
    saved
        .await
        .unwrap_or_else(|err| Err(internal(err.to_string())))
}

/// Reloads the configuration after `files` were written, and puts them back
/// if that fails. The caller holds `state.saving`.
async fn reload_or_restore(state: &AdminState, files: Vec<ConfigFile>) -> Result<(), Failure> {
    let Err((status, message)) = admin::request(state, Control::Reload).await else {
        return Ok(());
    };
    blocking(move || {
        let files: Vec<&ConfigFile> = files.iter().collect();
        edit::restore(&files)
            .map_err(|err| internal(format!("the reload failed and {err} was not put back")))
    })
    .await?;
    Err((status, message))
}

/// Writes file `index` with `change` applied. An error leaves it as it was.
fn write(
    main: &Path,
    index: usize,
    revision: Option<&str>,
    target: Target,
    change: impl FnOnce(&mut ConfigFile) -> Result<(), Failure>,
) -> Result<ConfigFile, Failure> {
    let paths: Vec<PathBuf> = match target {
        Target::Edit => paths(main).map_err(internal)?,
        Target::Repair => paths_to_repair(main).map_err(internal)?.0,
    };
    let path: &Path = paths.get(index).ok_or_else(|| no_file(index))?;
    let mut file: ConfigFile = match target {
        Target::Edit => open(path)?,
        Target::Repair => ConfigFile::open_to_replace(path).map_err(internal)?,
    };
    let stored: String = self::revision(file.original().unwrap_or_default());
    if revision.is_some_and(|revision| revision != stored) {
        return Err((StatusCode::CONFLICT, String::from(FILE_CHANGED)));
    }
    change(&mut file)?;
    match edit::try_save_all(&[&file], main) {
        Ok(_) => Ok(file),
        Err(SaveError::Invalid(message)) => Err(bad_request(message)),
        Err(SaveError::Io(message)) => Err(internal(message)),
    }
}
