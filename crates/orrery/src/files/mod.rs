//! Files in the `config`, `logs`, and `gcodes` roots, after Moonraker's `file_manager.py`, and
//! the `server.files.*` endpoints.
//!
//! orrery sees the changes made through its own API, and [`watch`] sees the ones made to the
//! folders directly, with scp or by Klipper. It scans the gcodes folder for metadata when it
//! starts.

pub mod analysis;
mod bgcode;
pub mod http;
pub mod metadata;
pub mod place;
pub mod processors;
mod watch;
pub mod work;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::api::{ApiError, ApiResult, Request, RequestType, Transports, handler, json_handler};
use crate::config::Config;
use crate::database::Database;
use crate::klippy::KlippyState;
use crate::server::{App, Paths};

pub const VALID_GCODE_EXTS: &[&str] = &[".gcode", ".g", ".gco", ".nc"];
/// The store's internal namespace for gcode metadata. Clients can't reach it.
const METADATA_NAMESPACE: &str = "gcode_metadata";

/// The stored metadata's key for why a file's reader couldn't read it. Clients don't get it as
/// metadata; `file_info` says it as the `reason` the file can't be printed.
const READ_ERROR: &str = "_read_error";

/// The stored metadata's key for processors that failed on a file, keyed by processor name.
/// Clients don't see it; automatic background/scan and `start_print` runs skip failed
/// processors until `metascan`, `server.files.process`, or file replacement clears it.
const PROCESSOR_FAILURES: &str = "_processor_failures";

/// What a URL path segment keeps unescaped: RFC 3986's unreserved characters.
const SEGMENT: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// One thing a download of a file can give, named as `content=` names it
/// (docs/design/2026-11-27-file-info.md).
pub struct Stream {
    /// `gcode`, `original`, or `thumbnail`.
    pub kind: &'static str,
    /// The value of `content=`: `gcode`, `original`, or `thumbnail-<width>x<height>`.
    pub name: String,
    /// A thumbnail's file, with its width, height, and size.
    pub thumbnail: Option<(PathBuf, Value, Value, Value)>,
}

/// A file's streams, and whether it can be printed, with the reason when it can't.
pub struct Streams {
    pub printable: bool,
    pub format: Option<String>,
    pub reason: Option<String>,
    pub list: Vec<Stream>,
}

pub struct Root {
    pub name: String,
    pub path: PathBuf,
    pub full_access: bool,
}

pub struct FileManager {
    roots: Vec<Root>,
    /// Paths clients can't write, and can't read either when the flag is false.
    reserved: Vec<(String, PathBuf, bool)>,
    /// Gcode metadata by path in the gcodes root. A copy of what the store holds.
    metadata: Mutex<BTreeMap<String, StoredMetadata>>,
    /// Held during each file operation, as Moonraker's `sync_lock` is.
    op_lock: tokio::sync::Mutex<()>,
    /// Metadata is parsed one file at a time per relative path, so slow processors don't block other files.
    parse_locks: PathLocks,
    pub max_upload_size: usize,
    /// Uploads that ask to print go into the job queue when the print can't start.
    pub queue_gcodes: bool,
    /// `file_system_observer`: `inotify` watches the roots, `none` doesn't.
    observer: String,
    observer_warnings: bool,
    /// Paths the API is changing, for the watcher to leave out.
    own_changes: Mutex<Vec<watch::OwnChange>>,
    next_own_change: AtomicU64,
    /// `[processor.<name>]`: format converters, gcode transformers, and metadata enrichers.
    pub processors: processors::Processors,
    processor_queue: Mutex<ProcessorQueueState>,
    processor_notify: tokio::sync::Notify,
}

#[derive(Debug, Clone)]
struct ProcessJob {
    rel: String,
    explicit: bool,
    force: bool,
    processors: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct ActiveProcessor {
    filename: String,
    processor: String,
}

#[derive(Debug, Default)]
struct ProcessorQueueState {
    active: Option<ActiveProcessor>,
    pending: VecDeque<ProcessJob>,
}

#[derive(Default)]
struct PathLocks(Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>);

impl PathLocks {
    async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut map = self.0.lock().expect("path locks");
            map.retain(|_, w| w.strong_count() > 0);
            if let Some(m) = map.get(key).and_then(Weak::upgrade) {
                m
            } else {
                let m = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key.to_owned(), Arc::downgrade(&m));
                m
            }
        };
        mutex.lock_owned().await
    }
}

/// The file extension, lowercase and with its dot, as Python's `os.path.splitext` gives it.
pub fn extension(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.trim_start_matches('.').rfind('.') {
        Some(i) => base[i + (base.len() - base.trim_start_matches('.').len())..].to_lowercase(),
        None => String::new(),
    }
}

pub fn is_gcode(name: &str) -> bool {
    VALID_GCODE_EXTS.contains(&extension(name).as_str())
}

/// Collapses `.` and `..` without touching the disk, as Python's `os.path.normpath` does.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(c),
            },
            other => out.push(other),
        }
    }
    out.iter().collect()
}

/// Resolves symlinks in the part of `path` that exists, as `pathlib.Path.resolve()` does.
fn resolve(path: &Path) -> PathBuf {
    let path = normalize(path);
    let mut existing = path.as_path();
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return rest.iter().rev().fold(real, |p: PathBuf, c| p.join(c));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return path,
        }
    }
}

fn mtime(meta: &std::fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or_default()
}

fn io_error(e: io::Error) -> ApiError {
    ApiError::bad_request(e.to_string())
}

impl FileManager {
    pub fn new(config: &Config, paths: &Paths, presets: &crate::presets::Presets) -> Result<Self> {
        let section = config.section("file_manager");
        let config_write = section.get_bool("enable_config_write_access", true)?;
        let queue_gcodes = section.get_bool("queue_gcode_uploads", false)?;
        section.get_bool("check_klipper_config_path", true)?;
        let observer = section.get_str("file_system_observer", "inotify").to_lowercase();
        let observer_warnings = section.get_bool("enable_observer_warnings", true)?;
        drop(section);
        let max_upload_size = config.section("server").get_int("max_upload_size", 1024)?.max(1) as usize * 1024 * 1024;
        let mut roots = Vec::new();
        for (name, full_access) in [("config", config_write), ("logs", false), ("gcodes", true)] {
            let path = paths.data.join(name);
            if !path.exists() {
                let _ = std::fs::create_dir(&path);
            }
            let path = path.canonicalize().unwrap_or(path);
            roots.push(Root { name: name.into(), path, full_access });
        }
        let reserved = [
            ("database", paths.database_dir(), false),
            ("certs", paths.data.join("certs"), false),
            ("systemd", paths.data.join("systemd"), false),
            ("backup", paths.data.join("backup"), false),
            ("secrets", paths.data.join("moonraker.secrets"), false),
            ("allowed_services", paths.data.join("moonraker.asvc"), false),
            // Klipper prints from it; clients reach its files only through the files they're for.
            ("gcode_cache", paths.gcodes_dir().join(processors::CACHE_DIR), false),
        ]
        .into_iter()
        .map(|(n, p, r)| (n.to_owned(), resolve(&p), r))
        .collect();
        let processors = processors::Processors::new(config, presets)?;
        work::clean(&paths.data);
        Ok(Self {
            roots,
            reserved,
            metadata: Mutex::new(BTreeMap::new()),
            op_lock: tokio::sync::Mutex::new(()),
            parse_locks: PathLocks::default(),
            max_upload_size,
            queue_gcodes,
            observer,
            observer_warnings,
            own_changes: Mutex::new(Vec::new()),
            next_own_change: AtomicU64::new(0),
            processors,
            processor_queue: Mutex::new(ProcessorQueueState::default()),
            processor_notify: tokio::sync::Notify::new(),
        })
    }

    fn enqueue_process_job(&self, job: ProcessJob) -> bool {
        let mut q = self.processor_queue.lock().expect("processor queue lock");
        if let Some(existing) = q.pending.iter_mut().find(|j| j.rel == job.rel) {
            if job.explicit && !existing.explicit {
                *existing = job;
                self.processor_notify.notify_one();
                return true;
            }
            if job.force && !existing.force {
                existing.force = true;
            }
            return false;
        }
        q.pending.push_back(job);
        drop(q);
        self.processor_notify.notify_one();
        true
    }

    fn set_active_processor(&self, active: Option<ActiveProcessor>) {
        self.processor_queue.lock().expect("processor queue lock").active = active;
    }

    fn enqueue_upload_processors(&self, rel: &str) {
        if !self.processors.has_upload() {
            return;
        }
        let Some(md) = self.stored_metadata(rel) else { return };
        if md.contains_key(READ_ERROR) {
            return;
        }
        let done: Vec<&str> = md
            .get("file_processors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let failed = md.get(PROCESSOR_FAILURES).and_then(Value::as_object);
        if self.processors.iter().any(|p| {
            self.processors.applies_to(p, rel)
                && p.priority >= 0
                && p.postprocess.runs_on_upload()
                && !done.contains(&p.name.as_str())
                && !failed.is_some_and(|f| f.contains_key(&p.name))
        }) {
            self.enqueue_process_job(ProcessJob {
                rel: rel.to_owned(),
                explicit: false,
                force: false,
                processors: None,
            });
        }
    }

    /// Whether a file in the gcodes folder can be printed: gcode, or a format handled by a processor.
    pub fn is_printable(&self, name: &str) -> bool {
        is_gcode(name) || self.processors.for_path(name).is_some()
    }

    /// Where the gcode a processor made for `rel` is kept, for Klipper to print.
    pub fn cache_path(&self, rel: &str) -> PathBuf {
        self.gcodes_dir().join(processors::cache_name(rel))
    }

    pub fn root_names(&self) -> Vec<&str> {
        self.roots.iter().map(|r| r.name.as_str()).collect()
    }

    pub fn root(&self, name: &str) -> Option<&Root> {
        self.roots.iter().find(|r| r.name == name)
    }

    fn root_path(&self, name: &str) -> Result<&Path, ApiError> {
        self.root(name).map(|r| r.path.as_path()).ok_or_else(|| ApiError::bad_request(format!("Unknown root {name}")))
    }

    pub fn full_access(&self, name: &str) -> bool {
        self.root(name).is_some_and(|r| r.full_access)
    }

    pub fn gcodes_dir(&self) -> &Path {
        &self.root("gcodes").expect("gcodes is always registered").path
    }

    /// Splits a request path like `gcodes/sub/a.gcode` into its root and the path on disk.
    pub fn convert_request_path(&self, request: &str) -> Result<(String, PathBuf), ApiError> {
        let norm = normalize(Path::new(request));
        let norm = norm.to_string_lossy();
        let mut parts = norm.trim_matches('/').splitn(2, '/');
        let root = parts.next().unwrap_or_default().to_owned();
        let root_path = self.root(&root).ok_or_else(|| ApiError::bad_request(format!("Invalid root path ({root})")))?;
        let mut dest = root_path.path.clone();
        if let Some(rest) = parts.next() {
            dest = normalize(&dest.join(rest));
            if !dest.starts_with(&root_path.path) {
                return Err(ApiError::bad_request(format!(
                    "Invalid path request, '{request}'' is outside root '{root}'"
                )));
            }
        }
        Ok((root, dest))
    }

    /// The path relative to a root, or an empty string if it isn't inside the root.
    pub fn relative_path(&self, root: &str, full: &Path) -> String {
        let Some(r) = self.root(root) else { return String::new() };
        match full.strip_prefix(&r.path) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => rel.to_string_lossy().into_owned(),
            Err(_) => String::new(),
        }
    }

    /// Whether `path` is inside a reserved path that forbids this access.
    fn is_reserved(&self, path: &Path, need_write: bool) -> Option<String> {
        self.is_reserved_real(&resolve(path), need_write)
    }

