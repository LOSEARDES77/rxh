//! Static file server: streaming, ranges, conditional requests, precompressed
//! files and a directory listing page.

use std::ffi::OsString;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::{Method, StatusCode};
use rxh_core::config::{Encoding, FileServer};
use rxh_core::matcher::PathPattern;
use rxh_core::path::{Case, canonical_path, canonical_prefix, strip_prefix};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::http::body::{self, ReaderBody};
use crate::http::encode;
use crate::http::response::{self, BoxResponse};

const FILE_EXPLORER_TEMPLATE: &str = include_str!("../assets/file_explorer.html");

/// Compiled settings of a `serve` action.
#[derive(Debug)]
pub(crate) struct Files {
    root: String,
    browse: bool,
    index: Vec<String>,
    hide: Vec<PathPattern>,
    dotfiles: bool,
    try_files: Vec<String>,
    precompressed: Vec<Encoding>,
}

/// What a `Range` header asks for.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// Serve the whole file.
    Full,
    /// Serve bytes `start..=end`.
    Partial(u64, u64),
    /// Nothing of the file is in range.
    Unsatisfiable,
}

impl Files {
    pub(crate) fn new(config: &FileServer) -> Self {
        Self {
            root: config.root.clone(),
            browse: config.browse,
            index: config.index.clone(),
            hide: config
                .hide
                .iter()
                .filter_map(|pattern| PathPattern::new(&format!("/{pattern}")).ok())
                .collect(),
            dotfiles: config.dotfiles,
            try_files: config.try_files.clone(),
            precompressed: config.precompressed.clone(),
        }
    }

    /// Returns true if `name`, a component of a path, matches a `hide` entry
    /// or is a dotfile.
    fn hidden(&self, name: &str) -> bool {
        let is_dotfile = name.starts_with('.') && ![".", "..", ".well-known"].contains(&name);
        if is_dotfile && !self.dotfiles {
            return true;
        }
        let name = format!("/{name}");
        self.hide.iter().any(|pattern| pattern.matches(&name))
    }

    fn hidden_path(&self, path: &Path) -> bool {
        path.components()
            .any(|part| self.hidden(&part.as_os_str().to_string_lossy()))
    }

    /// Whether `found`, a canonical path, is under `root` and not hidden: a
    /// symlink uncovers nothing. The names Kubernetes gives to the versions
    /// of a mounted volume (`..data`) are let through, its files are links
    /// into them.
    fn is_shown(&self, root: &Path, found: &Path) -> bool {
        found.strip_prefix(root).is_ok_and(|inside| {
            inside.components().all(|part| {
                let name = part.as_os_str().to_string_lossy();
                name.starts_with("..") || !self.hidden(&name)
            })
        })
    }

    /// The file or directory `path` leads to from `directory`, which is under
    /// `root`, both canonical. `None` if it does not exist, is hidden or is
    /// outside `root`.
    fn find(&self, root: &Path, directory: &Path, path: &Path) -> Option<PathBuf> {
        if self.hidden_path(path) {
            return None;
        }
        let found = directory.join(path).canonicalize().ok()?;
        self.is_shown(root, &found).then_some(found)
    }

    /// The first of `try_files` that exists for `path`, relative to the root,
    /// and whether it is made from `path`.
    fn try_files(&self, root: &Path, path: &str) -> Option<(PathBuf, bool)> {
        self.try_files.iter().find_map(|entry| {
            let suffix = entry.strip_prefix("{path}");
            let candidate = match suffix {
                Some(suffix) => format!("{path}{suffix}"),
                None => entry.clone(),
            };
            let candidate = candidate.trim_start_matches('/');
            let is_directory = candidate.is_empty() || candidate.ends_with('/');
            let found = self.find(root, root, Path::new(candidate))?;
            (found.is_dir() == is_directory).then_some((found, suffix.is_some()))
        })
    }