    /// [`is_reserved`](Self::is_reserved) for a path that's already resolved.
    fn is_reserved_real(&self, real: &Path, need_write: bool) -> Option<String> {
        if real.components().any(|c| c.as_os_str() == ".git") {
            return Some("Access to .git folders is forbidden".into());
        }
        for (name, res, can_read) in &self.reserved {
            if real.starts_with(res) && (need_write || !can_read) {
                let file = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                return Some(format!("Access to file {file} forbidden by reserved path '{name}'"));
            }
        }
        None
    }

    pub fn check_reserved(&self, path: &Path, need_write: bool) -> Result<(), ApiError> {
        match self.is_reserved(path, need_write) {
            Some(msg) => Err(ApiError::new(403, msg)),
            None => Ok(()),
        }
    }

    /// `modified`, `size`, and `permissions` for a file or folder.
    pub fn path_info(&self, path: &Path, root: &str) -> io::Result<Map<String, Value>> {
        let meta = std::fs::metadata(path)?;
        let is_link = path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink());
        Ok(self.info_from(&meta, &resolve(path), is_link, root))
    }

    /// [`path_info`](Self::path_info) from what the caller already has: the path's metadata,
    /// its resolved path, and whether it's a symlink.
    fn info_from(&self, meta: &std::fs::Metadata, real: &Path, is_link: bool, root: &str) -> Map<String, Value> {
        let permissions = if real.components().any(|c| c.as_os_str() == ".git") {
            ""
        } else {
            let is_link_file = is_link && meta.is_file();
            let mut p = if !self.full_access(root) || is_link_file { "r" } else { "rw" };
            for (_, res, can_read) in &self.reserved {
                if real.starts_with(res) {
                    if !can_read {
                        p = "";
                        break;
                    }
                    p = "r";
                }
            }
            p
        };
        let mut info = Map::new();
        info.insert("modified".into(), json!(mtime(meta)));
        info.insert("size".into(), json!(meta.len()));
        info.insert("permissions".into(), json!(permissions));
        info
    }

    fn path_info_or_empty(&self, path: &Path, root: &str) -> Map<String, Value> {
        self.path_info(path, root).unwrap_or_else(|_| {
            let mut m = Map::new();
            m.insert("modified".into(), json!(0));
            m.insert("size".into(), json!(0));
            m.insert("permissions".into(), json!(""));
            m
        })
    }

    /// Refuses to change a file that's printing, or a folder that holds it. Returns whether
    /// no print is running.
    pub fn operation_check(&self, app: &App, path: &Path) -> Result<bool, ApiError> {
        if self.relative_path("gcodes", path).is_empty() {
            return Ok(true);
        }
        let stats = app.job_state.last_stats();
        let loaded = stats.get("filename").and_then(Value::as_str).unwrap_or_default();
        let state = stats.get("state").and_then(Value::as_str).unwrap_or_default();
        let printing = app.klippy.state().0 == KlippyState::Ready && matches!(state, "printing" | "paused");
        if !loaded.is_empty() && printing {
            let full = self.gcodes_dir().join(loaded);
            let in_use = if path.is_dir() { full.starts_with(path) } else { full == path };
            if in_use {
                return Err(ApiError::new(403, "File currently in use"));
            }
        }
        Ok(!printing)
    }

    // *** Metadata ***

    pub fn get_metadata(&self, rel: &str) -> Option<Map<String, Value>> {
        self.stored_metadata(rel).map(client_metadata)
    }

    /// The stored metadata as it's kept, with Orrery's own keys, such as [`READ_ERROR`].
    fn stored_metadata(&self, rel: &str) -> Option<Map<String, Value>> {
        self.metadata.lock().expect("metadata lock").get(rel).map(StoredMetadata::parse)
    }

    /// The stored metadata's fields that [`content_streams`](Self::content_streams) reads, the
    /// thumbnails and [`READ_ERROR`], without parsing the rest. Fluidd asks for the job of
    /// each file it lists, each with its `file_info`, and parsing whole records was half of
    /// that work (2026-11-28).
    fn stream_metadata(&self, rel: &str) -> Option<Map<String, Value>> {
        self.metadata.lock().expect("metadata lock").get(rel).map(StoredMetadata::stream_fields)
    }

    /// What a download of `rel` in `root` can give, from what's known already: the readers
    /// and the stored metadata. The file isn't read.
    pub fn content_streams(&self, root: &str, rel: &str) -> Streams {
        let stored = if root == "gcodes" { self.stream_metadata(rel) } else { None };
        self.content_streams_with(root, rel, stored.as_ref())
    }

    /// [`content_streams`](Self::content_streams) from stored metadata the caller has already
    /// read, so a listing reads each file's once.
    fn content_streams_with(&self, root: &str, rel: &str, stored: Option<&Map<String, Value>>) -> Streams {
        // A format processor first: `.ufp` is in Moonraker's gcode extensions, and is the ufp processor's.
        let format = if root != "gcodes" {
            None
        } else if let Some(p) = self.processors.for_path(rel) {
            Some(p.name.clone())
        } else {
            is_gcode(rel).then(|| "gcode".to_owned())
        };
        let reason = format
            .as_deref()
            .filter(|f| *f != "gcode")
            .and_then(|_| stored?.get(READ_ERROR)?.as_str().map(str::to_owned));
        let printable = format.is_some() && reason.is_none();
        let mut list = Vec::new();
        if printable {
            list.push(Stream { kind: "gcode", name: "gcode".into(), thumbnail: None });
        }
        list.push(Stream { kind: "original", name: "original".into(), thumbnail: None });
        if root == "gcodes"
            && let Some(md) = stored
        {
            let folder = self.gcodes_dir().join(rel);
            let folder = folder.parent().unwrap_or(self.gcodes_dir()).to_path_buf();
            for t in md.get("thumbnails").and_then(Value::as_array).into_iter().flatten() {
                let (Some(w), Some(h), Some(path)) =
                    (t.get("width"), t.get("height"), t.get("relative_path").and_then(Value::as_str))
                else {
                    continue;
                };
                let name = format!("thumbnail-{w}x{h}");
                // Two of one size, such as a PNG and a JPEG: the first is the one.
                if list.iter().any(|s| s.name == name) {
                    continue;
                }
                let size = t.get("size").cloned().unwrap_or(Value::Null);
                list.push(Stream {
                    kind: "thumbnail",
                    name,
                    thumbnail: Some((folder.join(path), w.clone(), h.clone(), size)),
                });
            }
        }
        Streams { printable, format, reason, list }
    }

    /// `file_info` for a file: whether it can be printed, as which format, its URL, a reference
    /// to resolve against the API's base URL, and its streams, each with a URL to resolve against
    /// the file's (docs/design/2026-11-27-file-info.md).
    pub fn file_info(&self, root: &str, rel: &str) -> Value {
        let stored = if root == "gcodes" { self.stream_metadata(rel) } else { None };
        self.file_info_with(root, rel, stored.as_ref())
    }

    /// [`file_info`](Self::file_info) from stored metadata the caller has already read.
    fn file_info_with(&self, root: &str, rel: &str, stored: Option<&Map<String, Value>>) -> Value {
        let streams = self.content_streams_with(root, rel, stored);
        let path: Vec<String> = std::iter::once(root)
            .chain(rel.split('/'))
            .map(|s| percent_encoding::utf8_percent_encode(s, SEGMENT).to_string())
            .collect();
        let base = format!("server/files/{}", path.join("/"));
        let content: Vec<Value> = streams
            .list
            .iter()
            .map(|s| {
                let mut m = Map::new();
                m.insert("kind".into(), json!(s.kind));
                m.insert("name".into(), json!(s.name));
                if let Some((_, w, h, size)) = &s.thumbnail {
                    m.insert("width".into(), w.clone());
                    m.insert("height".into(), h.clone());
                    m.insert("size".into(), size.clone());
                }
                m.insert("url".into(), json!(format!("?content={}", s.name)));
                Value::Object(m)
            })
            .collect();
        let mut info = Map::new();
        info.insert("printable".into(), json!(streams.printable));
        if let Some(reason) = streams.reason {
            info.insert("reason".into(), json!(reason));
        }
        if let Some(format) = streams.format {
            info.insert("format".into(), json!(format));
        }
        info.insert("url".into(), json!(base));
        info.insert("content".into(), Value::Array(content));
        Value::Object(info)
    }

    /// `file_info` for each file in the gcodes folder that `names` names, once each, keyed by
    /// the name: for a list that names files, such as history or the job queue, where one file
    /// can be named many times. A file that isn't there gets only `printable: false`.
    pub fn file_info_map<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Value {
        let mut map = Map::new();
        for name in names {
            if map.contains_key(name) {
                continue;
            }
            let info = if self.gcodes_dir().join(name).is_file() {
                self.file_info("gcodes", name)
            } else {
                json!({"printable": false, "reason": "the file doesn't exist any more"})
            };
            map.insert(name.to_owned(), info);
        }
        Value::Object(map)
    }

    /// Adds `file_info`, a [`file_info_map`](Self::file_info_map), to `result` for the files
    /// its list `key` names by their `filename`.
    pub fn add_file_info(&self, result: &mut Value, key: &str) {
        let names: Vec<String> = result[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|j| j.get("filename").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if let Value::Object(m) = result {
            m.insert("file_info".into(), self.file_info_map(names.iter().map(String::as_str)));
        }
    }

    /// Records the latest job for a file, as Moonraker's history does with `print_start_time`
    /// and `job_id`. Files without metadata are left alone.
    pub fn set_job_info(&self, db: &Database, rel: &str, start_time: f64, job_id: &str) {
        let Some(mut md) = self.get_metadata(rel) else { return };
        md.insert("print_start_time".into(), json!(start_time));
        md.insert("job_id".into(), json!(job_id));
        self.store_metadata(db, rel, md);
    }

    fn store_metadata(&self, db: &Database, rel: &str, md: Map<String, Value>) {
        let stored = StoredMetadata::new(&md);
        let text = serde_json::to_string(&md).expect("a JSON map serializes");
        if let Err(e) = db.local_put_text(METADATA_NAMESPACE, rel, &text) {
            tracing::warn!("Can't store metadata for {rel}: {e:#}");
        }
        self.metadata.lock().expect("metadata lock").insert(rel.to_owned(), stored);
    }

    fn forget_metadata(&self, db: &Database, rels: &[String]) {
        if let Err(e) = db.local_delete(METADATA_NAMESPACE, rels) {
            tracing::warn!("Can't remove metadata: {e:#}");
        }
    }

    /// Whether the stored metadata still matches the file's size and modified time.
    fn has_valid_metadata(&self, rel: &str, info: &Map<String, Value>) -> bool {
        self.metadata.lock().expect("metadata lock").get(rel).is_some_and(|md| {
            let stamp = md.stamp();
            stamp.size.as_ref() == info.get("size") && stamp.modified.as_ref() == info.get("modified")
        })
    }

    /// Removes what was made from each file: its thumbnails, and its cached gcode.
    fn remove_thumbs(&self, records: &[(String, Map<String, Value>)]) {
        for (rel, md) in records {
            let _ = std::fs::remove_file(self.cache_path(rel));
            let dir = self.gcodes_dir().join(rel);
            let dir = dir.parent().unwrap_or(self.gcodes_dir());
            for thumb in md.get("thumbnails").and_then(Value::as_array).into_iter().flatten() {
                if let Some(p) = thumb.get("relative_path").and_then(Value::as_str) {
                    let _ = std::fs::remove_file(dir.join(p));
                }
            }
        }
    }

    fn remove_file_metadata(&self, db: &Database, rel: &str) {
        let removed = self.metadata.lock().expect("metadata lock").remove(rel);
        if let Some(md) = removed {
            self.forget_metadata(db, &[rel.to_owned()]);
            self.remove_thumbs(&[(rel.to_owned(), md.parse())]);
        }
    }

    fn remove_directory_metadata(&self, db: &Database, dir: &str) {
        let prefix = if dir.ends_with('/') { dir.to_owned() } else { format!("{dir}/") };
        let removed: Vec<(String, StoredMetadata)> = {
            let mut md = self.metadata.lock().expect("metadata lock");
            let keys: Vec<String> = md.keys().filter(|k| k.starts_with(&prefix)).cloned().collect();
            keys.into_iter().filter_map(|k| md.remove(&k).map(|v| (k, v))).collect()
        };
        if !removed.is_empty() {
            let keys: Vec<String> = removed.iter().map(|(k, _)| k.clone()).collect();
            self.forget_metadata(db, &keys);
            let removed: Vec<(String, Map<String, Value>)> = removed.into_iter().map(|(k, v)| (k, v.parse())).collect();
            self.remove_thumbs(&removed);
        }
    }

    fn move_directory_metadata(&self, db: &Database, prev: &str, new: &str) {
        let prefix = if prev.ends_with('/') { prev.to_owned() } else { format!("{prev}/") };
        let moved: Vec<(String, String, StoredMetadata)> = {
            let mut md = self.metadata.lock().expect("metadata lock");
            let keys: Vec<String> = md.keys().filter(|k| k.starts_with(&prefix)).cloned().collect();
            keys.into_iter()
                .filter_map(|k| {
                    let v = md.remove(&k)?;
                    let n = Path::new(new).join(&k[prefix.len()..]).to_string_lossy().into_owned();
                    md.insert(n.clone(), v.clone());
                    Some((k, n, v))
                })
                .collect()
        };
        let prev_cache = self.gcodes_dir().join(processors::CACHE_DIR).join(prev);
        let new_cache = self.gcodes_dir().join(processors::CACHE_DIR).join(new);
        let _ = std::fs::remove_dir_all(&new_cache);
        if prev_cache.exists() {
            if let Some(parent) = new_cache.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = move_path(&prev_cache, &new_cache) {
                tracing::info!(
                    "Error moving cached gcode dir from {} to {}: {e}",
                    prev_cache.display(),
                    new_cache.display()
                );
            }
        }
        if !moved.is_empty() {
            self.forget_metadata(db, &moved.iter().map(|m| m.0.clone()).collect::<Vec<_>>());
            for (_, n, v) in moved {
                let _ = db.local_put_text(METADATA_NAMESPACE, &n, &v.text());
            }
        }
    }

    /// Moves a file's metadata and thumbnails. Returns false if it had none, so the new file
    /// needs a scan.
    fn move_file_metadata(&self, db: &Database, prev: &str, new: &str) -> bool {
        let md = self.metadata.lock().expect("metadata lock").remove(prev);
        let Some(md) = md.map(|md| md.parse()) else {
            // A move over an existing file needs a rescan, so its old metadata goes.
            if self.metadata.lock().expect("metadata lock").remove(new).is_some() {
                self.forget_metadata(db, &[new.to_owned()]);
            }
            let _ = std::fs::remove_file(self.cache_path(new));
            return false;
        };
        self.forget_metadata(db, &[prev.to_owned()]);
        let prev_cache = self.cache_path(prev);
        let new_cache = self.cache_path(new);
        if prev_cache.is_file() {
            if let Some(parent) = new_cache.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = move_path(&prev_cache, &new_cache) {
                tracing::info!(
                    "Error moving cached gcode from {} to {}: {e}",
                    prev_cache.display(),
                    new_cache.display()
                );
            }
        } else {
            let _ = std::fs::remove_file(&new_cache);
        }
        let gc = self.gcodes_dir();
        let prev_dir = gc.join(prev).parent().map(Path::to_path_buf).unwrap_or_else(|| gc.to_path_buf());
        let new_dir = gc.join(new).parent().map(Path::to_path_buf).unwrap_or_else(|| gc.to_path_buf());
        for thumb in md.get("thumbnails").and_then(Value::as_array).into_iter().flatten() {
            let Some(p) = thumb.get("relative_path").and_then(Value::as_str) else { continue };
            let from = prev_dir.join(p);
            if !from.is_file() {
                continue;
            }
            let to = new_dir.join(p);
            if let Some(parent) = to.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = move_path(&from, &to) {
                tracing::info!("Error moving thumb from {} to {}: {e}", from.display(), to.display());
            }
        }
        self.store_metadata(db, new, md);
        true
    }
}