    /// Answers a `GET` or `HEAD` for `path` (the request path, starting with
    /// "/") with a file or a directory listing found under the root, or a 404.
    /// `slashed` is asked for the location of a directory with its final
    /// slash, `None` if the client asked for it that way.
    pub(crate) async fn transfer(
        &self,
        method: &Method,
        headers: &HeaderMap,
        path: &str,
        mount_uri: &str,
        case: Case,
        slashed: impl Fn() -> Option<String>,
    ) -> BoxResponse {
        let mount_uri = normalize_mount_uri(mount_uri);
        if method != Method::GET && method != Method::HEAD {
            let mut response = response::plain(
                StatusCode::METHOD_NOT_ALLOWED,
                "HTTP 405 METHOD NOT ALLOWED\n",
            );
            response
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return response;
        }
        // The form in which the route matched the path.
        let path = canonical_path(path);
        let mount = canonical_prefix(mount_uri.trim_end_matches('/'));
        let Some(relative_path) = strip_prefix(&path, &mount, case) else {
            return response::not_found();
        };
        let relative_path = percent_decode(&relative_path[1..]);
        if relative_path.contains('\0') {
            return response::bad_request();
        }
        // Not left to `try_files`: hidden is 404, not the page of the app.
        if self.hidden_path(Path::new(&relative_path)) {
            return response::not_found();
        }

        let Ok(directory) = Path::new(&self.root).canonicalize() else {
            return response::not_found();
        };
        let found = if self.try_files.is_empty() {
            self.find(&directory, &directory, Path::new(&relative_path))
                .map(|file| (file, true))
        } else {
            self.try_files(&directory, &relative_path)
        };
        let Some((file, is_asked_for)) = found else {
            return response::not_found();
        };

        if file.is_dir() {
            // Relative links of the page start at the last slash.
            let redirect = || {
                slashed()
                    .filter(|_| is_asked_for)
                    .map(|location| response::redirect(StatusCode::PERMANENT_REDIRECT, &location))
            };
            for name in &self.index {
                // Same checks as the requested path: symlinks must not leave the root.
                if let Some(index) = self.find(&directory, &file, Path::new(name))
                    && index.is_file()
                {
                    if let Some(redirect) = redirect() {
                        return redirect;
                    }
                    return self.serve_file(&index, &directory, method, headers).await;
                }
            }
            if !self.browse {
                return response::not_found();
            }
            if let Some(redirect) = redirect() {
                return redirect;
            }
            return self.explorer_html(&directory, &file, &mount_uri).await;
        }

        if !file.is_file() {
            return response::not_found();
        }
        self.serve_file(&file, &directory, method, headers).await
    }

    async fn serve_file(
        &self,
        file: &Path,
        root: &Path,
        method: &Method,
        headers: &HeaderMap,
    ) -> BoxResponse {
        let accepted = encode::accept_encoding(headers);
        let mut served = (file.to_path_buf(), None);
        for encoding in &self.precompressed {
            if !encode::accepts(&accepted, *encoding) {
                continue;
            }
            let mut name: OsString = file.as_os_str().to_owned();
            name.push(match encoding {
                Encoding::Zstd => ".zst",
                Encoding::Br => ".br",
                Encoding::Gzip => ".gz",
            });
            let name = PathBuf::from(name);
            let Ok(sidecar) = name.canonicalize() else {
                continue;
            };
            // `hide` can keep `*.gz` from being asked for by name; a link to
            // something else is checked like any other.
            let is_shown = sidecar == name || self.is_shown(root, &sidecar);
            if is_shown && sidecar.is_file() {
                served = (sidecar, Some(*encoding));
                break;
            }
        }
        let (path, encoding) = served;

        let Ok(mut opened) = File::open(&path).await else {
            return response::not_found();
        };
        let Ok(metadata) = opened.metadata().await else {
            return response::not_found();
        };
        let length = metadata.len();
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let nanos = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        // Strong, as `If-Range` needs: a file changed twice within one tick of
        // the clock of the file system, to the same size, is not told apart.
        let variant = encoding.map_or(String::new(), |encoding| format!("-{}", encoding.token()));
        let etag = format!("\"{length:x}-{nanos:x}{variant}\"");
        let last_modified = httpdate::fmt_http_date(modified);

        let mut builder = response::builder()
            .header(header::CONTENT_TYPE, content_type(file))
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::LAST_MODIFIED, &last_modified)
            .header(header::ETAG, &etag);
        if !self.precompressed.is_empty() {
            builder = builder.header(header::VARY, "Accept-Encoding");
        }
        if let Some(encoding) = encoding {
            builder = builder.header(header::CONTENT_ENCODING, encoding.token());
        }