/// One file's metadata, kept as JSON text: as `serde_json` values, bluev2's 749 files took
/// 7.9 MB, and as text under 1 MB (2026-11-22). Each read parses a copy, as reads returned a
/// copy before.
///
/// The text is the part clients see, so a listing copies it into its answer without parsing
/// it (2026-11-28). The size and modified time, which a listing takes from the file, and
/// Orrery's own keys, which start with `_`, are kept apart. The store holds the whole record.
#[derive(Clone)]
struct StoredMetadata {
    size: Option<Value>,
    modified: Option<Value>,
    /// The other keys clients see, as a JSON object.
    client: Box<str>,
    /// Orrery's own keys, such as [`READ_ERROR`], as a JSON object, if there are any.
    internal: Option<Box<str>>,
}

/// The fields that tell whether stored metadata is still current.
struct Stamp {
    size: Option<Value>,
    modified: Option<Value>,
}

/// Some of a map's entries, serialized as a JSON object without copying them.
struct Entries<'a>(Vec<(&'a String, &'a Value)>);

impl serde::Serialize for Entries<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().copied())
    }
}

impl StoredMetadata {
    fn new(md: &Map<String, Value>) -> Self {
        let (mut client, mut internal) = (Vec::new(), Vec::new());
        for (k, v) in md {
            match k.as_str() {
                "size" | "modified" => {}
                _ if k.starts_with('_') => internal.push((k, v)),
                _ => client.push((k, v)),
            }
        }
        let text = |e: Vec<_>| serde_json::to_string(&Entries(e)).expect("a JSON map serializes").into_boxed_str();
        Self {
            size: md.get("size").cloned(),
            modified: md.get("modified").cloned(),
            client: text(client),
            internal: (!internal.is_empty()).then(|| text(internal)),
        }
    }

    /// The stored text of a whole record, if it's a JSON object.
    fn from_text(text: &str) -> Option<Self> {
        Some(Self::new(&serde_json::from_str(text).ok()?))
    }

    /// The whole record, as the store holds it.
    fn parse(&self) -> Map<String, Value> {
        let mut md = Map::new();
        for (k, v) in [("size", &self.size), ("modified", &self.modified)] {
            if let Some(v) = v {
                md.insert(k.into(), v.clone());
            }
        }
        md.extend(serde_json::from_str::<Map<String, Value>>(&self.client).unwrap_or_default());
        if let Some(internal) = &self.internal {
            md.extend(serde_json::from_str::<Map<String, Value>>(internal).unwrap_or_default());
        }
        md
    }

    /// The whole record's text, for the store.
    fn text(&self) -> String {
        serde_json::to_string(&self.parse()).expect("a JSON map serializes")
    }

    /// The keys clients see, other than the size and modified time, as the inside of a JSON
    /// object: `"a":1,"b":2`, or nothing.
    fn client_entries(&self) -> &str {
        self.client.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or_default()
    }

    /// Only the fields that a file's streams come from: `thumbnails` and [`READ_ERROR`].
    fn stream_fields(&self) -> Map<String, Value> {
        #[derive(serde::Deserialize)]
        struct Thumbnails {
            thumbnails: Option<Value>,
        }
        let mut md = Map::new();
        if let Ok(Thumbnails { thumbnails: Some(t) }) = serde_json::from_str(&self.client) {
            md.insert("thumbnails".into(), t);
        }
        if let Some(internal) = &self.internal
            && let Ok(mut m) = serde_json::from_str::<Map<String, Value>>(internal)
            && let Some(e) = m.remove(READ_ERROR)
        {
            md.insert(READ_ERROR.into(), e);
        }
        md
    }

    fn stamp(&self) -> Stamp {
        Stamp { size: self.size.clone(), modified: self.modified.clone() }
    }
}

/// Moves a file or folder, copying when it has to cross file systems.
fn move_path(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::XDEV.raw_os_error()) => {
            if from.is_dir() {
                copy_tree(from, to)?;
                std::fs::remove_dir_all(from)
            } else {
                copy_file(from, to)?;
                std::fs::remove_file(from)
            }
        }
        other => other,
    }
}

/// Copies a file with its modified time, as Python's `shutil.copy2` does.
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::copy(from, to)?;
    let modified = std::fs::metadata(from)?.modified()?;
    std::fs::File::options().write(true).open(to)?.set_modified(modified)
}

/// Copies a folder into a new one, as Python's `shutil.copytree` does.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else {
            copy_file(&entry.path(), &dest)?;
        }
    }
    Ok(())
}

/// Loads the stored metadata and scans the gcodes folder for files that changed while orrery
/// was stopped.
pub fn start(app: &Arc<App>) {
    let fm = &app.files;
    // As text, so the files' metadata is never all parsed at once.
    match app.database.local_items_text(METADATA_NAMESPACE) {
        Ok(items) => {
            let mut md = fm.metadata.lock().expect("metadata lock");
            for (k, text) in items {
                if let Some(stored) = StoredMetadata::from_text(&text) {
                    md.insert(k, stored);
                }
            }
        }
        Err(e) => tracing::warn!("Can't load gcode metadata: {e:#}"),
    }
    // Prune metadata for files removed while orrery was stopped.
    let gone: Vec<String> = {
        let md = fm.metadata.lock().expect("metadata lock");
        md.keys().filter(|k| !fm.gcodes_dir().join(k).is_file()).cloned().collect()
    };
    if !gone.is_empty() {
        tracing::info!("Pruned metadata for the following:\n{}", gone.join("\n"));
        for k in &gone {
            fm.remove_file_metadata(&app.database, k);
        }
    }
    let app_for_watch = app.clone();
    let app_for_proc = app.clone();
    let app = app.clone();
    tokio::spawn(processor_worker(app_for_proc));
    tokio::spawn(async move {
        let dir = app.files.gcodes_dir().to_path_buf();
        let started = std::time::Instant::now();
        let count = scan_directory_metadata(&app, &dir).await;
        tracing::info!("Checked metadata for {count} gcode files in {:.1?}", started.elapsed());
    });
    watch::start(&app_for_watch);
}

/// Reads a file's metadata unless the stored copy is still current. A file a reader can't
/// read gets only its size and times, and the reason is logged.
pub async fn parse_metadata(app: &Arc<App>, full: &Path) {
    if let Err(e) = read_file(app, full).await {
        tracing::info!("Unable to read {}: {e}", app.files.relative_path("gcodes", full));
    }
}