        if not_modified(headers, Some(&etag), Some(modified)) {
            return builder
                .status(StatusCode::NOT_MODIFIED)
                .body(body::empty())
                .expect("static headers are valid");
        }

        // A validator that does not match the file means the range is stale.
        let if_range_ok = headers
            .get(header::IF_RANGE)
            .is_none_or(|value| *value == last_modified || *value == etag);
        let range = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .filter(|_| if_range_ok)
            .map_or(ByteRange::Full, |value| parse_range(value, length));

        let (status, start, count) = match range {
            ByteRange::Full => (StatusCode::OK, 0, length),
            ByteRange::Partial(start, end) => {
                builder = builder.header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{length}"),
                );
                (StatusCode::PARTIAL_CONTENT, start, end - start + 1)
            }
            ByteRange::Unsatisfiable => {
                return builder
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{length}"))
                    .header(header::CONTENT_LENGTH, 0)
                    .body(body::empty())
                    .expect("static headers are valid");
            }
        };
        builder = builder.status(status).header(header::CONTENT_LENGTH, count);

        let body = if method == Method::HEAD {
            body::empty()
        } else {
            if start > 0 && opened.seek(SeekFrom::Start(start)).await.is_err() {
                return response::not_found();
            }
            http_body_util::BodyExt::boxed(
                ReaderBody::new(opened.take(count)).labeled(path.display().to_string()),
            )
        };
        builder.body(body).expect("static headers are valid")
    }

    async fn explorer_html(&self, root: &Path, dir: &Path, mount_uri: &str) -> BoxResponse {
        let relative = dir
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let mut parent_entry = None;

        if dir != root {
            let mut parent_display = mount_uri.to_string();
            if !relative.is_empty() {
                let parent = relative
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>();
                if parent.len() > 1 {
                    parent_display = join_url(
                        mount_uri,
                        &format!("{}/", parent[..parent.len() - 1].join("/")),
                    );
                }
            }

            parent_entry = Some(format!(
                r#"<li class="file-item"><a href="{}"><svg class="file-icon" viewBox="0 0 20 20"><path d="M2 6a2 2 0 012-2h5l2 2h5a2 2 0 012 2v6a2 2 0 01-2 2H4a2 2 0 01-2-2V6z"/></svg>..</a></li>"#,
                escape_html(&encode_path(&parent_display))
            ));
        }

        let Ok(mut dir_entries) = tokio::fs::read_dir(dir).await else {
            return response::not_found();
        };

        let mut entries = Vec::new();
        while let Ok(Some(entry)) = dir_entries.next_entry().await {
            // Only what asking for it would find.
            let Some(found) = self.find(root, dir, Path::new(&entry.file_name())) else {
                continue;
            };
            let Ok(metadata) = tokio::fs::metadata(found).await else {
                continue;
            };

            let raw_name = entry.file_name().to_string_lossy().to_string();
            let name = escape_html(&raw_name);
            let is_dir = metadata.is_dir();
            let size = if is_dir {
                String::new()
            } else {
                format!("{:.1} KB", metadata.len() as f64 / 1024.0)
            };

            let icon = if is_dir {
                r#"<path d="M2 6a2 2 0 012-2h5l2 2h5a2 2 0 012 2v6a2 2 0 01-2 2H4a2 2 0 01-2-2V6z"/>"#
            } else {
                r#"<path d="M4 4a2 2 0 012-2h4.586A2 2 0 0112 2.586L15.414 6A2 2 0 0116 7.414V16a2 2 0 01-2 2H6a2 2 0 01-2-2V4z"/>"#
            };

            let href = if relative.is_empty() {
                join_url(
                    mount_uri,
                    &format!("{}{}", raw_name, if is_dir { "/" } else { "" }),
                )
            } else {
                join_url(
                    mount_uri,
                    &format!(
                        "{}/{}{}",
                        relative.trim_end_matches('/'),
                        raw_name,
                        if is_dir { "/" } else { "" }
                    ),
                )
            };

            let item = format!(
                r#"<li class="file-item"><a href="{}"><svg class="file-icon" viewBox="0 0 20 20">{}</svg>{}</a><span class="file-info"><span class="file-size">{}</span></span></li>"#,
                escape_html(&encode_path(&href)),
                icon,
                name,
                size
            );
            // Directories first, then by name whatever its case.
            entries.push(((!is_dir, raw_name.to_lowercase(), raw_name), item));
        }
        entries.sort();
        let list: Vec<String> = parent_entry
            .into_iter()
            .chain(entries.into_iter().map(|(_, item)| item))
            .collect();

        let cwd = if relative.is_empty() {
            mount_uri.to_string()
        } else {
            join_url(mount_uri, relative.trim_end_matches('/'))
        };

        let html = FILE_EXPLORER_TEMPLATE
            .replace("{cwd}", &escape_html(&cwd))
            .replace("{home}", mount_uri)
            .replace("{list}", &list.join("\n"));

        response::builder()
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(body::full(html))
            .expect("static headers are valid")
    }
}