/// Reads a printable file in the gcodes folder, with its reader if it has one, and the gcode
/// reader, then stores what they found. Returns the reader's reason when the file can't be
/// read, after storing its size and times.
pub(crate) async fn read_file(app: &Arc<App>, full: &Path) -> Result<(), String> {
    let fm = &app.files;
    let rel = fm.relative_path("gcodes", full);
    let Ok(info) = fm.path_info(full, "gcodes") else { return Ok(()) };
    if !fm.is_printable(&rel) || info.get("size").and_then(Value::as_u64) == Some(0) {
        return Ok(());
    }
    let _guard = fm.parse_locks.lock(&rel).await;
    if fm.has_valid_metadata(&rel, &info) {
        fm.enqueue_upload_processors(&rel);
        return Ok(());
    }
    // Drop any stale cached/processed gcode from an earlier version of this file.
    let _ = std::fs::remove_file(fm.cache_path(&rel));
    // The thumbnails go into `.thumbs` next to the file. Moonraker announces them too, but
    // clients hide that folder.
    let folder = full.parent().unwrap_or(full).to_path_buf();
    let thumbs = folder.join(".thumbs");
    let _own = fm.own_change(&[&thumbs]);
    let mut md = Map::new();
    md.insert("size".into(), info.get("size").cloned().unwrap_or(json!(0)));
    md.insert("modified".into(), info.get("modified").cloned().unwrap_or(json!(0)));
    let started = std::time::Instant::now();
    let result = read_and_place(app, full, &rel, &folder).await;
    app.metrics.metadata_reads.observe(started.elapsed());
    let outcome = match result {
        Ok((found, ran)) => {
            md.insert("uuid".into(), json!(uuid::Uuid::new_v4().to_string()));
            md.extend(found);
            md.insert("file_processors".into(), json!(ran));
            Ok(())
        }
        Err(e) => {
            md.insert(READ_ERROR.into(), json!(e));
            Err(e)
        }
    };
    md.insert("print_start_time".into(), Value::Null);
    md.insert("job_id".into(), Value::Null);
    fm.store_metadata(&app.database, &rel, md);
    if outcome.is_ok() {
        fm.enqueue_upload_processors(&rel);
    }
    outcome
}

fn merge_placed_output(
    target: &mut Map<String, Value>,
    done: &mut Vec<String>,
    proc: &processors::Processor,
    mut placed: place::Placed,
) {
    let detected = placed.metadata.remove("file_processors");
    let is_metadata = proc.is_gcode_metadata();
    if is_metadata {
        for (k, v) in placed.metadata {
            target.entry(k).or_insert(v);
        }
        if !placed.thumbnails.is_empty() && !target.contains_key("thumbnails") {
            target.insert("thumbnails".into(), Value::Array(placed.thumbnails));
        }
    } else {
        target.extend(placed.metadata);
        if !placed.thumbnails.is_empty() {
            target.insert("thumbnails".into(), Value::Array(placed.thumbnails));
        }
    }
    if !done.iter().any(|d| d == &proc.name) {
        done.push(proc.name.clone());
    }
    if is_metadata && let Some(Value::Array(items)) = detected {
        for item in items {
            if let Some(name) = item.as_str()
                && !done.iter().any(|d| d == name)
            {
                done.push(name.to_owned());
            }
        }
    }
}

/// Runs all synchronous (`priority < 0`) upload processors for `rel` in priority order, placing
/// what they made. Format processors run before G-code processors, and `gcode_metadata` fills in
/// any fields or thumbnails not already provided by an earlier processor.
async fn read_and_place(
    app: &Arc<App>,
    full: &Path,
    rel: &str,
    folder: &Path,
) -> Result<(Map<String, Value>, Vec<String>), String> {
    let fm = &app.files;
    let format_proc = fm.processors.for_path(rel).cloned();
    let name = |p: Option<&std::ffi::OsStr>| p.map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A gcode file's thumbnails are named as Moonraker names them, `cube-32x32.png`. Another
    // format's keep its extension, `cube.ufp-32x32.png`, so the two don't meet.
    let base = if format_proc.is_some() { name(full.file_name()) } else { name(full.file_stem()) };
    let cache = fm.cache_path(rel);
    let mut to_run: Vec<processors::Processor> = fm
        .processors
        .iter()
        .filter(|p| fm.processors.applies_to(p, rel) && p.priority < 0 && p.postprocess.runs_on_upload())
        .cloned()
        .collect();
    // Format processors must run before G-code processors so `.cache/<rel>.gcode` exists.
    to_run.sort_by_key(|p| p.extension.is_none());

    let mut found = Map::new();
    let mut ran = Vec::new();
    for proc in to_run {
        if proc.extension.is_none() && format_proc.is_some() && !cache.is_file() {
            continue;
        }
        let current_input =
            if proc.extension.is_none() && cache.is_file() { cache.clone() } else { full.to_path_buf() };
        let work = work::WorkDir::new(&app.paths.data).map_err(|e| format!("can't make a work folder: {e}"))?;
        let output = proc.process(&current_input, &work, &app.paths.data).await?;
        let placed = place::place(output, &work.dir, Some(&cache), folder, &base)?;
        merge_placed_output(&mut found, &mut ran, &proc, placed);
    }
    Ok((found, ran))
}

/// The gcode Klipper prints for a file in the gcodes folder: its cached gcode (from a processor)
/// if present, or for a format handled by a processor, its cached gcode made again if it's gone,
/// or otherwise the file itself.
pub async fn printable_gcode(app: &Arc<App>, rel: &str) -> Result<PathBuf, String> {
    let fm = &app.files;
    let cache = fm.cache_path(rel);
    if cache.is_file() {
        return Ok(cache);
    }
    let full = fm.gcodes_dir().join(rel);
    let Some(proc) = fm.processors.for_path(rel).cloned() else { return Ok(full) };
    let _guard = fm.parse_locks.lock(rel).await;
    if cache.is_file() {
        return Ok(cache);
    }
    ensure_format_cache(app, &proc, &full, rel, &cache).await?;
    Ok(cache)
}

async fn ensure_format_cache(
    app: &Arc<App>,
    proc: &processors::Processor,
    full: &Path,
    rel: &str,
    cache: &Path,
) -> Result<(), String> {
    let work = work::WorkDir::new(&app.paths.data).map_err(|e| format!("can't make a work folder: {e}"))?;
    let mut output = proc.process(full, &work, &app.paths.data).await?;
    // The thumbnails and metadata are stored already.
    output.thumbnails.clear();
    output.metadata.clear();
    let folder = full.parent().unwrap_or(full).to_path_buf();
    place::place(output, &work.dir, Some(cache), &folder, "")?;
    tracing::info!("Made the gcode for {rel} again");
    Ok(())
}

fn is_printing(app: &App) -> bool {
    let stats = app.job_state.last_stats();
    let state = stats.get("state").and_then(Value::as_str).unwrap_or_default();
    app.klippy.state().0 == KlippyState::Ready && matches!(state, "printing" | "paused")
}

/// Runs processors with `postprocess = "print" | "always"` synchronously on `rel` if they have
/// not yet run on the file. Called from `start_print_as` before starting the print in Klippy.
pub async fn process_for_print(app: &Arc<App>, rel: &str) {
    if !app.files.processors.iter().any(|p| app.files.processors.applies_to(p, rel) && p.postprocess.runs_on_print()) {
        return;
    }
    let opts = ReprocessOptions {
        force: false,
        processors: None,
        command_overrides: HashMap::new(),
        explicit: false,
        for_print: true,
        defer_if_printing: false,
        track_active: false,
    };
    if let Ok(ReprocessOutcome::Done(true)) = run_reprocess(app, rel, &opts).await {
        let full = app.files.gcodes_dir().join(rel);
        if full.is_file() {
            changed_event(app, "modify_file", "gcodes", &full, None);
        }
    }
}

async fn processor_worker(app: Arc<App>) {
    let mut events = app.events.subscribe();
    loop {
        let has_pending = !app.files.processor_queue.lock().expect("processor queue lock").pending.is_empty();
        if !has_pending {
            tokio::select! {
                () = app.files.processor_notify.notified() => {}
                res = events.recv() => {
                    if matches!(res, Err(broadcast::error::RecvError::Closed)) {
                        return;
                    }
                }
            }
            continue;
        }
        while is_printing(&app) {
            tokio::select! {
                () = app.files.processor_notify.notified() => {}
                res = events.recv() => {
                    match res {
                        Err(broadcast::error::RecvError::Closed) => return,
                        _ => tokio::task::yield_now().await,
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
        let job = {
            let mut q = app.files.processor_queue.lock().expect("processor queue lock");
            q.pending.pop_front()
        };
        let Some(job) = job else { continue };
        let opts = ReprocessOptions {
            force: job.force,
            processors: job.processors.clone(),
            command_overrides: HashMap::new(),
            explicit: job.explicit,
            for_print: false,
            defer_if_printing: true,
            track_active: true,
        };
        match run_reprocess(&app, &job.rel, &opts).await {
            Ok(ReprocessOutcome::Done(true)) => {
                let full = app.files.gcodes_dir().join(&job.rel);
                if full.is_file() {
                    changed_event(&app, "modify_file", "gcodes", &full, None);
                }
            }
            Ok(ReprocessOutcome::Done(false)) => {}
            Ok(ReprocessOutcome::Deferred) => {
                let mut q = app.files.processor_queue.lock().expect("processor queue lock");
                q.pending.push_front(job);
            }
            Err(e) => {
                tracing::warn!("Background processing failed for {}: {}", job.rel, e.message);
            }
        }
        app.files.set_active_processor(None);
    }
}

pub(crate) struct ReprocessOptions {
    pub force: bool,
    pub processors: Option<Vec<String>>,
    pub command_overrides: HashMap<String, Vec<String>>,
    pub explicit: bool,
    pub for_print: bool,
    pub defer_if_printing: bool,
    pub track_active: bool,
}

enum ReprocessOutcome {
    Done(bool),
    Deferred,
}

pub(crate) fn validate_gcode_file(app: &App, filename: &str) -> Result<String, ApiError> {
    let gcodes = app.files.gcodes_dir();
    let path = normalize(&gcodes.join(filename));
    if !path.starts_with(gcodes) {
        return Err(ApiError::bad_request(format!("Invalid file path '{filename}'")));
    }
    if !path.is_file() {
        return Err(ApiError::not_found(format!("File '{filename}' does not exist")));
    }
    let rel = app.files.relative_path("gcodes", &path);
    if !app.files.is_printable(&rel) {
        return Err(ApiError::bad_request(format!("File {} is not a valid gcode file", path.display())));
    }
    Ok(rel)
}

pub(crate) async fn reprocess_file_sync(
    app: &Arc<App>,
    rel: &str,
    opts: &ReprocessOptions,
) -> Result<Map<String, Value>, ApiError> {
    let outcome = run_reprocess(app, rel, opts).await?;
    if matches!(outcome, ReprocessOutcome::Done(true)) {
        let full = app.files.gcodes_dir().join(rel);
        if full.is_file() {
            changed_event(app, "modify_file", "gcodes", &full, None);
        }
    }
    let mut md = app
        .files
        .get_metadata(rel)
        .ok_or_else(|| ApiError::new(500, format!("Failed to process metadata for file '{rel}'")))?;
    md.insert("filename".into(), json!(rel));
    md.insert("file_info".into(), app.files.file_info("gcodes", rel));
    Ok(md)
}

fn save_processor_state(md: &mut Map<String, Value>, done: &[String], failures: &Map<String, Value>) {
    md.insert("file_processors".into(), json!(done));
    if failures.is_empty() {
        md.remove(PROCESSOR_FAILURES);
    } else {
        md.insert(PROCESSOR_FAILURES.into(), Value::Object(failures.clone()));
    }
}

/// Runs eligible processors on `rel` in priority order.
async fn run_reprocess(app: &Arc<App>, rel: &str, opts: &ReprocessOptions) -> Result<ReprocessOutcome, ApiError> {
    let fm = &app.files;
    let full = fm.gcodes_dir().join(rel);
    if !full.is_file() || !fm.is_printable(rel) {
        return Ok(ReprocessOutcome::Done(false));
    }
    if !opts.force
        && fm.stored_metadata(rel).is_none()
        && let Err(e) = read_file(app, &full).await
    {
        if opts.explicit && !opts.defer_if_printing {
            return Err(ApiError::bad_request(e));
        }
        return Ok(ReprocessOutcome::Done(false));
    }
    let _guard = fm.parse_locks.lock(rel).await;
    if !full.is_file() {
        return Ok(ReprocessOutcome::Done(false));
    }
    let folder = full.parent().unwrap_or(&full).to_path_buf();
    let thumbs = folder.join(".thumbs");
    let _own = fm.own_change(&[&thumbs]);

    let (mut md, mut done, mut failures) = if opts.force {
        fm.remove_file_metadata(&app.database, rel);
        let _ = std::fs::remove_file(fm.cache_path(rel));
        let info = fm.path_info(&full, "gcodes").map_err(|e| ApiError::new(500, e.to_string()))?;
        let mut md = Map::new();
        md.insert("size".into(), info.get("size").cloned().unwrap_or(json!(0)));
        md.insert("modified".into(), info.get("modified").cloned().unwrap_or(json!(0)));
        md.insert("uuid".into(), json!(uuid::Uuid::new_v4().to_string()));
        md.insert("print_start_time".into(), Value::Null);
        md.insert("job_id".into(), Value::Null);
        (md, Vec::new(), Map::new())
    } else {
        let Some(md) = fm.stored_metadata(rel) else { return Ok(ReprocessOutcome::Done(false)) };
        if let Some(err) = md.get(READ_ERROR).and_then(Value::as_str) {
            if opts.explicit && !opts.defer_if_printing {
                return Err(ApiError::bad_request(err.to_owned()));
            }
            return Ok(ReprocessOutcome::Done(false));
        }
        let done: Vec<String> = md
            .get("file_processors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let failures = md.get(PROCESSOR_FAILURES).and_then(Value::as_object).cloned().unwrap_or_default();
        (md, done, failures)
    };

    let format_proc = fm.processors.for_path(rel).cloned();
    let mut to_run: Vec<processors::Processor> = fm
        .processors
        .iter()
        .filter(|p| {
            if !fm.processors.applies_to(p, rel) {
                return false;
            }
            if !opts.force && done.iter().any(|d| d == &p.name) {
                return false;
            }
            if !opts.force && !opts.explicit && failures.contains_key(&p.name) {
                return false;
            }
            if opts.explicit {
                match &opts.processors {
                    Some(filter) => {
                        filter.iter().any(|f| f == &p.name)
                            || (opts.force && p.priority < 0 && p.postprocess.runs_on_upload())
                    }
                    None => true,
                }
            } else if opts.for_print {
                p.postprocess.runs_on_print()
            } else {
                p.postprocess.runs_on_upload()
                    && (p.priority >= 0
                        || (p.extension.is_none()
                            && format_proc.as_ref().is_some_and(|fp| fp.postprocess.runs_on_upload())))
            }
        })
        .cloned()
        .collect();

    if to_run.is_empty() {
        if opts.force {
            md.insert("file_processors".into(), json!(done));
            fm.store_metadata(&app.database, rel, md);
            return Ok(ReprocessOutcome::Done(true));
        }
        return Ok(ReprocessOutcome::Done(false));
    }

    to_run.sort_by_key(|p| p.extension.is_none());
    let cache = fm.cache_path(rel);
    if let Some(ref p) = format_proc
        && !cache.is_file()
        && !to_run.iter().any(|r| r.name == p.name)
        && let Err(e) = ensure_format_cache(app, p, &full, rel, &cache).await
    {
        if opts.explicit && !opts.defer_if_printing {
            return Err(ApiError::new(500, format!("Can't prepare cached gcode for {rel}: {e}")));
        }
        tracing::warn!("Can't prepare cached gcode for {rel}: {e}");
        return Ok(ReprocessOutcome::Done(false));
    }

    let name = |p: Option<&std::ffi::OsStr>| p.map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let base = if format_proc.is_some() { name(full.file_name()) } else { name(full.file_stem()) };
    let mut changed = false;
    let mut failures_changed = false;
    let sync_strict = opts.explicit && !opts.defer_if_printing;

    for proc in to_run {
        if opts.defer_if_printing && is_printing(app) {
            if changed || failures_changed || opts.force {
                save_processor_state(&mut md, &done, &failures);
                fm.store_metadata(&app.database, rel, md);
            }
            if opts.track_active {
                fm.set_active_processor(None);
            }
            return Ok(ReprocessOutcome::Deferred);
        }
        if opts.track_active {
            fm.set_active_processor(Some(ActiveProcessor { filename: rel.to_owned(), processor: proc.name.clone() }));
        }
        let current_input =
            if proc.extension.is_none() && cache.is_file() { cache.clone() } else { full.to_path_buf() };
        let work = match work::WorkDir::new(&app.paths.data) {
            Ok(w) => w,
            Err(e) => {
                if sync_strict {
                    if changed || failures_changed || opts.force {
                        save_processor_state(&mut md, &done, &failures);
                        fm.store_metadata(&app.database, rel, md);
                    }
                    return Err(ApiError::new(
                        500,
                        format!("[processor.{}] can't make a work folder for {rel}: {e}", proc.name),
                    ));
                }
                tracing::warn!("[processor.{}] can't make a work folder for {rel}: {e}", proc.name);
                continue;
            }
        };
        let cmd_override = opts.command_overrides.get(&proc.name).map(Vec::as_slice);
        let output = match proc.process_with_command(&current_input, &work, &app.paths.data, cmd_override).await {
            Ok(o) => o,
            Err(e) => {
                failures.insert(proc.name.clone(), json!(e));
                failures_changed = true;
                if sync_strict {
                    save_processor_state(&mut md, &done, &failures);
                    fm.store_metadata(&app.database, rel, md);
                    return Err(ApiError::new(500, e));
                }
                tracing::warn!("[processor.{}] failed on {rel}: {e}", proc.name);
                continue;
            }
        };
        let placed = match place::place(output, &work.dir, Some(&cache), &folder, &base) {
            Ok(p) => p,
            Err(e) => {
                failures.insert(proc.name.clone(), json!(e));
                failures_changed = true;
                if sync_strict {
                    save_processor_state(&mut md, &done, &failures);
                    fm.store_metadata(&app.database, rel, md);
                    return Err(ApiError::new(500, e));
                }
                tracing::warn!("[processor.{}] failed to place output for {rel}: {e}", proc.name);
                continue;
            }
        };
        merge_placed_output(&mut md, &mut done, &proc, placed);
        if failures.remove(&proc.name).is_some() {
            failures_changed = true;
        }
        changed = true;
    }

    if opts.track_active {
        fm.set_active_processor(None);
    }
    if changed || failures_changed || opts.force {
        save_processor_state(&mut md, &done, &failures);
        fm.store_metadata(&app.database, rel, md);
    }
    Ok(ReprocessOutcome::Done(changed || opts.force))
}

/// Parses every gcode file below `start`. Returns how many it found.
async fn scan_directory_metadata(app: &Arc<App>, start: &Path) -> usize {
    let mut files = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![start.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = std::fs::metadata(&dir) else { continue };
        if !visited.insert((meta.dev(), meta.ino())) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                // Not the cache: its gcode belongs to other files.
                if app.files.is_reserved(&path, false).is_none() {
                    stack.push(path);
                }
            } else if path.is_file() && app.files.is_printable(&path.to_string_lossy()) {
                files.push(path);
            }
        }
    }
    for f in &files {
        parse_metadata(app, f).await;
    }
    files.len()
}

/// Builds the `notify_filelist_changed` payload and sends it shortly after the reply.
pub fn changed_event(
    app: &Arc<App>,
    action: &str,
    root: &str,
    full: &Path,
    source: Option<(&str, &Path)>,
) -> Map<String, Value> {
    let fm = &app.files;
    let mut item = fm.path_info_or_empty(full, root);
    item.insert("path".into(), json!(fm.relative_path(root, full)));
    item.insert("root".into(), json!(root));
    if full.is_file() {
        item.insert("file_info".into(), fm.file_info(root, &fm.relative_path(root, full)));
    }
    let mut info = Map::new();
    info.insert("action".into(), json!(action));
    info.insert("item".into(), Value::Object(item));
    if let Some((src_root, src_path)) = source {
        info.insert("source_item".into(), json!({"path": fm.relative_path(src_root, src_path), "root": src_root}));
    }
    let app = app.clone();
    let payload = Value::Object(info.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        app.notify("filelist_changed", vec![payload]);
    });
    info
}

/// Updates metadata after a move, after Moonraker's `try_move_metadata`.
async fn after_move(app: &Arc<App>, src_root: &str, dest_root: &str, src: &Path, dest: &Path) {
    let fm = &app.files;
    let is_dir = dest.is_dir();
    let needs_scan = if dest_root == "gcodes" {
        if src_root == "gcodes" {
            let prev = fm.relative_path("gcodes", src);
            let new = fm.relative_path("gcodes", dest);
            if is_dir {
                fm.move_directory_metadata(&app.database, &prev, &new);
                false
            } else if fm.move_file_metadata(&app.database, &prev, &new) {
                fm.enqueue_upload_processors(&new);
                false
            } else {
                true
            }
        } else {
            true
        }
    } else {
        if src_root == "gcodes" {
            clear_metadata(app, src_root, src, is_dir);
        }
        false
    };
    if needs_scan {
        if is_dir {
            scan_directory_metadata(app, dest).await;
        } else if dest.is_file() && fm.is_printable(&dest.to_string_lossy()) {
            parse_metadata(app, dest).await;
        }
    }
}

async fn after_copy(app: &Arc<App>, root: &str, path: &Path) {
    if root != "gcodes" {
        return;
    }
    if path.is_file() && app.files.is_printable(&path.to_string_lossy()) {
        parse_metadata(app, path).await;
    } else if path.is_dir() {
        scan_directory_metadata(app, path).await;
    }
}

fn clear_metadata(app: &Arc<App>, root: &str, path: &Path, is_dir: bool) {
    if root == "gcodes" {
        let rel = app.files.relative_path(root, path);
        if is_dir {
            app.files.remove_directory_metadata(&app.database, &rel);
        } else {
            app.files.remove_file_metadata(&app.database, &rel);
        }
    }
}

pub fn register_endpoints(app: &Arc<App>) {
    {
        let mut r = app.registry.write().expect("registry lock");
        r.register("/server/files/list", &[RequestType::Get], Transports::All, handler(file_list));
        r.register("/server/files/metadata", &[RequestType::Get], Transports::All, handler(file_metadata));
        r.register("/server/files/metascan", &[RequestType::Post], Transports::All, handler(metascan));
        r.register("/server/files/process", &[RequestType::Post], Transports::All, handler(process_files));
        r.register("/server/files/process/status", &[RequestType::Get], Transports::All, handler(process_status));
        r.register_method("server.files.process_status", "/server/files/process/status", RequestType::Get);
        r.register("/server/files/thumbnails", &[RequestType::Get], Transports::All, handler(thumbnails));
        r.register("/server/files/roots", &[RequestType::Get], Transports::All, handler(list_roots));
        r.register_json(
            "/server/files/directory",
            &[RequestType::Get, RequestType::Post, RequestType::Delete],
            Transports::All,
            json_handler(directory),
        );
        r.register("/server/files/move", &[RequestType::Post], Transports::All, handler(move_copy));
        r.register("/server/files/copy", &[RequestType::Post], Transports::All, handler(move_copy));
        r.register("/server/files/zip", &[RequestType::Post], Transports::All, handler(zip_files));
        r.register(
            "/server/files/delete_file",
            &[RequestType::Delete],
            Transports::WebsocketOnly,
            handler(delete_request),
        );
    }
    analysis::register_endpoints(app);
}

/// Stored metadata without Orrery's own keys, which start with `_`: what clients get.
fn client_metadata(mut md: Map<String, Value>) -> Map<String, Value> {
    md.retain(|k, _| !k.starts_with('_'));
    md
}

async fn file_list(app: Arc<App>, req: Request) -> ApiResult {
    let root = req.args.opt_str("root")?.unwrap_or_else(|| "gcodes".into());
    let with_file_info = req.args.opt_bool("file_info")?.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        let fm = &app.files;
        let Some(r) = fm.root(&root).filter(|r| r.path.is_dir()) else {
            return Err(ApiError::bad_request(format!("Failed to build file list, invalid path: {root}: None")));
        };
        let base = r.path.clone();
        let mut files: Vec<(String, Map<String, Value>)> = Vec::new();
        let mut visited = HashSet::new();
        if let Ok(m) = std::fs::metadata(&base) {
            visited.insert((m.dev(), m.ino()));
        }
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::metadata(&path) else { continue };
                if meta.is_dir() {
                    if visited.insert((meta.dev(), meta.ino())) && fm.is_reserved(&path, false).is_none() {
                        stack.push(path);
                    }
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if root == "gcodes" && !fm.is_printable(&name) {
                    continue;
                }
                let rel = path.strip_prefix(&base).map(|p| p.to_string_lossy().into_owned()).unwrap_or(name);
                if let Ok(info) = fm.path_info(&path, &root) {
                    files.push((rel, info));
                }
            }
        }
        files.sort_by_key(|(name, _)| name.to_lowercase());
        let list: Vec<Value> = files
            .into_iter()
            .map(|(path, info)| {
                let mut m = Map::new();
                m.insert("path".into(), json!(path));
                m.extend(info);
                if with_file_info {
                    m.insert("file_info".into(), fm.file_info(&root, &path));
                }
                Value::Object(m)
            })
            .collect();
        Ok(Value::Array(list))
    })
    .await
    .map_err(|e| ApiError::new(500, e.to_string()))?
}