/// Evaluates `If-None-Match`, or else `If-Modified-Since`, of a request for
/// a response with this `ETag` and `Last-Modified`.
pub(crate) fn not_modified(
    headers: &HeaderMap,
    etag: Option<&str>,
    modified: Option<SystemTime>,
) -> bool {
    if let Some(value) = headers.get(header::IF_NONE_MATCH) {
        let tag = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
        return value.to_str().is_ok_and(|list| {
            list.split(',')
                .any(|item| item.trim() == "*" || etag.is_some_and(|etag| tag(item) == tag(etag)))
        });
    }
    let Some(modified) = modified else {
        return false;
    };
    let Some(since) = headers
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
    else {
        return false;
    };
    let seconds = |time: SystemTime| time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    seconds(modified) <= seconds(since)
}

/// Parses a single `bytes=` range. Malformed or multiple ranges mean the
/// whole file.
fn parse_range(value: &str, length: u64) -> ByteRange {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return ByteRange::Full;
    };
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    let (first, last) = (first.trim(), last.trim());
    let start: Option<u64> = first.parse().ok();
    let end: Option<u64> = last.parse().ok();
    match (start, end) {
        (Some(start), None) if last.is_empty() => {
            if start >= length {
                ByteRange::Unsatisfiable
            } else {
                ByteRange::Partial(start, length - 1)
            }
        }
        (Some(start), Some(end)) if start <= end => {
            if start >= length {
                ByteRange::Unsatisfiable
            } else {
                ByteRange::Partial(start, end.min(length - 1))
            }
        }
        (None, Some(suffix)) if first.is_empty() => {
            if suffix == 0 || length == 0 {
                ByteRange::Unsatisfiable
            } else {
                ByteRange::Partial(length.saturating_sub(suffix), length - 1)
            }
        }
        _ => ByteRange::Full,
    }
}

/// Percent-encodes everything in a URL path except unreserved characters and `/`.
fn encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Decodes `%XX` escapes. Invalid escapes stay as they are. Shared with
/// the admin API's path segments.
pub(crate) fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                at += 3;
            }
            None => {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub(crate) fn content_type(path: &Path) -> &'static str {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("txt");
    match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "yaml" | "yml" => "application/yaml",
        "xml" => "application/xml",
        "txt" | "md" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        _ => "application/octet-stream",
    }
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn normalize_mount_uri(uri: &str) -> String {
    let mut uri = if uri.trim().is_empty() {
        String::from("/")
    } else if uri.starts_with('/') {
        uri.to_string()
    } else {
        format!("/{uri}")
    };

    if uri != "/" {
        uri = uri.trim_end_matches('/').to_string();
    }

    uri
}

fn join_url(base: &str, suffix: &str) -> String {
    if base == "/" {
        if suffix.is_empty() {
            String::from("/")
        } else {
            format!("/{}", suffix.trim_start_matches('/'))
        }
    } else if suffix.is_empty() {
        base.to_string()
    } else {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            suffix.trim_start_matches('/')
        )
    }
}