async fn file_metadata(app: Arc<App>, req: Request) -> ApiResult {
    let filename = req.args.str("filename")?;
    // The startup scan can take minutes on a large folder, so a file it hasn't reached yet is
    // parsed now. Moonraker answers 404 until its scan gets there.
    if app.files.get_metadata(&filename).is_none() {
        let path = normalize(&app.files.gcodes_dir().join(&filename));
        if path.starts_with(app.files.gcodes_dir()) && path.is_file() {
            parse_metadata(&app, &path).await;
        }
    }
    let mut md = app
        .files
        .get_metadata(&filename)
        .ok_or_else(|| ApiError::not_found(format!("Metadata not available for <{filename}>")))?;
    md.insert("filename".into(), json!(filename));
    md.insert("file_info".into(), app.files.file_info("gcodes", &filename));
    Ok(Value::Object(md))
}

async fn metascan(app: Arc<App>, req: Request) -> ApiResult {
    let _guard = app.files.op_lock.lock().await;
    let filename = req.args.str("filename")?;
    let gcodes = app.files.gcodes_dir();
    let path = normalize(&gcodes.join(&filename));
    if !path.starts_with(gcodes) {
        return Err(ApiError::bad_request(format!("Invalid file path '{filename}'")));
    }
    if !path.is_file() {
        return Err(ApiError::not_found(format!("File '{filename}' does not exist")));
    }
    let rel = app.files.relative_path("gcodes", &path);
    if !app.files.is_printable(&rel) {
        return Err(ApiError::bad_request(format!("File {} is not a valid gcode file", path.display())));
    }
    app.files.remove_file_metadata(&app.database, &rel);
    parse_metadata(&app, &path).await;
    let mut md = app
        .files
        .get_metadata(&rel)
        .ok_or_else(|| ApiError::new(500, format!("Failed to parse metadata for file '{filename}'")))?;
    md.insert("filename".into(), json!(rel));
    md.insert("file_info".into(), app.files.file_info("gcodes", &rel));
    Ok(Value::Object(md))
}

fn resolve_gcodes_dir(fm: &FileManager, raw: &str) -> Result<PathBuf, ApiError> {
    let trimmed = raw.trim();
    let dir = if trimmed == "gcodes" || trimmed.starts_with("gcodes/") {
        let (root, path) = fm.convert_request_path(trimmed)?;
        if root != "gcodes" {
            return Err(ApiError::bad_request(format!("Path '{raw}' must be in the gcodes root")));
        }
        path
    } else {
        let gcodes = fm.gcodes_dir();
        let path = normalize(&gcodes.join(trimmed));
        if !path.starts_with(gcodes) {
            return Err(ApiError::bad_request(format!("Invalid directory path '{raw}'")));
        }
        path
    };
    if !dir.is_dir() {
        return Err(ApiError::not_found(format!("Directory '{raw}' does not exist")));
    }
    Ok(dir)
}

fn collect_printable_files(fm: &FileManager, start: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![start.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(meta) = std::fs::metadata(&dir) else { continue };
        if !visited.insert((meta.dev(), meta.ino())) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if fm.is_reserved(&path, false).is_none() {
                    stack.push(path);
                }
            } else if path.is_file() {
                let rel = fm.relative_path("gcodes", &path);
                if !rel.is_empty() && fm.is_printable(&rel) {
                    files.push(rel);
                }
            }
        }
    }
    files.sort();
    files
}

async fn process_files(app: Arc<App>, req: Request) -> ApiResult {
    let fm = &app.files;
    let filename =
        if req.args.get("filename").is_some_and(|v| !v.is_null()) { Some(req.args.str("filename")?) } else { None };
    let path = if req.args.get("path").is_some_and(|v| !v.is_null()) { Some(req.args.str("path")?) } else { None };
    let all = req.args.opt_bool("all")?.unwrap_or(false);
    let force = req.args.opt_bool("force")?.unwrap_or(true);
    let processors = req.args.opt_list("processors")?;
    let is_async = req.args.opt_bool("async")?.unwrap_or(false);

    if let Some(ref list) = processors {
        for name in list {
            if fm.processors.get(name).is_none() {
                return Err(ApiError::bad_request(format!("Unknown or disabled processor '{name}'")));
            }
        }
    }

    match (filename, all || path.is_some()) {
        (Some(filename), false) => {
            let rel = validate_gcode_file(&app, &filename)?;
            if is_async {
                let queued = usize::from(fm.enqueue_process_job(ProcessJob {
                    rel: rel.clone(),
                    explicit: true,
                    force,
                    processors,
                }));
                Ok(json!({"queued": queued, "filename": rel}))
            } else {
                let opts = ReprocessOptions {
                    force,
                    processors,
                    command_overrides: HashMap::new(),
                    explicit: true,
                    for_print: false,
                    defer_if_printing: false,
                    track_active: false,
                };
                let md = reprocess_file_sync(&app, &rel, &opts).await?;
                Ok(Value::Object(md))
            }
        }
        (None, true) => {
            let start = match path {
                Some(ref p) => resolve_gcodes_dir(fm, p)?,
                None => fm.gcodes_dir().to_path_buf(),
            };
            let candidates = collect_printable_files(fm, &start);
            let mut queued = 0usize;
            for rel in candidates {
                let matches_any = fm.processors.iter().any(|p| {
                    fm.processors.applies_to(p, &rel)
                        && processors.as_ref().is_none_or(|list| list.iter().any(|f| f == &p.name))
                });
                if !matches_any {
                    continue;
                }
                if !force && let Some(md) = fm.stored_metadata(&rel) {
                    let done: Vec<&str> = md
                        .get("file_processors")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let all_done = fm
                        .processors
                        .iter()
                        .filter(|p| {
                            fm.processors.applies_to(p, &rel)
                                && processors.as_ref().is_none_or(|list| list.iter().any(|f| f == &p.name))
                        })
                        .all(|p| done.contains(&p.name.as_str()));
                    if all_done {
                        continue;
                    }
                }
                if fm.enqueue_process_job(ProcessJob { rel, explicit: true, force, processors: processors.clone() }) {
                    queued += 1;
                }
            }
            Ok(json!({"queued": queued}))
        }
        (Some(_), true) => Err(ApiError::bad_request("Specify either 'filename' or 'all'/'path', not both")),
        (None, false) => Err(ApiError::bad_request("Expected 'filename', 'path', or 'all'")),
    }
}

async fn process_status(app: Arc<App>, _req: Request) -> ApiResult {
    let processors: Vec<Value> = app
        .files
        .processors
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "extension": p.extension,
                "priority": p.priority,
                "postprocess": p.postprocess.as_str(),
            })
        })
        .collect();
    let (active, pending) = {
        let q = app.files.processor_queue.lock().expect("processor queue lock");
        let active = q.active.as_ref().map(|a| json!({"filename": a.filename, "processor": a.processor}));
        (active, q.pending.len())
    };
    Ok(json!({
        "processors": processors,
        "queue": {
            "active": active,
            "pending": pending,
            "paused_for_print": is_printing(&app),
        },
    }))
}

async fn thumbnails(app: Arc<App>, req: Request) -> ApiResult {
    let filename = req.args.str("filename")?;
    let Some(md) = app.files.get_metadata(&filename) else { return Ok(json!([])) };
    let Some(Value::Array(thumbs)) = md.get("thumbnails") else { return Ok(json!([])) };
    let parent = Path::new(&filename).parent().unwrap_or(Path::new(""));
    let list: Vec<Value> = thumbs
        .iter()
        .map(|t| {
            let mut t = t.as_object().cloned().unwrap_or_default();
            if let Some(Value::String(rel)) = t.remove("relative_path") {
                t.insert("thumbnail_path".into(), json!(parent.join(rel).to_string_lossy()));
            }
            Value::Object(t)
        })
        .collect();
    Ok(Value::Array(list))
}

async fn list_roots(app: Arc<App>, _req: Request) -> ApiResult {
    let roots: Vec<Value> = app
        .files
        .roots
        .iter()
        .map(|r| {
            json!({"name": r.name, "path": r.path.to_string_lossy(), "permissions": if r.full_access { "rw" } else { "r" }})
        })
        .collect();
    Ok(Value::Array(roots))
}

fn disk_usage(path: &Path) -> Value {
    match rustix::fs::statvfs(path) {
        Ok(s) => json!({
            "total": s.f_blocks * s.f_frsize,
            "used": (s.f_blocks - s.f_bfree) * s.f_frsize,
            "free": s.f_bavail * s.f_frsize,
        }),
        Err(_) => json!({"total": 0, "used": 0, "free": 0}),
    }
}

/// A folder's listing, as JSON text: each file's metadata goes in as the stored text, without
/// being parsed. That was most of a listing's time (2026-11-28).
///
/// `with_file_info` adds each file's `file_info`, which a listing has only when the client
/// asks: in a long folder it's much of the reply, and clients written for Moonraker don't read
/// it (docs/design/2026-11-27-file-info.md).
fn list_directory(
    app: &App,
    path: &Path,
    root: &str,
    extended: bool,
    with_file_info: bool,
) -> Result<String, ApiError> {
    let fm = &app.files;
    if !path.is_dir() {
        return Err(ApiError::bad_request(format!("Directory does not exist ({})", path.display())));
    }
    fm.check_reserved(path, false)?;
    // The folder is resolved once. An entry that isn't a symlink is then the resolved folder
    // and its name, so only symlinks are resolved one by one: resolving is a system call for
    // each part of the path, and a listing can have hundreds of files.
    let real_dir = resolve(path);
    let mut dirs = Vec::new();
    let mut files = String::from("[");
    for entry in std::fs::read_dir(path).map_err(io_error)?.flatten() {
        let full = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
        let real = if is_link { resolve(&full) } else { real_dir.join(entry.file_name()) };
        // What no client can read, such as the gcode cache, isn't listed: it would only answer
        // that it's forbidden. Moonraker's reserved paths aren't in the folders clients browse.
        if fm.is_reserved_real(&real, false).is_some() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&full) else { continue };
        let mut info = fm.info_from(&meta, &real, is_link, root);
        if meta.is_dir() {
            info.insert("dirname".into(), json!(name));
            dirs.push(Value::Object(info));
        } else if meta.is_file() {
            info.insert("filename".into(), json!(name));
            let rel = fm.relative_path(root, &full);
            let file_info = with_file_info.then(|| {
                let stored = if root == "gcodes" { fm.stream_metadata(&rel) } else { None };
                fm.file_info_with(root, &rel, stored.as_ref())
            });
            if files.len() > 1 {
                files.push(',');
            }
            let md = fm.metadata.lock().expect("metadata lock");
            let stored = (root == "gcodes" && extended && fm.is_printable(&name)).then(|| md.get(&rel)).flatten();
            // The metadata's own size and modified time win, as they did when the metadata was
            // merged into the entry as values.
            if let Some(stored) = stored {
                for (k, v) in [("size", &stored.size), ("modified", &stored.modified)] {
                    if let Some(v) = v {
                        info.insert(k.into(), v.clone());
                    }
                }
            }
            let entry = Value::Object(info).to_string();
            files.push_str(entry.strip_suffix('}').expect("an object's text ends with }"));
            if let Some(stored) = stored
                && !stored.client_entries().is_empty()
            {
                files.push(',');
                files.push_str(stored.client_entries());
            }
            drop(md);
            if let Some(fi) = file_info {
                files.push_str(r#","file_info":"#);
                files.push_str(&fi.to_string());
            }
            files.push('}');
        }
    }
    files.push(']');
    let root_info = json!({"name": root, "permissions": if fm.full_access(root) { "rw" } else { "r" }});
    Ok(format!(
        r#"{{"dirs":{},"files":{files},"disk_usage":{},"root_info":{root_info}}}"#,
        Value::Array(dirs),
        disk_usage(path),
    ))
}

async fn directory(app: Arc<App>, req: Request) -> Result<String, ApiError> {
    let directory = req.args.opt_str("path")?.unwrap_or_else(|| "gcodes".into());
    let (root, dir_path) = app.files.convert_request_path(&directory)?;
    if req.kind == RequestType::Get {
        let extended = req.args.opt_bool("extended")?.unwrap_or(false);
        let with_file_info = req.args.opt_bool("file_info")?.unwrap_or(false);
        let app_clone = app.clone();
        return tokio::task::spawn_blocking(move || {
            list_directory(&app_clone, &dir_path, &root, extended, with_file_info)
        })
        .await
        .map_err(|e| ApiError::new(500, e.to_string()))?;
    }
    let fm = &app.files;
    let _guard = fm.op_lock.lock().await;
    fm.check_reserved(&dir_path, true)?;
    let _own = fm.own_change(&[&dir_path]);
    let action = match req.kind {
        RequestType::Post if fm.full_access(&root) => {
            std::fs::create_dir(&dir_path).map_err(io_error)?;
            "create_dir"
        }
        RequestType::Delete if fm.full_access(&root) => {
            if directory.trim_matches('/') == root {
                return Err(ApiError::bad_request("Cannot delete root directory"));
            }
            if !dir_path.is_dir() {
                return Err(ApiError::bad_request(format!("Directory does not exist ({directory})")));
            }
            if req.args.opt_bool("force")?.unwrap_or(false) {
                fm.operation_check(&app, &dir_path)?;
                let p = dir_path.clone();
                tokio::task::spawn_blocking(move || std::fs::remove_dir_all(p))
                    .await
                    .map_err(|e| ApiError::new(500, e.to_string()))?
                    .map_err(|e| ApiError::new(500, e.to_string()))?;
            } else {
                std::fs::remove_dir(&dir_path).map_err(io_error)?;
            }
            clear_metadata(&app, &root, &dir_path, true);
            "delete_dir"
        }
        _ => return Err(ApiError::new(405, "Operation Not Supported")),
    };
    Ok(Value::Object(changed_event(&app, action, &root, &dir_path, None)).to_string())
}

async fn move_copy(app: Arc<App>, req: Request) -> ApiResult {
    let fm = &app.files;
    let source = req.args.str("source")?;
    let destination = req.args.str("dest")?;
    let (src_root, src_path) = fm.convert_request_path(&source)?;
    let (dest_root, dest_path) = fm.convert_request_path(&destination)?;
    if !fm.full_access(&dest_root) {
        return Err(ApiError::bad_request(format!("Destination path is read-only: {dest_root}")));
    }
    fm.check_reserved(&src_path, false)?;
    fm.check_reserved(&dest_path, true)?;
    let _guard = fm.op_lock.lock().await;
    if !src_path.exists() {
        return Err(ApiError::bad_request(format!("File {} does not exist", src_path.display())));
    }
    let is_move = req.endpoint == "/server/files/move";
    // As with Python's shutil, a folder destination means "into this folder".
    let into_dir = |dest: &Path| {
        if dest.is_dir() { dest.join(src_path.file_name().unwrap_or_default()) } else { dest.to_path_buf() }
    };
    let (action, full_dest) = if is_move {
        if !fm.full_access(&src_root) {
            return Err(ApiError::bad_request(format!("Source path is read-only, cannot move: {src_root}")));
        }
        fm.operation_check(&app, &src_path)?;
        let action = if src_path.is_dir() { "move_dir" } else { "move_file" };
        (action, into_dir(&dest_path))
    } else if src_path.is_dir() {
        ("create_dir", dest_path.clone())
    } else {
        let full_dest = into_dir(&dest_path);
        let action = if full_dest.is_file() { "modify_file" } else { "create_file" };
        (action, full_dest)
    };
    fm.check_reserved(&full_dest, true)?;
    if full_dest.exists() {
        fm.operation_check(&app, &full_dest)?;
    }
    let _own = fm.own_change(&[&src_path, &full_dest]);
    let (from, to) = (src_path.clone(), full_dest.clone());
    let op = tokio::task::spawn_blocking(move || {
        if is_move {
            move_path(&from, &to)
        } else if from.is_dir() {
            copy_tree(&from, &to)
        } else {
            copy_file(&from, &to)
        }
    });
    op.await.map_err(|e| ApiError::new(500, e.to_string()))?.map_err(io_error)?;
    if is_move {
        after_move(&app, &src_root, &dest_root, &src_path, &full_dest).await;
        Ok(Value::Object(changed_event(&app, action, &dest_root, &full_dest, Some((&src_root, &src_path)))))
    } else {
        after_copy(&app, &dest_root, &full_dest).await;
        Ok(Value::Object(changed_event(&app, action, &dest_root, &full_dest, None)))
    }
}

/// `items` as a list, from JSON or a comma-separated string.
pub fn string_list(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().map(|i| i.as_str().map(str::to_owned).unwrap_or_else(|| i.to_string())).collect(),
        Value::String(s) => s.split(',').map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect(),
        _ => Vec::new(),
    }
}

async fn zip_files(app: Arc<App>, req: Request) -> ApiResult {
    let fm = &app.files;
    let _guard = fm.op_lock.lock().await;
    let store_only = req.args.opt_bool("store_only")?.unwrap_or(false);
    let dest = match req.args.opt_str("dest")? {
        Some(d) => d,
        None => format!("config/collection-{}.zip", crate::database::timestamp()),
    };
    let (dest_root, dest_path) = fm.convert_request_path(&dest)?;
    if !fm.full_access(&dest_root) {
        return Err(ApiError::bad_request(format!("Destination Root '{dest_root}' is read-only")));
    }
    fm.check_reserved(&dest_path, true)?;
    if dest_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "Cannot create archive at '{}'.  Path exists as a directory.",
            dest_path.display()
        )));
    }
    if !dest_path.parent().is_some_and(Path::exists) {
        return Err(ApiError::bad_request(format!(
            "Cannot create archive at '{}'.  Parent directory does not exist.",
            dest_path.display()
        )));
    }
    let items = req.args.get("items").map(string_list).unwrap_or_default();
    if items.is_empty() {
        return Err(ApiError::bad_request("At least one file or directory must be specified"));
    }
    let mut sources = Vec::new();
    for item in &items {
        let (root, path) = fm.convert_request_path(item)?;
        fm.check_reserved(&path, false)?;
        if !path.exists() {
            return Err(ApiError::bad_request(format!("No file/directory exits at '{item}'")));
        }
        if !path.is_file() && !path.is_dir() {
            return Err(ApiError::bad_request(format!("Item at path '{item}' is not a valid file or directory")));
        }
        let base = fm.root_path(&root)?.parent().map(Path::to_path_buf).unwrap_or_default();
        let children: Vec<PathBuf> = if path.is_file() {
            vec![path]
        } else {
            // Moonraker packs the files directly in a folder, not its subfolders.
            std::fs::read_dir(&path)
                .map_err(io_error)?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && fm.is_reserved(p, false).is_none())
                .collect()
        };
        sources.extend(children.into_iter().map(|p| (p.clone(), base.clone())));
    }
    let _own = fm.own_change(&[&dest_path]);
    let dest_for_task = dest_path.clone();
    let temp = work::unique(&app.paths.data, "zip");
    let _ = std::fs::create_dir_all(work::root(&app.paths.data));
    tokio::task::spawn_blocking(move || write_zip(&sources, &dest_for_task, &temp, store_only))
        .await
        .map_err(|e| ApiError::new(500, e.to_string()))??;
    let info = changed_event(&app, "create_file", &dest_root, &dest_path, None);
    Ok(json!({"destination": info["item"], "action": "zip_files"}))
}

struct TempZip(PathBuf);

impl Drop for TempZip {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_zip(sources: &[(PathBuf, PathBuf)], dest: &Path, temp_path: &Path, store_only: bool) -> Result<(), ApiError> {
    let fail = |e: &dyn std::fmt::Display| ApiError::new(500, e.to_string());
    let temp = TempZip(temp_path.to_path_buf());
    let file = std::fs::File::create(&temp.0).map_err(|e| fail(&e))?;
    let mut zip = zip::ZipWriter::new(file);
    let method = if store_only { zip::CompressionMethod::Stored } else { zip::CompressionMethod::Deflated };
    let mut seen = HashSet::new();
    for (path, base) in sources {
        let Ok(meta) = std::fs::metadata(path) else { continue };
        if !seen.insert((meta.dev(), meta.ino())) {
            continue;
        }
        let arcname = path.strip_prefix(base).unwrap_or(path).to_string_lossy().into_owned();
        let options = zip::write::SimpleFileOptions::default().compression_method(method);
        let Ok(mut src) = std::fs::File::open(path) else { continue };
        zip.start_file(arcname, options).map_err(|e| fail(&e))?;
        io::copy(&mut src, &mut zip).map_err(|e| fail(&e))?;
    }
    zip.finish().map_err(|e| fail(&e))?;
    move_path(&temp.0, dest).map_err(|e| fail(&e))
}

async fn delete_request(app: Arc<App>, req: Request) -> ApiResult {
    let path = req.args.str("path")?;
    delete_file(&app, &path).await.map(Value::Object)
}

pub async fn delete_file(app: &Arc<App>, path: &str) -> Result<Map<String, Value>, ApiError> {
    let fm = &app.files;
    let _guard = fm.op_lock.lock().await;
    let (root, full) = fm.convert_request_path(path)?;
    fm.check_reserved(&full, true)?;
    if !fm.full_access(&root) {
        return Err(ApiError::new(405, format!("Path not available for DELETE: {path}")));
    }
    if !full.is_file() {
        return Err(ApiError::bad_request(format!("Invalid file path: {path}")));
    }
    if let Err(e) = fm.operation_check(app, &full)
        && e.status == 403
    {
        return Err(e);
    }
    let _own = fm.own_change(&[&full]);
    std::fs::remove_file(&full).map_err(io_error)?;
    clear_metadata(app, &root, &full, false);
    Ok(changed_event(app, "delete_file", &root, &full, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        assert_eq!(extension("a/b.GCODE"), ".gcode");
        assert_eq!(extension(".hidden"), "");
        assert_eq!(extension("x.tar.gz"), ".gz");
        assert!(is_gcode("sub/part.gco"));
        assert!(!is_gcode("notes.txt"));
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize(Path::new("gcodes/../config/./a")), PathBuf::from("config/a"));
        assert_eq!(normalize(Path::new("/a/../../b")), PathBuf::from("/b"));
    }

    #[test]
    fn request_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("moonraker.conf"),
            log_file: None,
            database: None,
        };
        let cfg = Config::parse("").unwrap();
        let presets = crate::presets::Presets::from_config(&cfg, false).unwrap();
        let fm = FileManager::new(&cfg, &paths, &presets).unwrap();
        let (root, p) = fm.convert_request_path("gcodes/sub/a.gcode").unwrap();
        assert_eq!(root, "gcodes");
        assert_eq!(fm.relative_path("gcodes", &p), "sub/a.gcode");
        assert!(fm.convert_request_path("gcodes/../../etc/passwd").is_err());
        assert!(fm.convert_request_path("nope/a").is_err());
        assert!(fm.check_reserved(&dir.path().join("database/x"), false).is_err());
        assert!(fm.check_reserved(&p, true).is_ok());
    }

    /// The listing written as text gives what merging the metadata as values gave, in the
    /// same order: the metadata's size and modified time win, Orrery's own keys stay out, and
    /// `file_info` comes last.
    #[tokio::test]
    async fn listing_text_matches_listing_values() {
        use crate::server::App;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let fm = &app.files;
        let gcodes = fm.gcodes_dir().to_path_buf();
        std::fs::create_dir_all(gcodes.join("sub")).unwrap();
        for (name, body) in [("a.gcode", "G28\n"), ("b.gcode", "G1\n"), ("notes.txt", "x"), ("c.gcode", "")] {
            std::fs::write(gcodes.join(name), body).unwrap();
        }
        let store = |rel: &str, md: Value| {
            fm.metadata.lock().unwrap().insert(rel.into(), StoredMetadata::new(md.as_object().unwrap()));
        };
        store("a.gcode", json!({"size": 999, "modified": 1.5, "slicer": "X", "thumbnails": [], "_read_error": "no"}));
        store("b.gcode", json!({"slicer": "Y", "estimated_time": 12}));
        store("c.gcode", json!({"size": 0, "modified": 2.0}));
        store("notes.txt", json!({"slicer": "never listed"}));
        for (extended, with_file_info) in [(false, false), (true, false), (false, true), (true, true)] {
            let text = list_directory(&app, &gcodes, "gcodes", extended, with_file_info).unwrap();
            let got: Value = serde_json::from_str(&text).unwrap();
            // The old way: values merged into each file's entry.
            for f in got["files"].as_array().unwrap() {
                let name = f["filename"].as_str().unwrap();
                let full = gcodes.join(name);
                let mut want = fm.path_info(&full, "gcodes").unwrap();
                want.insert("filename".into(), json!(name));
                let stored = fm.stored_metadata(name);
                if extended
                    && fm.is_printable(name)
                    && let Some(md) = &stored
                {
                    want.extend(client_metadata(md.clone()));
                }
                if with_file_info {
                    want.insert("file_info".into(), fm.file_info_with("gcodes", name, stored.as_ref()));
                }
                assert_eq!(f.to_string(), Value::Object(want).to_string(), "{name}, extended {extended}");
            }
            assert_eq!(got["files"].as_array().unwrap().len(), 4);
            assert_eq!(got["dirs"][0]["dirname"], "sub");
            assert_eq!(got["root_info"], json!({"name": "gcodes", "permissions": "rw"}));
            let keys: Vec<&String> = got.as_object().unwrap().keys().collect();
            assert_eq!(keys, ["dirs", "files", "disk_usage", "root_info"]);
        }
        // `file_info` reads only the thumbnails and the read error, without the rest.
        std::fs::write(gcodes.join("d.ufp"), "x").unwrap();
        store(
            "d.ufp",
            json!({"size": 1, "slicer": "Z", "_read_error": "not a zip file",
                   "thumbnails": [{"width": 32, "height": 32, "size": 9, "relative_path": ".thumbs/d.png"}]}),
        );
        let info = fm.file_info("gcodes", "d.ufp");
        assert_eq!(info["printable"], false);
        assert_eq!(info["reason"], "not a zip file");
        assert_eq!(
            info["content"][1],
            json!({"kind": "thumbnail", "name": "thumbnail-32x32", "width": 32, "height": 32, "size": 9, "url": "?content=thumbnail-32x32"})
        );
        assert_eq!(info, fm.file_info_with("gcodes", "d.ufp", fm.stored_metadata("d.ufp").as_ref()));

        // What the store keeps is the whole record, Orrery's keys included.
        let a = fm.metadata.lock().unwrap().get("a.gcode").unwrap().text();
        assert_eq!(a, r#"{"size":999,"modified":1.5,"slicer":"X","thumbnails":[],"_read_error":"no"}"#);
        assert_eq!(StoredMetadata::from_text(&a).unwrap().text(), a);
    }

    /// Times an extended listing of a folder like a real printer's: run with
    /// `just bench-listing`. `ORRERY_BENCH_FILES` sets the number of files (750 by default).
    #[test]
    #[ignore = "a benchmark, run with `just bench-listing`"]
    fn listing_benchmark() {
        use crate::server::App;
        use std::time::{Duration, Instant};

        let count: usize = std::env::var("ORRERY_BENCH_FILES").ok().and_then(|n| n.parse().ok()).unwrap_or(750);
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let gcodes = app.files.gcodes_dir().to_path_buf();
        std::fs::create_dir_all(gcodes.join(".thumbs")).unwrap();
        for i in 0..count {
            let name = format!("part {i:04} 0.2mm PLA MK4 {}h{}m.gcode", i % 9, i % 60);
            let size = 1_000_000 + i as u64 * 7919;
            let f = std::fs::File::create(gcodes.join(&name)).unwrap();
            f.set_len(size).unwrap();
            // The shape of a PrusaSlicer or SuperSlicer file's metadata, as Orrery stores it.
            let thumb = |w: u32, h: u32, size: u32| {
                json!({"width": w, "height": h, "size": size,
                       "relative_path": format!(".thumbs/{}-{w}x{h}.png", name.trim_end_matches(".gcode"))})
            };
            let md = json!({
                "size": size, "modified": 1_700_000_000.123_456 + i as f64,
                "uuid": format!("ae4ab71e-eb21-4a44-8fa0-{i:012x}"), "file_processors": [],
                "slicer": "SuperSlicer", "slicer_version": "2.5.59",
                "gcode_start_byte": 110_805 + i, "gcode_end_byte": size - 15_000,
                "layer_count": 100 + i % 400, "object_height": 24.5, "estimated_time": 3_000 + i * 37,
                "nozzle_diameter": 0.4, "layer_height": 0.15, "first_layer_height": 0.2,
                "first_layer_extr_temp": 245.0, "first_layer_bed_temp": 100.0, "chamber_temp": 40.0,
                "filament_name": "Generic PLA", "filament_type": "PLA",
                "filament_colors": ["#3A80CA"], "extruder_colors": ["#FFE3CA"], "filament_temps": [0],
                "referenced_tools": [], "mmu_print": 0, "filament_total": 42_845.38 + i as f64,
                "filament_weight_total": 107.18, "filament_weights": [107.18],
                "printer_vendor": "", "printer_model": "", "printer_variant": "0.4",
                "thumbnails": [thumb(32, 24, 2_368), thumb(64, 64, 5_958), thumb(400, 300, 68_629)],
                "print_start_time": 1_700_000_100.5 + i as f64, "job_id": format!("{i:06X}"),
            });
            let rel = app.files.relative_path("gcodes", &gcodes.join(&name));
            let stored = StoredMetadata::new(md.as_object().unwrap());
            app.files.metadata.lock().unwrap().insert(rel, stored);
        }

        let runs = 30;
        let (mut list, mut body) = (Vec::new(), Vec::new());
        let mut bytes = 0;
        for _ in 0..runs {
            let start = Instant::now();
            let result = list_directory(&app, &gcodes, "gcodes", true, false).unwrap();
            let listed = Instant::now();
            bytes = crate::web::result_body(crate::api::Answer::Json(result)).len();
            list.push(listed - start);
            body.push(listed.elapsed());
        }
        let median = |v: &mut Vec<Duration>| {
            v.sort();
            v[v.len() / 2].as_secs_f64() * 1000.0
        };
        let (l, b) = (median(&mut list), median(&mut body));
        println!(
            "extended listing of {count} files, {bytes} bytes, median of {runs}: \
             {:.1} ms = {l:.1} ms listing + {b:.1} ms answer",
            l + b
        );
    }

    #[tokio::test]
    async fn metascan_rejects_path_traversal_and_normalizes_relative_paths() {
        use crate::api::{Args, Request, RequestType, Transport};
        use crate::auth::Access;
        use crate::server::App;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let gcodes = app.files.gcodes_dir().to_path_buf();
        std::fs::create_dir_all(gcodes.join("sub")).unwrap();
        std::fs::write(gcodes.join("a.gcode"), "G28\n").unwrap();
        std::fs::write(dir.path().join("config/evil.gcode"), "G28\n").unwrap();

        let req = |filename: &str| Request {
            endpoint: "/server/files/metascan".into(),
            kind: RequestType::Post,
            args: Args(json!({"filename": filename}).as_object().unwrap().clone()),
            transport: Transport::Http,
            conn: None,
            access: Access::default(),
        };

        assert_eq!(metascan(app.clone(), req("../config/evil.gcode")).await.unwrap_err().status, 400);
        assert_eq!(metascan(app.clone(), req("/etc/passwd")).await.unwrap_err().status, 400);

        let res = metascan(app.clone(), req("sub/../a.gcode")).await.unwrap();
        assert_eq!(res["filename"], "a.gcode");
        assert!(app.files.get_metadata("a.gcode").is_some());
    }

    #[tokio::test]
    async fn move_copy_into_directory_resolves_destination_file() {
        use crate::api::{Args, Request, RequestType, Transport};
        use crate::auth::Access;
        use crate::server::App;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().to_path_buf(),
            config_file: dir.path().join("x.conf"),
            log_file: None,
            database: None,
        };
        let app = App::new(Config::parse("[server]\n").unwrap(), paths).unwrap();
        let gcodes = app.files.gcodes_dir().to_path_buf();
        std::fs::create_dir_all(gcodes.join("sub")).unwrap();
        std::fs::write(gcodes.join("sub/other.gcode"), "G28\n").unwrap();

        let req = Request {
            endpoint: "/server/files/move".into(),
            kind: RequestType::Post,
            args: Args(json!({"source": "gcodes/sub/other.gcode", "dest": "gcodes"}).as_object().unwrap().clone()),
            transport: Transport::Http,
            conn: None,
            access: Access::default(),
        };
        let res = move_copy(app.clone(), req).await.unwrap();
        assert_eq!(res["item"]["path"], "other.gcode");
        assert!(gcodes.join("other.gcode").is_file());
        assert!(!gcodes.join("sub/other.gcode").exists());
    }

    #[test]
    fn write_zip_cleans_temp_file_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("zip-temp");
        // Missing parent directory for dest forces move_path to fail.
        let dest = dir.path().join("nonexistent/out.zip");
        assert!(write_zip(&[], &dest, &temp, false).is_err());
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn path_locks_serialize_same_key_and_allow_different_keys() {
        let locks = PathLocks::default();
        let g1 = locks.lock("a.gcode").await;
        // Different key can be locked concurrently while "a.gcode" is held.
        let g2 = tokio::time::timeout(Duration::from_millis(100), locks.lock("b.gcode"))
            .await
            .expect("different key should not block");
        // Same key must wait until g1 is dropped.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), locks.lock("a.gcode")).await.is_err(),
            "same key should block while held"
        );
        drop(g1);
        drop(g2);
        let _g1_again = tokio::time::timeout(Duration::from_millis(100), locks.lock("a.gcode"))
            .await
            .expect("same key should unlock after drop");
    }
}
